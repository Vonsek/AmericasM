//! Host runtime profiles: which program runs the title, where it reads mods from, and which
//! environment variables it listens to.
//!
//! AmericasM is one mod that runs inside many host runtimes (larp and its forks). They share one
//! command line (`<host> run <title.exe> --execute [--stream-budget MB] -- <title args>`) but
//! differ in three places that decide whether the mod loads at all and whether multiplayer data
//! stays apart from singleplayer saves: the program name, the folder (and file extension) mods
//! are read from, and the prefix of the environment variables.
//!
//! There are too many forks to list, so a host is resolved in three steps, first match wins:
//!
//! 1. **Profile file** ([`HOSTS_FILE_NAME`]) in the install folder or in
//!    `%LOCALAPPDATA%\AmericasM\`: the user (or a fork's author) describes a host in a few lines,
//!    no rebuild needed. See [`parse_profiles`].
//! 2. **Built-in profiles** ([`builtin_specs`]) for the hosts that were read and compared.
//! 3. **Detection by content** ([`scan_host_program`]): every fork keeps the variable scheme of
//!    its ancestor, `<PREFIX>_DATA_DIR` beside `<PREFIX>_CACHE_DIR`, with hundreds of
//!    `<PREFIX>_*` names in the program file. The program in the folder with the most of them is
//!    the host, whatever it is called, and `<PREFIX>_NO_MODS` tells a folder-based mod loader
//!    from a per-user one.
//!
//! Everything here is pure path and byte logic, so it is unit tested without any host installed.

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::{ASI_FILENAME, MODS_SUBDIR};

/// File name the mod is installed under for hosts that only load `.dll` files.
pub const ASI_AS_DLL_FILENAME: &str = "americasm.dll";
/// Folder under the multiplayer data folder that stands in for the per-user application folders
/// of a host whose save variable is unknown.
pub const HOST_APPDATA_SUBDIR: &str = "host-appdata";
/// User-editable host profile file.
pub const HOSTS_FILE_NAME: &str = "americasm-hosts.toml";
/// Largest profile file read.
const MAX_HOSTS_FILE_BYTES: u64 = 64 * 1024;
/// Largest program file scanned by [`scan_host_program`].
const MAX_SCAN_BYTES: u64 = 512 * 1024 * 1024;
/// Fewest `<PREFIX>_` names a program must hold to count as a host runtime (a launcher that only
/// passes a few variables on stays below it; real hosts hold hundreds).
const MIN_HOST_VARIABLES: usize = 24;
/// Programs looked at per folder during detection.
const MAX_PROGRAMS_PER_DIR: usize = 64;

/// Where a resolved profile came from.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HostSource {
    /// [`HOSTS_FILE_NAME`].
    ProfileFile,
    /// [`builtin_specs`].
    BuiltIn,
    /// [`scan_host_program`].
    Detected,
    /// Nothing matched: the largest program in the folder that renders through Direct3D.
    Guessed,
}

/// Description of one host runtime, independent of any install folder.
///
/// `mods_dirs` entries are templates: `{root}` is the install folder, `{exe_dir}` the folder of
/// the host program, `{localappdata}` is `%LOCALAPPDATA%`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HostSpec {
    /// Name shown to the user and reported to the server.
    pub name: String,
    /// Program file names, lowercase.
    pub exe_names: Vec<String>,
    /// Prefix of the host's environment variables (`LARP`, `VICTORY`, ...).
    pub env_prefix: String,
    /// Folders the host loads mods from (templates).
    pub mods_dirs: Vec<String>,
    /// File names the mod is written under in each of those folders.
    pub mod_files: Vec<String>,
    /// Command line for a host that does not take larp's (`{game_exe}`, `{game_dir}`, `{root}`
    /// are filled in). Empty means larp's: `run <game exe> --execute -- -skipToIIS`.
    pub launch_args: Vec<String>,
    /// Further variables the host reads its save folder from; each is set to the isolated
    /// multiplayer data folder.
    pub data_env: Vec<String>,
    /// The host is known to load the mod from `mods_dirs`. When `false` the pass-through
    /// library is installed beside the host program as well.
    pub mod_loader_known: bool,
    /// The variable the host reads its save folder from is known. When `false` the launch
    /// moves the host's per-user folders into the multiplayer data folder instead.
    pub isolation_known: bool,
}

/// The hosts whose sources were read and compared.
pub fn builtin_specs() -> Vec<HostSpec> {
    let spec = |name: &str, exe: &str, prefix: &str, dir: &str, file: &str| HostSpec {
        name: name.to_owned(),
        exe_names: vec![exe.to_owned()],
        env_prefix: prefix.to_owned(),
        mods_dirs: vec![dir.to_owned()],
        mod_files: vec![file.to_owned()],
        launch_args: Vec::new(),
        data_env: Vec::new(),
        mod_loader_known: true,
        isolation_known: true,
    };
    vec![
        // Upstream larp, the CNF build, larp-dilih: `<root>\mods` is read wherever larp.exe is.
        spec("larp", "larp.exe", "LARP", r"{root}\mods", ASI_FILENAME),
        // VODKA reads only the `mods` folder beside vodka.exe.
        spec(
            "vodka",
            "vodka.exe",
            "LARP",
            r"{exe_dir}\mods",
            ASI_FILENAME,
        ),
        // OceanDrive reads only `.dll` files of its per-user folder.
        spec(
            "oceandrive",
            "victory.exe",
            "VICTORY",
            r"{localappdata}\victory\mods",
            ASI_AS_DLL_FILENAME,
        ),
    ]
}

/// A host runtime found in an install folder.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HostProfile {
    pub name: String,
    /// Full path of the host program.
    pub exe: PathBuf,
    pub env_prefix: String,
    pub mods_dirs: Vec<String>,
    pub mod_files: Vec<String>,
    /// Command line for a host that does not take larp's (`{game_exe}`, `{game_dir}`, `{root}`
    /// are filled in). Empty means larp's: `run <game exe> --execute -- -skipToIIS`.
    pub launch_args: Vec<String>,
    /// Further variables the host reads its save folder from; each is set to the isolated
    /// multiplayer data folder.
    pub data_env: Vec<String>,
    /// The host is known to load the mod from `mods_dirs`. When `false` the pass-through
    /// library is installed beside the host program as well.
    pub mod_loader_known: bool,
    /// The variable the host reads its save folder from is known. When `false` the launch
    /// moves the host's per-user folders into the multiplayer data folder instead.
    pub isolation_known: bool,
    pub source: HostSource,
}

// -----------------------------------------------------------------------------
// Profile file
// -----------------------------------------------------------------------------

/// Parses [`HOSTS_FILE_NAME`]. The format is the small part of TOML needed here:
///
/// ```toml
/// [[host]]
/// name = "myfork"
/// exe = "myfork.exe"                 # or ["myfork.exe", "myfork-diag.exe"]
/// env_prefix = "LARP"
/// mods_dir = '{exe_dir}\mods'        # or a list; {root} {exe_dir} {localappdata}
/// mod_file = "americasm.asi"         # or "americasm.dll", or both in a list
/// # Only for a host that is not of the larp line:
/// launch_args = ["--game", "{game_exe}"]   # its own command line
/// data_env = ["OTHERHOST_SAVE_PATH"]       # variables it reads its save folder from
/// load = "proxy"                           # it has no mod loader: use the pass-through library
/// ```
///
/// Only `exe` is required. A host without `mods_dir` gets `{root}\mods`, without `mod_file`
/// `americasm.asi`, without `env_prefix` `LARP`. Unknown keys and tables are ignored, a table
/// without `exe` is dropped.
pub fn parse_profiles(text: &str) -> Vec<HostSpec> {
    let mut specs = Vec::new();
    let mut current: Option<BTreeMap<String, Vec<String>>> = None;
    let finish = |table: Option<BTreeMap<String, Vec<String>>>, specs: &mut Vec<HostSpec>| {
        let Some(mut table) = table else { return };
        let mut take = |key: &str| table.remove(key).unwrap_or_default();
        let exe_names: Vec<String> = take("exe")
            .into_iter()
            .map(|e| e.to_ascii_lowercase())
            .filter(|e| is_plain_file_name(e))
            .collect();
        if exe_names.is_empty() {
            return;
        }
        let first_or = |values: Vec<String>, default: &str| {
            values
                .into_iter()
                .next()
                .unwrap_or_else(|| default.to_owned())
        };
        let or_default = |values: Vec<String>, default: &str| {
            if values.is_empty() {
                vec![default.to_owned()]
            } else {
                values
            }
        };
        let default_name = exe_names[0].trim_end_matches(".exe").to_owned();
        let data_env: Vec<String> = take("data_env")
            .into_iter()
            .filter(|v| is_variable_name(v))
            .collect();
        let given_prefix = take("env_prefix");
        // Saves are known to be kept apart only when the profile names the variable.
        let isolation_known = !given_prefix.is_empty() || !data_env.is_empty();
        let given_dirs = take("mods_dir");
        let use_proxy = first_or(take("load"), "").eq_ignore_ascii_case("proxy");
        let prefix: String = first_or(given_prefix, "LARP")
            .to_ascii_uppercase()
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .collect();
        let mod_files: Vec<String> = or_default(take("mod_file"), ASI_FILENAME)
            .into_iter()
            .filter(|f| is_plain_file_name(f))
            .collect();
        specs.push(HostSpec {
            name: first_or(take("name"), &default_name),
            exe_names,
            env_prefix: if prefix.is_empty() {
                "LARP".to_owned()
            } else {
                prefix
            },
            mods_dirs: or_default(given_dirs, r"{root}\mods"),
            mod_files: if mod_files.is_empty() {
                vec![ASI_FILENAME.to_owned()]
            } else {
                mod_files
            },
            launch_args: take("launch_args"),
            data_env,
            mod_loader_known: !use_proxy,
            isolation_known,
        });
    };

    for raw in text.trim_start_matches('\u{FEFF}').lines() {
        let line = strip_comment(raw).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            finish(current.take(), &mut specs);
            if line.replace(' ', "") == "[[host]]" {
                current = Some(BTreeMap::new());
            }
            continue;
        }
        if let (Some(table), Some((key, value))) = (current.as_mut(), line.split_once('=')) {
            table.insert(key.trim().to_ascii_lowercase(), parse_value(value.trim()));
        }
    }
    finish(current, &mut specs);
    specs
}

/// A plain environment variable name.
fn is_variable_name(name: &str) -> bool {
    !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// A bare file name: no folder part, so a profile cannot point outside the folder it names.
fn is_plain_file_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\\', ':'])
}

/// Cuts a `#` comment that is outside quotes.
fn strip_comment(line: &str) -> &str {
    let mut quote = None;
    for (i, c) in line.char_indices() {
        match (quote, c) {
            (None, '#') => return &line[..i],
            (None, '"' | '\'') => quote = Some(c),
            (Some(q), _) if q == c => quote = None,
            _ => {}
        }
    }
    line
}

/// One quoted string or a `[...]` list of them. Double quotes take `\\` for a backslash, single
/// quotes are literal.
fn parse_value(value: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut chars = value.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '"' && c != '\'' {
            continue;
        }
        let mut item = String::new();
        while let Some(n) = chars.next() {
            if n == c {
                break;
            }
            if c == '"' && n == '\\' && chars.peek() == Some(&'\\') {
                chars.next();
            }
            item.push(n);
        }
        if !item.is_empty() {
            out.push(item);
        }
    }
    out
}

/// Reads the profile files that apply to `target_dir`: the one in the folder first, then the
/// per-user one.
pub fn load_profile_specs(target_dir: &Path, local_appdata: Option<&Path>) -> Vec<HostSpec> {
    let mut files = vec![target_dir.join(HOSTS_FILE_NAME)];
    if let Some(lad) = local_appdata {
        files.push(lad.join("AmericasM").join(HOSTS_FILE_NAME));
    }
    files
        .iter()
        .filter_map(|f| read_capped(f, MAX_HOSTS_FILE_BYTES))
        .filter_map(|bytes| String::from_utf8(bytes).ok())
        .flat_map(|text| parse_profiles(&text))
        .collect()
}

fn read_capped(path: &Path, cap: u64) -> Option<Vec<u8>> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.len() > cap {
        return None;
    }
    let mut bytes = Vec::new();
    fs::File::open(path)
        .ok()?
        .take(cap)
        .read_to_end(&mut bytes)
        .ok()?;
    Some(bytes)
}

// -----------------------------------------------------------------------------
// Detection by content
// -----------------------------------------------------------------------------

/// What the bytes of a program say about it as a host runtime.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProgramTraits {
    /// Prefix of its environment variables.
    pub env_prefix: String,
    /// How many `<PREFIX>_` names it holds.
    pub variables: usize,
    /// It has `<PREFIX>_NO_MODS`: the folder-based mod loader of the larp line.
    pub folder_mod_loader: bool,
}

/// Looks for the variable scheme every fork inherits: `<PREFIX>_DATA_DIR` together with
/// `<PREFIX>_CACHE_DIR`. String constants sit back to back in a program file, so the capitals
/// before `_DATA_DIR` may start with the tail of another constant (`...INILARP_DATA_DIR`); the
/// prefix is what the two names have in common, and of several candidates the one the program
/// uses most.
pub fn scan_host_program(bytes: &[u8]) -> Option<ProgramTraits> {
    let data = runs_before(bytes, b"_DATA_DIR");
    let cache = runs_before(bytes, b"_CACHE_DIR");
    let mut best: Option<(usize, &[u8])> = None;
    for d in &data {
        for c in &cache {
            let common = d
                .iter()
                .rev()
                .zip(c.iter().rev())
                .take_while(|(a, b)| a == b)
                .count();
            if common < 3 {
                continue;
            }
            let prefix = &d[d.len() - common..];
            if best.is_some_and(|(_, p)| p == prefix) {
                continue;
            }
            let mut name = prefix.to_vec();
            name.push(b'_');
            let uses = count(bytes, &name);
            if best.is_none_or(|(n, p)| uses > n || (uses == n && prefix.len() < p.len())) {
                best = Some((uses, prefix));
            }
        }
    }
    let (variables, prefix) = best?;
    let env_prefix = String::from_utf8(prefix.to_vec()).ok()?;
    let no_mods = format!("{env_prefix}_NO_MODS");
    Some(ProgramTraits {
        folder_mod_loader: count(bytes, no_mods.as_bytes()) > 0,
        env_prefix,
        variables,
    })
}

/// The runs of capitals and digits (at most 16) right before each `suffix`.
fn runs_before<'a>(bytes: &'a [u8], suffix: &[u8]) -> Vec<&'a [u8]> {
    let mut out: Vec<&[u8]> = Vec::new();
    let mut from = 0;
    while let Some(at) = find(&bytes[from..], suffix).map(|i| i + from) {
        let mut start = at;
        while start > 0
            && at - start < 16
            && (bytes[start - 1].is_ascii_uppercase() || bytes[start - 1].is_ascii_digit())
        {
            start -= 1;
        }
        let run = &bytes[start..at];
        if run.len() >= 3 && !out.contains(&run) && out.len() < 32 {
            out.push(run);
        }
        from = at + suffix.len();
    }
    out
}

/// Text a host program of the larp line carries when it takes `--console series-x|series-s`.
const CONSOLE_FLAG_MARKER: &[u8] = b"--console series-s";

/// Whether the host program takes `--console series-x|series-s`. larp picks the console the
/// title sees (Series X or Series S: device type and memory) from this flag, else from its own
/// settings menu; it reads no variable for it. A fork without the flag is left alone.
pub fn accepts_console_flag(exe: &Path) -> bool {
    read_capped(exe, MAX_SCAN_BYTES)
        .is_some_and(|bytes| find(&bytes, CONSOLE_FLAG_MARKER).is_some())
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn count(haystack: &[u8], needle: &[u8]) -> usize {
    haystack
        .windows(needle.len())
        .filter(|w| *w == needle)
        .count()
}

/// The spec a detected program gets. A folder-based loader (the larp line) reads `.asi` files
/// from `mods` in the install folder and beside the program. Anything else is treated like the
/// per-user loader of OceanDrive, which takes `.dll` files only; the folder copies are kept as
/// well in case the fork reads them.
pub fn spec_from_traits(exe_name: &str, traits: &ProgramTraits) -> HostSpec {
    let exe = exe_name.to_ascii_lowercase();
    let folder_dirs = [r"{root}\mods", r"{exe_dir}\mods"].map(str::to_owned);
    let (mods_dirs, mod_files) = if traits.folder_mod_loader {
        (folder_dirs.to_vec(), vec![ASI_FILENAME.to_owned()])
    } else {
        let per_user = format!(
            r"{{localappdata}}\{}\mods",
            traits.env_prefix.to_ascii_lowercase()
        );
        let mut dirs = vec![per_user];
        dirs.extend(folder_dirs);
        (
            dirs,
            vec![ASI_AS_DLL_FILENAME.to_owned(), ASI_FILENAME.to_owned()],
        )
    };
    HostSpec {
        name: exe.trim_end_matches(".exe").to_owned(),
        exe_names: vec![exe],
        env_prefix: traits.env_prefix.clone(),
        mods_dirs,
        mod_files,
        launch_args: Vec::new(),
        data_env: Vec::new(),
        mod_loader_known: traits.folder_mod_loader,
        isolation_known: true,
    }
}

// -----------------------------------------------------------------------------
// Resolution
// -----------------------------------------------------------------------------

/// Finds the host runtime of `target_dir` (see the module docs for the order).
pub fn detect_host(target_dir: &Path) -> Option<HostProfile> {
    let local_appdata = std::env::var_os("LOCALAPPDATA")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    detect_host_in(target_dir, local_appdata.as_deref())
}

/// [`detect_host`] with `%LOCALAPPDATA%` passed in.
pub fn detect_host_in(target_dir: &Path, local_appdata: Option<&Path>) -> Option<HostProfile> {
    let by_name = |specs: Vec<HostSpec>, source| {
        find_by_name(target_dir, &specs, |p| p.is_file())
            .map(|(spec, exe)| profile(spec, exe, source))
    };
    by_name(
        load_profile_specs(target_dir, local_appdata),
        HostSource::ProfileFile,
    )
    .or_else(|| by_name(builtin_specs(), HostSource::BuiltIn))
    .or_else(|| detect_by_content(target_dir))
    .or_else(|| guess_host(target_dir))
}

fn profile(spec: HostSpec, exe: PathBuf, source: HostSource) -> HostProfile {
    HostProfile {
        name: spec.name,
        exe,
        env_prefix: spec.env_prefix,
        mods_dirs: spec.mods_dirs,
        mod_files: spec.mod_files,
        launch_args: spec.launch_args,
        data_env: spec.data_env,
        mod_loader_known: spec.mod_loader_known,
        isolation_known: spec.isolation_known,
        source,
    }
}

/// First spec with a program in `bin\` or in the folder itself; `is_file` answers whether a
/// path is an existing file.
pub fn find_by_name(
    target_dir: &Path,
    specs: &[HostSpec],
    is_file: impl Fn(&Path) -> bool,
) -> Option<(HostSpec, PathBuf)> {
    specs.iter().find_map(|spec| {
        [target_dir.join("bin"), target_dir.to_path_buf()]
            .into_iter()
            .flat_map(|dir| spec.exe_names.iter().map(move |name| dir.join(name)))
            .find(|exe| is_file(exe))
            .map(|exe| (spec.clone(), exe))
    })
}

/// Program names that are never the host: our own tools, launchers, installers, crash reporters.
fn is_helper_program(file_name: &str) -> bool {
    let name = file_name.to_ascii_lowercase();
    [
        "americasm",
        "cta-",
        "launcher",
        "setup",
        "unins",
        "crash",
        "update",
        "redist",
    ]
    .iter()
    .any(|part| name.contains(part))
}

/// Last resort for a host that is not of the larp line: the largest program in `bin\` or the
/// folder itself that imports Direct3D 12 or DXGI. Nothing is known about its mod loader or its
/// save folder, so it gets the pass-through library and moved per-user folders.
fn guess_host(target_dir: &Path) -> Option<HostProfile> {
    let mut best: Option<(u64, PathBuf)> = None;
    for path in programs_in(target_dir) {
        let name = path.file_name()?.to_string_lossy().into_owned();
        if is_helper_program(&name) {
            continue;
        }
        let Some(bytes) = read_capped(&path, MAX_SCAN_BYTES) else {
            continue;
        };
        let renders = imported_libraries(&bytes)
            .iter()
            .any(|lib| lib == "d3d12.dll" || lib == "dxgi.dll");
        let size = bytes.len() as u64;
        if renders && best.as_ref().is_none_or(|(s, _)| size > *s) {
            best = Some((size, path));
        }
    }
    let (_, exe) = best?;
    let file = exe.file_name()?.to_string_lossy().to_ascii_lowercase();
    let spec = HostSpec {
        name: file.trim_end_matches(".exe").to_owned(),
        exe_names: vec![file],
        env_prefix: "LARP".to_owned(),
        mods_dirs: vec![r"{root}\mods".to_owned()],
        mod_files: vec![ASI_FILENAME.to_owned()],
        launch_args: Vec::new(),
        data_env: Vec::new(),
        mod_loader_known: false,
        isolation_known: false,
    };
    Some(profile(spec, exe, HostSource::Guessed))
}

/// The `.exe` files of `bin\` and of the folder itself.
fn programs_in(target_dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for dir in [target_dir.join("bin"), target_dir.to_path_buf()] {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        out.extend(
            entries
                .flatten()
                .map(|e| e.path())
                .take(MAX_PROGRAMS_PER_DIR)
                .filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("exe"))),
        );
    }
    out
}

/// Scans the programs of `bin\` and of the folder itself and takes the one with the most host
/// variables.
fn detect_by_content(target_dir: &Path) -> Option<HostProfile> {
    let mut best: Option<(ProgramTraits, PathBuf)> = None;
    for dir in [target_dir.join("bin"), target_dir.to_path_buf()] {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for path in entries
            .flatten()
            .map(|e| e.path())
            .take(MAX_PROGRAMS_PER_DIR)
        {
            let is_exe = path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("exe"));
            if !is_exe {
                continue;
            }
            let Some(traits) =
                read_capped(&path, MAX_SCAN_BYTES).and_then(|bytes| scan_host_program(&bytes))
            else {
                continue;
            };
            if traits.variables >= MIN_HOST_VARIABLES
                && best
                    .as_ref()
                    .is_none_or(|(b, _)| traits.variables > b.variables)
            {
                best = Some((traits, path));
            }
        }
    }
    let (traits, exe) = best?;
    let name = exe.file_name()?.to_string_lossy().into_owned();
    Some(profile(
        spec_from_traits(&name, &traits),
        exe,
        HostSource::Detected,
    ))
}

impl HostProfile {
    /// Folder the host program is in.
    pub fn exe_dir(&self) -> PathBuf {
        self.exe.parent().map(Path::to_path_buf).unwrap_or_default()
    }

    /// The folders this host loads mods from. A template that needs `%LOCALAPPDATA%` is left
    /// out when it is not known, and so is one that does not come out as an absolute or
    /// install-relative plain path.
    pub fn mods_dirs(&self, target_dir: &Path, local_appdata: Option<&Path>) -> Vec<PathBuf> {
        let exe_dir = self.exe_dir();
        let mut out: Vec<PathBuf> = Vec::new();
        for template in &self.mods_dirs {
            if template.contains("{localappdata}") && local_appdata.is_none() {
                continue;
            }
            let lad = local_appdata.map(|p| p.to_string_lossy().into_owned());
            let text = template
                .replace("{root}", &target_dir.to_string_lossy())
                .replace("{exe_dir}", &exe_dir.to_string_lossy())
                .replace("{localappdata}", lad.as_deref().unwrap_or(""));
            let path = PathBuf::from(text);
            let plain = !path
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir));
            if plain && !text_has_template(&path) && !out.contains(&path) {
                out.push(path);
            }
        }
        out
    }

    /// Every place the mod must be written so this host loads it, other than the standard
    /// `<target>\mods\americasm.asi` the installer always writes.
    pub fn extra_mod_locations(
        &self,
        target_dir: &Path,
        local_appdata: Option<&Path>,
    ) -> Vec<(PathBuf, String)> {
        let standard = (target_dir.join(MODS_SUBDIR), ASI_FILENAME.to_owned());
        let mut out = Vec::new();
        for dir in self.mods_dirs(target_dir, local_appdata) {
            for name in &self.mod_files {
                let place = (dir.clone(), name.clone());
                if place != standard && !out.contains(&place) {
                    out.push(place);
                }
            }
        }
        out
    }

    /// Fills `env` with the isolated multiplayer environment for this host. The AmericasM
    /// variables are always set; the host variables use the host's own prefix so its saves and
    /// caches go to `data_mp_dir` / `cache_dir` and never to singleplayer `data\`.
    pub fn apply_launch_env(
        &self,
        env: &mut BTreeMap<String, String>,
        target_dir: &Path,
        data_mp_dir: &Path,
        cache_dir: &Path,
        frame_rate: &str,
    ) {
        let prefix = &self.env_prefix;
        let data_mp = data_mp_dir.to_string_lossy().into_owned();
        let bin_dir = self.exe_dir();
        let text = |p: PathBuf| p.to_string_lossy().into_owned();
        env.insert("AMERICASM_MP".to_owned(), "1".to_owned());
        env.insert("CTA_MP".to_owned(), "1".to_owned());
        env.insert("AMERICASM_DATA_DIR".to_owned(), data_mp.clone());
        env.insert("AMERICASM_HOST".to_owned(), self.name.clone());
        // The host's own multiplayer (if it has one) must stay off beside the standalone mod.
        env.insert("LARP_MP".to_owned(), "0".to_owned());
        for name in &self.data_env {
            env.insert(name.clone(), data_mp.clone());
        }
        if !self.isolation_known {
            // The host's save variable is unknown. Nearly every host keeps saves under the
            // per-user application folders when nothing says otherwise, so those are moved
            // into the multiplayer data folder for this launch only.
            let appdata = data_mp_dir.join(HOST_APPDATA_SUBDIR);
            env.insert("LOCALAPPDATA".to_owned(), text(appdata.join("Local")));
            env.insert("APPDATA".to_owned(), text(appdata.join("Roaming")));
        }
        env.insert(format!("{prefix}_DATA_DIR"), data_mp);
        env.insert(format!("{prefix}_CACHE_DIR"), text(cache_dir.to_path_buf()));
        env.insert(format!("{prefix}_FRAME_RATE"), frame_rate.to_owned());
        env.insert(format!("{prefix}_DLSS_PATH"), text(bin_dir.join("dlss")));
        env.insert(format!("{prefix}_FSR_PATH"), text(bin_dir.join("fsr")));
        // Hosts with a mods-folder variable (VODKA and its forks) also read this folder, so the
        // standard install location works there even when no profile names the right one.
        env.insert(
            format!("{prefix}_MODS_DIR"),
            text(target_dir.join(MODS_SUBDIR)),
        );
    }
}

impl HostProfile {
    /// The host's own command line from its profile, or `None` for larp's.
    pub fn custom_launch_args(&self, game_exe: &Path, target_dir: &Path) -> Option<Vec<String>> {
        if self.launch_args.is_empty() {
            return None;
        }
        let game_dir = game_exe.parent().unwrap_or(Path::new(""));
        Some(
            self.launch_args
                .iter()
                .map(|arg| {
                    arg.replace("{game_exe}", &game_exe.to_string_lossy())
                        .replace("{game_dir}", &game_dir.to_string_lossy())
                        .replace("{root}", &target_dir.to_string_lossy())
                })
                .collect(),
        )
    }
}

// -----------------------------------------------------------------------------
// Load path that needs no mod loader (the pass-through library of `americasm-proxy`)
// -----------------------------------------------------------------------------

/// System libraries the pass-through library can stand in for, best first. Must match
/// `americasm_proxy::PROXY_FILE_NAMES`.
pub const PROXY_FILE_NAMES: [&str; 2] = ["xinput1_4.dll", "version.dll"];
/// Text inside the pass-through library; a file without it is never overwritten or removed.
pub const PROXY_MARKER: &str = "AMERICASM-LOAD-PROXY-V1";

/// Names (lowercase) of the libraries a 64-bit program imports, from its import table and its
/// delay-load table. Returns an empty list for anything that is not such a program.
pub fn imported_libraries(bytes: &[u8]) -> Vec<String> {
    let u16_at = |o: usize| {
        bytes
            .get(o..o + 2)
            .map(|b| u16::from_le_bytes([b[0], b[1]]))
    };
    let u32_at = |o: usize| {
        bytes
            .get(o..o + 4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize)
    };
    let mut out = Vec::new();
    let parse = || -> Option<Vec<String>> {
        if bytes.get(..2)? != b"MZ" {
            return None;
        }
        let pe = u32_at(0x3c)?;
        if bytes.get(pe..pe + 4)? != b"PE\0\0" {
            return None;
        }
        let sections = usize::from(u16_at(pe + 6)?);
        let optional = pe + 24;
        // PE32+ only: its data directories start 112 bytes into the optional header.
        if u16_at(optional)? != 0x20b {
            return None;
        }
        let table = optional + usize::from(u16_at(pe + 20)?);
        let to_offset = |rva: usize| -> Option<usize> {
            (0..sections.min(96)).find_map(|i| {
                let s = table + 40 * i;
                let (vsize, va) = (u32_at(s + 8)?, u32_at(s + 12)?);
                let (rsize, raw) = (u32_at(s + 16)?, u32_at(s + 20)?);
                (rva >= va && rva < va + vsize.max(rsize)).then(|| rva - va + raw)
            })
        };
        let name_at = |rva: usize| -> Option<String> {
            let start = to_offset(rva)?;
            let tail = bytes.get(start..)?;
            let len = tail.iter().take(260).position(|b| *b == 0)?;
            Some(String::from_utf8_lossy(&tail[..len]).to_ascii_lowercase())
        };
        let mut names = Vec::new();
        // (data directory index, entry size, offset of the name RVA in an entry)
        for (index, size, name_field) in [(1usize, 20usize, 12usize), (13, 32, 4)] {
            let Some(rva) = u32_at(optional + 112 + 8 * index).filter(|r| *r != 0) else {
                continue;
            };
            let Some(mut entry) = to_offset(rva) else {
                continue;
            };
            for _ in 0..512 {
                let Some(name_rva) = u32_at(entry + name_field).filter(|r| *r != 0) else {
                    break;
                };
                if let Some(name) = name_at(name_rva)
                    && !names.contains(&name)
                {
                    names.push(name);
                }
                entry += size;
            }
        }
        Some(names)
    };
    if let Some(names) = parse() {
        out = names;
    }
    out
}

/// The file name the pass-through library should take beside a host that imports `imports`,
/// or `None` when the host imports none of the libraries it can stand in for.
pub fn choose_proxy_name(imports: &[String]) -> Option<&'static str> {
    PROXY_FILE_NAMES
        .into_iter()
        .find(|name| imports.iter().any(|i| i == name))
}

/// Whether `bytes` is the pass-through library of this project.
pub fn is_own_proxy(bytes: &[u8]) -> bool {
    find(bytes, PROXY_MARKER.as_bytes()).is_some()
}

/// Largest program read for its import table, and largest pass-through library accepted.
pub const MAX_PROXY_SCAN_BYTES: u64 = MAX_SCAN_BYTES;

/// Reads at most `cap` bytes of a regular file (not a symlink); `None` when it is larger.
pub fn read_file_capped(path: &Path, cap: u64) -> Option<Vec<u8>> {
    read_capped(path, cap)
}

fn text_has_template(path: &Path) -> bool {
    let text = path.to_string_lossy();
    text.contains('{') || text.contains('}')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn detect(root: &str, files: &[&str]) -> Option<HostProfile> {
        let files: Vec<PathBuf> = files.iter().map(|f| Path::new(root).join(f)).collect();
        find_by_name(Path::new(root), &builtin_specs(), |p| {
            files.iter().any(|f| f == p)
        })
        .map(|(spec, exe)| profile(spec, exe, HostSource::BuiltIn))
    }

    #[test]
    fn each_builtin_host_is_found_in_bin_or_in_the_folder_itself() {
        for spec in builtin_specs() {
            let exe = &spec.exe_names[0];
            let in_bin = format!("bin/{exe}");
            assert_eq!(detect("root", &[&in_bin]).unwrap().name, spec.name);
            assert_eq!(detect("root", &[exe]).unwrap().name, spec.name);
        }
        assert_eq!(detect("root", &["something-else.exe"]), None);
    }

    #[test]
    fn bin_wins_over_the_folder_and_larp_wins_over_the_others() {
        let host = detect("root", &["larp.exe", "bin/larp.exe", "vodka.exe"]).unwrap();
        assert_eq!(host.name, "larp");
        assert_eq!(host.exe, Path::new("root").join("bin").join("larp.exe"));
    }

    #[test]
    fn builtin_hosts_get_the_mod_where_they_load_it() {
        let root = Path::new("root");
        let lad = Path::new("lad");
        let larp = detect("root", &["bin/larp.exe"]).unwrap();
        assert!(larp.extra_mod_locations(root, Some(lad)).is_empty());

        let vodka = detect("root", &["bin/vodka.exe"]).unwrap();
        assert_eq!(
            vodka.extra_mod_locations(root, None),
            [(root.join("bin").join("mods"), ASI_FILENAME.to_owned())]
        );
        // vodka.exe in the folder itself reads `<root>\mods`, the standard place.
        let flat = detect("root", &["vodka.exe"]).unwrap();
        assert!(flat.extra_mod_locations(root, None).is_empty());

        let ocean = detect("root", &["victory.exe"]).unwrap();
        assert_eq!(
            ocean.extra_mod_locations(root, Some(lad)),
            [(
                lad.join("victory").join("mods"),
                ASI_AS_DLL_FILENAME.to_owned()
            )]
        );
        assert!(ocean.extra_mod_locations(root, None).is_empty());
    }

    #[test]
    fn launch_env_uses_the_prefix_of_the_host() {
        let root = Path::new("root");
        let data = root.join("data-mp");
        let cache = root.join("cache");
        for (file, prefix, other) in [
            ("bin/larp.exe", "LARP", "VICTORY"),
            ("bin/vodka.exe", "LARP", "VICTORY"),
            ("victory.exe", "VICTORY", "LARP"),
        ] {
            let host = detect("root", &[file]).unwrap();
            let mut env = BTreeMap::new();
            host.apply_launch_env(&mut env, root, &data, &cache, "60");
            let data_str = data.to_string_lossy().into_owned();
            assert_eq!(env.get(&format!("{prefix}_DATA_DIR")), Some(&data_str));
            assert_eq!(env.get("AMERICASM_DATA_DIR"), Some(&data_str));
            assert!(!env.contains_key(&format!("{other}_DATA_DIR")));
            assert!(env.contains_key(&format!("{prefix}_MODS_DIR")));
            assert_eq!(env.get("AMERICASM_MP").map(String::as_str), Some("1"));
            assert_eq!(env.get("LARP_MP").map(String::as_str), Some("0"));
        }
    }

    #[test]
    fn a_profile_file_describes_a_new_fork_without_a_rebuild() {
        let specs = parse_profiles(
            "# my forks\n\
             [[host]]\n\
             name = \"hashfork\"   # trailing comment\n\
             exe = [\"HashFork.exe\", \"hashfork-diag.exe\"]\n\
             env_prefix = \"hf\"\n\
             mods_dir = ['{exe_dir}\\plugins', \"{localappdata}\\\\hf\\\\mods\"]\n\
             mod_file = [\"americasm.dll\"]\n\
             future_key = \"ignored\"\n\
             [other]\n\
             exe = \"not-a-host.exe\"\n\
             [[host]]\n\
             exe = \"plain.exe\"\n\
             [[host]]\n\
             name = \"no exe, dropped\"\n\
             [[host]]\n\
             exe = \"..\\\\escape.exe\"\n",
        );
        assert_eq!(specs.len(), 2);
        assert_eq!(specs[0].name, "hashfork");
        assert_eq!(specs[0].exe_names, ["hashfork.exe", "hashfork-diag.exe"]);
        assert_eq!(specs[0].env_prefix, "HF");
        assert_eq!(
            specs[0].mods_dirs,
            [r"{exe_dir}\plugins", r"{localappdata}\hf\mods"]
        );
        assert_eq!(specs[0].mod_files, [ASI_AS_DLL_FILENAME]);
        // Defaults: larp-style.
        assert_eq!(specs[1].name, "plain");
        assert_eq!(specs[1].env_prefix, "LARP");
        assert_eq!(specs[1].mods_dirs, [r"{root}\mods"]);
        assert_eq!(specs[1].mod_files, [ASI_FILENAME]);
    }

    #[test]
    fn mods_folders_that_climb_out_or_keep_a_placeholder_are_dropped() {
        let host = HostProfile {
            name: "x".to_owned(),
            exe: Path::new("root").join("x.exe"),
            env_prefix: "LARP".to_owned(),
            mods_dirs: vec![
                r"{root}\..\elsewhere".to_owned(),
                r"{unknown}\mods".to_owned(),
                r"{localappdata}\x\mods".to_owned(),
                r"{root}\mods".to_owned(),
            ],
            mod_files: vec![ASI_FILENAME.to_owned()],
            launch_args: Vec::new(),
            data_env: Vec::new(),
            mod_loader_known: true,
            isolation_known: true,
            source: HostSource::ProfileFile,
        };
        let root = Path::new("root");
        assert_eq!(host.mods_dirs(root, None), [root.join("mods")]);
    }

    /// A stand-in for a program file: constants back to back, as a compiler lays them out.
    fn program(prefix: &str, extra_vars: usize, no_mods: bool) -> Vec<u8> {
        let mut text = format!("settings.ini{prefix}_DATA_DIRcache.log{prefix}_CACHE_DIR");
        for i in 0..extra_vars {
            text.push_str(&format!("{prefix}_OPTION_{i}x"));
        }
        if no_mods {
            text.push_str(&format!("mods: off ({prefix}_NO_MODS=1)"));
        }
        text.push_str("PIPELINE_CACHE_DIRSOME_DATA_DIR");
        text.into_bytes()
    }

    #[test]
    fn a_host_is_recognised_by_its_variables_whatever_it_is_called() {
        let larp_like = scan_host_program(&program("LARP", 40, true)).unwrap();
        assert_eq!(larp_like.env_prefix, "LARP");
        assert!(larp_like.folder_mod_loader);
        assert!(larp_like.variables >= 40);

        let renamed = scan_host_program(&program("ZEBRA9", 40, false)).unwrap();
        assert_eq!(renamed.env_prefix, "ZEBRA9");
        assert!(!renamed.folder_mod_loader);

        // No data-dir / cache-dir pair with a common prefix: not a host.
        assert_eq!(scan_host_program(b"FOO_DATA_DIR and BAR_CACHE_DIR"), None);
        assert_eq!(scan_host_program(b"plain program"), None);
    }

    #[test]
    fn a_detected_host_gets_folders_that_fit_its_mod_loader() {
        let folder = spec_from_traits(
            "Renamed.exe",
            &scan_host_program(&program("LARP", 40, true)).unwrap(),
        );
        assert_eq!(folder.name, "renamed");
        assert_eq!(folder.mods_dirs, [r"{root}\mods", r"{exe_dir}\mods"]);
        assert_eq!(folder.mod_files, [ASI_FILENAME]);

        let per_user = spec_from_traits(
            "ocean2.exe",
            &scan_host_program(&program("OCEAN", 40, false)).unwrap(),
        );
        assert_eq!(per_user.mods_dirs[0], r"{localappdata}\ocean\mods");
        assert_eq!(per_user.mod_files, [ASI_AS_DLL_FILENAME, ASI_FILENAME]);
    }

    #[test]
    fn a_profile_can_describe_a_host_that_is_not_of_the_larp_line() {
        let specs = parse_profiles(
            "[[host]]\nexe = \"other.exe\"\nlaunch_args = [\"--game\", \"{game_exe}\", \"--dir={game_dir}\"]\ndata_env = [\"OTHER_SAVE_PATH\", \"bad name\"]\n",
        );
        assert_eq!(specs[0].data_env, ["OTHER_SAVE_PATH"]);
        let host = profile(
            specs[0].clone(),
            Path::new("root").join("other.exe"),
            HostSource::ProfileFile,
        );
        let game = Path::new("games").join("game_scarlett_master.exe");
        assert_eq!(
            host.custom_launch_args(&game, Path::new("root")).unwrap(),
            [
                "--game".to_owned(),
                game.to_string_lossy().into_owned(),
                format!("--dir={}", Path::new("games").display()),
            ]
        );
        let mut env = BTreeMap::new();
        let data = Path::new("root").join("data-mp");
        host.apply_launch_env(&mut env, Path::new("root"), &data, Path::new("c"), "60");
        assert_eq!(
            env.get("OTHER_SAVE_PATH"),
            Some(&data.to_string_lossy().into_owned())
        );
        // The built-in hosts keep larp's command line.
        let larp = detect("root", &["bin/larp.exe"]).unwrap();
        assert_eq!(larp.custom_launch_args(&game, Path::new("root")), None);
    }

    #[test]
    fn the_import_table_of_a_program_is_read_and_a_stand_in_name_chosen() {
        // This test program is itself a 64-bit Windows program that imports kernel32.
        #[cfg(all(windows, target_arch = "x86_64"))]
        {
            let me = std::fs::read(std::env::current_exe().unwrap()).unwrap();
            let imports = imported_libraries(&me);
            assert!(imports.iter().any(|i| i == "kernel32.dll"), "{imports:?}");
        }
        assert!(imported_libraries(b"MZ but not a program").is_empty());
        assert!(imported_libraries(&[]).is_empty());

        let libs = |names: &[&str]| names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            choose_proxy_name(&libs(&["kernel32.dll", "version.dll", "xinput1_4.dll"])),
            Some("xinput1_4.dll")
        );
        assert_eq!(
            choose_proxy_name(&libs(&["version.dll"])),
            Some("version.dll")
        );
        assert_eq!(
            choose_proxy_name(&libs(&["kernel32.dll", "dxgi.dll"])),
            None
        );
        assert!(is_own_proxy(b"..AMERICASM-LOAD-PROXY-V1.."));
        assert!(!is_own_proxy(b"some other library"));
    }

    #[test]
    fn a_host_with_an_unknown_save_variable_gets_its_per_user_folders_moved() {
        let root = Path::new("root");
        let data = root.join("data-mp");
        let env_of = |text: &str| {
            let spec = parse_profiles(text).remove(0);
            let host = profile(spec, root.join("h.exe"), HostSource::ProfileFile);
            let mut env = BTreeMap::new();
            host.apply_launch_env(&mut env, root, &data, &root.join("cache"), "60");
            (host, env)
        };
        // Nothing said about saves: per-user folders move under data-mp.
        let (host, env) = env_of("[[host]]\nexe = \"h.exe\"\nload = \"proxy\"\n");
        assert!(!host.isolation_known && !host.mod_loader_known);
        let local = data.join(HOST_APPDATA_SUBDIR).join("Local");
        assert_eq!(
            env.get("LOCALAPPDATA"),
            Some(&local.to_string_lossy().into_owned())
        );
        assert!(env.contains_key("APPDATA"));
        // The profile names the variable: the user's own folders are left alone.
        let (host, env) = env_of("[[host]]\nexe = \"h.exe\"\ndata_env = \"H_SAVES\"\n");
        assert!(host.isolation_known && host.mod_loader_known);
        assert!(!env.contains_key("LOCALAPPDATA"));
        // Built-in hosts are known on both counts.
        let larp = detect("root", &["bin/larp.exe"]).unwrap();
        assert!(larp.isolation_known && larp.mod_loader_known);
        assert!(is_helper_program("Game-Launcher.exe"));
        assert!(is_helper_program("AmericasM-Setup.exe"));
        assert!(!is_helper_program("otherhost.exe"));
    }
}
