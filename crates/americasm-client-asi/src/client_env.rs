//! What the player's game runs on: Series X or Series S mode, host runtime and version, game
//! files, operating system and signature coverage.
//!
//! Collected once at attach ([`record_attach`]) and at connect ([`current`]), then sent to the
//! server on [`americasm_proto::EVENT_CLIENT_ENV`] and written to the diag log, so logs, bug
//! reports and the panel can tell an S-mode problem from a sync problem.
//!
//! Console mode, best source first:
//! 1. the title's own console flag (`title_console_flag` signature, optional tier: a byte that is
//!    1 in Series S mode; `byte_1492E32E0` on 1.0.2.1), which is what the game really does;
//! 2. the host command line (`--console series-s`, yotikz `--preset medium`);
//! 3. a host config file next to the host program (`CONSOLE=series-s` in VIctory-xmem `run.conf`);
//! 4. variables (`AMERICASM_CONSOLE`, `*_CONSOLE`, `*_SERIES_S`) the launcher or host set.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

use americasm_aob::SignatureTier;
use americasm_proto::{
    CLIENT_SCRIPT_API_LEVEL, ClientEnv, ConsoleMode, ConsoleSource, SigCoverage,
    console_mode_from_args, console_mode_from_conf, console_mode_from_env,
};

/// Signature naming the title's console-mode byte (RVA of the byte, resolved RIP-relative).
pub const TITLE_CONSOLE_FLAG_SIG: &str = "title_console_flag";

/// Host config files that may carry `CONSOLE=`, looked up next to the host program.
const HOST_CONF_FILES: &[&str] = &["run.conf", "victory.conf", "host.conf", "launch.conf"];

#[derive(Clone, Debug, Default)]
struct AttachFacts {
    base: usize,
    image_size: usize,
    time_date_stamp: u32,
    size_of_image: u32,
    console_flag_rva: Option<usize>,
    coverage: SigCoverage,
}

static ATTACH: OnceLock<Mutex<Option<AttachFacts>>> = OnceLock::new();
static TITLE: OnceLock<Mutex<Option<(String, String)>>> = OnceLock::new();

fn attach_slot() -> &'static Mutex<Option<AttachFacts>> {
    ATTACH.get_or_init(|| Mutex::new(None))
}

/// Records what the attach found: image span, PE identity and how many signatures of each
/// tier resolved. Called once the title image is validated.
pub fn record_attach(
    base: usize,
    image_size: usize,
    pe: Option<americasm_aob::PeImageIdentity>,
    resolved: &HashMap<String, usize>,
    toml_text: &str,
) {
    let coverage = sig_coverage(resolved, toml_text);
    let facts = AttachFacts {
        base,
        image_size,
        time_date_stamp: pe.map_or(0, |p| p.time_date_stamp),
        size_of_image: pe.map_or(0, |p| p.size_of_image),
        console_flag_rva: resolved
            .get(TITLE_CONSOLE_FLAG_SIG)
            .copied()
            .filter(|&rva| rva < image_size),
        coverage,
    };
    crate::diag_log::log(
        "client_env_attach",
        &format!(
            "title_id={} sigs={} console_flag={}",
            pe_title_id(facts.time_date_stamp, facts.size_of_image),
            facts.coverage,
            facts
                .console_flag_rva
                .map_or_else(|| "unresolved".to_owned(), |r| format!("{r:#x}")),
        ),
    );
    if let Ok(mut slot) = attach_slot().lock() {
        *slot = Some(facts);
    }
}

/// Records the game files' name and SHA-256 prefix once the launcher-side table lookup or the
/// title-builds file has named them (`"1.0.2.1"`, `"sha256:b99f876b…"`).
pub fn record_title(name: &str, sha_prefix: &str) {
    if let Ok(mut slot) = TITLE.get_or_init(|| Mutex::new(None)).lock() {
        *slot = Some((name.to_owned(), sha_prefix.to_owned()));
    }
}

/// Build name and `sha256:<16 hex>` from the launcher's `AMERICASM_TITLE_BUILD` /
/// `AMERICASM_TITLE_SHA256` variables.
pub fn title_from_launcher(vars: &[(String, String)]) -> (String, String) {
    let get = |k: &str| {
        vars.iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(k))
            .map(|(_, v)| v.trim().to_owned())
            .unwrap_or_default()
    };
    let name: String = get("AMERICASM_TITLE_BUILD").chars().take(32).collect();
    let sha = get("AMERICASM_TITLE_SHA256");
    let sha = if sha.len() >= 16 && sha.bytes().all(|c| c.is_ascii_hexdigit()) {
        format!("sha256:{}", sha[..16].to_ascii_lowercase())
    } else {
        String::new()
    };
    (name, sha)
}

/// Counts resolved versus listed signatures per tier.
pub fn sig_coverage(resolved: &HashMap<String, usize>, toml_text: &str) -> SigCoverage {
    let mut cov = SigCoverage::default();
    let Ok(profile) = americasm_aob::SignatureProfile::from_toml_str(toml_text) else {
        return cov;
    };
    for sig in profile.signatures {
        let slot = match sig.tier {
            SignatureTier::Critical => &mut cov.critical,
            SignatureTier::Sync => &mut cov.sync,
            SignatureTier::Optional => &mut cov.optional,
            SignatureTier::Cosmetic => &mut cov.cosmetic,
        };
        slot.1 = slot.1.saturating_add(1);
        if resolved.contains_key(&sig.name) {
            slot.0 = slot.0.saturating_add(1);
        }
    }
    cov
}

fn pe_title_id(stamp: u32, size: u32) -> String {
    if stamp == 0 && size == 0 {
        String::new()
    } else {
        format!("pe:{stamp:08x}-{size:x}")
    }
}

/// Reads the title's console flag byte, when its signature resolved and the byte is readable.
fn title_flag_mode(facts: &AttachFacts) -> Option<ConsoleMode> {
    let rva = facts.console_flag_rva?;
    if facts.base == 0 || rva >= facts.image_size {
        return None;
    }
    let byte = read_byte(facts.base, facts.image_size, rva)?;
    match byte {
        0 => Some(ConsoleMode::SeriesX),
        1 => Some(ConsoleMode::SeriesS),
        _ => None,
    }
}

fn read_byte(base: usize, image_size: usize, rva: usize) -> Option<u8> {
    crate::sig_cache::read_live_prologue(base, image_size, rva, 1).and_then(|v| v.first().copied())
}

/// Console mode from host config files next to `host_exe` (and one folder up).
pub fn console_mode_from_host_files(host_exe: &Path) -> Option<ConsoleMode> {
    let dir = host_exe.parent()?;
    let dirs = [Some(dir), dir.parent()];
    for d in dirs.into_iter().flatten() {
        for name in HOST_CONF_FILES {
            let path = d.join(name);
            if let Ok(meta) = std::fs::metadata(&path)
                && meta.len() <= 64 * 1024
                && let Ok(text) = std::fs::read_to_string(&path)
                && let Some(mode) = console_mode_from_conf(&text)
            {
                return Some(mode);
            }
        }
    }
    None
}

/// Picks the console mode from every source, best first.
pub fn detect_console(
    title_flag: Option<ConsoleMode>,
    args: &[String],
    host_exe: Option<&Path>,
    vars: &[(String, String)],
) -> (ConsoleMode, ConsoleSource) {
    if let Some(m) = title_flag {
        return (m, ConsoleSource::TitleFlag);
    }
    if let Some(m) = console_mode_from_args(args) {
        return (m, ConsoleSource::HostArgs);
    }
    if let Some(m) = host_exe.and_then(console_mode_from_host_files) {
        return (m, ConsoleSource::HostConfig);
    }
    if let Some(m) = console_mode_from_env(vars) {
        return (m, ConsoleSource::Env);
    }
    (ConsoleMode::Unknown, ConsoleSource::None)
}

/// Host family from the host program's file name and the command line it got.
pub fn host_family(host: &str, args: &[String]) -> &'static str {
    let first = args
        .iter()
        .skip(1)
        .find(|a| !a.starts_with('-'))
        .map(|a| a.to_ascii_lowercase());
    match first.as_deref() {
        Some("play") => return "play",
        Some("run") => {}
        _ => {}
    }
    match host {
        "oceandrive" | "victory" | "darner" | "revive-runtime" => "victory",
        "ravana" => "clean-room",
        "" => "",
        _ if first.as_deref() == Some("run") => "larp",
        "larp" | "vodka" => "larp",
        _ => "",
    }
}

/// Version text of a host program: its `ProductVersion`/`FileVersion` resource string, else a
/// `VERSION`/`version.txt` file beside it. Never runs the program.
pub fn host_version(host_exe: &Path) -> String {
    if let Ok(bytes) = std::fs::read(host_exe)
        && let Some(v) = version_from_pe_bytes(&bytes)
    {
        return v;
    }
    let Some(dir) = host_exe.parent() else {
        return String::new();
    };
    for name in ["VERSION", "version.txt", "VERSION.txt"] {
        if let Ok(text) = std::fs::read_to_string(dir.join(name)) {
            let line = text.lines().next().unwrap_or("").trim();
            if !line.is_empty() && line.len() <= 32 {
                return line.to_owned();
            }
        }
    }
    String::new()
}

/// Finds the `ProductVersion` (else `FileVersion`) string in a PE's version resource by its
/// UTF-16 key, without parsing the resource tree.
pub fn version_from_pe_bytes(bytes: &[u8]) -> Option<String> {
    for key in ["ProductVersion", "FileVersion"] {
        let mut needle: Vec<u8> = key.encode_utf16().flat_map(u16::to_le_bytes).collect();
        needle.extend_from_slice(&[0, 0]);
        let Some(pos) = bytes
            .windows(needle.len())
            .position(|w| w == needle.as_slice())
        else {
            continue;
        };
        // Value follows after padding to a 4-byte boundary (relative to the struct, which is
        // itself 4-aligned in the file).
        let mut at = pos + needle.len();
        while !at.is_multiple_of(4) {
            at += 1;
        }
        let mut out = String::new();
        while at + 1 < bytes.len() && out.len() < 32 {
            let ch = u16::from_le_bytes([bytes[at], bytes[at + 1]]);
            if ch == 0 {
                break;
            }
            match char::from_u32(u32::from(ch)) {
                Some(c) if !c.is_control() => out.push(c),
                _ => break,
            }
            at += 2;
        }
        let out = out.trim().to_owned();
        if !out.is_empty() && out.chars().any(|c| c.is_ascii_digit()) {
            return Some(out);
        }
    }
    None
}

/// Operating system label: `windows <major>.<minor>.<build>`, `wine <version>` or
/// `proton (wine <version>)`.
pub fn os_label() -> String {
    let wine = wine_version();
    let proton = std::env::var_os("STEAM_COMPAT_DATA_PATH").is_some()
        || std::env::var_os("PROTON_VERSION").is_some();
    match (wine, proton) {
        (Some(w), true) => format!("proton (wine {w})"),
        (Some(w), false) => format!("wine {w}"),
        (None, _) => {
            windows_version().map_or_else(|| "windows".to_owned(), |v| format!("windows {v}"))
        }
    }
}

#[cfg(windows)]
fn ntdll_proc(name: &[u8]) -> Option<unsafe extern "system" fn() -> isize> {
    use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
    // SAFETY: ntdll is always loaded; both strings are NUL-terminated.
    unsafe {
        let module = GetModuleHandleA(c"ntdll.dll".as_ptr().cast());
        if module.is_null() {
            return None;
        }
        GetProcAddress(module, name.as_ptr())
    }
}

#[cfg(windows)]
fn wine_version() -> Option<String> {
    let f = ntdll_proc(b"wine_get_version\0")?;
    // SAFETY: Wine's `const char* CDECL wine_get_version(void)` returns a static string.
    let ptr = unsafe {
        let f: unsafe extern "C" fn() -> *const std::ffi::c_char = std::mem::transmute(f);
        f()
    };
    if ptr.is_null() {
        return Some(String::new());
    }
    // SAFETY: NUL-terminated static string from Wine.
    let s = unsafe { std::ffi::CStr::from_ptr(ptr) };
    Some(s.to_string_lossy().chars().take(24).collect())
}

#[cfg(windows)]
fn windows_version() -> Option<String> {
    #[repr(C)]
    struct OsVersionInfoW {
        size: u32,
        major: u32,
        minor: u32,
        build: u32,
        platform: u32,
        csd: [u16; 128],
    }
    let f = ntdll_proc(b"RtlGetVersion\0")?;
    let mut info = OsVersionInfoW {
        size: std::mem::size_of::<OsVersionInfoW>() as u32,
        major: 0,
        minor: 0,
        build: 0,
        platform: 0,
        csd: [0; 128],
    };
    // SAFETY: `NTSTATUS RtlGetVersion(PRTL_OSVERSIONINFOW)`; the struct matches the layout.
    let status = unsafe {
        let f: unsafe extern "system" fn(*mut OsVersionInfoW) -> i32 = std::mem::transmute(f);
        f(&mut info)
    };
    (status == 0).then(|| format!("{}.{}.{}", info.major, info.minor, info.build))
}

#[cfg(not(windows))]
fn wine_version() -> Option<String> {
    None
}

#[cfg(not(windows))]
fn windows_version() -> Option<String> {
    None
}

/// Whether `americasm_proxy.dll` (placed as `xinput1_4.dll` / `version.dll` beside the host)
/// loaded the mod, rather than the host's own mod folder.
#[cfg(windows)]
fn loaded_through_proxy(host_dir: Option<&Path>) -> bool {
    use windows_sys::Win32::System::LibraryLoader::{GetModuleFileNameW, GetModuleHandleW};
    let Some(host_dir) = host_dir else {
        return false;
    };
    for name in ["xinput1_4.dll", "version.dll"] {
        let wide: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
        // SAFETY: NUL-terminated wide string; a null handle means not loaded.
        let module = unsafe { GetModuleHandleW(wide.as_ptr()) };
        if module.is_null() {
            continue;
        }
        let mut buf = [0u16; 1024];
        // SAFETY: buffer length passed matches the buffer.
        let len = unsafe { GetModuleFileNameW(module, buf.as_mut_ptr(), buf.len() as u32) };
        if len == 0 {
            continue;
        }
        let path = std::path::PathBuf::from(String::from_utf16_lossy(&buf[..len as usize]));
        if path
            .parent()
            .is_some_and(|d| d.as_os_str().eq_ignore_ascii_case(host_dir.as_os_str()))
        {
            return true;
        }
    }
    false
}

#[cfg(not(windows))]
fn loaded_through_proxy(_host_dir: Option<&Path>) -> bool {
    false
}

/// Builds the environment descriptor for this process now. Reads the title flag live, so call
/// it after the game has booted (on connect).
pub fn current() -> ClientEnv {
    let facts = attach_slot()
        .lock()
        .ok()
        .and_then(|s| s.clone())
        .unwrap_or_default();
    let args: Vec<String> = std::env::args().collect();
    let vars: Vec<(String, String)> = std::env::vars().collect();
    let host_exe = std::env::current_exe().ok();
    let (console, console_source) =
        detect_console(title_flag_mode(&facts), &args, host_exe.as_deref(), &vars);
    let host = americasm_proto::local_host_runtime();
    let (mut title_name, title_sha) = TITLE
        .get()
        .and_then(|m| m.lock().ok().and_then(|s| s.clone()))
        .unwrap_or_else(|| title_from_launcher(&vars));
    if title_name.is_empty()
        && let Some(b) = americasm_aob::TitleBuildTable::builtin()
            .find_by_pe(facts.time_date_stamp, facts.size_of_image)
    {
        title_name = b.name.clone();
    }
    let mut title_id = pe_title_id(facts.time_date_stamp, facts.size_of_image);
    if !title_sha.is_empty() {
        if !title_id.is_empty() {
            title_id.push(' ');
        }
        title_id.push_str(&title_sha);
    }
    ClientEnv {
        console,
        console_source,
        host_family: host_family(&host, &args).to_owned(),
        host_version: host_exe.as_deref().map(host_version).unwrap_or_default(),
        host,
        title_name,
        title_id,
        os: os_label(),
        script_api: CLIENT_SCRIPT_API_LEVEL,
        sig_coverage: facts.coverage,
        proxy_loader: loaded_through_proxy(host_exe.as_deref().and_then(Path::parent)),
        content_class: String::new(),
    }
}

static SENT_LOG: OnceLock<()> = OnceLock::new();

/// Descriptor to send on connect, written to the diag log the first time.
pub fn for_connect() -> ClientEnv {
    let env = current();
    if SENT_LOG.set(()).is_ok() {
        crate::diag_log::log("client_env", &env.to_string());
    }
    env
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &str) -> Vec<String> {
        v.split_whitespace().map(str::to_owned).collect()
    }

    #[test]
    fn title_flag_wins_then_args_then_env() {
        let vars = vec![("LARP_SERIES_S".to_owned(), "1".to_owned())];
        assert_eq!(
            detect_console(
                Some(ConsoleMode::SeriesX),
                &s("larp run g.exe --console series-s"),
                None,
                &vars
            ),
            (ConsoleMode::SeriesX, ConsoleSource::TitleFlag)
        );
        assert_eq!(
            detect_console(None, &s("larp run g.exe --console series-x"), None, &vars),
            (ConsoleMode::SeriesX, ConsoleSource::HostArgs)
        );
        assert_eq!(
            detect_console(None, &s("larp run g.exe"), None, &vars),
            (ConsoleMode::SeriesS, ConsoleSource::Env)
        );
        assert_eq!(
            detect_console(None, &s("larp"), None, &[]),
            (ConsoleMode::Unknown, ConsoleSource::None)
        );
    }

    #[test]
    fn host_conf_next_to_program() {
        let dir = std::env::temp_dir().join(format!("am-env-{}", std::process::id()));
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(dir.join("run.conf"), "GAME=/g\nCONSOLE=series-s\n").unwrap();
        let exe = bin.join("victory.exe");
        assert_eq!(
            console_mode_from_host_files(&exe),
            Some(ConsoleMode::SeriesS)
        );
        assert_eq!(
            detect_console(None, &s("victory.exe run g"), Some(&exe), &[]),
            (ConsoleMode::SeriesS, ConsoleSource::HostConfig)
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn title_from_launcher_variables() {
        let vars = vec![
            ("AMERICASM_TITLE_BUILD".to_owned(), "1.0.2.1".to_owned()),
            (
                "AMERICASM_TITLE_SHA256".to_owned(),
                "B99F876B74D4A77F0011".to_owned(),
            ),
        ];
        assert_eq!(
            title_from_launcher(&vars),
            ("1.0.2.1".to_owned(), "sha256:b99f876b74d4a77f".to_owned())
        );
        assert_eq!(title_from_launcher(&[]), (String::new(), String::new()));
    }

    #[test]
    fn families() {
        assert_eq!(
            host_family("kelvaroq", &s("Kelvaroq.exe play C:\\g")),
            "play"
        );
        assert_eq!(
            host_family("vodka", &s("vodka.exe run g.exe --execute")),
            "larp"
        );
        assert_eq!(
            host_family("myfork", &s("myfork.exe run g.exe --execute")),
            "larp"
        );
        assert_eq!(
            host_family("oceandrive", &s("victory.exe run g.exe")),
            "victory"
        );
        assert_eq!(
            host_family("ravana", &s("ravana run --plain")),
            "clean-room"
        );
        assert_eq!(host_family("unknown", &s("x.exe")), "");
    }

    #[test]
    fn version_resource_string_is_found() {
        let mut pe = vec![0u8; 64];
        let key: Vec<u8> = "ProductVersion\0"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        pe.extend_from_slice(&key);
        while !pe.len().is_multiple_of(4) {
            pe.push(0);
        }
        pe.extend("0.7.0\0".encode_utf16().flat_map(u16::to_le_bytes));
        assert_eq!(version_from_pe_bytes(&pe).as_deref(), Some("0.7.0"));
        assert_eq!(version_from_pe_bytes(b"MZ nothing here"), None);
    }

    #[test]
    fn coverage_counts_tiers() {
        let toml = r#"
[profile]
name = "t"
[[signatures]]
name = "a"
pattern = "90 90"
resolve = "direct"
offset = 0
tier = "critical"
[[signatures]]
name = "b"
pattern = "90 91"
resolve = "direct"
offset = 0
tier = "cosmetic"
"#;
        let mut map = HashMap::new();
        map.insert("a".to_owned(), 0x10usize);
        let cov = sig_coverage(&map, toml);
        assert_eq!(cov.critical, (1, 1));
        assert_eq!(cov.cosmetic, (0, 1));
        assert_eq!(cov.missing(), 1);
    }
}
