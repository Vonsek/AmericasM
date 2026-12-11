//! Custom content from resource `stream/` folders (phase 1 of the custom-content handover).
//!
//! The engine registers loose resource files with its streamer without a signature check, and
//! the `fiDevice` mount table lets us add our own read-only folder devices. For each resource:
//!
//! 1. [`stage_plan`] copies the BLAKE3-verified stream files into
//!    `<data-mp>\stream-cache\<resource>\<file name>` (base names are the asset names).
//! 2. [`EngineStreamState::apply`] mounts that folder once as `amres_<resource>:/` and calls the
//!    streaming registrar for every file (`amres_<resource>:/<file name>`).
//!
//! Both engine steps run on the main script thread after the engine finished its own content
//! mount. Loose entries cannot be unregistered, so mounts stay for the whole process; a changed
//! file under a name that is already registered needs a game restart to take effect.
//!
//! Only RAGE9 formats (`.zft`, `.zdr`, `.ztd`, ...) can load. GTA V formats (`.yft`, `.ydr`,
//! `.ytd`, ...) are reported and skipped.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use crate::discovery::DiscoveredTitle;

/// Folder under `<data-mp>` holding one sub-folder per resource.
pub const STREAM_CACHE_DIR: &str = "stream-cache";

/// Folder name used by the F8 `streamproof` check (`<data-mp>\stream-cache\proof\`).
pub const PROOF_FOLDER: &str = "proof";

/// Prefix mounted by the F8 `streamproof` check.
pub const PROOF_PREFIX: &str = "amproof:/";

/// Plain file the proof reads back through the mounted device.
pub const PROOF_MARKER: &str = "am_proof.txt";
const PROOF_MARKER_BYTES: &[u8] = b"americasm stream proof\n";

/// Placeholder texture dictionary the proof registers (nothing references the name, so the
/// streamer never loads it).
pub const PROOF_PROBE: &str = "am_proof_probe.ztd";
const PROOF_PROBE_BYTES: &[u8] = b"AMERICASM-PROOF-PLACEHOLDER\n";

/// Value the streaming registrar writes when it rejects a file.
pub const REGISTER_FAILED_INDEX: u32 = 0x0FFF_FFFF;

/// Most stream files registered for one resource (loose entries are a shared `u16` space).
pub const MAX_STREAM_FILES_PER_RESOURCE: usize = 4096;

const FI_DEVICE_RELATIVE_SIZE: usize = 0x118;
const MAX_ENGINE_PATH_LEN: usize = 250;
const MAX_PREFIX_NAME_LEN: usize = 48;

/// RAGE9 resource file extensions the streaming registrar can pick a module for (the platform
/// letter is `z`). The engine itself rejects unknown ones, so this is a filter, not a promise.
pub const ENGINE_STREAM_EXTENSIONS: &[&str] = &[
    "zft", "zdr", "zdd", "ztd", "zbn", "zmap", "ztyp", "zmt", "znv", "zld", "zvr", "zcd", "zpt",
];

/// GTA V resource formats, which this engine cannot load.
pub const GTA5_STREAM_EXTENSIONS: &[&str] = &[
    "yft", "ydr", "ydd", "ytd", "ybn", "ymap", "ytyp", "ymt", "ynv", "yld", "yvr", "ycd", "ypt",
];

/// Drive letters the engine or its host shim claim (`G:` game, `T:` scratch, `R:`, `Y:` settings).
const ENGINE_CLAIMED_DRIVES: &[u8] = b"GTRY";

/// Lower-case extension of a file name, if any.
pub fn file_extension(name: &str) -> Option<String> {
    let (_, ext) = name.rsplit_once('.')?;
    if ext.is_empty() {
        return None;
    }
    Some(ext.to_ascii_lowercase())
}

/// `true` when `name` has a RAGE9 streamable extension.
pub fn is_engine_stream_file(name: &str) -> bool {
    file_extension(name).is_some_and(|e| ENGINE_STREAM_EXTENSIONS.contains(&e.as_str()))
}

/// `true` when `name` is a GTA V resource format.
pub fn is_gta5_stream_file(name: &str) -> bool {
    file_extension(name).is_some_and(|e| GTA5_STREAM_EXTENSIONS.contains(&e.as_str()))
}

/// Reduces a resource name to `[a-z0-9_]` for mount prefixes and cache folder names.
pub fn sanitize_resource_component(resource: &str) -> String {
    let mut out: String = resource
        .chars()
        .map(|c| {
            let c = c.to_ascii_lowercase();
            if c.is_ascii_alphanumeric() { c } else { '_' }
        })
        .take(MAX_PREFIX_NAME_LEN)
        .collect();
    if out.is_empty() {
        out.push('_');
    }
    out
}

/// Mount prefix of a resource's stream folder: `amres_<resource>:/`.
pub fn mount_prefix_for_resource(resource: &str) -> String {
    format!("amres_{}:/", sanitize_resource_component(resource))
}

/// A stream file name the engine can take: a bare base name of ASCII letters, digits, `_ - .`.
pub fn is_valid_stream_file_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 96
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

/// Converts a host folder into the engine's path form (`K:/.../`, forward slashes, trailing `/`).
/// Returns `None` for non-ASCII or over-long paths, and for drive letters the engine claims.
pub fn engine_folder_path(dir: &Path) -> Option<String> {
    let raw = dir.to_str()?;
    if !raw.is_ascii() || raw.contains('\0') {
        return None;
    }
    let mut path = raw.replace('\\', "/");
    if let Some(rest) = path.strip_prefix("//?/") {
        path = rest.to_owned();
    }
    let bytes = path.as_bytes();
    if bytes.len() < 3 || bytes[1] != b':' || bytes[2] != b'/' {
        return None;
    }
    let drive = bytes[0].to_ascii_uppercase();
    if !drive.is_ascii_uppercase() || ENGINE_CLAIMED_DRIVES.contains(&drive) {
        return None;
    }
    if !path.ends_with('/') {
        path.push('/');
    }
    (path.len() <= MAX_ENGINE_PATH_LEN).then_some(path)
}

/// One verified stream file of a resource.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StreamFile {
    /// Path inside the resource (`stream/cars/am_car.zft`).
    pub rel_path: String,
    /// Verified file on disk.
    pub source: PathBuf,
    pub blake3_hex: String,
    pub size_bytes: u64,
}

/// The stream files of one loaded resource, waiting for engine registration.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct StreamPlan {
    pub resource: String,
    pub files: Vec<StreamFile>,
}

/// Result of [`stage_plan`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct StagedFolder {
    pub resource: String,
    pub folder: PathBuf,
    /// Base names ready to register, in plan order.
    pub files: Vec<String>,
    /// `(rel_path, reason)` for files that were left out.
    pub skipped: Vec<(String, String)>,
}

fn blake3_file_hex(path: &Path) -> io::Result<String> {
    let mut file = fs::File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().to_hex().to_string())
}

fn base_name(rel_path: &str) -> &str {
    rel_path.rsplit(['/', '\\']).next().unwrap_or(rel_path)
}

/// Copies a plan's RAGE9 stream files into `<data_mp>/stream-cache/<resource>/` under their
/// base names, verifying size and BLAKE3 of every copy. Existing identical copies are reused.
pub fn stage_plan(data_mp: &Path, plan: &StreamPlan) -> Result<StagedFolder, String> {
    let folder = data_mp
        .join(STREAM_CACHE_DIR)
        .join(sanitize_resource_component(&plan.resource));
    let folder = crate::sp_isolation::guard_mp_write_path_io(&folder)
        .map_err(|e| format!("stream cache path rejected: {e}"))?;
    fs::create_dir_all(&folder).map_err(|e| format!("create {}: {e}", folder.display()))?;

    let mut staged = StagedFolder {
        resource: plan.resource.clone(),
        folder: folder.clone(),
        ..StagedFolder::default()
    };
    let mut seen: BTreeMap<String, String> = BTreeMap::new();
    for file in &plan.files {
        let name = base_name(&file.rel_path);
        if is_gta5_stream_file(name) {
            staged.skipped.push((
                file.rel_path.clone(),
                "GTA V format; this engine loads RAGE9 files (.zft, .zdr, .ztd, ...)".to_owned(),
            ));
            continue;
        }
        if !is_engine_stream_file(name) {
            staged.skipped.push((
                file.rel_path.clone(),
                "not a streamable RAGE9 file type".to_owned(),
            ));
            continue;
        }
        if !is_valid_stream_file_name(name) {
            staged.skipped.push((
                file.rel_path.clone(),
                "file name must use only letters, digits, '_', '-' and '.'".to_owned(),
            ));
            continue;
        }
        let key = name.to_ascii_lowercase();
        if let Some(first) = seen.get(&key) {
            staged.skipped.push((
                file.rel_path.clone(),
                format!("same asset name as '{first}'"),
            ));
            continue;
        }
        if staged.files.len() >= MAX_STREAM_FILES_PER_RESOURCE {
            staged
                .skipped
                .push((file.rel_path.clone(), "too many stream files".to_owned()));
            continue;
        }
        seen.insert(key, file.rel_path.clone());

        let dest = folder.join(name);
        let reusable = fs::metadata(&dest).is_ok_and(|m| m.is_file() && m.len() == file.size_bytes)
            && blake3_file_hex(&dest).is_ok_and(|h| h.eq_ignore_ascii_case(&file.blake3_hex));
        if !reusable {
            let tmp = folder.join(format!("{name}.tmp"));
            let copied = fs::copy(&file.source, &tmp)
                .map_err(|e| e.to_string())
                .and_then(|_| blake3_file_hex(&tmp).map_err(|e| e.to_string()))
                .and_then(|h| {
                    if h.eq_ignore_ascii_case(&file.blake3_hex) {
                        Ok(())
                    } else {
                        Err("hash mismatch after copy".to_owned())
                    }
                })
                .and_then(|()| {
                    let _ = fs::remove_file(&dest);
                    fs::rename(&tmp, &dest).map_err(|e| e.to_string())
                });
            if let Err(err) = copied {
                let _ = fs::remove_file(&tmp);
                staged
                    .skipped
                    .push((file.rel_path.clone(), format!("staging failed: {err}")));
                continue;
            }
        }
        staged.files.push(name.to_owned());
    }
    Ok(staged)
}

/// Outcome of mounting and registering one staged folder.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RegisterReport {
    pub resource: String,
    pub prefix: String,
    pub mounted_now: bool,
    pub registered: Vec<(String, u32)>,
    pub already_registered: usize,
    pub failed: Vec<(String, String)>,
}

impl RegisterReport {
    /// One-line summary for the diagnostics log.
    pub fn summary(&self) -> String {
        format!(
            "resource={} prefix={} mounted_now={} registered={} reused={} failed={}",
            self.resource,
            self.prefix,
            self.mounted_now,
            self.registered.len(),
            self.already_registered,
            self.failed.len()
        )
    }
}

/// Mounted stream devices and registered stream files of this process.
#[derive(Debug, Default)]
pub struct EngineStreamState {
    /// Mount prefix -> `fiDeviceRelative*`.
    devices: BTreeMap<String, usize>,
    /// Full engine path (`amres_x:/file.zft`) -> streaming index.
    registered: BTreeMap<String, u32>,
    pending: Vec<StreamPlan>,
    proof_attempts: u32,
}

impl EngineStreamState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Queues a resource's stream files for the next main-thread pass.
    pub fn queue(&mut self, plan: StreamPlan) {
        if plan.files.is_empty() {
            return;
        }
        self.pending.retain(|p| p.resource != plan.resource);
        self.pending.push(plan);
    }

    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    pub fn take_pending(&mut self) -> Vec<StreamPlan> {
        std::mem::take(&mut self.pending)
    }

    pub fn mounted_count(&self) -> usize {
        self.devices.len()
    }

    pub fn registered_count(&self) -> usize {
        self.registered.len()
    }

    /// Mounts `staged.folder` (once per process) and registers every staged file.
    ///
    /// # Safety
    /// Main script thread only; `title` must be the live discovered game image.
    pub unsafe fn apply(
        &mut self,
        title: &DiscoveredTitle,
        staged: &StagedFolder,
    ) -> RegisterReport {
        let prefix = mount_prefix_for_resource(&staged.resource);
        let mut report = RegisterReport {
            resource: staged.resource.clone(),
            prefix: prefix.clone(),
            ..RegisterReport::default()
        };
        match unsafe { self.ensure_mounted(title, &prefix, &staged.folder) } {
            Ok(mounted_now) => report.mounted_now = mounted_now,
            Err(err) => {
                report.failed.push(("<mount>".to_owned(), err));
                return report;
            }
        }
        for name in &staged.files {
            let full = format!("{prefix}{name}");
            if self.registered.contains_key(&full) {
                report.already_registered += 1;
                continue;
            }
            match unsafe { register_individual_file(title, &full) } {
                Ok(idx) => {
                    self.registered.insert(full, idx);
                    report.registered.push((name.clone(), idx));
                }
                Err(err) => report.failed.push((name.clone(), err)),
            }
        }
        report
    }

    /// # Safety
    /// Main script thread only.
    unsafe fn ensure_mounted(
        &mut self,
        title: &DiscoveredTitle,
        prefix: &str,
        folder: &Path,
    ) -> Result<bool, String> {
        if self.devices.contains_key(prefix) {
            return Ok(false);
        }
        let engine_path = engine_folder_path(folder).ok_or_else(|| {
            format!(
                "folder '{}' cannot be mounted (needs an ASCII path under 250 characters, not on drive G:, T:, R: or Y:)",
                folder.display()
            )
        })?;
        unsafe { self.mount_engine_path(title, prefix, &engine_path) }
    }

    /// # Safety
    /// Main script thread only.
    unsafe fn mount_engine_path(
        &mut self,
        title: &DiscoveredTitle,
        prefix: &str,
        engine_path: &str,
    ) -> Result<bool, String> {
        if self.devices.contains_key(prefix) {
            return Ok(false);
        }
        let device = unsafe { mount_relative_folder(title, engine_path, prefix)? };
        self.devices.insert(prefix.to_owned(), device);
        Ok(true)
    }

    /// Section 5 proof of the handover (steps 1 to 6): mounts `<data-mp>\stream-cache\proof\` as
    /// `amproof:/`, checks the device lookup, the mount-table count and that the host file is
    /// reachable through the device, then registers every `.z*` file in the folder.
    /// `engine_path` overrides how the game addresses that folder (for example `T:/stream-cache/proof/`)
    /// and mounts it under a fresh `amproofN:/` prefix. Returns lines for the console and the log.
    ///
    /// # Safety
    /// Main script thread only.
    pub unsafe fn run_proof(
        &mut self,
        title: &DiscoveredTitle,
        data_mp: &Path,
        engine_path: Option<&str>,
    ) -> Vec<String> {
        let mut lines = Vec::new();
        let sc = &title.stream_content;
        for (name, rva) in sc.entries() {
            lines.push(match rva {
                Some(rva) => format!("SIG {name} rva=0x{rva:X}"),
                None => format!("SIG {name} NOT RESOLVED"),
            });
        }
        if !sc.has_mount_and_register() {
            lines.push("PROOF ABORTED: required signatures missing".to_owned());
            return lines;
        }
        let folder = data_mp.join(STREAM_CACHE_DIR).join(PROOF_FOLDER);
        if let Err(err) = fs::create_dir_all(&folder) {
            lines.push(format!(
                "PROOF ABORTED: cannot create {}: {err}",
                folder.display()
            ));
            return lines;
        }
        let marker = folder.join(PROOF_MARKER);
        let _ = fs::write(&marker, PROOF_MARKER_BYTES);
        let probe = folder.join(PROOF_PROBE);
        if !probe.exists() {
            let _ = fs::write(&probe, PROOF_PROBE_BYTES);
        }

        let (prefix, engine_folder) = match engine_path {
            None => match engine_folder_path(&folder) {
                Some(path) => (PROOF_PREFIX.to_owned(), path),
                None => {
                    lines.push(format!(
                        "PROOF ABORTED: '{}' has no usable engine path; pass one: streamproof <X:/.../>",
                        folder.display()
                    ));
                    return lines;
                }
            },
            Some(raw) => match normalize_engine_folder_override(raw) {
                Some(path) => {
                    self.proof_attempts += 1;
                    (format!("amproof{}:/", self.proof_attempts), path)
                }
                None => {
                    lines.push(format!("PROOF ABORTED: '{raw}' is not an ASCII folder path like T:/stream-cache/proof/"));
                    return lines;
                }
            },
        };
        lines.push(format!(
            "FOLDER host={} engine={engine_folder}",
            folder.display()
        ));

        let before = unsafe { mount_table_count(title) };
        match unsafe { self.mount_engine_path(title, &prefix, &engine_folder) } {
            Ok(now) => lines.push(format!("MOUNT {prefix} ok (new={now})")),
            Err(err) => {
                lines.push(format!("MOUNT {prefix} FAILED: {err}"));
                return lines;
            }
        }
        let after = unsafe { mount_table_count(title) };
        lines.push(format!(
            "CHECK A: mount table count {} -> {}",
            before.map_or("?".to_owned(), |c| c.to_string()),
            after.map_or("?".to_owned(), |c| c.to_string())
        ));
        let ours = self.devices.get(&prefix).copied().unwrap_or(0);
        let marker_path = format!("{prefix}{PROOF_MARKER}");
        match unsafe { get_device(title, &marker_path) } {
            Some(dev) => lines.push(format!(
                "CHECK A: GetDevice({marker_path}) = 0x{dev:X} (ours 0x{ours:X}, match={})",
                dev == ours
            )),
            None => lines.push("CHECK A: GetDevice unavailable or returned null".to_owned()),
        }
        if ours != 0 {
            let want = PROOF_MARKER_BYTES.len() as u64;
            match unsafe { device_file_size(title, ours, &marker_path) } {
                Some(size) => lines.push(format!(
                    "CHECK A2: host file through the device: size={size} expected={want} ok={}",
                    size == want
                )),
                None => lines.push("CHECK A2: device vtable not usable".to_owned()),
            }
            if let Some(attr) = unsafe { device_file_attributes(title, ours, &marker_path) } {
                lines.push(format!(
                    "CHECK A2: attributes=0x{attr:X} (0xFFFFFFFF means not found)"
                ));
            }
        }

        let mut names: Vec<String> = fs::read_dir(&folder)
            .map(|rd| {
                rd.filter_map(Result::ok)
                    .filter_map(|e| e.file_name().into_string().ok())
                    .filter(|n| is_engine_stream_file(n) && is_valid_stream_file_name(n))
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        for name in names {
            let full = format!("{prefix}{name}");
            if let Some(idx) = self.registered.get(&full) {
                lines.push(format!("CHECK B: {full} already registered idx=0x{idx:X}"));
                continue;
            }
            match unsafe { register_individual_file(title, &full) } {
                Ok(idx) => {
                    self.registered.insert(full.clone(), idx);
                    lines.push(format!("CHECK B: {full} registered idx=0x{idx:X} ok=true"));
                }
                Err(err) => lines.push(format!("CHECK B: {full} FAILED: {err}")),
            }
        }
        lines
    }
}

/// Normalises a folder path typed after `streamproof` (`T:\x`, `T:/x/`) to the engine form.
pub fn normalize_engine_folder_override(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() || !raw.is_ascii() || raw.contains('\0') || raw.contains("..") {
        return None;
    }
    let mut path = raw.replace('\\', "/");
    let (head, _) = path.split_once(':')?;
    if head.is_empty() || !head.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return None;
    }
    if !path[head.len() + 1..].starts_with('/') {
        return None;
    }
    if !path.ends_with('/') {
        path.push('/');
    }
    (path.len() <= MAX_ENGINE_PATH_LEN).then_some(path)
}

/// Reads virtual slot `slot_offset` of an engine object and checks it points into the game image.
///
/// # Safety
/// `object` must be a live engine object.
unsafe fn engine_vfunc(
    title: &DiscoveredTitle,
    object: usize,
    slot_offset: usize,
) -> Option<usize> {
    if !crate::discovery::is_readable_range(object, 8) {
        return None;
    }
    // SAFETY: range checked readable.
    let vtable =
        crate::runtime::untag_ptr(unsafe { std::ptr::read_unaligned(object as *const u64) });
    if !plausible_ptr(vtable) || !crate::discovery::is_readable_range(vtable + slot_offset, 8) {
        return None;
    }
    // SAFETY: range checked readable.
    let func = unsafe { std::ptr::read_unaligned((vtable + slot_offset) as *const u64) } as usize;
    (title.base..title.base + title.size)
        .contains(&func)
        .then_some(func)
}

/// `fiDevice` virtual `GetFileSize(path)` (slot `+248`).
///
/// # Safety
/// Main script thread only; `device` must be a live `fiDevice`.
unsafe fn device_file_size(title: &DiscoveredTitle, device: usize, path: &str) -> Option<u64> {
    let func = unsafe { engine_vfunc(title, device, 248)? };
    let path = c_string(path).ok()?;
    type SizeFn = unsafe extern "C" fn(*mut u8, *const std::ffi::c_char) -> u64;
    // SAFETY: slot read from the device's own vtable, inside the game image.
    let size: SizeFn = unsafe { std::mem::transmute::<usize, SizeFn>(func) };
    Some(unsafe { size(device as *mut u8, path.as_ptr()) })
}

/// `fiDevice` virtual `GetAttributes(path)` (slot `+360`).
///
/// # Safety
/// Main script thread only; `device` must be a live `fiDevice`.
unsafe fn device_file_attributes(
    title: &DiscoveredTitle,
    device: usize,
    path: &str,
) -> Option<u32> {
    let func = unsafe { engine_vfunc(title, device, 360)? };
    let path = c_string(path).ok()?;
    type AttrFn = unsafe extern "C" fn(*mut u8, *const std::ffi::c_char) -> u32;
    // SAFETY: slot read from the device's own vtable, inside the game image.
    let attr: AttrFn = unsafe { std::mem::transmute::<usize, AttrFn>(func) };
    Some(unsafe { attr(device as *mut u8, path.as_ptr()) })
}

fn plausible_ptr(addr: usize) -> bool {
    (0x1_0000..0x7FFF_FFFF_FFFF).contains(&addr)
}

fn c_string(s: &str) -> Result<std::ffi::CString, String> {
    std::ffi::CString::new(s).map_err(|_| "path contains a NUL byte".to_owned())
}

/// Allocates, constructs, initialises and mounts a read-only `fiDeviceRelative`.
///
/// # Safety
/// Main script thread only.
unsafe fn mount_relative_folder(
    title: &DiscoveredTitle,
    engine_folder: &str,
    prefix: &str,
) -> Result<usize, String> {
    let sc = &title.stream_content;
    let (Some(alloc), Some(ctor), Some(init), Some(mount_as)) = (
        sc.rage_alloc,
        sc.fi_device_relative_ctor,
        sc.fi_device_relative_init,
        sc.fi_device_relative_mount_as,
    ) else {
        return Err("mount signatures not resolved".to_owned());
    };
    let path = c_string(engine_folder)?;
    let prefix_c = c_string(prefix)?;

    type AllocFn = unsafe extern "C" fn(usize) -> *mut u8;
    type CtorFn = unsafe extern "C" fn(*mut u8) -> *mut u8;
    type InitFn = unsafe extern "C" fn(*mut u8, *const std::ffi::c_char, bool, *mut u8);
    type MountAsFn = unsafe extern "C" fn(*mut u8, *const std::ffi::c_char) -> u8;
    // SAFETY: RVAs come from unique AOB matches in the live image (see the signature file).
    let (alloc, ctor, init, mount_as): (AllocFn, CtorFn, InitFn, MountAsFn) = unsafe {
        (
            std::mem::transmute::<usize, AllocFn>(title.base + alloc),
            std::mem::transmute::<usize, CtorFn>(title.base + ctor),
            std::mem::transmute::<usize, InitFn>(title.base + init),
            std::mem::transmute::<usize, MountAsFn>(title.base + mount_as),
        )
    };

    let mem = unsafe { alloc(FI_DEVICE_RELATIVE_SIZE) };
    let mem_addr = crate::runtime::untag_ptr(mem as u64);
    if !plausible_ptr(mem_addr)
        || !crate::discovery::is_writable_range(mem_addr, FI_DEVICE_RELATIVE_SIZE)
    {
        return Err("engine allocation failed".to_owned());
    }
    unsafe { std::ptr::write_bytes(mem_addr as *mut u8, 0, FI_DEVICE_RELATIVE_SIZE) };
    let device = crate::runtime::untag_ptr(unsafe { ctor(mem_addr as *mut u8) } as u64);
    if !plausible_ptr(device) {
        return Err("fiDeviceRelative constructor returned null".to_owned());
    }
    unsafe { init(device as *mut u8, path.as_ptr(), true, std::ptr::null_mut()) };
    // Every relative-device method forwards to the parent device at +8 (the constructor zeroes
    // it, Init resolves it from the path). No parent means no engine device serves the folder;
    // mounting anyway would crash on the first lookup.
    let parent = if crate::discovery::is_readable_range(device + 8, 8) {
        // SAFETY: range checked readable.
        crate::runtime::untag_ptr(unsafe { std::ptr::read_unaligned((device + 8) as *const u64) })
    } else {
        0
    };
    if !plausible_ptr(parent) || unsafe { engine_vfunc(title, parent, 248) }.is_none() {
        return Err(format!(
            "no engine device serves '{engine_folder}' (parent=0x{parent:X})"
        ));
    }
    let ok = unsafe { mount_as(device as *mut u8, prefix_c.as_ptr()) } != 0;
    if !ok {
        return Err(format!("MountAs('{prefix}') returned false"));
    }
    Ok(device)
}

/// Registers one loose file with the streamer; returns its streaming index.
///
/// # Safety
/// Main script thread only.
unsafe fn register_individual_file(
    title: &DiscoveredTitle,
    full_path: &str,
) -> Result<u32, String> {
    let Some(rva) = title.stream_content.str_register_individual_file else {
        return Err("str_register_individual_file not resolved".to_owned());
    };
    let path = c_string(full_path)?;
    type RegisterFn = unsafe extern "C" fn(*mut u32, *const std::ffi::c_char);
    // SAFETY: RVA from a unique AOB match.
    let register: RegisterFn =
        unsafe { std::mem::transmute::<usize, RegisterFn>(title.base + rva) };
    let mut idx: u32 = REGISTER_FAILED_INDEX;
    unsafe { register(&mut idx, path.as_ptr()) };
    if idx == REGISTER_FAILED_INDEX {
        Err("streamer rejected the file (unknown type or device)".to_owned())
    } else {
        Ok(idx)
    }
}

/// `fiDevice::GetDevice(path, true)`.
///
/// # Safety
/// Main script thread only.
unsafe fn get_device(title: &DiscoveredTitle, path: &str) -> Option<usize> {
    let rva = title.stream_content.fi_device_get_device?;
    let path = c_string(path).ok()?;
    type GetDeviceFn = unsafe extern "C" fn(*const std::ffi::c_char, bool) -> *mut u8;
    // SAFETY: RVA from a unique AOB match.
    let get: GetDeviceFn = unsafe { std::mem::transmute::<usize, GetDeviceFn>(title.base + rva) };
    let dev = crate::runtime::untag_ptr(unsafe { get(path.as_ptr(), true) } as u64);
    plausible_ptr(dev).then_some(dev)
}

/// Number of prefixes in the global mount table (`table.count`, 4 bytes before `table.data`).
///
/// # Safety
/// Reads engine memory; any thread, but the value is only stable on the main thread.
unsafe fn mount_table_count(title: &DiscoveredTitle) -> Option<u32> {
    let rva = title.stream_content.g_fi_mount_table_data?;
    let addr = title.base + rva - 4;
    if !crate::discovery::is_readable_range(addr, 4) {
        return None;
    }
    // SAFETY: range checked readable just above.
    Some(unsafe { std::ptr::read_unaligned(addr as *const u32) })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "am_engine_stream_{label}_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn stream_file(dir: &Path, rel: &str, bytes: &[u8]) -> StreamFile {
        let src = dir.join(rel.replace('/', "_"));
        fs::write(&src, bytes).unwrap();
        StreamFile {
            rel_path: rel.to_owned(),
            source: src,
            blake3_hex: blake3::hash(bytes).to_hex().to_string(),
            size_bytes: bytes.len() as u64,
        }
    }

    #[test]
    fn extensions_and_names() {
        assert!(is_engine_stream_file("am_car.ZFT"));
        assert!(is_engine_stream_file("props.ztyp"));
        assert!(!is_engine_stream_file("car.yft"));
        assert!(is_gta5_stream_file("car.yft"));
        assert!(!is_engine_stream_file("readme"));
        assert!(is_valid_stream_file_name("am_car-01.zft"));
        assert!(!is_valid_stream_file_name("bad name.zft"));
        assert!(!is_valid_stream_file_name(".hidden.zft"));
        assert_eq!(mount_prefix_for_resource("My-Cars"), "amres_my_cars:/");
    }

    #[test]
    fn engine_paths() {
        assert_eq!(
            engine_folder_path(Path::new(r"K:\Larp Game\data-mp\stream-cache\cars")).as_deref(),
            Some("K:/Larp Game/data-mp/stream-cache/cars/")
        );
        assert_eq!(
            engine_folder_path(Path::new(r"G:\data-mp\stream-cache\cars")),
            None
        );
        assert_eq!(engine_folder_path(Path::new(r"t:\x")), None);
        assert_eq!(engine_folder_path(Path::new("relative/dir")), None);
        assert_eq!(engine_folder_path(Path::new("K:\\caf\u{e9}\\x")), None);
        let long = format!(r"K:\{}", "a".repeat(300));
        assert_eq!(engine_folder_path(Path::new(&long)), None);
    }

    #[test]
    fn proof_folder_overrides() {
        assert_eq!(
            normalize_engine_folder_override(r"T:\stream-cache\proof").as_deref(),
            Some("T:/stream-cache/proof/")
        );
        assert_eq!(
            normalize_engine_folder_override("data:/stream-cache/proof/").as_deref(),
            Some("data:/stream-cache/proof/")
        );
        assert_eq!(normalize_engine_folder_override("T:/../x"), None);
        assert_eq!(normalize_engine_folder_override("no-colon"), None);
        assert_eq!(normalize_engine_folder_override("T:x"), None);
    }

    #[test]
    fn staging_copies_verifies_and_skips() {
        let src = temp_dir("src");
        let data_mp = temp_dir("data-mp");
        let plan = StreamPlan {
            resource: "Car Pack".to_owned(),
            files: vec![
                stream_file(&src, "stream/cars/am_car.zft", b"zft bytes"),
                stream_file(&src, "stream/am_car.ztd", b"ztd bytes"),
                stream_file(&src, "stream/other/AM_CAR.zft", b"dup"),
                stream_file(&src, "stream/gta.yft", b"old"),
                stream_file(&src, "stream/notes.txt", b"txt"),
                StreamFile {
                    blake3_hex: "00".repeat(32),
                    ..stream_file(&src, "stream/bad_hash.zdr", b"tampered")
                },
            ],
        };
        let staged = stage_plan(&data_mp, &plan).unwrap();
        assert_eq!(staged.files, vec!["am_car.zft", "am_car.ztd"]);
        assert_eq!(staged.skipped.len(), 4);
        assert!(
            staged
                .folder
                .ends_with(Path::new("stream-cache").join("car_pack"))
        );
        assert_eq!(
            fs::read(staged.folder.join("am_car.zft")).unwrap(),
            b"zft bytes"
        );
        assert!(!staged.folder.join("bad_hash.zdr").exists());
        assert!(!staged.folder.join("bad_hash.zdr.tmp").exists());

        // Second pass reuses the verified copies.
        let again = stage_plan(&data_mp, &plan).unwrap();
        assert_eq!(again.files, staged.files);
        let _ = fs::remove_dir_all(&src);
        let _ = fs::remove_dir_all(&data_mp);
    }

    #[test]
    fn queue_keeps_latest_plan_per_resource() {
        let mut st = EngineStreamState::new();
        let file = StreamFile {
            rel_path: "stream/a.zft".to_owned(),
            source: PathBuf::from("a"),
            blake3_hex: String::new(),
            size_bytes: 0,
        };
        st.queue(StreamPlan {
            resource: "r".to_owned(),
            files: vec![file.clone()],
        });
        st.queue(StreamPlan {
            resource: "r".to_owned(),
            files: vec![file.clone(), file],
        });
        st.queue(StreamPlan {
            resource: "empty".to_owned(),
            files: Vec::new(),
        });
        let plans = st.take_pending();
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0].files.len(), 2);
        assert!(!st.has_pending());
    }
}
