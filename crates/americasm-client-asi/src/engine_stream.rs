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
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::discovery::DiscoveredTitle;

/// Folder under `<data-mp>` holding one sub-folder per resource.
pub const STREAM_CACHE_DIR: &str = "stream-cache";

/// Drive-independent V3.0 virtual stream mount prefix routed through [`HostReadOnlyFiDevice`].
///
/// Unlike `fiDeviceRelative`, paths under `v3_stream:/` are served directly from the host
/// filesystem inside `<data-mp>/stream-cache/` without ever consulting RAGE9's drive-letter mount
/// table, permanently eliminating `G:/T:/R:/Y:` collisions.
pub const V3_STREAM_PREFIX: &str = "v3_stream:/";

/// Sentinel handle returned by `fiDevice::Open` / `FindFileBegin` on failure.
pub const FI_INVALID_HANDLE: u64 = u64::MAX;

/// Sentinel attribute value returned by `fiDevice::GetAttributes` when a path does not exist.
pub const FI_INVALID_ATTR: u32 = u32::MAX;

/// Win32/RAGE9 `FILE_ATTRIBUTE_READONLY`.
pub const FI_ATTR_READONLY: u32 = 0x01;
/// Win32/RAGE9 `FILE_ATTRIBUTE_DIRECTORY`.
pub const FI_ATTR_DIRECTORY: u32 = 0x10;
/// Win32/RAGE9 `FILE_ATTRIBUTE_NORMAL`.
pub const FI_ATTR_NORMAL: u32 = 0x80;

/// Maximum simultaneous open read-only file handles per [`HostReadOnlyFiDevice`].
pub const MAX_FI_OPEN_HANDLES: usize = 256;

/// Maximum simultaneous directory enumeration handles per [`HostReadOnlyFiDevice`].
pub const MAX_FI_FIND_HANDLES: usize = 64;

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
/// letter is `z`, plus `.ttpf` texture pools). The engine itself rejects unknown ones, so this is
/// a filter, not a promise.
pub const ENGINE_STREAM_EXTENSIONS: &[&str] = &[
    "zft", "zdr", "zdd", "ztd", "zbn", "zmap", "ztyp", "zmt", "znv", "zld", "zvr", "zcd", "zpt",
    "ttpf",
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

/// `true` when `name` has a RAGE9 streamable extension (loose streamer resource or `.ttpf` pool).
pub fn is_engine_stream_file(name: &str) -> bool {
    file_extension(name).is_some_and(|e| ENGINE_STREAM_EXTENSIONS.contains(&e.as_str()))
}

/// `true` when RAGE9's loose file registrar (`str_register_individual_file`) accepts `name`.
///
/// `.ttpf` texture pool files are staged into `<data-mp>/stream-cache/<resource>/` alongside loose
/// resources, but RAGE9's loose registrar rejects `.ttpf` as an unknown extension.
pub fn is_loose_registrar_file(name: &str) -> bool {
    !matches!(file_extension(name).as_deref(), Some("ttpf")) && is_engine_stream_file(name)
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

/// Dependency tier for RAGE9 engine streaming registration so textures/containers (`.ttpf`/`.ztd`),
/// collision bounds (`.zbn`), and drawables/fragments (`.zdr`/`.zdd`/`.zft`) always register
/// before archetypes (`.ztyp`) and map/MLO placements (`.zmap`).
pub fn registration_tier(name: &str) -> u8 {
    match file_extension(name).as_deref() {
        Some("ttpf") => 0,
        Some("ztd") => 1,
        Some("zbn") => 2,
        Some("zdd" | "zdr" | "zft") => 3,
        Some("zmt" | "zld" | "zcd" | "zpt" | "znv" | "zvr") => 4,
        Some("ztyp") => 5,
        Some("zmap") => 6,
        _ => 7,
    }
}

/// Deterministic comparator for engine streaming registration order.
pub fn compare_registration_order(a: &str, b: &str) -> std::cmp::Ordering {
    let base_a = base_name(a);
    let base_b = base_name(b);
    registration_tier(base_a)
        .cmp(&registration_tier(base_b))
        .then_with(|| base_a.to_ascii_lowercase().cmp(&base_b.to_ascii_lowercase()))
        .then_with(|| a.cmp(b))
}

/// Sorts staged stream asset names into strict engine registration dependency order.
pub fn sort_registration_order(names: &mut [String]) {
    names.sort_by(|a, b| compare_registration_order(a, b));
}

/// A stream file name the engine can take: a bare base name of ASCII letters, digits, `_ - .`.
pub fn is_valid_stream_file_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 96
        && !name.starts_with('.')
        && !name.ends_with('.')
        && !name.contains("..")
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
    /// Base names ready to register, in strict dependency registration order.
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
                .and_then(|n| {
                    if n != file.size_bytes {
                        Err(format!("size mismatch after copy ({n} != {})", file.size_bytes))
                    } else {
                        Ok(())
                    }
                })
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
    sort_registration_order(&mut staged.files);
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
    pub staged_only: Vec<String>,
    pub failed: Vec<(String, String)>,
}

impl RegisterReport {
    /// One-line summary for the diagnostics log.
    pub fn summary(&self) -> String {
        format!(
            "resource={} prefix={} mounted_now={} registered={} reused={} staged_only={} failed={}",
            self.resource,
            self.prefix,
            self.mounted_now,
            self.registered.len(),
            self.already_registered,
            self.staged_only.len(),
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

    /// `(engine path, streaming index)` of every registered file (F8 `strlist`).
    pub fn registered_entries(&self) -> Vec<(String, u32)> {
        self.registered.iter().map(|(p, &i)| (p.clone(), i)).collect()
    }

    fn has_registered(&self, full: &str) -> bool {
        self.registered.keys().any(|k| k.eq_ignore_ascii_case(full))
    }

    /// Registers `files` under `prefix` in strict dependency order using `register_fn`.
    pub fn register_staged_files<F>(
        &mut self,
        prefix: &str,
        files: &[String],
        mut register_fn: F,
    ) -> RegisterReport
    where
        F: FnMut(&str) -> Result<u32, String>,
    {
        let mut report = RegisterReport {
            prefix: prefix.to_owned(),
            ..RegisterReport::default()
        };
        self.register_staged_into_report(prefix, files, &mut report, &mut register_fn);
        report
    }

    fn register_staged_into_report<F>(
        &mut self,
        prefix: &str,
        files: &[String],
        report: &mut RegisterReport,
        register_fn: &mut F,
    ) where
        F: FnMut(&str) -> Result<u32, String>,
    {
        let mut ordered = files.to_vec();
        sort_registration_order(&mut ordered);
        for name in ordered {
            if !is_loose_registrar_file(&name) {
                report.staged_only.push(name);
                continue;
            }
            let full = format!("{prefix}{name}");
            if self.has_registered(&full) {
                report.already_registered += 1;
                continue;
            }
            match register_fn(&full) {
                Ok(idx) => {
                    self.registered.insert(full, idx);
                    report.registered.push((name, idx));
                }
                Err(err) => report.failed.push((name, err)),
            }
        }
    }

    /// Mounts `staged.folder` (once per process) and registers every staged file in dependency order.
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
        self.register_staged_into_report(&prefix, &staged.files, &mut report, &mut |full| unsafe {
            register_individual_file(title, full)
        });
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
                    .filter(|n| is_loose_registrar_file(n) && is_valid_stream_file_name(n))
                    .collect()
            })
            .unwrap_or_default();
        sort_registration_order(&mut names);
        for name in names {
            let full = format!("{prefix}{name}");
            if self.has_registered(&full) {
                let idx = self
                    .registered
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(&full))
                    .map(|(_, &i)| i)
                    .unwrap_or(0);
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

// ---------------------------------------------------------------------------
// V3.0 Clean-Room Read-Only `fiDevice` & Drive-Independent Virtual Router
// ---------------------------------------------------------------------------

/// Verified RAGE9 `fiDevice` virtual table byte offsets for read-only custom devices.
pub struct FiDeviceVtableSlots;

impl FiDeviceVtableSlots {
    pub const OPEN: usize = 40;
    pub const READ: usize = 88;
    pub const READ_BULK: usize = 96;
    pub const CLOSE: usize = 136;
    pub const GET_FILE_SIZE: usize = 248;
    pub const SEEK64: usize = 264;
    pub const GET_ATTRIBUTES: usize = 360;
    pub const FIND_FIRST: usize = 464;
}

/// Seek origin matching RAGE9 `fiSeekWhence` (`SEEK_SET` / `SEEK_CUR` / `SEEK_END`).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum FiSeekOrigin {
    Start = 0,
    Current = 1,
    End = 2,
}

/// Single directory entry returned by [`FiDeviceReadOnly::find_first`] / `find_next`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FiFindData {
    pub name: String,
    pub size: u64,
    pub attributes: u32,
}

/// Builds a drive-independent virtual path (`v3_stream:/<sanitized_resource>/<file_name>`).
pub fn v3_virtual_path(resource: &str, file_name: &str) -> Option<String> {
    if !is_valid_stream_file_name(file_name) {
        return None;
    }
    let res = sanitize_resource_component(resource);
    let path = format!("{V3_STREAM_PREFIX}{res}/{file_name}");
    (path.len() <= MAX_ENGINE_PATH_LEN).then_some(path)
}

/// Drive-independent virtual path router confining every `v3_stream:/...` and `amres_<res>:/...`
/// lookup strictly inside `<data-mp>/stream-cache/`.
///
/// Works identically regardless of whether `<data-mp>` resides on `C:`, `G:`, `T:`, `R:`, `Y:`,
/// `K:`, or any other drive letter.
#[derive(Clone, Debug)]
pub struct VirtualStreamRouter {
    /// Canonicalized `<data-mp>/stream-cache` root directory.
    stream_cache_root: PathBuf,
    /// Optional explicit prefix -> sanitized resource folder map.
    custom_prefixes: BTreeMap<String, String>,
}

/// Returns `true` if `meta` (from `fs::symlink_metadata`) represents a symlink or Windows NTFS
/// reparse point (junction / mount point / symlink).
fn is_symlink_or_reparse_point(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    let reparse = {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    };
    #[cfg(not(windows))]
    let reparse = false;
    meta.file_type().is_symlink() || reparse
}

impl VirtualStreamRouter {
    /// Creates a router confined strictly to `<data_mp>/stream-cache/`.
    ///
    /// Enforces `sp_isolation::guard_mp_write_path_io` and pre-create symlink/reparse checks
    /// before creating `<data_mp>/stream-cache/`.
    pub fn new(data_mp: &Path) -> io::Result<Self> {
        if let Ok(meta) = fs::symlink_metadata(data_mp)
            && is_symlink_or_reparse_point(&meta)
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "refused symlinked data-mp root",
            ));
        }
        let raw_root = data_mp.join(STREAM_CACHE_DIR);
        let guarded_root = crate::sp_isolation::guard_mp_write_path_io(&raw_root)?;
        if let Ok(meta) = fs::symlink_metadata(&guarded_root)
            && is_symlink_or_reparse_point(&meta)
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "refused symlinked stream-cache root",
            ));
        }
        fs::create_dir_all(&guarded_root)?;
        let canon_data_mp = fs::canonicalize(data_mp)?;
        let stream_cache_root = fs::canonicalize(&guarded_root)?;
        if !stream_cache_root.starts_with(&canon_data_mp) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "stream-cache root escaped data-mp",
            ));
        }
        Ok(Self {
            stream_cache_root,
            custom_prefixes: BTreeMap::new(),
        })
    }

    /// Registers an additional virtual mount prefix (e.g. `amres_cars:/`) pointing at a sanitized
    /// resource sub-folder inside `<data-mp>/stream-cache/`.
    pub fn register_resource_prefix(&mut self, resource: &str) -> String {
        let res = sanitize_resource_component(resource);
        let prefix = format!("amres_{res}:/");
        self.custom_prefixes.insert(prefix.clone(), res);
        prefix
    }

    /// Returns the canonicalized `<data-mp>/stream-cache/` root path.
    pub fn root(&self) -> &Path {
        &self.stream_cache_root
    }

    /// Parses a virtual path (`v3_stream:/<resource>/<file>` or registered `amres_<res>:/<file>`)
    /// into `(resource_dir, optional_file_name)` while rejecting traversal, drive-letter injection,
    /// non-ASCII, and NUL bytes.
    pub fn parse_virtual_path(&self, vpath: &str) -> Option<(String, Option<String>)> {
        if vpath.is_empty()
            || vpath.len() > MAX_ENGINE_PATH_LEN
            || !vpath.is_ascii()
            || vpath.contains('\0')
            || vpath.contains('\\')
            || vpath.contains("..")
        {
            return None;
        }
        let lower = vpath.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix(V3_STREAM_PREFIX) {
            let trimmed = rest.trim_matches('/');
            if trimmed.is_empty() {
                return None;
            }
            let mut parts = trimmed.split('/');
            let res_raw = parts.next()?;
            let file_raw = parts.next();
            if parts.next().is_some() {
                // Strictly one level `<resource>/<file>` inside stream-cache.
                return None;
            }
            if !is_safe_resource_segment(res_raw) {
                return None;
            }
            if let Some(fname) = file_raw
                && !is_valid_stream_file_name(fname)
            {
                return None;
            }
            return Some((res_raw.to_owned(), file_raw.map(str::to_owned)));
        }

        // Check registered `amres_<resource>:/` prefixes (case-insensitive prefix match).
        for (prefix, res_folder) in &self.custom_prefixes {
            if let Some(rest) = lower.strip_prefix(prefix.as_str()) {
                let trimmed = rest.trim_matches('/');
                if trimmed.is_empty() {
                    return Some((res_folder.clone(), None));
                }
                if trimmed.contains('/') || !is_valid_stream_file_name(trimmed) {
                    return None;
                }
                return Some((res_folder.clone(), Some(trimmed.to_owned())));
            }
        }
        None
    }

    /// Resolves a virtual path to an existing canonical host path guaranteed to sit strictly
    /// inside `<data-mp>/stream-cache/` (blocking symlinks/junctions escaping the cache root).
    pub fn resolve_existing_confined(&self, vpath: &str) -> Option<PathBuf> {
        let (resource, file_opt) = self.parse_virtual_path(vpath)?;
        let res_dir = self.stream_cache_root.join(&resource);
        if let Ok(meta) = fs::symlink_metadata(&res_dir)
            && is_symlink_or_reparse_point(&meta)
        {
            return None;
        }
        let candidate = match file_opt {
            Some(file) => res_dir.join(file),
            None => res_dir,
        };
        let meta = fs::symlink_metadata(&candidate).ok()?;
        if is_symlink_or_reparse_point(&meta) {
            return None;
        }
        let canonical = fs::canonicalize(&candidate).ok()?;
        if !canonical.starts_with(&self.stream_cache_root) {
            return None;
        }
        Some(canonical)
    }

    /// Resolves a virtual path for a loose file strictly inside `<data-mp>/stream-cache/`,
    /// verifying that it is a regular file (not a directory or symlink escape).
    pub fn resolve_existing_file(&self, vpath: &str) -> Option<PathBuf> {
        let (_, file_opt) = self.parse_virtual_path(vpath)?;
        file_opt.as_ref()?;
        let path = self.resolve_existing_confined(vpath)?;
        path.is_file().then_some(path)
    }
}

fn is_safe_resource_segment(seg: &str) -> bool {
    !seg.is_empty()
        && seg.len() <= MAX_PREFIX_NAME_LEN
        && seg
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// Clean-room read-only `fiDevice` abstraction mirroring RAGE9's streaming read methods.
pub trait FiDeviceReadOnly {
    fn open(&mut self, vpath: &str) -> u64;
    fn read(&mut self, handle: u64, dst: &mut [u8]) -> Option<usize>;
    fn read_bulk(&mut self, handle: u64, offset: u64, dst: &mut [u8]) -> Option<usize>;
    fn seek64(&mut self, handle: u64, offset: i64, origin: FiSeekOrigin) -> Option<u64>;
    fn close(&mut self, handle: u64) -> bool;
    fn get_file_size(&self, vpath: &str) -> Option<u64>;
    fn get_attributes(&self, vpath: &str) -> u32;
    fn find_first(&mut self, vdir: &str) -> Option<(u64, FiFindData)>;
    fn find_next(&mut self, find_handle: u64) -> Option<FiFindData>;
    fn find_close(&mut self, find_handle: u64) -> bool;
}

struct OpenFiFile {
    file: fs::File,
    size: u64,
}

struct OpenFiFind {
    entries: Vec<FiFindData>,
    cursor: usize,
}

/// Host-filesystem-backed read-only `fiDevice` implementation confined to `<data-mp>/stream-cache/`.
///
/// Serves loose `.z*` custom content from any host drive letter (including `G:`, `T:`, `R:`, `Y:`)
/// without delegating to `fiDeviceRelative`.
pub struct HostReadOnlyFiDevice {
    router: VirtualStreamRouter,
    next_handle: u64,
    open_files: BTreeMap<u64, OpenFiFile>,
    open_finds: BTreeMap<u64, OpenFiFind>,
}

impl HostReadOnlyFiDevice {
    /// Creates a new read-only host device rooted at `<data_mp>/stream-cache/`.
    pub fn new(data_mp: &Path) -> io::Result<Self> {
        Ok(Self {
            router: VirtualStreamRouter::new(data_mp)?,
            next_handle: 1,
            open_files: BTreeMap::new(),
            open_finds: BTreeMap::new(),
        })
    }

    /// Mutable access to the underlying [`VirtualStreamRouter`] for registering `amres_<res>:/`
    /// prefixes.
    pub fn router_mut(&mut self) -> &mut VirtualStreamRouter {
        &mut self.router
    }

    /// Number of currently open file handles.
    pub fn open_file_count(&self) -> usize {
        self.open_files.len()
    }

    /// Number of currently open directory find handles.
    pub fn open_find_count(&self) -> usize {
        self.open_finds.len()
    }

    fn alloc_handle(&mut self) -> u64 {
        let mut h = self.next_handle;
        if h == 0 || h == FI_INVALID_HANDLE {
            h = 1;
        }
        self.next_handle = h.wrapping_add(1);
        if self.next_handle == 0 || self.next_handle == FI_INVALID_HANDLE {
            self.next_handle = 1;
        }
        h
    }
}

impl FiDeviceReadOnly for HostReadOnlyFiDevice {
    fn open(&mut self, vpath: &str) -> u64 {
        if self.open_files.len() >= MAX_FI_OPEN_HANDLES {
            return FI_INVALID_HANDLE;
        }
        let Some(host_path) = self.router.resolve_existing_file(vpath) else {
            return FI_INVALID_HANDLE;
        };
        let Ok(file) = fs::File::open(&host_path) else {
            return FI_INVALID_HANDLE;
        };
        let Ok(meta) = file.metadata() else {
            return FI_INVALID_HANDLE;
        };
        if !meta.is_file() {
            return FI_INVALID_HANDLE;
        }
        let handle = self.alloc_handle();
        self.open_files.insert(
            handle,
            OpenFiFile {
                file,
                size: meta.len(),
            },
        );
        handle
    }

    fn read(&mut self, handle: u64, dst: &mut [u8]) -> Option<usize> {
        let entry = self.open_files.get_mut(&handle)?;
        entry.file.read(dst).ok()
    }

    fn read_bulk(&mut self, handle: u64, offset: u64, dst: &mut [u8]) -> Option<usize> {
        let entry = self.open_files.get_mut(&handle)?;
        if offset > entry.size {
            return Some(0);
        }
        let saved_pos = entry.file.stream_position().ok()?;
        entry.file.seek(SeekFrom::Start(offset)).ok()?;
        let mut total = 0usize;
        while total < dst.len() {
            match entry.file.read(&mut dst[total..]) {
                Ok(0) => break,
                Ok(n) => total += n,
                Err(_) => {
                    let _ = entry.file.seek(SeekFrom::Start(saved_pos));
                    return None;
                }
            }
        }
        let _ = entry.file.seek(SeekFrom::Start(saved_pos));
        Some(total)
    }

    fn seek64(&mut self, handle: u64, offset: i64, origin: FiSeekOrigin) -> Option<u64> {
        let entry = self.open_files.get_mut(&handle)?;
        let seek_from = match origin {
            FiSeekOrigin::Start => SeekFrom::Start(u64::try_from(offset).ok()?),
            FiSeekOrigin::Current => SeekFrom::Current(offset),
            FiSeekOrigin::End => SeekFrom::End(offset),
        };
        entry.file.seek(seek_from).ok()
    }

    fn close(&mut self, handle: u64) -> bool {
        self.open_files.remove(&handle).is_some()
    }

    fn get_file_size(&self, vpath: &str) -> Option<u64> {
        let host_path = self.router.resolve_existing_file(vpath)?;
        fs::metadata(host_path).ok().map(|m| m.len())
    }

    fn get_attributes(&self, vpath: &str) -> u32 {
        let Some(host_path) = self.router.resolve_existing_confined(vpath) else {
            return FI_INVALID_ATTR;
        };
        let Ok(meta) = fs::metadata(&host_path) else {
            return FI_INVALID_ATTR;
        };
        if meta.is_dir() {
            FI_ATTR_DIRECTORY | FI_ATTR_READONLY
        } else if meta.is_file() {
            FI_ATTR_NORMAL | FI_ATTR_READONLY
        } else {
            FI_INVALID_ATTR
        }
    }

    fn find_first(&mut self, vdir: &str) -> Option<(u64, FiFindData)> {
        if self.open_finds.len() >= MAX_FI_FIND_HANDLES {
            return None;
        }
        let host_dir = self.router.resolve_existing_confined(vdir)?;
        if !host_dir.is_dir() {
            return None;
        }
        let rd = fs::read_dir(&host_dir).ok()?;
        let mut entries = Vec::new();
        for item in rd.flatten() {
            let Ok(name) = item.file_name().into_string() else {
                continue;
            };
            if !is_valid_stream_file_name(&name) {
                continue;
            }
            let item_path = item.path();
            let Ok(meta) = fs::symlink_metadata(&item_path) else {
                continue;
            };
            if is_symlink_or_reparse_point(&meta) || !meta.is_file() {
                continue;
            }
            let Ok(canon) = fs::canonicalize(&item_path) else {
                continue;
            };
            if !canon.starts_with(&self.router.stream_cache_root) {
                continue;
            }
            entries.push(FiFindData {
                name,
                size: meta.len(),
                attributes: FI_ATTR_NORMAL | FI_ATTR_READONLY,
            });
        }
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        let first = entries.first()?.clone();
        let handle = self.alloc_handle();
        self.open_finds.insert(handle, OpenFiFind { entries, cursor: 1 });
        Some((handle, first))
    }

    fn find_next(&mut self, find_handle: u64) -> Option<FiFindData> {
        let state = self.open_finds.get_mut(&find_handle)?;
        let next = state.entries.get(state.cursor)?.clone();
        state.cursor += 1;
        Some(next)
    }

    fn find_close(&mut self, find_handle: u64) -> bool {
        self.open_finds.remove(&find_handle).is_some()
    }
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
        assert!(is_engine_stream_file("livery.ttpf"));
        assert!(is_engine_stream_file("LIVERY.TTPF"));
        assert!(!is_engine_stream_file("car.yft"));
        assert!(is_gta5_stream_file("car.yft"));
        assert!(!is_engine_stream_file("readme"));
        assert!(is_valid_stream_file_name("am_car-01.zft"));
        assert!(!is_valid_stream_file_name("bad name.zft"));
        assert!(!is_valid_stream_file_name(".hidden.zft"));
        assert!(!is_valid_stream_file_name("bad..car.zft"));
        assert!(!is_valid_stream_file_name("trailing_dot."));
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
        assert_eq!(staged.files, vec!["am_car.ztd", "am_car.zft"]);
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

    #[test]
    fn v3_virtual_router_eliminates_drive_collisions_and_enforces_sp_confinement() {
        let data_mp = temp_dir("v3_router");
        let cars_dir = data_mp.join(STREAM_CACHE_DIR).join("car_pack");
        fs::create_dir_all(&cars_dir).unwrap();
        let asset = cars_dir.join("am_car.zft");
        fs::write(&asset, b"RAGE9-ZFT-PAYLOAD-1234567890").unwrap();
        // Sibling file outside `stream-cache/` must NEVER be reachable.
        let secret = data_mp.join("sp_save.dat");
        fs::write(&secret, b"PRIVATE-SP-SAVE").unwrap();

        let mut dev = HostReadOnlyFiDevice::new(&data_mp).expect("create read-only fiDevice");
        let legacy_prefix = dev.router_mut().register_resource_prefix("Car Pack");
        assert_eq!(legacy_prefix, "amres_car_pack:/");

        let vpath = v3_virtual_path("Car Pack", "am_car.zft").expect("v3 path");
        assert_eq!(vpath, "v3_stream:/car_pack/am_car.zft");

        // Drive-independent lookup succeeds regardless of host drive letter.
        assert_eq!(dev.get_file_size(&vpath), Some(28));
        assert_eq!(
            dev.get_file_size("amres_car_pack:/am_car.zft"),
            Some(28)
        );
        assert_eq!(
            dev.get_attributes(&vpath),
            FI_ATTR_NORMAL | FI_ATTR_READONLY
        );
        assert_eq!(
            dev.get_attributes("v3_stream:/car_pack"),
            FI_ATTR_DIRECTORY | FI_ATTR_READONLY
        );

        // Open, read, seek64, read_bulk, and close behave cleanly.
        let h = dev.open(&vpath);
        assert_ne!(h, FI_INVALID_HANDLE);
        let mut head = [0u8; 5];
        assert_eq!(dev.read(h, &mut head), Some(5));
        assert_eq!(&head, b"RAGE9");
        let mut bulk = [0u8; 4];
        assert_eq!(dev.read_bulk(h, 6, &mut bulk), Some(4));
        assert_eq!(&bulk, b"ZFT-");
        // read_bulk must preserve sequential cursor at offset 5.
        let mut next = [0u8; 1];
        assert_eq!(dev.read(h, &mut next), Some(1));
        assert_eq!(&next, b"-");
        assert_eq!(dev.seek64(h, -4, FiSeekOrigin::End), Some(24));
        let mut tail = [0u8; 4];
        assert_eq!(dev.read(h, &mut tail), Some(4));
        assert_eq!(&tail, b"7890");
        assert!(dev.close(h));
        assert_eq!(dev.open_file_count(), 0);

        // Directory enumeration lists staged assets deterministically.
        fs::write(cars_dir.join("am_car.ztd"), b"ZTD").unwrap();
        let (fh, first) = dev.find_first("v3_stream:/car_pack").expect("find_first");
        assert_eq!(first.name, "am_car.zft");
        let second = dev.find_next(fh).expect("find_next");
        assert_eq!(second.name, "am_car.ztd");
        assert!(dev.find_next(fh).is_none());
        assert!(dev.find_close(fh));
        assert_eq!(dev.open_find_count(), 0);

        // Strict SP-isolation confinement rejects traversal & drive-letter escape attempts!
        for bad in [
            "v3_stream:/../sp_save.dat",
            "v3_stream:/car_pack/../../sp_save.dat",
            "v3_stream:/car_pack/..\\sp_save.dat",
            "G:/data-mp/stream-cache/car_pack/am_car.zft",
            "T:/sp_save.dat",
            "C:/Windows/System32/cmd.exe",
            "unknown:/car_pack/am_car.zft",
        ] {
            assert_eq!(dev.open(bad), FI_INVALID_HANDLE, "must reject '{bad}'");
            assert_eq!(dev.get_file_size(bad), None, "must reject size '{bad}'");
            assert_eq!(
                dev.get_attributes(bad),
                FI_INVALID_ATTR,
                "must reject attr '{bad}'"
            );
        }

        let _ = fs::remove_dir_all(&data_mp);
    }

    #[test]
    fn virtual_stream_router_enforces_sp_isolation_guard_on_data_segment() {
        let forbidden_sp = temp_dir("sp_guard").join("data");
        let err = VirtualStreamRouter::new(&forbidden_sp).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        let _ = fs::remove_dir_all(forbidden_sp.parent().unwrap());
    }

    #[test]
    fn registration_ordering_places_textures_bounds_and_drawables_before_archetypes_and_maps() {
        let src = temp_dir("reg_order");
        let data_mp = temp_dir("reg_order_mp");
        let plan = StreamPlan {
            resource: "City Interior".to_owned(),
            files: vec![
                stream_file(&src, "stream/a_block.zmap", b"zmap"),
                stream_file(&src, "stream/a_arch.ztyp", b"ztyp"),
                stream_file(&src, "stream/z_car.zft", b"zft"),
                stream_file(&src, "stream/z_cloth.zdd", b"zdd"),
                stream_file(&src, "stream/z_prop.zdr", b"zdr"),
                stream_file(&src, "stream/z_meta.zmt", b"zmt"),
                stream_file(&src, "stream/z_col.zbn", b"zbn"),
                stream_file(&src, "stream/z_tex.ztd", b"ztd"),
                stream_file(&src, "stream/z_pool.ttpf", b"ttpf"),
                stream_file(&src, "stream/legacy.ymap", b"ymap"),
                stream_file(&src, "stream/legacy.ytyp", b"ytyp"),
                stream_file(&src, "stream/legacy.ybn", b"ybn"),
            ],
        };
        let staged = stage_plan(&data_mp, &plan).unwrap();
        assert_eq!(
            staged.files,
            vec![
                "z_pool.ttpf",
                "z_tex.ztd",
                "z_col.zbn",
                "z_car.zft",
                "z_cloth.zdd",
                "z_prop.zdr",
                "z_meta.zmt",
                "a_arch.ztyp",
                "a_block.zmap",
            ]
        );
        assert_eq!(staged.skipped.len(), 3);
        assert!(staged.skipped.iter().all(|(_, reason)| reason.contains("GTA V")));
        let _ = fs::remove_dir_all(&src);
        let _ = fs::remove_dir_all(&data_mp);
    }

    #[test]
    fn engine_stream_state_registers_unsorted_staged_folder_in_dependency_order_and_dedups_case() {
        let mut st = EngineStreamState::new();
        let staged = StagedFolder {
            resource: "My Interior".to_owned(),
            folder: PathBuf::from("stream-cache/my_interior"),
            files: vec![
                "a_place.zmap".to_owned(),
                "b_def.ztyp".to_owned(),
                "c_mesh.zdr".to_owned(),
                "d_col.zbn".to_owned(),
                "e_tex.ztd".to_owned(),
                "f_pool.ttpf".to_owned(),
            ],
            skipped: Vec::new(),
        };
        let mut seen = Vec::new();
        let report = st.register_staged_files("amres_my_interior:/", &staged.files, |full| {
            seen.push(full.to_owned());
            Ok(seen.len() as u32)
        });
        assert!(report.failed.is_empty());
        assert_eq!(report.staged_only, vec!["f_pool.ttpf"]);
        assert_eq!(
            seen,
            vec![
                "amres_my_interior:/e_tex.ztd",
                "amres_my_interior:/d_col.zbn",
                "amres_my_interior:/c_mesh.zdr",
                "amres_my_interior:/b_def.ztyp",
                "amres_my_interior:/a_place.zmap",
            ]
        );

        let dup_files = vec!["E_TEX.ZTD".to_owned(), "g_extra.zft".to_owned()];
        let mut seen_again = Vec::new();
        let report2 = st.register_staged_files("amres_my_interior:/", &dup_files, |full| {
            seen_again.push(full.to_owned());
            Ok(99)
        });
        assert_eq!(report2.already_registered, 1);
        assert_eq!(seen_again, vec!["amres_my_interior:/g_extra.zft"]);
    }
}
