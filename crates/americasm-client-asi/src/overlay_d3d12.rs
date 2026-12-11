//! Standalone cross-fork D3D12 `IDXGISwapChain::Present` & `ResizeBuffers` overlay hook.
//!
//! - Completely dormant in Singleplayer (`!enabled`) and whenever the host emulator fork sets
//!   `CTA_MP_HOST_UI_ACTIVE=1` / `cta_mp_set_host_ui_active(true)` (zero double-draw!).
//! - Resolves `IDXGISwapChain::Present`, `IDXGISwapChain::ResizeBuffers`, and
//!   `ID3D12CommandQueue::ExecuteCommandLists` dynamically via a temporary dummy D3D12 swapchain
//!   (0 hardcoded RVAs) and installs panic-safe [`americasm_hook::EntryDetour::install_safe`] detours.
//! - Composites the flat Design #2 RGBA8 [`OverlayCanvas`] onto the live swapchain backbuffer
//!   right before `Present` with resize-safe RTV teardown and zero-leak cleanup on detach.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use americasm_hook::{EntryDetour, HookRegs};
use americasm_nui::{
    FallbackRenderMode, NotificationSeverity, ProtonFallbackBridge, detect_host_runtime_env,
};

use crate::discovery::{ResolvedWorld3dSync, is_readable_range};
use crate::host_abi::is_host_ui_active;
use crate::overlay_input::{
    InputTracker, NuiInputGate, ensure_wndproc_hooked, process_window_message_with_nui,
    read_clipboard_text, sync_cursor_visibility, uninstall_wndproc_hook,
};
use crate::overlay_ui::{
    CameraProjectionSnapshot, InWorldHudSnapshot, LoadingScreenTheme, LoadingStage, OverlayCanvas,
    OverlayCommand, StandaloneOverlayUi,
};

/// Embedded HLSL shader compositing the RGBA8 Design #2 overlay texture over the D3D12 backbuffer.
#[cfg(all(windows, target_arch = "x86_64"))]
const OVERLAY_HLSL: &str = r#"
Texture2D<float4> g_overlay : register(t0);
SamplerState g_samp : register(s0);

struct VsOut {
    float4 pos : SV_Position;
    float2 uv  : TEXCOORD0;
};

VsOut VSMain(uint id : SV_VertexID) {
    VsOut o;
    float2 uv = float2((id << 1) & 2, id & 2);
    o.uv = uv;
    o.pos = float4(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0, 0.0, 1.0);
    return o;
}

float4 PSMain(VsOut i) : SV_Target {
    return g_overlay.Sample(g_samp, i.uv);
}
"#;

static OVERLAY_HOOKS_INSTALLED: AtomicBool = AtomicBool::new(false);
static OVERLAY_CAPTURES_INPUT: AtomicBool = AtomicBool::new(false);
static OVERLAY_CREATOR_OPEN: AtomicBool = AtomicBool::new(false);
static NUI_HAS_FOCUS: AtomicBool = AtomicBool::new(false);
static NUI_HAS_CURSOR: AtomicBool = AtomicBool::new(false);
static NUI_KEEP_INPUT: AtomicBool = AtomicBool::new(false);
/// Set when a `Shift+Esc` release could not be queued under a lock; [`drain_pending_commands`]
/// turns it into [`OverlayCommand::EmergencyReleaseNuiFocus`].
static NUI_EMERGENCY_RELEASE_PENDING: AtomicBool = AtomicBool::new(false);
static GAME_PAUSED: AtomicBool = AtomicBool::new(false);
static MEASURED_FPS: AtomicU32 = AtomicU32::new(0);
static CAPTURED_GAME_HWND: AtomicIsize = AtomicIsize::new(0);
static LIVE_CAMERA_SOURCE: OnceLock<Mutex<Option<(usize, ResolvedWorld3dSync)>>> = OnceLock::new();

/// Size in bytes of a single `grcViewport` entry in the render-thread double-buffered array.
pub const GRC_VIEWPORT_STRIDE: usize = 0x730;
/// Offset of `grcViewport` inside `CViewportGame` (verified via `viewport_get_grc`: `lea rax, [rcx+0x10]`).
pub const CVIEWPORT_GRC_OFF: usize = 0x10;
/// Offset of column-major 4x4 `m_View` matrix inside `grcViewport`.
pub const GRC_VP_VIEW_OFF: usize = 0x040;
/// Offset of column-major 4x4 `m_Projection` matrix inside `grcViewport`.
pub const GRC_VP_PROJ_OFF: usize = 0x080;
/// Offset of column-major 4x4 `m_CameraMtx` inside `grcViewport` (`+0x0f0` = world camera pos).
pub const GRC_VP_CAMERA_MTX_OFF: usize = 0x0C0;
/// Offset of world camera position `[x, y, z, 1.0]` inside `grcViewport`.
pub const GRC_VP_CAMERA_POS_OFF: usize = 0x0F0;

/// Multiplies two column-major 4x4 matrices `p * v` (matching `grcViewport::RegenerateMatrices`).
#[inline]
pub fn mul_mat4_col_major(p: &[[f32; 4]; 4], v: &[[f32; 4]; 4]) -> [[f32; 4]; 4] {
    let mut out = [[0.0f32; 4]; 4];
    for col in 0..4 {
        for row in 0..4 {
            out[col][row] = p[0][row] * v[col][0]
                + p[1][row] * v[col][1]
                + p[2][row] * v[col][2]
                + p[3][row] * v[col][3];
        }
    }
    out
}

/// Pure 3D-to-2D screen projection for column-major `ViewProj = P * V`.
///
/// - Rejects points on or behind the near plane (`w <= 0.01`) or with non-finite coordinates.
/// - Maps clip coordinates through perspective divide to NDC `[-1, 1]` and scales to viewport
///   pixels `(sx, sy)` (`+Y` downward) plus NDC depth `ndc_z`.
#[inline]
pub fn world_to_screen(
    world_pos: [f32; 3],
    view_proj: &[[f32; 4]; 4],
    vp_w: f32,
    vp_h: f32,
) -> Option<(f32, f32, f32)> {
    if !vp_w.is_finite()
        || !vp_h.is_finite()
        || vp_w <= 0.0
        || vp_h <= 0.0
        || !world_pos[0].is_finite()
        || !world_pos[1].is_finite()
        || !world_pos[2].is_finite()
    {
        return None;
    }
    let wx = world_pos[0];
    let wy = world_pos[1];
    let wz = world_pos[2];

    let cx = view_proj[0][0] * wx + view_proj[1][0] * wy + view_proj[2][0] * wz + view_proj[3][0];
    let cy = view_proj[0][1] * wx + view_proj[1][1] * wy + view_proj[2][1] * wz + view_proj[3][1];
    let cz = view_proj[0][2] * wx + view_proj[1][2] * wy + view_proj[2][2] * wz + view_proj[3][2];
    let cw = view_proj[0][3] * wx + view_proj[1][3] * wy + view_proj[2][3] * wz + view_proj[3][3];

    if !cw.is_finite() || cw <= 0.01 {
        return None;
    }

    let inv_w = 1.0 / cw;
    let ndc_x = cx * inv_w;
    let ndc_y = cy * inv_w;
    let ndc_z = cz * inv_w;
    if !ndc_x.is_finite() || !ndc_y.is_finite() || !ndc_z.is_finite() {
        return None;
    }

    let sx = (ndc_x * 0.5 + 0.5) * vp_w;
    let sy = (0.5 - ndc_y * 0.5) * vp_h;
    if !sx.is_finite() || !sy.is_finite() {
        return None;
    }
    Some((sx, sy, ndc_z))
}

/// Registers the live PE base and AOB-resolved V2.3 camera symbols so DX12 `Present` can sample
/// `grcViewport` directly at native framerate. Pass `None` on detach.
pub fn set_live_camera_source(source: Option<(usize, ResolvedWorld3dSync)>) {
    let cell = LIVE_CAMERA_SOURCE.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = cell.lock() {
        *guard = source;
    }
}

/// Reads a live `grcViewport` snapshot (`ViewProj = P * V`, `cam_pos`, `cam_fwd`) using only
/// AOB-resolved RVAs from [`ResolvedWorld3dSync`]. Returns `None` gracefully if unavailable.
pub fn read_live_camera_snapshot(
    base: usize,
    w3d: &ResolvedWorld3dSync,
    prefer_render_thread: bool,
) -> Option<CameraProjectionSnapshot> {
    if base == 0 {
        return None;
    }
    let vp_ptr = if prefer_render_thread {
        resolve_render_thread_viewport_ptr(base, w3d)
            .or_else(|| resolve_primary_game_viewport_ptr(base, w3d))
    } else {
        resolve_primary_game_viewport_ptr(base, w3d)
            .or_else(|| resolve_render_thread_viewport_ptr(base, w3d))
    }?;
    read_grc_viewport_at(vp_ptr)
}

fn resolve_render_thread_viewport_ptr(base: usize, w3d: &ResolvedWorld3dSync) -> Option<usize> {
    let arr_rva = w3d.render_thread_viewports?;
    let idx_rva = w3d.render_thread_buf_idx?;
    let idx_addr = base.checked_add(idx_rva)?;
    if !is_readable_range(idx_addr, 4) {
        return None;
    }
    // SAFETY: verified committed readable 4-byte `i32` buffer index via `is_readable_range`.
    let idx = unsafe { std::ptr::read_unaligned(idx_addr as *const i32) };
    if !(0..4).contains(&idx) {
        return None;
    }
    let vp_addr = base
        .checked_add(arr_rva)?
        .checked_add((idx as usize).checked_mul(GRC_VIEWPORT_STRIDE)?)?;
    Some(vp_addr)
}

fn resolve_primary_game_viewport_ptr(base: usize, w3d: &ResolvedWorld3dSync) -> Option<usize> {
    let ptr_rva = w3d.primary_game_viewport?;
    let slot_addr = base.checked_add(ptr_rva)?;
    if !is_readable_range(slot_addr, 8) {
        return None;
    }
    // SAFETY: verified committed readable pointer slot via `is_readable_range`.
    let cvp = unsafe { std::ptr::read_unaligned(slot_addr as *const usize) };
    if cvp < 0x10000 {
        return None;
    }
    cvp.checked_add(CVIEWPORT_GRC_OFF)
}

fn read_grc_viewport_at(vp_addr: usize) -> Option<CameraProjectionSnapshot> {
    if !is_readable_range(vp_addr, GRC_VP_CAMERA_POS_OFF + 16) {
        return None;
    }
    // SAFETY: verified committed readable `[vp_addr, vp_addr + 0x100)` via `is_readable_range`.
    unsafe {
        let view = std::ptr::read_unaligned((vp_addr + GRC_VP_VIEW_OFF) as *const [[f32; 4]; 4]);
        let proj = std::ptr::read_unaligned((vp_addr + GRC_VP_PROJ_OFF) as *const [[f32; 4]; 4]);
        let cam_mtx =
            std::ptr::read_unaligned((vp_addr + GRC_VP_CAMERA_MTX_OFF) as *const [[f32; 4]; 4]);
        let cam_pos = [cam_mtx[3][0], cam_mtx[3][1], cam_mtx[3][2]];
        if !cam_pos.iter().all(|v| v.is_finite()) {
            return None;
        }
        // RAGE camera looks along -Z in camera local space -> forward is `-cam_mtx[2]`.
        let mut cam_fwd = [-cam_mtx[2][0], -cam_mtx[2][1], -cam_mtx[2][2]];
        let len =
            (cam_fwd[0] * cam_fwd[0] + cam_fwd[1] * cam_fwd[1] + cam_fwd[2] * cam_fwd[2]).sqrt();
        if len > 1e-4 && len.is_finite() {
            cam_fwd[0] /= len;
            cam_fwd[1] /= len;
            cam_fwd[2] /= len;
        } else {
            cam_fwd = [0.0, 1.0, 0.0];
        }
        let view_proj = mul_mat4_col_major(&proj, &view);
        if !view_proj
            .iter()
            .flat_map(|c| c.iter())
            .all(|v| v.is_finite())
        {
            return None;
        }
        Some(CameraProjectionSnapshot {
            view_proj,
            cam_pos,
            cam_fwd,
        })
    }
}

/// Returns `true` when gameplay controls (such as Lua `IsControlJustPressed` or weapon fire)
/// must be suppressed because chat, `F8` console, character creator, startup browser, pause menu,
/// or focused NUI is active.
/// Why gameplay input is suppressed, for diagnostics: `(paused, nui_focus, overlay_capture)`.
pub fn gameplay_input_suppression_reasons() -> (bool, bool, bool) {
    (
        GAME_PAUSED.load(Ordering::Acquire),
        NUI_HAS_FOCUS.load(Ordering::Acquire) && !NUI_KEEP_INPUT.load(Ordering::Acquire),
        is_overlay_capturing_input(),
    )
}

pub fn is_gameplay_input_suppressed() -> bool {
    if GAME_PAUSED.load(Ordering::Acquire) {
        return true;
    }
    if NUI_HAS_FOCUS.load(Ordering::Acquire) && !NUI_KEEP_INPUT.load(Ordering::Acquire) {
        return true;
    }
    is_overlay_capturing_input()
}

#[inline]
fn sync_overlay_ui_flags(ui: &StandaloneOverlayUi) {
    OVERLAY_CAPTURES_INPUT.store(ui.captures_input(), Ordering::Release);
    OVERLAY_CREATOR_OPEN.store(ui.creator_open, Ordering::Release);
}

/// Returns `true` when the standalone D3D12 overlay itself is capturing mouse/keyboard input
/// (Startup Browser, Loading, Chat, F8 Console, or Character Creator).
///
/// Lock-free atomic mirror so D3D12 `Present()` lock contention never leaks gameplay input
/// or causes false negatives during rasterization.
pub fn is_overlay_capturing_input() -> bool {
    let _ = overlay_state_lock();
    OVERLAY_CAPTURES_INPUT.load(Ordering::Acquire)
}

/// Returns `true` while the standalone RP Character Creator modal is open.
///
/// Lock-free atomic mirror so D3D12 `Present()` lock contention never causes the script tick
/// to see false `creator_closed` / `creator_opened` flaps or unfreeze the player mid-creation.
pub fn is_creator_open() -> bool {
    let _ = overlay_state_lock();
    OVERLAY_CREATOR_OPEN.load(Ordering::Acquire)
}

static PHOTO_MODE_ACTIVE: AtomicBool = AtomicBool::new(false);
static PHOTO_MODE_HINT: AtomicBool = AtomicBool::new(false);

/// Photo mode hides our in-world HUD; `hint` shows the short key legend.
pub fn set_photo_mode(active: bool, hint: bool) {
    PHOTO_MODE_ACTIVE.store(active, Ordering::Release);
    PHOTO_MODE_HINT.store(active && hint, Ordering::Release);
}

/// `(active, hint_visible)` for the HUD renderer.
pub fn photo_mode_state() -> (bool, bool) {
    (
        PHOTO_MODE_ACTIVE.load(Ordering::Acquire),
        PHOTO_MODE_HINT.load(Ordering::Acquire),
    )
}

/// Returns `true` while the game's native frontend / pause menu is active.
pub fn is_game_paused() -> bool {
    GAME_PAUSED.load(Ordering::Acquire)
}

/// Updates whether the game's native frontend / pause menu is currently active.
pub fn set_game_paused(paused: bool) {
    GAME_PAUSED.store(paused, Ordering::Release);
}

/// Returns the latest measured D3D12 `Present()` FPS (0 before hooks run).
pub fn current_fps() -> u32 {
    MEASURED_FPS.load(Ordering::Relaxed)
}

/// Synchronizes live WebView2 NUI focus/cursor/keep-input flags consulted by `WndProc` and cursor visibility.
pub fn set_nui_focus_state(has_focus: bool, has_cursor: bool, keep_input: bool) {
    NUI_HAS_FOCUS.store(has_focus, Ordering::Release);
    NUI_HAS_CURSOR.store(has_cursor, Ordering::Release);
    NUI_KEEP_INPUT.store(keep_input, Ordering::Release);
}

/// Lock-free `Shift+Esc` path: stops routing input to the NUI at once and queues the full release
/// for the next [`drain_pending_commands`], even while `overlay_state_lock()` or `runtime_lock()`
/// is busy.
pub fn request_emergency_nui_release() {
    set_nui_focus_state(false, false, false);
    NUI_EMERGENCY_RELEASE_PENDING.store(true, Ordering::Release);
}

/// Returns the live game window `HWND` captured from D3D12 `IDXGISwapChain::GetDesc`, or `0`.
pub fn captured_game_hwnd() -> usize {
    let raw = CAPTURED_GAME_HWND.load(Ordering::Acquire);
    if raw > 0 { raw as usize } else { 0 }
}

/// Returns `true` when the standalone D3D12 overlay hooks are installed and active.
pub fn is_overlay_active() -> bool {
    OVERLAY_HOOKS_INSTALLED.load(Ordering::Acquire)
}

/// Evaluates whether the standalone overlay is permitted to activate (requires MP enabled AND
/// host built-in UI NOT active AND not detaching).
pub fn should_activate_overlay(mp_enabled: bool, host_ui_active: bool, detaching: bool) -> bool {
    mp_enabled && !host_ui_active && !detaching
}

struct SharedOverlayState {
    ui: StandaloneOverlayUi,
    input: InputTracker,
    canvas: OverlayCanvas,
    hud: InWorldHudSnapshot,
    pending_commands: Vec<OverlayCommand>,
    proton_bridge: ProtonFallbackBridge,
}

static OVERLAY_STATE: OnceLock<Mutex<SharedOverlayState>> = OnceLock::new();

fn overlay_state_lock() -> &'static Mutex<SharedOverlayState> {
    OVERLAY_STATE.get_or_init(|| {
        let host_env = detect_host_runtime_env();
        let bridge = ProtonFallbackBridge::new(host_env, false);
        let ui = StandaloneOverlayUi::new(crate::discovery::default_masterlist_url());
        sync_overlay_ui_flags(&ui);
        Mutex::new(SharedOverlayState {
            ui,
            input: InputTracker::default(),
            canvas: OverlayCanvas::new(1280, 720),
            hud: InWorldHudSnapshot::default(),
            pending_commands: Vec::new(),
            proton_bridge: bridge,
        })
    })
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis().min(u128::from(u64::MAX)) as u64)
}

/// Updates the `ProtonFallbackBridge` WebView2 availability flag so that under Wine/Proton
/// when WebView2 is absent (`mode=ProtonNativeDx12Fallback`), NUI banners/chat/toasts/focus
/// render automatically through the native DX12 overlay.
pub fn sync_proton_fallback_webview2(webview2_available: bool) {
    if let Ok(mut st) = overlay_state_lock().try_lock() {
        let host_env = detect_host_runtime_env();
        let desired = americasm_nui::select_fallback_render_mode(host_env, webview2_available);
        if st.proton_bridge.mode() != desired {
            st.proton_bridge = ProtonFallbackBridge::new(host_env, webview2_available);
            if st.proton_bridge.is_proton_dx12_fallback() {
                st.proton_bridge.set_banner(
                    "proton_mode",
                    "Proton Native DX12 NUI Fallback",
                    "WebView2 absent — rendering NUI overlays via DX12",
                    0x2F80_EDFF,
                );
            }
            crate::diag_log::log(
                "nui_proton_fallback",
                &format!("env={host_env} webview2={webview2_available} mode={desired}"),
            );
        }
    }
}

/// Returns the active [`FallbackRenderMode`] tracked by the DX12 overlay's [`ProtonFallbackBridge`].
pub fn proton_fallback_mode() -> FallbackRenderMode {
    overlay_state_lock()
        .try_lock()
        .map_or(FallbackRenderMode::HeadlessFallback, |st| {
            st.proton_bridge.mode()
        })
}

/// Updates the in-world HUD snapshot pushed from the script tick thread, automatically attaching
/// native DX12 [`ProtonFallbackBridge::build_render_commands`] when `ProtonNativeDx12Fallback`
/// is active.
pub fn update_hud_snapshot(mut snapshot: InWorldHudSnapshot) {
    if let Ok(mut st) = overlay_state_lock().try_lock() {
        if st.proton_bridge.is_proton_dx12_fallback()
            && snapshot.proton_fallback_commands.is_empty()
        {
            snapshot.proton_fallback_commands =
                st.proton_bridge.build_render_commands(now_unix_ms());
        }
        st.hud = snapshot;
    }
}

/// Transitions the standalone overlay into Loading state for `endpoint` / `server_name`
/// (used by Quick-Play Hub / `AMERICASM_SERVER` auto-connect and programmatic connects).
pub fn notify_begin_loading(endpoint: &str, server_name: &str) {
    if let Ok(mut st) = overlay_state_lock().lock() {
        st.ui.begin_loading(endpoint, server_name);
        sync_overlay_ui_flags(&st.ui);
    }
}

/// Transitions the standalone overlay into Loading state with a specific stage.
pub fn notify_loading_stage(stage: LoadingStage) {
    if let Ok(mut st) = overlay_state_lock().lock() {
        st.ui.set_loading_stage(stage);
        sync_overlay_ui_flags(&st.ui);
    }
}

/// Updates resource sync `(synced, total)` counters displayed on the Loading screen.
pub fn notify_loading_resource_progress(synced: usize, total: usize) {
    if let Ok(mut st) = overlay_state_lock().try_lock() {
        st.ui.set_loading_resource_progress(synced, total);
    }
}

/// Updates the running resource download shown on the Loading screen (`None` when none runs).
pub fn notify_loading_download(download: Option<crate::join_gate::LoadingDownload>) {
    if let Ok(mut st) = overlay_state_lock().try_lock() {
        st.ui.set_loading_download(download);
    }
}

/// Shows (non-empty) or clears the Loading screen's "resources did not load" panel.
pub fn notify_loading_failures(failures: Vec<(String, String)>) {
    if let Ok(mut st) = overlay_state_lock().lock() {
        st.ui.set_loading_failures(failures);
        sync_overlay_ui_flags(&st.ui);
    }
}

/// Applies a parsed server-authoritative [`LoadingScreenTheme`] from `GlobalState["americasm:loading_screen"]`.
pub fn notify_loading_theme(theme: Option<LoadingScreenTheme>) {
    if let Ok(mut st) = overlay_state_lock().lock()
        && st.ui.loading_theme != theme
    {
        st.ui.set_loading_theme(theme);
    }
}

/// Transitions the standalone overlay into InWorld HUD mode.
pub fn notify_entered_world() {
    crate::process_audio::set_muted(false);
    if let Ok(mut st) = overlay_state_lock().lock() {
        st.ui.enter_world();
        sync_overlay_ui_flags(&st.ui);
    }
}

/// Transitions the standalone overlay back to the Startup Server Browser.
pub fn notify_disconnected(reason: Option<String>) {
    crate::process_audio::set_muted(true);
    if let Ok(mut st) = overlay_state_lock().lock() {
        st.ui.return_to_browser(reason);
        sync_overlay_ui_flags(&st.ui);
    }
}

/// Shows the Flat Industrial **Reconnect / Back to Browser** card after an unexpected disconnect or server restart.
pub fn notify_unexpected_disconnect(endpoint: String, server_name: String, reason: String) {
    crate::process_audio::set_muted(true);
    if let Ok(mut st) = overlay_state_lock().lock() {
        st.ui.show_disconnect_card(endpoint, server_name, reason);
        sync_overlay_ui_flags(&st.ui);
    }
}

/// Configures the isolated `<data-mp>\known_servers.json` persistence path for browser favorites & recents.
pub fn configure_known_servers_path(path: &Path) {
    if let Ok(mut st) = overlay_state_lock().lock() {
        st.ui.configure_known_servers_path(path);
    }
}

/// Appends a line to the `F8` client console log buffer.
pub fn push_console_log(line: String) {
    if let Ok(mut st) = overlay_state_lock().try_lock() {
        st.ui.push_console_log(line);
    }
}

/// Appends a chat line received from the server into the standalone overlay chat box.
pub fn push_incoming_chat(line: String) {
    if let Ok(mut st) = overlay_state_lock().try_lock() {
        if st.proton_bridge.is_proton_dx12_fallback() {
            let (sender, msg) = line
                .split_once(':')
                .map_or(("Server", line.as_str()), |(s, m)| (s.trim(), m.trim()));
            st.proton_bridge
                .push_chat(sender, "global", msg, now_unix_ms());
        }
        st.ui.push_chat_line(line);
    }
}

/// Opens the standalone Design #2 RP Character Creator modal on first login.
pub fn notify_character_required(default_name: &str) {
    if let Ok(mut st) = overlay_state_lock().lock() {
        st.ui.open_character_creator(default_name);
        st.ui.apply_default_starter_outfit();
        sync_overlay_ui_flags(&st.ui);
        let draft = st.ui.creator_appearance;
        st.pending_commands
            .push(OverlayCommand::PreviewCharacterAppearance(draft));
    }
}

/// Closes the standalone RP Character Creator modal once character creation succeeds or loads.
pub fn notify_character_ready() {
    if let Ok(mut st) = overlay_state_lock().lock() {
        st.ui.close_character_creator();
        sync_overlay_ui_flags(&st.ui);
    }
}

/// Shows an error banner inside the RP Character Creator modal.
pub fn notify_character_error(msg: String) {
    if let Ok(mut st) = overlay_state_lock().lock() {
        st.ui.set_creator_error(msg);
    }
}

/// The outfit the Creator's new ped wears (a game character's look), read back after a swap.
pub fn notify_creator_outfit(model: u64, outfit: u32) {
    if let Ok(mut st) = overlay_state_lock().lock() {
        st.ui.note_creator_outfit(model, outfit);
    }
}

/// The server's `[characters]` rules for the Creator's character list.
pub fn set_creator_character_rules(
    game_characters: bool,
    locked: Vec<americasm_proto::ped_catalog::PedGroup>,
) {
    if let Ok(mut st) = overlay_state_lock().try_lock()
        && (st.ui.creator_game_characters != game_characters
            || st.ui.creator_locked_groups != locked)
    {
        st.ui.set_creator_character_rules(game_characters, locked);
    }
}

/// Pushes a client Lua `ShowNotification` toast to the in-world HUD.
pub fn push_toast(text: String) {
    if let Ok(mut st) = overlay_state_lock().try_lock() {
        if st.proton_bridge.is_proton_dx12_fallback() {
            st.proton_bridge.push_toast(
                NotificationSeverity::Info,
                "Notification",
                &text,
                now_unix_ms(),
                5_000,
            );
        }
        st.ui.push_toast(text);
    }
}

/// Updates the client Lua `ShowHelpText` prompt on the in-world HUD.
pub fn set_help_text(text: String) {
    if let Ok(mut st) = overlay_state_lock().try_lock() {
        st.ui.set_help_text(text);
    }
}

/// Flashes the crisp Flat Industrial combat hitmarker on the in-world HUD.
pub fn notify_hitmarker(lethal: bool) {
    if let Ok(mut st) = overlay_state_lock().try_lock() {
        st.ui.trigger_hitmarker(lethal);
    }
}

/// Triggers a non-blocking refresh of the masterlist + LAN server directory.
pub fn trigger_directory_refresh() {
    if let Ok(mut st) = overlay_state_lock().try_lock() {
        st.ui.trigger_directory_refresh();
    }
}

/// Drains queued [`OverlayCommand`]s produced by mouse/keyboard input for execution in `runtime`.
pub fn drain_pending_commands() -> Vec<OverlayCommand> {
    let mut out = match overlay_state_lock().try_lock() {
        Ok(mut st) => std::mem::take(&mut st.pending_commands),
        Err(_) => Vec::new(),
    };
    if NUI_EMERGENCY_RELEASE_PENDING.swap(false, Ordering::AcqRel)
        && !out.contains(&OverlayCommand::EmergencyReleaseNuiFocus)
    {
        out.push(OverlayCommand::EmergencyReleaseNuiFocus);
    }
    out
}

/// Computes the capped logical software-canvas resolution for the D3D12 overlay.
///
/// Layouts and fonts in `overlay_ui.rs` are designed for 1080p logical coordinates. On 1440p/4K
/// displays (`physical_h > 1080`), capping logical height to `1080` while preserving exact aspect
/// ratio makes the UI scale cleanly (2.0x at 4K `3840x2160` -> `1920x1080`) and cuts CPU software
/// rasterization + GPU upload bandwidth by 4x while the D3D12 hardware sampler stretches crisply
/// to the full swapchain viewport.
#[inline]
pub fn logical_overlay_size(physical_w: u32, physical_h: u32) -> (u32, u32) {
    let pw = physical_w.max(1);
    let ph = physical_h.max(1);
    if ph <= 1080 {
        return (pw, ph);
    }
    let log_h = 1080u32;
    let log_w = ((pw as f64 * 1080.0 / ph as f64).round() as u32).clamp(640, 2560);
    (log_w, log_h)
}

/// Invoked from [`crate::overlay_input`]'s Win32 `WndProc` hook. Returns `true` if consumed.
pub fn handle_live_wndproc_message(
    msg: u32,
    wparam: usize,
    lparam: isize,
    client_size: Option<(i32, i32)>,
) -> bool {
    if !is_overlay_active() || is_host_ui_active() || crate::runtime::is_detaching() {
        return false;
    }
    let is_discrete_input = matches!(
        msg,
        0x0100 | 0x0101 | 0x0102 | 0x0201 | 0x0202 | 0x0204 | 0x0205 | 0x020A
    );
    let mut guard = overlay_state_lock().try_lock();
    if guard.is_err() && is_discrete_input {
        // Bounded 4 ms retry so discrete hotkeys (T/F8/Z/N) and clicks/typing in Browser/Creator/Chat
        // are never dropped when D3D12 `Present()` is briefly rasterizing a dirty overlay frame.
        for _ in 0..16 {
            std::thread::sleep(std::time::Duration::from_micros(250));
            guard = overlay_state_lock().try_lock();
            if guard.is_ok() {
                break;
            }
        }
    }
    let Ok(mut st) = guard else {
        // The Present thread holds the lock while rasterizing: never drop the escape hatch,
        // and never leak discrete gameplay keys/clicks into the game while the overlay captures input.
        if msg == crate::overlay_input::WM_APP_NUI_SHIFT_ESC {
            request_emergency_nui_release();
            return true;
        }
        return is_discrete_input && is_overlay_capturing_input();
    };
    let canvas_size = (st.canvas.width, st.canvas.height);
    let nui_gate = NuiInputGate {
        has_focus: NUI_HAS_FOCUS.load(Ordering::Acquire),
        has_cursor: NUI_HAS_CURSOR.load(Ordering::Acquire),
        keep_input: NUI_KEEP_INPUT.load(Ordering::Acquire),
        game_paused: GAME_PAUSED.load(Ordering::Acquire),
    };
    let SharedOverlayState {
        ui,
        input,
        pending_commands,
        ..
    } = &mut *st;
    let res = process_window_message_with_nui(
        ui,
        input,
        nui_gate,
        msg,
        wparam,
        lparam,
        client_size,
        canvas_size,
        Instant::now(),
        read_clipboard_text,
    );
    sync_overlay_ui_flags(ui);
    if let Some(cmd) = res.command {
        if matches!(cmd, OverlayCommand::EmergencyReleaseNuiFocus) {
            set_nui_focus_state(false, false, false);
        }
        pending_commands.push(cmd);
    }
    res.consumed
}

// ---------------------------------------------------------------------------
// D3D12 hook manager + GPU compositing pipeline (Windows x86_64)
// ---------------------------------------------------------------------------

struct OverlayHooks {
    _present: EntryDetour,
    _resize_buffers: EntryDetour,
    _execute_cmd_lists: EntryDetour,
}

static HOOKS: OnceLock<Mutex<Option<OverlayHooks>>> = OnceLock::new();

#[cfg(all(windows, target_arch = "x86_64"))]
mod d3d12_backend {
    use std::ffi::c_void;
    use std::ptr;
    use std::sync::{Mutex, OnceLock};

    use windows::Win32::Foundation::{CloseHandle, HANDLE, RECT};
    use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
    use windows::Win32::Graphics::Direct3D::{
        D3D_FEATURE_LEVEL_11_0, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, ID3DBlob,
    };
    use windows::Win32::Graphics::Direct3D12::{
        D3D_ROOT_SIGNATURE_VERSION_1, D3D12_BLEND_DESC, D3D12_BLEND_INV_SRC_ALPHA, D3D12_BLEND_ONE,
        D3D12_BLEND_OP_ADD, D3D12_BLEND_SRC_ALPHA, D3D12_BOX, D3D12_COLOR_WRITE_ENABLE_ALL,
        D3D12_COMMAND_LIST_TYPE_DIRECT, D3D12_COMMAND_QUEUE_DESC, D3D12_COMPARISON_FUNC_NEVER,
        D3D12_CPU_DESCRIPTOR_HANDLE, D3D12_CULL_MODE_NONE,
        D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING, D3D12_DESCRIPTOR_HEAP_DESC,
        D3D12_DESCRIPTOR_HEAP_FLAG_NONE, D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
        D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
        D3D12_DESCRIPTOR_RANGE, D3D12_DESCRIPTOR_RANGE_TYPE_SRV, D3D12_FENCE_FLAG_NONE,
        D3D12_FILL_MODE_SOLID, D3D12_FILTER_MIN_MAG_MIP_POINT, D3D12_GRAPHICS_PIPELINE_STATE_DESC,
        D3D12_HEAP_FLAG_NONE, D3D12_HEAP_PROPERTIES, D3D12_HEAP_TYPE_DEFAULT,
        D3D12_HEAP_TYPE_READBACK, D3D12_HEAP_TYPE_UPLOAD, D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
        D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE, D3D12_RASTERIZER_DESC,
        D3D12_RENDER_TARGET_BLEND_DESC, D3D12_RESOURCE_BARRIER, D3D12_RESOURCE_BARRIER_0,
        D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES, D3D12_RESOURCE_BARRIER_FLAG_NONE,
        D3D12_RESOURCE_BARRIER_TYPE_TRANSITION, D3D12_RESOURCE_DESC,
        D3D12_RESOURCE_DIMENSION_BUFFER, D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_DEST,
        D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_GENERIC_READ,
        D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_PRESENT,
        D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATES,
        D3D12_RESOURCE_TRANSITION_BARRIER, D3D12_ROOT_DESCRIPTOR_TABLE, D3D12_ROOT_PARAMETER,
        D3D12_ROOT_PARAMETER_0, D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
        D3D12_ROOT_SIGNATURE_DESC, D3D12_ROOT_SIGNATURE_FLAG_NONE, D3D12_SHADER_BYTECODE,
        D3D12_SHADER_RESOURCE_VIEW_DESC, D3D12_SHADER_RESOURCE_VIEW_DESC_0,
        D3D12_SHADER_VISIBILITY_PIXEL, D3D12_SRV_DIMENSION_TEXTURE2D,
        D3D12_STATIC_BORDER_COLOR_TRANSPARENT_BLACK, D3D12_STATIC_SAMPLER_DESC,
        D3D12_SUBRESOURCE_FOOTPRINT, D3D12_TEX2D_SRV, D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        D3D12_TEXTURE_COPY_LOCATION, D3D12_TEXTURE_COPY_LOCATION_0,
        D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT, D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        D3D12_TEXTURE_LAYOUT_ROW_MAJOR, D3D12_TEXTURE_LAYOUT_UNKNOWN, D3D12_VIEWPORT,
        D3D12CreateDevice, D3D12SerializeRootSignature, ID3D12CommandAllocator, ID3D12CommandList,
        ID3D12CommandQueue, ID3D12DescriptorHeap, ID3D12Device, ID3D12Fence,
        ID3D12GraphicsCommandList, ID3D12PipelineState, ID3D12Resource, ID3D12RootSignature,
    };
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8A8_UNORM_SRGB,
        DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM_SRGB, DXGI_FORMAT_R10G10B10A2_UNORM,
        DXGI_SAMPLE_DESC,
    };
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1,
        DXGI_SWAP_EFFECT_FLIP_DISCARD, DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIFactory4,
        IDXGISwapChain, IDXGISwapChain3,
    };
    use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, WS_OVERLAPPEDWINDOW,
    };
    use windows::core::{Interface, PCSTR, PCWSTR};

    use super::{
        OVERLAY_HLSL, SharedOverlayState, ensure_wndproc_hooked, is_host_ui_active,
        overlay_state_lock, sync_cursor_visibility,
    };

    const VTABLE_SWAPCHAIN_PRESENT: usize = 8;
    const VTABLE_SWAPCHAIN_RESIZE_BUFFERS: usize = 13;
    const VTABLE_CMDQUEUE_EXECUTE: usize = 10;

    /// Resolved D3D12 / DXGI vtable method addresses obtained via temporary dummy swapchain.
    #[derive(Copy, Clone, Debug)]
    pub struct ResolvedD3d12Vtable {
        pub present: usize,
        pub resize_buffers: usize,
        pub execute_command_lists: usize,
    }

    /// Creates a temporary dummy D3D12 device, queue, hidden window, and swapchain solely to
    /// inspect the live OS `IDXGISwapChain` & `ID3D12CommandQueue` vtables, then destroys them.
    pub fn resolve_vtable_targets() -> Option<ResolvedD3d12Vtable> {
        // SAFETY: creating temporary isolated D3D12/DXGI objects and releasing them immediately.
        unsafe {
            let class_name: Vec<u16> = "STATIC\0".encode_utf16().collect();
            let title: Vec<u16> = "cta_asi_dummy\0".encode_utf16().collect();
            let hwnd = CreateWindowExW(
                Default::default(),
                PCWSTR(class_name.as_ptr()),
                PCWSTR(title.as_ptr()),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                64,
                64,
                None,
                None,
                None,
                None,
            )
            .ok()?;

            let res = (|| -> Option<ResolvedD3d12Vtable> {
                let factory: IDXGIFactory4 = CreateDXGIFactory1().ok()?;
                let mut device: Option<ID3D12Device> = None;
                D3D12CreateDevice(None, D3D_FEATURE_LEVEL_11_0, &mut device).ok()?;
                let device = device?;
                let qdesc = D3D12_COMMAND_QUEUE_DESC {
                    Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                    ..Default::default()
                };
                let queue: ID3D12CommandQueue = device.CreateCommandQueue(&qdesc).ok()?;
                let sc_desc = DXGI_SWAP_CHAIN_DESC1 {
                    Width: 64,
                    Height: 64,
                    Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                    BufferCount: 2,
                    Scaling: DXGI_SCALING_STRETCH,
                    SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                    ..Default::default()
                };
                let sc1 = factory
                    .CreateSwapChainForHwnd(&queue, hwnd, &sc_desc, None, None)
                    .ok()?;
                let sc: IDXGISwapChain = sc1.cast().ok()?;

                let sc_vtable = *(sc.as_raw() as *const *const usize);
                let q_vtable = *(queue.as_raw() as *const *const usize);
                if sc_vtable.is_null() || q_vtable.is_null() {
                    return None;
                }
                let present = *sc_vtable.add(VTABLE_SWAPCHAIN_PRESENT);
                let resize_buffers = *sc_vtable.add(VTABLE_SWAPCHAIN_RESIZE_BUFFERS);
                let execute_command_lists = *q_vtable.add(VTABLE_CMDQUEUE_EXECUTE);
                if present == 0 || resize_buffers == 0 || execute_command_lists == 0 {
                    return None;
                }
                Some(ResolvedD3d12Vtable {
                    present,
                    resize_buffers,
                    execute_command_lists,
                })
            })();

            let _ = DestroyWindow(hwnd);
            res
        }
    }

    struct GpuCompositor {
        device_raw: usize,
        device: ID3D12Device,
        cmd_allocs: Vec<ID3D12CommandAllocator>,
        frame_fence_values: Vec<u64>,
        last_inworld_upload_at: Option<std::time::Instant>,
        cmd_list: ID3D12GraphicsCommandList,
        fence: ID3D12Fence,
        fence_value: u64,
        fence_event: HANDLE,
        root_sig: ID3D12RootSignature,
        pso: ID3D12PipelineState,
        rtv_format: DXGI_FORMAT,
        rtv_heap: ID3D12DescriptorHeap,
        rtv_stride: usize,
        backbuffers: Vec<ID3D12Resource>,
        srv_heap: ID3D12DescriptorHeap,
        overlay_tex: Option<ID3D12Resource>,
        upload_bufs: Vec<ID3D12Resource>,
        upload_mapped: Vec<*mut u8>,
        tex_width: u32,
        tex_height: u32,
        upload_row_pitch: u32,
        tex_in_srv_state: bool,
        /// A command list was executed but its fence signal failed, so nothing tells us when
        /// the GPU is done with it. No new work is submitted until a later signal covers it.
        unsignaled_submit: bool,
    }

    // SAFETY: `GpuCompositor` is synchronized strictly behind `RENDERER` mutex.
    unsafe impl Send for GpuCompositor {}

    impl Drop for GpuCompositor {
        fn drop(&mut self) {
            // SAFETY: wait for any in-flight GPU work before unmapping/releasing resources.
            let idle = !self.unsignaled_submit
                && (self.fence_value == 0
                    || unsafe {
                        wait_for_fence_value(&self.fence, self.fence_event, self.fence_value)
                    });
            if !idle {
                // The GPU may still read our upload buffers and texture, and record from our
                // allocators. Releasing them now is a use-after-free on the GPU; a one-off leak
                // of a stalled compositor is the safe trade. Backbuffers are also owned by the
                // swapchain, so dropping our references to them is fine.
                crate::diag_log::log(
                    "overlay_gpu_drop",
                    "GPU did not finish our last frame: leaking overlay buffers instead of freeing them",
                );
                std::mem::forget(std::mem::take(&mut self.upload_bufs));
                std::mem::forget(self.overlay_tex.take());
                std::mem::forget(std::mem::take(&mut self.cmd_allocs));
                std::mem::forget(self.cmd_list.clone());
                // Everything the in-flight list binds must outlive it as well.
                std::mem::forget(self.fence.clone());
                std::mem::forget(self.root_sig.clone());
                std::mem::forget(self.pso.clone());
                std::mem::forget(self.rtv_heap.clone());
                std::mem::forget(self.srv_heap.clone());
                self.upload_mapped.clear();
                self.backbuffers.clear();
                // The event may still be signalled by the driver later: keep the handle open.
                return;
            }
            for (up, mapped) in self.upload_bufs.iter().zip(self.upload_mapped.iter_mut()) {
                if !mapped.is_null() {
                    // SAFETY: matching Unmap for mapped per-backbuffer upload buffer before release.
                    unsafe { up.Unmap(0, None) };
                    *mapped = ptr::null_mut();
                }
            }
            self.backbuffers.clear();
            self.overlay_tex = None;
            self.upload_bufs.clear();
            self.upload_mapped.clear();
            if !self.fence_event.is_invalid() {
                // SAFETY: closing Win32 event handle created by CreateEventW.
                unsafe {
                    let _ = CloseHandle(self.fence_event);
                }
                self.fence_event = HANDLE::default();
            }
        }
    }

    #[derive(Default)]
    struct RendererSlot {
        /// DIRECT queues the game submitted on (device raw, queue) while the present queue is unknown.
        candidate_queues: Vec<(usize, ID3D12CommandQueue)>,
        /// The queue the game presents on: (swapchain raw, device raw, queue).
        present_queue: Option<(usize, usize, ID3D12CommandQueue)>,
        unresolved_presents: u32,
        /// Device last seen removed (TDR), so the reason is logged once.
        lost_device_raw: usize,
        compositor: Option<GpuCompositor>,
        fps_window_start: Option<std::time::Instant>,
        fps_frames: u32,
    }

    // SAFETY: `RendererSlot` is synchronized strictly behind `RENDERER` mutex.
    unsafe impl Send for RendererSlot {}

    static RENDERER: OnceLock<Mutex<RendererSlot>> = OnceLock::new();

    /// Set once the present queue is known, so `ExecuteCommandLists` stops looking at queues.
    static PRESENT_QUEUE_KNOWN: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);

    thread_local! {
        /// Last queue this thread submitted on. Fallback only: games usually submit the frame's
        /// final work on the present queue from the presenting thread.
        static LAST_SUBMIT_QUEUE: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    /// Bytes of the DXGI swapchain object searched for the D3D12 queue it presents on. DXGI
    /// keeps that pointer inside the object (0x140 on Windows 11 26300, other builds use other
    /// offsets) and no API returns it: `GetDevice` refuses `ID3D12CommandQueue`.
    const SWAPCHAIN_QUEUE_SCAN_BYTES: usize = 0x300;
    /// Distinct DIRECT queues remembered while looking for the present queue.
    const MAX_CANDIDATE_QUEUES: usize = 8;
    /// Presents to wait for a swapchain match before falling back to a heuristic.
    const PRESENT_QUEUE_FALLBACK_AFTER: u32 = 120;
    /// Longest wait on our own fence. Windows resets a hung GPU (TDR) after about 2 s, which
    /// completes the fence; never block the game's render thread forever.
    const FENCE_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

    fn renderer_lock() -> &'static Mutex<RendererSlot> {
        RENDERER.get_or_init(|| Mutex::new(RendererSlot::default()))
    }

    fn forget_present_queue(slot: &mut RendererSlot) {
        slot.present_queue = None;
        slot.candidate_queues.clear();
        slot.unresolved_presents = 0;
        PRESENT_QUEUE_KNOWN.store(false, std::sync::atomic::Ordering::Release);
    }

    pub fn shutdown_gpu_resources() {
        if let Ok(mut slot) = renderer_lock().lock() {
            slot.compositor = None;
            forget_present_queue(&mut slot);
        }
    }

    /// True when the DXGI swapchain object at `swapchain_raw` holds the pointer `queue_raw`.
    unsafe fn swapchain_holds_queue(swapchain_raw: usize, queue_raw: usize) -> bool {
        if queue_raw == 0
            || !crate::discovery::is_readable_range(swapchain_raw, SWAPCHAIN_QUEUE_SCAN_BYTES)
        {
            return false;
        }
        let words = swapchain_raw as *const usize;
        // SAFETY: the whole scanned range was just checked committed and readable.
        (0..SWAPCHAIN_QUEUE_SCAN_BYTES / 8)
            .any(|i| unsafe { ptr::read_volatile(words.add(i)) } == queue_raw)
    }

    /// Finds the queue `swapchain_raw` presents on among the DIRECT queues the game submitted
    /// on. The overlay must draw on that queue: on any other queue it writes the backbuffer
    /// with no ordering against the game's own frame, which AMD drivers can turn into a GPU hang.
    unsafe fn resolve_present_queue(
        slot: &mut RendererSlot,
        swapchain_raw: usize,
        dev_raw: usize,
    ) -> Option<ID3D12CommandQueue> {
        if let Some((sc, dev, ref queue)) = slot.present_queue {
            let queue = queue.clone();
            if sc == swapchain_raw && dev == dev_raw {
                return Some(queue);
            }
            // A new swapchain keeps the queue only when it presents on it too.
            if dev == dev_raw
                && unsafe { swapchain_holds_queue(swapchain_raw, queue.as_raw() as usize) }
            {
                slot.present_queue = Some((swapchain_raw, dev_raw, queue.clone()));
                return Some(queue);
            }
            forget_present_queue(slot);
            return None;
        }
        let candidates: Vec<ID3D12CommandQueue> = slot
            .candidate_queues
            .iter()
            .filter(|(dev, _)| *dev == dev_raw)
            .map(|(_, q)| q.clone())
            .collect();
        let mut method = "swapchain";
        let mut found = candidates
            .iter()
            .find(|q| unsafe { swapchain_holds_queue(swapchain_raw, q.as_raw() as usize) })
            .cloned();
        if found.is_none() {
            slot.unresolved_presents = slot.unresolved_presents.saturating_add(1);
            if slot.unresolved_presents < PRESENT_QUEUE_FALLBACK_AFTER {
                return None;
            }
            if candidates.len() == 1 {
                method = "only_direct_queue";
                found = candidates.first().cloned();
            } else {
                method = "presenting_thread";
                let last = LAST_SUBMIT_QUEUE.with(std::cell::Cell::get);
                found = candidates
                    .iter()
                    .find(|q| q.as_raw() as usize == last)
                    .cloned();
            }
            if found.is_none() {
                if slot.unresolved_presents == PRESENT_QUEUE_FALLBACK_AFTER {
                    crate::diag_log::log(
                        "present_queue",
                        &format!(
                            "unresolved direct_queues={} overlay=waiting",
                            candidates.len()
                        ),
                    );
                }
                return None;
            }
        }
        let queue = found?;
        crate::diag_log::log(
            "present_queue",
            &format!(
                "method={method} direct_queues={} queue=0x{:x}",
                candidates.len(),
                queue.as_raw() as usize
            ),
        );
        slot.present_queue = Some((swapchain_raw, dev_raw, queue.clone()));
        slot.candidate_queues.clear();
        slot.unresolved_presents = 0;
        PRESENT_QUEUE_KNOWN.store(true, std::sync::atomic::Ordering::Release);
        Some(queue)
    }

    pub fn on_execute_command_lists(queue_raw: usize) {
        if queue_raw == 0 {
            return;
        }
        LAST_SUBMIT_QUEUE.with(|c| c.set(queue_raw));
        if PRESENT_QUEUE_KNOWN.load(std::sync::atomic::Ordering::Acquire)
            || is_host_ui_active()
            || crate::runtime::is_detaching()
        {
            return;
        }
        let Ok(mut slot) = renderer_lock().try_lock() else {
            return;
        };
        if slot.present_queue.is_some()
            || slot.candidate_queues.len() >= MAX_CANDIDATE_QUEUES
            || slot
                .candidate_queues
                .iter()
                .any(|(_, q)| q.as_raw() as usize == queue_raw)
        {
            return;
        }
        // SAFETY: `queue_raw` is the live `this` pointer (`ID3D12CommandQueue*`) from `ExecuteCommandLists`.
        unsafe {
            let raw_ptr = queue_raw as *mut c_void;
            let Some(q_ref) = ID3D12CommandQueue::from_raw_borrowed(&raw_ptr) else {
                return;
            };
            if q_ref.GetDesc().Type != D3D12_COMMAND_LIST_TYPE_DIRECT {
                return;
            }
            let mut dev: Option<ID3D12Device> = None;
            if q_ref.GetDevice(&mut dev).is_err() {
                return;
            }
            let Some(dev) = dev else {
                return;
            };
            slot.candidate_queues
                .push((dev.as_raw() as usize, q_ref.clone()));
        }
    }

    pub fn on_resize_buffers() {
        if let Ok(mut slot) = renderer_lock().lock()
            && let Some(ref mut comp) = slot.compositor
        {
            // SAFETY: drain in-flight overlay command lists before releasing swapchain backbuffers.
            let idle = !comp.unsignaled_submit
                && unsafe { wait_for_fence_value(&comp.fence, comp.fence_event, comp.fence_value) };
            if !idle {
                // `ResizeBuffers` needs every backbuffer reference gone, so they are released
                // anyway: the swapchain owns them and the game drains its queue (which is also our
                // queue) before resizing. Our upload buffers stay alive with the compositor.
                crate::diag_log::log(
                    "overlay_gpu_resize",
                    "GPU had not finished our last frame when the swapchain resized",
                );
            }
            comp.backbuffers.clear();
            comp.frame_fence_values.fill(0);
            comp.last_inworld_upload_at = None;
        }
    }

    pub fn on_present(swapchain_raw: usize) {
        if swapchain_raw == 0 || is_host_ui_active() || crate::runtime::is_detaching() {
            return;
        }
        let Ok(mut slot) = renderer_lock().try_lock() else {
            return;
        };
        // SAFETY: `swapchain_raw` is the live `this` pointer (`IDXGISwapChain*`) from `Present`.
        unsafe {
            let raw_ptr = swapchain_raw as *mut c_void;
            let Some(sc_base) = IDXGISwapChain::from_raw_borrowed(&raw_ptr) else {
                return;
            };
            let Ok(sc3): Result<IDXGISwapChain3, _> = sc_base.cast() else {
                return;
            };
            let Ok(desc) = sc3.GetDesc1() else {
                return;
            };
            if desc.Width == 0 || desc.Height == 0 {
                return;
            }
            let Ok(full_desc) = sc3.GetDesc() else {
                return;
            };
            let hwnd_val = full_desc.OutputWindow.0 as isize;
            if hwnd_val != 0 {
                super::CAPTURED_GAME_HWND.store(hwnd_val, std::sync::atomic::Ordering::Release);
                let _ = ensure_wndproc_hooked(hwnd_val);
            }

            let Ok(device): Result<ID3D12Device, _> = sc3.GetDevice() else {
                return;
            };
            let dev_raw = device.as_raw() as usize;
            // After a GPU reset (TDR) the device is gone: record why once and stop drawing.
            if let Err(e) = device.GetDeviceRemovedReason() {
                if slot.lost_device_raw != dev_raw {
                    slot.lost_device_raw = dev_raw;
                    crate::diag_log::log(
                        "gpu_device_removed",
                        &format!("reason=0x{:08X} overlay=stopped", e.code().0 as u32),
                    );
                }
                slot.compositor = None;
                forget_present_queue(&mut slot);
                return;
            }
            let Some(queue) = resolve_present_queue(&mut slot, swapchain_raw, dev_raw) else {
                return;
            };

            // Measure smoothed D3D12 Present() FPS for `F8 netgraph`.
            let now_frame = std::time::Instant::now();
            slot.fps_frames = slot.fps_frames.saturating_add(1);
            match slot.fps_window_start {
                None => slot.fps_window_start = Some(now_frame),
                Some(start) => {
                    let elapsed = now_frame.saturating_duration_since(start);
                    if elapsed >= super::Duration::from_millis(500) {
                        let fps = ((slot.fps_frames as f64) / elapsed.as_secs_f64())
                            .round()
                            .clamp(0.0, 9999.0) as u32;
                        super::MEASURED_FPS.store(fps, std::sync::atomic::Ordering::Relaxed);
                        slot.fps_frames = 0;
                        slot.fps_window_start = Some(now_frame);
                    }
                }
            }

            // Ensure compositor, backbuffer RTVs, and overlay texture are initialized first so we
            // know whether an initial GPU upload is required before checking the UI fingerprint.
            let need_init = slot
                .compositor
                .as_ref()
                .is_none_or(|c| c.device_raw != dev_raw || c.rtv_format != desc.Format);
            if need_init {
                slot.compositor =
                    create_compositor(&device, dev_raw, desc.Format, desc.BufferCount);
            }
            let Some(ref mut comp) = slot.compositor else {
                return;
            };
            if comp.backbuffers.len() != desc.BufferCount as usize
                && !rebuild_backbuffer_rtvs(comp, &sc3, desc.BufferCount)
            {
                return;
            }
            let upload_slots = comp.cmd_allocs.len().max(2);
            if (comp.tex_width != desc.Width
                || comp.tex_height != desc.Height
                || comp.overlay_tex.is_none()
                || comp.upload_bufs.len() < upload_slots)
                && !rebuild_overlay_texture(comp, desc.Width, desc.Height, upload_slots)
            {
                return;
            }

            let bb_idx = sc3.GetCurrentBackBufferIndex() as usize;
            if bb_idx >= comp.backbuffers.len()
                || bb_idx >= comp.cmd_allocs.len()
                || bb_idx >= comp.frame_fence_values.len()
                || bb_idx >= comp.upload_bufs.len()
                || bb_idx >= comp.upload_mapped.len()
            {
                return;
            }
            let upload_ptr = comp.upload_mapped[bb_idx];
            if upload_ptr.is_null() {
                return;
            }

            // Wait ONLY if this specific backbuffer slot (2-3 frames old) is still in flight on GPU.
            // Because each backbuffer owns its own upload buffer, we NEVER stall on the previous frame!
            if comp.unsignaled_submit {
                // An earlier frame's signal failed. A new signal on the same queue comes after
                // that frame, so once it is in, every slot may wait on it; until then, submit
                // nothing that could reuse memory the GPU still reads.
                comp.fence_value = comp.fence_value.wrapping_add(1).max(1);
                if queue.Signal(&comp.fence, comp.fence_value).is_err() {
                    return;
                }
                comp.frame_fence_values.fill(comp.fence_value);
                comp.unsignaled_submit = false;
                crate::diag_log::log("overlay_gpu_signal", "recovered after a failed fence signal");
            }
            let pending_fence = comp.frame_fence_values[bb_idx];
            if !wait_for_fence_value(&comp.fence, comp.fence_event, pending_fence) {
                // Still on the GPU: skip this frame rather than reuse its upload/allocator.
                return;
            }

            let need_initial_upload = !comp.tex_in_srv_state;
            let live_cam = super::LIVE_CAMERA_SOURCE
                .get()
                .and_then(|m| m.try_lock().ok().and_then(|g| *g))
                .and_then(|(base, w3d)| super::read_live_camera_snapshot(base, &w3d, true));

            // Render Design #2 software canvas ONLY when the UI dirty-fingerprint changed
            // (or on initial/post-resize upload), skipping BOTH CPU rasterization AND the
            // GPU upload completely on idle frames. A changed frame copies and uploads only the
            // rectangle that changed, and the GPU blends only the rectangle that holds pixels.
            let (width, height, want_cursor, upload_rect, content_rect) = {
                let Ok(mut st) = overlay_state_lock().try_lock() else {
                    return;
                };
                st.ui.poll_directory_results();
                let mut hud = st.hud.clone();
                hud.fps = super::MEASURED_FPS.load(std::sync::atomic::Ordering::Relaxed);
                if let Some(cam) = live_cam {
                    hud.camera = Some(cam);
                }
                let SharedOverlayState { ui, canvas, .. } = &mut *st;
                let prev_phys = (canvas.phys_width, canvas.phys_height);
                canvas.resize_physical(desc.Width, desc.Height);
                if prev_phys != (canvas.phys_width, canvas.phys_height) {
                    crate::diag_log::log(
                        "swapchain_ready",
                        &format!(
                            "physical={}x{} logical={}x{} dpi_scale={:.2}",
                            canvas.phys_width,
                            canvas.phys_height,
                            canvas.width,
                            canvas.height,
                            canvas.dpi_scale
                        ),
                    );
                }
                // Cap passive InWorld HUD 4K re-rasterization to 20 Hz (50 ms) while keeping all
                // interactive screens (Browser, Loading, Creator, Chat, F8, Scoreboard) and any
                // world-anchored marker / prompt / nametag in range at full native framerate.
                let passive_inworld_throttled = !need_initial_upload
                    && ui.screen == crate::overlay_ui::OverlayScreen::InWorld
                    && !ui.captures_input()
                    && !ui.scoreboard_open
                    && !crate::overlay_ui::world_3d_overlay_in_range(&hud)
                    && comp
                        .last_inworld_upload_at
                        .is_some_and(|t| t.elapsed() < std::time::Duration::from_millis(50));
                let full_upload = overlay_full_upload_fallback();
                canvas.set_always_full_clear(full_upload);
                if need_initial_upload {
                    // A new texture holds nothing yet: its first upload carries the whole canvas.
                    canvas.mark_all_pending();
                }
                let dirty = if passive_inworld_throttled {
                    false
                } else {
                    let raster_started = std::time::Instant::now();
                    let rendered = ui.render_if_dirty(canvas, &hud, need_initial_upload);
                    if rendered {
                        crate::perf_stats::record_overlay_raster(raster_started.elapsed());
                    }
                    rendered
                };
                if dirty && full_upload {
                    canvas.mark_all_pending();
                }
                let mut uploaded = None;
                let pending = canvas.pending_upload_rects();
                if let Some(bounds) = pending.bounds() {
                    let w = canvas.phys_width as usize;
                    let h = canvas.phys_height as usize;
                    let src_stride = w * 4;
                    let dst_stride = comp.upload_row_pitch as usize;
                    // The copy footprint must fit the texture and upload buffer exactly, or the
                    // GPU reads/writes out of bounds.
                    if canvas.pixels.len() >= w * h * 4
                        && dst_stride >= src_stride
                        && canvas.phys_width == comp.tex_width
                        && canvas.phys_height == comp.tex_height
                        && bounds.x1 as usize <= w
                        && bounds.y1 as usize <= h
                    {
                        // Only the changed boxes, at the same place in the buffer, so the GPU
                        // copies below can take each box out of the full footprint.
                        for r in pending.as_slice() {
                            let col_off = r.x0 as usize * 4;
                            let span = r.width() as usize * 4;
                            for row in r.y0 as usize..r.y1 as usize {
                                ptr::copy_nonoverlapping(
                                    canvas.pixels.as_ptr().add(row * src_stride + col_off),
                                    upload_ptr.add(row * dst_stride + col_off),
                                    span,
                                );
                            }
                        }
                        canvas.ack_upload();
                        crate::perf_stats::record_overlay_upload(pending.area() * 4);
                        uploaded = Some(pending);
                        if ui.screen == crate::overlay_ui::OverlayScreen::InWorld {
                            comp.last_inworld_upload_at = Some(std::time::Instant::now());
                        }
                    }
                }
                super::sync_overlay_ui_flags(ui);
                let content = if full_upload {
                    crate::overlay_ui::RectSet::single(canvas.full_rect())
                } else {
                    canvas.content_rects()
                };
                (
                    canvas.phys_width,
                    canvas.phys_height,
                    ui.captures_input(),
                    uploaded,
                    content,
                )
            };
            sync_cursor_visibility(
                want_cursor || super::NUI_HAS_CURSOR.load(std::sync::atomic::Ordering::Acquire),
            );
            let do_gpu_upload = upload_rect.is_some();
            if !do_gpu_upload && !comp.tex_in_srv_state {
                // Nothing uploaded yet: the texture holds no pixels and is not in a readable state.
                return;
            }
            // Clip the blend to the boxes the canvas holds (and to the swapchain).
            let draw_rects = content_rect.clipped(desc.Width, desc.Height);
            let qa_capture_req = poll_qa_capture_request();
            if !do_gpu_upload && draw_rects.is_empty() && qa_capture_req.is_none() {
                // A fully transparent overlay with nothing new: no GPU work at all this frame.
                crate::perf_stats::record_overlay_idle_frame();
                return;
            }
            crate::perf_stats::record_overlay_blend(draw_rects.area());

            let bb = &comp.backbuffers[bb_idx];
            let cmd_alloc = &comp.cmd_allocs[bb_idx];
            let Some(ref tex) = comp.overlay_tex else {
                return;
            };
            let upload = &comp.upload_bufs[bb_idx];

            if cmd_alloc.Reset().is_err() {
                return;
            }
            if comp.cmd_list.Reset(cmd_alloc, Some(&comp.pso)).is_err() {
                return;
            }

            // The backbuffer is only touched when something is blended or captured.
            let touch_bb = !draw_rects.is_empty() || qa_capture_req.is_some();
            if let Some(ups) = upload_rect {
                let tex_before = if comp.tex_in_srv_state {
                    D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE
                } else {
                    D3D12_RESOURCE_STATE_COMMON
                };
                let b_tex_copy =
                    transition_barrier(tex, tex_before, D3D12_RESOURCE_STATE_COPY_DEST);
                record_transition_barriers(&comp.cmd_list, [b_tex_copy]);

                let dst_loc = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::ManuallyDrop::new(Some(tex.clone())),
                    Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                        SubresourceIndex: 0,
                    },
                };
                let src_loc = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::ManuallyDrop::new(Some(upload.clone())),
                    Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                        PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                            Offset: 0,
                            Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                                Width: width,
                                Height: height,
                                Depth: 1,
                                RowPitch: comp.upload_row_pitch,
                            },
                        },
                    },
                };
                // Only the changed boxes leave the (full-footprint) upload buffer.
                for up in ups.as_slice() {
                    let src_box = D3D12_BOX {
                        left: up.x0,
                        top: up.y0,
                        front: 0,
                        right: up.x1,
                        bottom: up.y1,
                        back: 1,
                    };
                    comp.cmd_list.CopyTextureRegion(
                        &dst_loc,
                        up.x0,
                        up.y0,
                        0,
                        &src_loc,
                        Some(&src_box),
                    );
                }
                // Release ManuallyDrop clones after CopyTextureRegion.
                let _ = std::mem::ManuallyDrop::into_inner(dst_loc.pResource);
                let _ = std::mem::ManuallyDrop::into_inner(src_loc.pResource);

                let b_tex_srv = transition_barrier(
                    tex,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
                );
                if touch_bb {
                    let b_bb_rtv = transition_barrier(
                        bb,
                        D3D12_RESOURCE_STATE_PRESENT,
                        D3D12_RESOURCE_STATE_RENDER_TARGET,
                    );
                    record_transition_barriers(&comp.cmd_list, [b_tex_srv, b_bb_rtv]);
                } else {
                    record_transition_barriers(&comp.cmd_list, [b_tex_srv]);
                }
                comp.tex_in_srv_state = true;
            } else if touch_bb {
                // Idle frame fast-path: `overlay_tex` is already in PIXEL_SHADER_RESOURCE with
                // identical pixels — skip CPU raster, memcpy, and CopyTextureRegion completely!
                let b_bb_rtv = transition_barrier(
                    bb,
                    D3D12_RESOURCE_STATE_PRESENT,
                    D3D12_RESOURCE_STATE_RENDER_TARGET,
                );
                record_transition_barriers(&comp.cmd_list, [b_bb_rtv]);
            }

            if !draw_rects.is_empty() {
                let rtv_start = comp.rtv_heap.GetCPUDescriptorHandleForHeapStart();
                let rtv = D3D12_CPU_DESCRIPTOR_HANDLE {
                    ptr: rtv_start.ptr + bb_idx * comp.rtv_stride,
                };
                comp.cmd_list.OMSetRenderTargets(1, Some(&rtv), false, None);

                let vp = D3D12_VIEWPORT {
                    TopLeftX: 0.0,
                    TopLeftY: 0.0,
                    Width: desc.Width as f32,
                    Height: desc.Height as f32,
                    MinDepth: 0.0,
                    MaxDepth: 1.0,
                };
                comp.cmd_list.RSSetViewports(&[vp]);
                comp.cmd_list.SetGraphicsRootSignature(&comp.root_sig);
                comp.cmd_list
                    .SetDescriptorHeaps(&[Some(comp.srv_heap.clone())]);
                comp.cmd_list.SetGraphicsRootDescriptorTable(
                    0,
                    comp.srv_heap.GetGPUDescriptorHandleForHeapStart(),
                );
                comp.cmd_list
                    .IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                // The full-screen triangle is clipped to each box the overlay holds, so a
                // nametag costs its own box of blending instead of the whole 4K screen. The
                // boxes never overlap, so no pixel is blended twice.
                for dr in draw_rects.as_slice() {
                    let sc_rect = RECT {
                        left: dr.x0 as i32,
                        top: dr.y0 as i32,
                        right: dr.x1 as i32,
                        bottom: dr.y1 as i32,
                    };
                    comp.cmd_list.RSSetScissorRects(&[sc_rect]);
                    comp.cmd_list.DrawInstanced(3, 1, 0, 0);
                }
            }

            let mut qa_readback: Option<(
                ID3D12Resource,
                u32,
                u32,
                u32,
                DXGI_FORMAT,
                std::path::PathBuf,
            )> = None;
            if !touch_bb {
                // Upload only: the backbuffer stays untouched in PRESENT.
            } else if let Some(out_path) = qa_capture_req {
                let row_pitch = (desc.Width * 4).div_ceil(256) * 256;
                let total_bytes = u64::from(row_pitch) * u64::from(desc.Height);
                if let Ok(rb) = create_readback_buffer(&comp.device, total_bytes) {
                    let b_bb_src = transition_barrier(
                        bb,
                        D3D12_RESOURCE_STATE_RENDER_TARGET,
                        D3D12_RESOURCE_STATE_COPY_SOURCE,
                    );
                    record_transition_barriers(&comp.cmd_list, [b_bb_src]);
                    let dst_loc = D3D12_TEXTURE_COPY_LOCATION {
                        pResource: std::mem::ManuallyDrop::new(Some(rb.clone())),
                        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                            PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                                Offset: 0,
                                Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                                    Format: desc.Format,
                                    Width: desc.Width,
                                    Height: desc.Height,
                                    Depth: 1,
                                    RowPitch: row_pitch,
                                },
                            },
                        },
                    };
                    let src_loc = D3D12_TEXTURE_COPY_LOCATION {
                        pResource: std::mem::ManuallyDrop::new(Some(bb.clone())),
                        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                            SubresourceIndex: 0,
                        },
                    };
                    comp.cmd_list
                        .CopyTextureRegion(&dst_loc, 0, 0, 0, &src_loc, None);
                    let _ = std::mem::ManuallyDrop::into_inner(dst_loc.pResource);
                    let _ = std::mem::ManuallyDrop::into_inner(src_loc.pResource);
                    let b_bb_pres = transition_barrier(
                        bb,
                        D3D12_RESOURCE_STATE_COPY_SOURCE,
                        D3D12_RESOURCE_STATE_PRESENT,
                    );
                    record_transition_barriers(&comp.cmd_list, [b_bb_pres]);
                    qa_readback = Some((
                        rb,
                        desc.Width,
                        desc.Height,
                        row_pitch,
                        desc.Format,
                        out_path,
                    ));
                } else {
                    let b_bb_pres = transition_barrier(
                        bb,
                        D3D12_RESOURCE_STATE_RENDER_TARGET,
                        D3D12_RESOURCE_STATE_PRESENT,
                    );
                    record_transition_barriers(&comp.cmd_list, [b_bb_pres]);
                }
            } else {
                let b_bb_pres = transition_barrier(
                    bb,
                    D3D12_RESOURCE_STATE_RENDER_TARGET,
                    D3D12_RESOURCE_STATE_PRESENT,
                );
                record_transition_barriers(&comp.cmd_list, [b_bb_pres]);
            }
            if comp.cmd_list.Close().is_err() {
                return;
            }

            let list_base: ID3D12CommandList = comp.cmd_list.clone().into();
            queue.ExecuteCommandLists(&[Some(list_base)]);
            // Crash-loop guard: first composited frame (lock-free; the file write is deferred).
            crate::boot_guard::note_first_overlay_frame();

            // Signal per-backbuffer fence asynchronously (zero synchronous pipeline drain!).
            comp.fence_value = comp.fence_value.wrapping_add(1);
            if comp.fence_value == 0 {
                comp.fence_value = 1;
            }
            if queue.Signal(&comp.fence, comp.fence_value).is_err() {
                comp.unsignaled_submit = true;
                crate::diag_log::log(
                    "overlay_gpu_signal",
                    "fence signal failed after submit: holding new overlay work",
                );
            } else {
                comp.frame_fence_values[bb_idx] = comp.fence_value;
                if let Some((rb, rw, rh, pitch, fmt, out_path)) = qa_readback
                    && wait_for_fence_value(&comp.fence, comp.fence_event, comp.fence_value)
                {
                    save_readback_bmp(&rb, rw, rh, pitch, fmt, &out_path);
                }
            }
        }
    }

    /// `AMERICASM_OVERLAY_FULL_UPLOAD=1`: re-upload and blend the whole canvas on every change,
    /// as before partial uploads (a fallback for a driver that mishandles boxed copies, and an
    /// A/B switch for measuring).
    fn overlay_full_upload_fallback() -> bool {
        static ON: OnceLock<bool> = OnceLock::new();
        *ON.get_or_init(|| {
            let on = std::env::var("AMERICASM_OVERLAY_FULL_UPLOAD").is_ok_and(|v| v.trim() == "1");
            if on {
                crate::diag_log::log(
                    "overlay_upload_mode",
                    "full (AMERICASM_OVERLAY_FULL_UPLOAD=1)",
                );
            }
            on
        })
    }

    /// Waits until our fence reaches `target_value`, at most [`FENCE_WAIT`]. Returns false when
    /// the GPU has not finished, so the caller must not reuse that frame's memory.
    unsafe fn wait_for_fence_value(
        fence: &ID3D12Fence,
        fence_event: HANDLE,
        target_value: u64,
    ) -> bool {
        if target_value == 0 {
            return true;
        }
        let deadline = std::time::Instant::now() + FENCE_WAIT;
        // SAFETY: `fence` and `fence_event` are valid D3D12/Win32 handles owned by `GpuCompositor`.
        unsafe {
            loop {
                // A removed device reports u64::MAX here, so a GPU reset never blocks.
                if fence.GetCompletedValue() >= target_value {
                    return true;
                }
                let left = deadline.saturating_duration_since(std::time::Instant::now());
                if left.is_zero()
                    || fence
                        .SetEventOnCompletion(target_value, fence_event)
                        .is_err()
                {
                    return false;
                }
                // The event may still be set from an older target; the loop re-checks the value.
                let _ = WaitForSingleObject(fence_event, left.as_millis().max(1) as u32);
            }
        }
    }

    fn qa_capture_dir() -> Option<&'static std::path::PathBuf> {
        static DIR: OnceLock<Option<std::path::PathBuf>> = OnceLock::new();
        DIR.get_or_init(|| {
            let raw = std::env::var_os("AMERICASM_QA_CAPTURE_DIR")?;
            if raw.is_empty() {
                return None;
            }
            let p = std::path::PathBuf::from(raw);
            let safe = crate::sp_isolation::guard_mp_write_path(&p.join("probe.bmp")).ok()?;
            safe.parent().map(std::path::Path::to_path_buf)
        })
        .as_ref()
    }

    fn poll_qa_capture_request() -> Option<std::path::PathBuf> {
        let dir = qa_capture_dir()?;
        static LAST_POLL: OnceLock<Mutex<std::time::Instant>> = OnceLock::new();
        let now = std::time::Instant::now();
        let mut last = LAST_POLL
            .get_or_init(|| Mutex::new(now - std::time::Duration::from_secs(1)))
            .try_lock()
            .ok()?;
        if now.duration_since(*last) < std::time::Duration::from_millis(150) {
            return None;
        }
        *last = now;
        drop(last);

        let req_path = dir.join("capture.req");
        let raw_label = std::fs::read_to_string(&req_path).ok()?;
        let _ = std::fs::remove_file(&req_path);
        let label: String = raw_label
            .trim()
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
            .take(64)
            .collect();
        if label.is_empty() {
            return None;
        }
        let out = dir.join(format!("{label}.bmp"));
        crate::sp_isolation::guard_mp_write_path(&out).ok()
    }

    unsafe fn create_readback_buffer(
        device: &ID3D12Device,
        byte_size: u64,
    ) -> windows::core::Result<ID3D12Resource> {
        let heap_props = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_READBACK,
            ..Default::default()
        };
        let buf_desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: byte_size,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        let mut out: Option<ID3D12Resource> = None;
        // SAFETY: `device` is a valid D3D12 device and `buf_desc` describes a linear readback buffer.
        unsafe {
            device.CreateCommittedResource(
                &heap_props,
                D3D12_HEAP_FLAG_NONE,
                &buf_desc,
                D3D12_RESOURCE_STATE_COPY_DEST,
                None,
                &mut out,
            )?;
        }
        out.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))
    }

    unsafe fn save_readback_bmp(
        rb: &ID3D12Resource,
        width: u32,
        height: u32,
        row_pitch: u32,
        fmt: DXGI_FORMAT,
        out_path: &std::path::Path,
    ) {
        let mut mapped: *mut c_void = ptr::null_mut();
        // SAFETY: `rb` is a committed READBACK buffer whose GPU copy fence has completed.
        if unsafe { rb.Map(0, None, Some(&mut mapped)) }.is_err() || mapped.is_null() {
            return;
        }
        let w = width as usize;
        let h = height as usize;
        let pitch = row_pitch as usize;
        let bmp_row_stride = (w * 3).div_ceil(4) * 4;
        let img_bytes = bmp_row_stride * h;
        let file_size = 54 + img_bytes;
        let mut bmp = Vec::with_capacity(file_size);
        // 14-byte BITMAPFILEHEADER
        bmp.extend_from_slice(b"BM");
        bmp.extend_from_slice(&(file_size as u32).to_le_bytes());
        bmp.extend_from_slice(&0u32.to_le_bytes());
        bmp.extend_from_slice(&54u32.to_le_bytes());
        // 40-byte BITMAPINFOHEADER (negative height = top-down scanlines)
        bmp.extend_from_slice(&40u32.to_le_bytes());
        bmp.extend_from_slice(&(width as i32).to_le_bytes());
        bmp.extend_from_slice(&(-(height as i32)).to_le_bytes());
        bmp.extend_from_slice(&1u16.to_le_bytes()); // planes
        bmp.extend_from_slice(&24u16.to_le_bytes()); // 24bpp BGR
        bmp.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
        bmp.extend_from_slice(&(img_bytes as u32).to_le_bytes());
        bmp.extend_from_slice(&2835i32.to_le_bytes());
        bmp.extend_from_slice(&2835i32.to_le_bytes());
        bmp.extend_from_slice(&0u32.to_le_bytes());
        bmp.extend_from_slice(&0u32.to_le_bytes());

        let is_bgra = fmt == DXGI_FORMAT_B8G8R8A8_UNORM || fmt == DXGI_FORMAT_B8G8R8A8_UNORM_SRGB;
        let is_r10g10b10a2 = fmt == DXGI_FORMAT_R10G10B10A2_UNORM;
        let _is_rgba = fmt == DXGI_FORMAT_R8G8B8A8_UNORM || fmt == DXGI_FORMAT_R8G8B8A8_UNORM_SRGB;
        let pad = bmp_row_stride - w * 3;
        let src_base = mapped.cast::<u8>();
        for y in 0..h {
            // SAFETY: `y * pitch + w * 4 <= total_bytes` of mapped readback buffer.
            let row = unsafe { std::slice::from_raw_parts(src_base.add(y * pitch), w * 4) };
            for x in 0..w {
                let p = x * 4;
                let (b, g, r) = if is_bgra {
                    (row[p], row[p + 1], row[p + 2])
                } else if is_r10g10b10a2 {
                    let v = u32::from_le_bytes([row[p], row[p + 1], row[p + 2], row[p + 3]]);
                    let r10 = ((v & 0x3FF) * 255 / 1023) as u8;
                    let g10 = (((v >> 10) & 0x3FF) * 255 / 1023) as u8;
                    let b10 = (((v >> 20) & 0x3FF) * 255 / 1023) as u8;
                    (b10, g10, r10)
                } else {
                    (row[p + 2], row[p + 1], row[p])
                };
                bmp.push(b);
                bmp.push(g);
                bmp.push(r);
            }
            if pad > 0 {
                bmp.resize(bmp.len() + pad, 0);
            }
        }
        unsafe { rb.Unmap(0, None) };
        if let Some(parent) = out_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let ok = std::fs::write(out_path, &bmp).is_ok();
        crate::diag_log::log(
            "qa_capture",
            &format!(
                "ok={ok} path={} size={width}x{height} fmt={}",
                out_path.display(),
                fmt.0
            ),
        );
    }

    unsafe fn release_transition_barrier(barrier: D3D12_RESOURCE_BARRIER) {
        debug_assert_eq!(barrier.Type, D3D12_RESOURCE_BARRIER_TYPE_TRANSITION);
        // SAFETY: `barrier` was created by `transition_barrier` with the `Transition` union variant.
        let trans = std::mem::ManuallyDrop::into_inner(unsafe { barrier.Anonymous.Transition });
        let _ = std::mem::ManuallyDrop::into_inner(trans.pResource);
    }

    unsafe fn record_transition_barriers<const N: usize>(
        cmd_list: &ID3D12GraphicsCommandList,
        barriers: [D3D12_RESOURCE_BARRIER; N],
    ) {
        // SAFETY: `cmd_list` is open and every barrier was created by `transition_barrier`.
        unsafe { cmd_list.ResourceBarrier(&barriers) };
        for barrier in barriers {
            unsafe { release_transition_barrier(barrier) };
        }
    }

    unsafe fn transition_barrier(
        res: &ID3D12Resource,
        before: D3D12_RESOURCE_STATES,
        after: D3D12_RESOURCE_STATES,
    ) -> D3D12_RESOURCE_BARRIER {
        D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                    pResource: std::mem::ManuallyDrop::new(Some(res.clone())),
                    Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                    StateBefore: before,
                    StateAfter: after,
                }),
            },
        }
    }

    unsafe fn compile_shader(entry: &str, target: &str) -> Option<ID3DBlob> {
        let entry_c = format!("{entry}\0");
        let target_c = format!("{target}\0");
        let mut blob: Option<ID3DBlob> = None;
        let mut err: Option<ID3DBlob> = None;
        let hr = unsafe {
            D3DCompile(
                OVERLAY_HLSL.as_ptr() as *const c_void,
                OVERLAY_HLSL.len(),
                PCSTR::null(),
                None,
                None,
                PCSTR(entry_c.as_ptr()),
                PCSTR(target_c.as_ptr()),
                0,
                0,
                &mut blob,
                Some(&mut err),
            )
        };
        if hr.is_ok() { blob } else { None }
    }

    unsafe fn create_compositor(
        device: &ID3D12Device,
        device_raw: usize,
        rtv_format: DXGI_FORMAT,
        buffer_count: u32,
    ) -> Option<GpuCompositor> {
        let alloc_count = buffer_count.max(2) as usize;
        let mut cmd_allocs = Vec::with_capacity(alloc_count);
        for _ in 0..alloc_count {
            let alloc: ID3D12CommandAllocator = unsafe {
                device
                    .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
                    .ok()?
            };
            cmd_allocs.push(alloc);
        }
        let cmd_list: ID3D12GraphicsCommandList = unsafe {
            device
                .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &cmd_allocs[0], None)
                .ok()?
        };
        unsafe {
            let _ = cmd_list.Close();
        }

        let fence: ID3D12Fence = unsafe { device.CreateFence(0, D3D12_FENCE_FLAG_NONE).ok()? };
        let fence_event = unsafe { CreateEventW(None, false, false, PCWSTR::null()).ok()? };

        let range = D3D12_DESCRIPTOR_RANGE {
            RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SRV,
            NumDescriptors: 1,
            BaseShaderRegister: 0,
            RegisterSpace: 0,
            OffsetInDescriptorsFromTableStart: 0,
        };
        let param = D3D12_ROOT_PARAMETER {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
            Anonymous: D3D12_ROOT_PARAMETER_0 {
                DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE {
                    NumDescriptorRanges: 1,
                    pDescriptorRanges: &range,
                },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
        };
        let sampler = D3D12_STATIC_SAMPLER_DESC {
            Filter: D3D12_FILTER_MIN_MAG_MIP_POINT,
            AddressU: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            AddressV: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            AddressW: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            ComparisonFunc: D3D12_COMPARISON_FUNC_NEVER,
            BorderColor: D3D12_STATIC_BORDER_COLOR_TRANSPARENT_BLACK,
            MaxLOD: f32::MAX,
            ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
            ..Default::default()
        };
        let rs_desc = D3D12_ROOT_SIGNATURE_DESC {
            NumParameters: 1,
            pParameters: &param,
            NumStaticSamplers: 1,
            pStaticSamplers: &sampler,
            Flags: D3D12_ROOT_SIGNATURE_FLAG_NONE,
        };
        let mut sig_blob: Option<ID3DBlob> = None;
        let mut sig_err: Option<ID3DBlob> = None;
        if unsafe {
            D3D12SerializeRootSignature(
                &rs_desc,
                D3D_ROOT_SIGNATURE_VERSION_1,
                &mut sig_blob,
                Some(&mut sig_err),
            )
        }
        .is_err()
        {
            return None;
        }
        let sig_blob = sig_blob?;
        let sig_slice = unsafe {
            std::slice::from_raw_parts(
                sig_blob.GetBufferPointer() as *const u8,
                sig_blob.GetBufferSize(),
            )
        };
        let root_sig: ID3D12RootSignature =
            unsafe { device.CreateRootSignature(0, sig_slice).ok()? };

        let vs = unsafe { compile_shader("VSMain", "vs_5_0")? };
        let ps = unsafe { compile_shader("PSMain", "ps_5_0")? };

        let mut rt_blends = [D3D12_RENDER_TARGET_BLEND_DESC::default(); 8];
        rt_blends[0] = D3D12_RENDER_TARGET_BLEND_DESC {
            BlendEnable: true.into(),
            LogicOpEnable: false.into(),
            SrcBlend: D3D12_BLEND_SRC_ALPHA,
            DestBlend: D3D12_BLEND_INV_SRC_ALPHA,
            BlendOp: D3D12_BLEND_OP_ADD,
            SrcBlendAlpha: D3D12_BLEND_ONE,
            DestBlendAlpha: D3D12_BLEND_INV_SRC_ALPHA,
            BlendOpAlpha: D3D12_BLEND_OP_ADD,
            RenderTargetWriteMask: D3D12_COLOR_WRITE_ENABLE_ALL.0 as u8,
            ..Default::default()
        };
        let mut rtv_formats = [DXGI_FORMAT::default(); 8];
        rtv_formats[0] = rtv_format;

        let pso_desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
            pRootSignature: std::mem::ManuallyDrop::new(Some(root_sig.clone())),
            VS: D3D12_SHADER_BYTECODE {
                pShaderBytecode: unsafe { vs.GetBufferPointer() },
                BytecodeLength: unsafe { vs.GetBufferSize() },
            },
            PS: D3D12_SHADER_BYTECODE {
                pShaderBytecode: unsafe { ps.GetBufferPointer() },
                BytecodeLength: unsafe { ps.GetBufferSize() },
            },
            BlendState: D3D12_BLEND_DESC {
                AlphaToCoverageEnable: false.into(),
                IndependentBlendEnable: false.into(),
                RenderTarget: rt_blends,
            },
            SampleMask: u32::MAX,
            RasterizerState: D3D12_RASTERIZER_DESC {
                FillMode: D3D12_FILL_MODE_SOLID,
                CullMode: D3D12_CULL_MODE_NONE,
                ..Default::default()
            },
            PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
            NumRenderTargets: 1,
            RTVFormats: rtv_formats,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            ..Default::default()
        };
        let pso_res = unsafe { device.CreateGraphicsPipelineState(&pso_desc) };
        let _ = std::mem::ManuallyDrop::into_inner(pso_desc.pRootSignature);
        let pso: ID3D12PipelineState = pso_res.ok()?;

        let rtv_heap: ID3D12DescriptorHeap = unsafe {
            device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
                    NumDescriptors: buffer_count.max(2),
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_NONE,
                    NodeMask: 0,
                })
                .ok()?
        };
        let rtv_stride =
            unsafe { device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_RTV) }
                as usize;

        let srv_heap: ID3D12DescriptorHeap = unsafe {
            device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    NumDescriptors: 1,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                    NodeMask: 0,
                })
                .ok()?
        };

        Some(GpuCompositor {
            device_raw,
            device: device.clone(),
            cmd_allocs,
            frame_fence_values: vec![0; alloc_count],
            last_inworld_upload_at: None,
            cmd_list,
            fence,
            fence_value: 0,
            fence_event,
            root_sig,
            pso,
            rtv_format,
            rtv_heap,
            rtv_stride,
            backbuffers: Vec::new(),
            srv_heap,
            overlay_tex: None,
            upload_bufs: Vec::new(),
            upload_mapped: Vec::new(),
            tex_width: 0,
            tex_height: 0,
            upload_row_pitch: 0,
            tex_in_srv_state: false,
            unsignaled_submit: false,
        })
    }

    unsafe fn rebuild_backbuffer_rtvs(
        comp: &mut GpuCompositor,
        sc3: &IDXGISwapChain3,
        buffer_count: u32,
    ) -> bool {
        comp.backbuffers.clear();
        let needed = buffer_count as usize;
        while comp.cmd_allocs.len() < needed {
            let Ok(alloc): Result<ID3D12CommandAllocator, _> = (unsafe {
                comp.device
                    .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
            }) else {
                return false;
            };
            comp.cmd_allocs.push(alloc);
            comp.frame_fence_values.push(0);
        }
        // The heap was sized for the swapchain seen at creation; grow it before writing past it
        // (d3d12-01). RTV heaps are CPU-only, so dropping the old one is safe once recorded.
        if unsafe { comp.rtv_heap.GetDesc() }.NumDescriptors < buffer_count {
            let Ok(heap) = (unsafe {
                comp.device.CreateDescriptorHeap::<ID3D12DescriptorHeap>(
                    &D3D12_DESCRIPTOR_HEAP_DESC {
                        Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
                        NumDescriptors: buffer_count,
                        Flags: D3D12_DESCRIPTOR_HEAP_FLAG_NONE,
                        NodeMask: 0,
                    },
                )
            }) else {
                return false;
            };
            comp.rtv_heap = heap;
        }
        let start = unsafe { comp.rtv_heap.GetCPUDescriptorHandleForHeapStart() };
        for i in 0..buffer_count {
            let Ok(bb): Result<ID3D12Resource, _> = (unsafe { sc3.GetBuffer(i) }) else {
                comp.backbuffers.clear();
                return false;
            };
            let handle = D3D12_CPU_DESCRIPTOR_HANDLE {
                ptr: start.ptr + (i as usize) * comp.rtv_stride,
            };
            unsafe { comp.device.CreateRenderTargetView(&bb, None, handle) };
            comp.backbuffers.push(bb);
        }
        true
    }

    unsafe fn rebuild_overlay_texture(
        comp: &mut GpuCompositor,
        width: u32,
        height: u32,
        upload_slots: usize,
    ) -> bool {
        if comp.fence_value != 0 {
            // SAFETY: ensure GPU is no longer reading the previous overlay texture or upload buffers.
            if !unsafe { wait_for_fence_value(&comp.fence, comp.fence_event, comp.fence_value) } {
                return false;
            }
            comp.frame_fence_values.fill(0);
        }
        for (up, mapped) in comp.upload_bufs.iter().zip(comp.upload_mapped.iter_mut()) {
            if !mapped.is_null() {
                unsafe { up.Unmap(0, None) };
                *mapped = ptr::null_mut();
            }
        }
        comp.overlay_tex = None;
        comp.upload_bufs.clear();
        comp.upload_mapped.clear();
        comp.tex_in_srv_state = false;
        comp.last_inworld_upload_at = None;

        let default_heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            ..Default::default()
        };
        let tex_desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: u64::from(width),
            Height: height,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
            Flags: D3D12_RESOURCE_FLAG_NONE,
            ..Default::default()
        };
        let mut tex: Option<ID3D12Resource> = None;
        if unsafe {
            comp.device.CreateCommittedResource(
                &default_heap,
                D3D12_HEAP_FLAG_NONE,
                &tex_desc,
                D3D12_RESOURCE_STATE_COMMON,
                None,
                &mut tex,
            )
        }
        .is_err()
        {
            return false;
        }
        let Some(tex) = tex else {
            return false;
        };

        let raw_pitch = width.saturating_mul(4);
        let row_pitch = (raw_pitch.saturating_add(255)) & !255;
        let upload_bytes = u64::from(row_pitch).saturating_mul(u64::from(height));

        let upload_heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_UPLOAD,
            ..Default::default()
        };
        let buf_desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: upload_bytes,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: D3D12_RESOURCE_FLAG_NONE,
            ..Default::default()
        };
        let mut upload_bufs: Vec<ID3D12Resource> = Vec::with_capacity(upload_slots);
        let mut upload_mapped: Vec<*mut u8> = Vec::with_capacity(upload_slots);
        for _ in 0..upload_slots {
            let mut upload: Option<ID3D12Resource> = None;
            if unsafe {
                comp.device.CreateCommittedResource(
                    &upload_heap,
                    D3D12_HEAP_FLAG_NONE,
                    &buf_desc,
                    D3D12_RESOURCE_STATE_GENERIC_READ,
                    None,
                    &mut upload,
                )
            }
            .is_err()
            {
                for (up, mapped) in upload_bufs.iter().zip(upload_mapped.iter_mut()) {
                    if !mapped.is_null() {
                        unsafe { up.Unmap(0, None) };
                        *mapped = ptr::null_mut();
                    }
                }
                return false;
            }
            let Some(upload) = upload else {
                for (up, mapped) in upload_bufs.iter().zip(upload_mapped.iter_mut()) {
                    if !mapped.is_null() {
                        unsafe { up.Unmap(0, None) };
                        *mapped = ptr::null_mut();
                    }
                }
                return false;
            };
            let mut mapped: *mut c_void = ptr::null_mut();
            if unsafe { upload.Map(0, None, Some(&mut mapped)) }.is_err() || mapped.is_null() {
                for (up, prev) in upload_bufs.iter().zip(upload_mapped.iter_mut()) {
                    if !prev.is_null() {
                        unsafe { up.Unmap(0, None) };
                        *prev = ptr::null_mut();
                    }
                }
                return false;
            }
            upload_bufs.push(upload);
            upload_mapped.push(mapped as *mut u8);
        }

        let srv_desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2D: D3D12_TEX2D_SRV {
                    MostDetailedMip: 0,
                    MipLevels: 1,
                    PlaneSlice: 0,
                    ResourceMinLODClamp: 0.0,
                },
            },
        };
        unsafe {
            comp.device.CreateShaderResourceView(
                &tex,
                Some(&srv_desc),
                comp.srv_heap.GetCPUDescriptorHandleForHeapStart(),
            );
        }

        comp.overlay_tex = Some(tex);
        comp.upload_bufs = upload_bufs;
        comp.upload_mapped = upload_mapped;
        comp.tex_width = width;
        comp.tex_height = height;
        comp.upload_row_pitch = row_pitch;
        true
    }

    /// The overlay finds the queue a swapchain presents on by scanning the swapchain object for a
    /// queue the game submitted on. Checks that on this Windows build, with a decoy queue that
    /// submitted first (the old "first DIRECT queue" pick would take the decoy).
    #[cfg(test)]
    pub fn assert_swapchain_scan_finds_present_queue() {
        // SAFETY: temporary isolated D3D12/DXGI objects, released before returning.
        let res = unsafe {
            let class_name: Vec<u16> = "STATIC\0".encode_utf16().collect();
            let Ok(hwnd) = CreateWindowExW(
                Default::default(),
                PCWSTR(class_name.as_ptr()),
                PCWSTR(class_name.as_ptr()),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                64,
                64,
                None,
                None,
                None,
                None,
            ) else {
                return;
            };
            let found = (|| -> Option<(bool, bool)> {
                let factory: IDXGIFactory4 = CreateDXGIFactory1().ok()?;
                let mut device: Option<ID3D12Device> = None;
                D3D12CreateDevice(None, D3D_FEATURE_LEVEL_11_0, &mut device).ok()?;
                let device = device?;
                let qdesc = D3D12_COMMAND_QUEUE_DESC {
                    Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                    ..Default::default()
                };
                let decoy: ID3D12CommandQueue = device.CreateCommandQueue(&qdesc).ok()?;
                let queue: ID3D12CommandQueue = device.CreateCommandQueue(&qdesc).ok()?;
                let sc_desc = DXGI_SWAP_CHAIN_DESC1 {
                    Width: 64,
                    Height: 64,
                    Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                    BufferCount: 2,
                    Scaling: DXGI_SCALING_STRETCH,
                    SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                    ..Default::default()
                };
                let sc = factory
                    .CreateSwapChainForHwnd(&queue, hwnd, &sc_desc, None, None)
                    .ok()?;
                let sc_raw = sc.as_raw() as usize;
                Some((
                    swapchain_holds_queue(sc_raw, queue.as_raw() as usize),
                    swapchain_holds_queue(sc_raw, decoy.as_raw() as usize),
                ))
            })();
            let _ = DestroyWindow(hwnd);
            found
        };
        // No D3D12 adapter (headless CI): nothing to check.
        let Some((present_found, decoy_found)) = res else {
            return;
        };
        assert!(
            present_found,
            "swapchain scan did not find its present queue"
        );
        assert!(
            !decoy_found,
            "swapchain scan matched a queue it does not present on"
        );
    }

    #[cfg(test)]
    pub fn assert_transition_barrier_zero_com_leak() {
        // SAFETY: creates a temporary D3D12 device and 256-byte upload buffer solely to verify
        // that `transition_barrier` + `release_transition_barrier` preserves exact COM refcount.
        unsafe {
            let mut device: Option<ID3D12Device> = None;
            if D3D12CreateDevice(None, D3D_FEATURE_LEVEL_11_0, &mut device).is_err() {
                return;
            }
            let Some(device) = device else {
                return;
            };
            let heap = D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_UPLOAD,
                ..Default::default()
            };
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Width: 256,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                Flags: D3D12_RESOURCE_FLAG_NONE,
                ..Default::default()
            };
            let mut res: Option<ID3D12Resource> = None;
            if device
                .CreateCommittedResource(
                    &heap,
                    D3D12_HEAP_FLAG_NONE,
                    &desc,
                    D3D12_RESOURCE_STATE_GENERIC_READ,
                    None,
                    &mut res,
                )
                .is_err()
            {
                return;
            }
            let Some(res) = res else {
                return;
            };

            let measure_refcount = |r: &ID3D12Resource| -> u32 {
                let raw = r.as_raw();
                let vtbl = *(raw as *const *const usize);
                let add_ref: unsafe extern "system" fn(*mut c_void) -> u32 =
                    std::mem::transmute(*vtbl.add(1));
                let release: unsafe extern "system" fn(*mut c_void) -> u32 =
                    std::mem::transmute(*vtbl.add(2));
                let _ = add_ref(raw);
                release(raw)
            };

            let rc_before = measure_refcount(&res);
            for _ in 0..64 {
                let b = transition_barrier(
                    &res,
                    D3D12_RESOURCE_STATE_GENERIC_READ,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                );
                release_transition_barrier(b);
            }
            let rc_after = measure_refcount(&res);
            assert_eq!(
                rc_after, rc_before,
                "transition_barrier leaked COM refcounts: before={rc_before}, after={rc_after}"
            );
        }
    }
}

fn on_present_detour(regs: &mut HookRegs, _user: usize) {
    #[cfg(all(windows, target_arch = "x86_64"))]
    {
        let entered = Instant::now();
        d3d12_backend::on_present(regs.rcx as usize);
        crate::perf_stats::record_present_hook(entered, entered.elapsed());
    }
    #[cfg(not(all(windows, target_arch = "x86_64")))]
    let _ = regs;
}

fn on_resize_buffers_detour(_regs: &mut HookRegs, _user: usize) {
    #[cfg(all(windows, target_arch = "x86_64"))]
    d3d12_backend::on_resize_buffers();
}

fn on_execute_cmd_lists_detour(regs: &mut HookRegs, _user: usize) {
    #[cfg(all(windows, target_arch = "x86_64"))]
    d3d12_backend::on_execute_command_lists(regs.rcx as usize);
    #[cfg(not(all(windows, target_arch = "x86_64")))]
    let _ = regs;
}

/// Installs the standalone D3D12 `Present` / `ResizeBuffers` / `ExecuteCommandLists` hooks
/// ONLY when MP is enabled, NOT detaching, and the host fork has NOT marked its own built-in UI
/// active (`CTA_MP_HOST_UI_ACTIVE` / `cta_mp_set_host_ui_active`).
pub fn try_install_overlay_hooks(mp_enabled: bool) -> bool {
    if !should_activate_overlay(
        mp_enabled,
        is_host_ui_active(),
        crate::runtime::is_detaching(),
    ) {
        return false;
    }
    let cell = HOOKS.get_or_init(|| Mutex::new(None));
    let Ok(mut guard) = cell.lock() else {
        return false;
    };
    if guard.is_some() {
        return true;
    }
    #[cfg(all(windows, target_arch = "x86_64"))]
    {
        let Some(vt) = d3d12_backend::resolve_vtable_targets() else {
            return false;
        };
        // SAFETY: `vt` addresses were resolved from live OS `IDXGISwapChain`/`ID3D12CommandQueue` vtables.
        let Ok(present) = (unsafe {
            EntryDetour::install_safe(vt.present, "asi::dxgi_present", on_present_detour, 0)
        }) else {
            return false;
        };
        let Ok(resize_buffers) = (unsafe {
            EntryDetour::install_safe(
                vt.resize_buffers,
                "asi::dxgi_resize_buffers",
                on_resize_buffers_detour,
                0,
            )
        }) else {
            return false;
        };
        let Ok(execute_cmd_lists) = (unsafe {
            EntryDetour::install_safe(
                vt.execute_command_lists,
                "asi::d3d12_execute_command_lists",
                on_execute_cmd_lists_detour,
                0,
            )
        }) else {
            return false;
        };
        *guard = Some(OverlayHooks {
            _present: present,
            _resize_buffers: resize_buffers,
            _execute_cmd_lists: execute_cmd_lists,
        });
        OVERLAY_HOOKS_INSTALLED.store(true, Ordering::Release);
        crate::diag_log::log(
            "overlay_init",
            &format!(
                "d3d12_hooks=installed present=0x{:x} resize=0x{:x} exec=0x{:x}",
                vt.present, vt.resize_buffers, vt.execute_command_lists
            ),
        );
        if let Ok(mut st) = overlay_state_lock().lock() {
            st.ui.trigger_directory_refresh();
        }
        true
    }
    #[cfg(not(all(windows, target_arch = "x86_64")))]
    {
        let _ = (
            &mut *guard,
            on_present_detour,
            on_resize_buffers_detour,
            on_execute_cmd_lists_detour,
        );
        false
    }
}

/// Unhooks D3D12 Present/ResizeBuffers/ExecuteCommandLists, releases GPU COM resources, and
/// restores the original Win32 `WndProc` cleanly on detach/shutdown.
pub fn uninstall_overlay_hooks() {
    OVERLAY_HOOKS_INSTALLED.store(false, Ordering::Release);
    uninstall_wndproc_hook();
    if let Some(cell) = HOOKS.get()
        && let Ok(mut guard) = cell.lock()
    {
        *guard = None;
    }
    #[cfg(all(windows, target_arch = "x86_64"))]
    d3d12_backend::shutdown_gpu_resources();
}

#[cfg(all(test, windows, target_arch = "x86_64"))]
mod d3d12_regression_tests {
    use super::d3d12_backend;

    #[test]
    fn transition_barrier_release_does_not_leak_com_refcount() {
        d3d12_backend::assert_transition_barrier_zero_com_leak();
    }

    #[test]
    fn overlay_draws_on_the_queue_the_swapchain_presents_on() {
        d3d12_backend::assert_swapchain_scan_finds_present_queue();
    }
}

#[cfg(test)]
mod nui_emergency_release_tests {
    use std::sync::atomic::Ordering;

    use super::{
        NUI_HAS_FOCUS, drain_pending_commands, overlay_state_lock, request_emergency_nui_release,
        set_nui_focus_state,
    };
    use crate::overlay_ui::OverlayCommand;

    #[test]
    fn nui_05_shift_esc_survives_overlay_lock_contention() {
        set_nui_focus_state(true, true, false);
        // Simulate the Present thread rasterizing while Shift+Esc arrives.
        let held = overlay_state_lock().lock().expect("overlay lock");
        request_emergency_nui_release();
        assert!(!NUI_HAS_FOCUS.load(Ordering::Acquire));
        let cmds = drain_pending_commands(); // try_lock fails: this thread holds the lock
        drop(held);
        assert!(cmds.contains(&OverlayCommand::EmergencyReleaseNuiFocus));
        // Delivered exactly once.
        assert!(!drain_pending_commands().contains(&OverlayCommand::EmergencyReleaseNuiFocus));
    }

    #[test]
    fn creator_open_and_input_capture_flags_never_flap_under_present_lock_contention() {
        super::notify_entered_world();
        super::notify_character_required("TestChar");
        assert!(super::is_creator_open());
        assert!(super::is_overlay_capturing_input());

        // Hold `overlay_state_lock()` like the D3D12 Present thread rasterizing a dirty frame.
        let held = overlay_state_lock().lock().expect("overlay lock");
        assert!(
            super::is_creator_open(),
            "is_creator_open must stay true under Present lock contention"
        );
        assert!(
            super::is_overlay_capturing_input(),
            "is_overlay_capturing_input must stay true under Present lock contention"
        );
        drop(held);

        super::notify_character_ready();
        assert!(!super::is_creator_open());
    }
}
