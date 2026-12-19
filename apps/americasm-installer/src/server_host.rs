//! Host a server from the launcher (the Host page).
//!
//! "Start your own server" in three clicks: the launcher downloads the server package of its own
//! version from the GitHub release, checks it against the release's `SHA256SUMS.txt`, unpacks it
//! into a folder, sets it up with `americasm-server --init` (name, kind, max players), and starts
//! it in its own console window. Status and the one-click control panel link come from the
//! server's loopback API.
//!
//! The steps that touch the network, the archive tool or a process go through [`HostIo`], so the
//! whole flow is unit tested on any OS with a fake release.
//!
//! Trust: the server zip has no Ed25519 signature yet (only the client files and Setup are
//! signed), so it is checked by SHA-256 from the same release. The page says so.

pub mod resources;
use std::collections::HashSet;
use std::io::{Seek, SeekFrom};
use std::net::SocketAddrV4;
use std::num::NonZeroU16;
use std::path::{Component, Prefix};

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

/// The Windows server package in every release.
pub const SERVER_ZIP: &str = "americasm-windows-x86_64.zip";
/// Checksums file in every release.
pub const SUMS_FILE: &str = "SHA256SUMS.txt";
/// The server program inside the package.
pub const SERVER_EXE: &str = "americasm-server.exe";
/// Log file the launcher writes the server's output to, in the server folder.
/// Largest server package accepted.
pub const MAX_ZIP_BYTES: usize = 512 * 1024 * 1024;
/// Where releases are downloaded from.
pub const RELEASE_DOWNLOAD_BASE: &str = "https://github.com/Vonsek/AmericasM/releases/download";

/// What kind of server to make (the same four cards as the panel's setup wizard).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ServerKind {
    #[default]
    Freeroam,
    Roleplay,
    Racing,
    Empty,
}

impl ServerKind {
    pub const ALL: [Self; 4] = [Self::Freeroam, Self::Roleplay, Self::Racing, Self::Empty];

    pub fn label(self) -> &'static str {
        match self {
            Self::Freeroam => "Freeroam",
            Self::Roleplay => "Roleplay",
            Self::Racing => "Game modes",
            Self::Empty => "Empty",
        }
    }

    pub fn sentence(self) -> &'static str {
        match self {
            Self::Freeroam => "Drive, explore and chat.",
            Self::Roleplay => "Characters, jobs, money, houses and cars.",
            Self::Racing => "Races and deathmatch with a vote.",
            Self::Empty => "Nothing switched on. Build your own.",
        }
    }

    /// `americasm-server --init` arguments for this kind.
    pub fn init_args(self) -> Vec<String> {
        let (preset, recipe) = match self {
            Self::Freeroam => ("freeroam", Some("freeroam")),
            Self::Roleplay => ("freeroam", Some("rp")),
            Self::Racing => ("freeroam", Some("race")),
            Self::Empty => ("blank-sandbox", None),
        };
        let mut args = vec![
            "--init".to_owned(),
            "--non-interactive".to_owned(),
            "--preset".to_owned(),
            preset.to_owned(),
        ];
        if let Some(r) = recipe {
            args.push("--recipe".to_owned());
            args.push(r.to_owned());
        }
        args
    }
}

/// What the owner filled in on the Host page.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NewServer {
    pub name: String,
    pub kind: ServerKind,
    pub max_players: u16,
    pub folder: PathBuf,
}

impl NewServer {
    /// A plain-words reason when something can't be used.
    pub fn validate(&self) -> Result<(), String> {
        let name = self.name.trim();
        if name.is_empty() {
            return Err("Give your server a name.".to_owned());
        }
        if name.chars().count() > 64 {
            return Err("Keep the name under 64 characters.".to_owned());
        }
        if name
            .chars()
            .any(|c| c == '"' || c == '\\' || c.is_control())
        {
            return Err("The name can't contain quotes or backslashes.".to_owned());
        }
        if !(1..=1024).contains(&self.max_players) {
            return Err("Max players must be between 1 and 1024.".to_owned());
        }
        if self.folder.as_os_str().is_empty() {
            return Err("Pick a folder for the server.".to_owned());
        }
        if self.folder.exists()
            && fs::read_dir(&self.folder).map_or(true, |mut d| d.next().is_some())
        {
            return Err("That folder isn't empty. Pick a new or empty folder.".to_owned());
        }
        Ok(())
    }

    /// `--init` arguments, name and max players included.
    pub fn init_args(&self) -> Vec<String> {
        let mut args = self.kind.init_args();
        args.push("--name".to_owned());
        args.push(self.name.trim().to_owned());
        args.push("--max-players".to_owned());
        args.push(self.max_players.to_string());
        args
    }
}

/// `Documents\AmericasM Servers`, from `%USERPROFILE%` (or `$HOME` off Windows).
pub fn default_servers_root() -> Option<PathBuf> {
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))?;
    Some(
        PathBuf::from(home)
            .join("Documents")
            .join("AmericasM Servers"),
    )
}

/// A folder name made from the server name (letters, digits, spaces, `-`, `_`).
pub fn folder_for(root: &Path, name: &str) -> PathBuf {
    let clean: String = name
        .trim()
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || matches!(c, ' ' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect::<String>()
        .trim_matches(|c: char| c == ' ' || c == '.')
        .chars()
        .take(48)
        .collect();
    root.join(if clean.is_empty() {
        "My Server".to_owned()
    } else {
        clean
    })
}

/// Download links for the server package of `version` (`3.5.0`).
pub fn release_urls(version: &str) -> (String, String) {
    let base = format!("{RELEASE_DOWNLOAD_BASE}/v{version}");
    (
        format!("{base}/{SERVER_ZIP}"),
        format!("{base}/{SUMS_FILE}"),
    )
}

/// The SHA-256 of `file` in a `sha256sum`-style list (`<hex>  <name>` or `<hex> *<name>`).
pub fn parse_sha256sums(text: &str, file: &str) -> Option<[u8; 32]> {
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let (Some(hex), Some(name)) = (parts.next(), parts.next()) else {
            continue;
        };
        let name = name.trim_start_matches('*');
        let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
        if base != file || hex.len() != 64 {
            continue;
        }
        let mut out = [0u8; 32];
        for (i, chunk) in hex.as_bytes().chunks(2).enumerate() {
            let s = std::str::from_utf8(chunk).ok()?;
            out[i] = u8::from_str_radix(s, 16).ok()?;
        }
        return Some(out);
    }
    None
}

pub fn sha256(bytes: &[u8]) -> [u8; 32] {
    use sha2::Digest;
    sha2::Sha256::digest(bytes).into()
}

/// The steps shown while a server is made.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Step {
    Download,
    Check,
    Unpack,
    SetUp,
}

impl Step {
    pub fn text(self) -> &'static str {
        match self {
            Self::Download => "Downloading the server",
            Self::Check => "Checking the download",
            Self::Unpack => "Unpacking",
            Self::SetUp => "Setting up your server",
        }
    }
}

/// The parts of making a server that touch the outside world.
pub struct HostIo<'a> {
    /// Downloads a URL (at most the given number of bytes).
    pub fetch: &'a dyn Fn(&str, usize) -> Result<Vec<u8>, String>,
    /// Unpacks a zip file into a folder.
    pub unpack: &'a dyn Fn(&Path, &Path) -> Result<(), String>,
    /// Runs `americasm-server` in a folder with these arguments and waits for it.
    pub run_server: &'a dyn Fn(&Path, &[String]) -> Result<(), String>,
}

/// Downloads, checks, unpacks and sets up a new server. Calls `progress` before each step.
/// Nothing is left behind on failure: the work happens in `<folder>.partial` and is renamed at
/// the end.
pub fn create_server(
    req: &NewServer,
    version: &str,
    io: &HostIo<'_>,
    progress: &mut dyn FnMut(Step),
) -> Result<PathBuf, String> {
    req.validate()?;
    let (zip_url, sums_url) = release_urls(version);
    progress(Step::Download);
    let sums = (io.fetch)(&sums_url, 64 * 1024)
        .map_err(|e| format!("Couldn't download the checksums for {version}: {e}"))?;
    let sums = String::from_utf8_lossy(&sums);
    let expected = parse_sha256sums(&sums, SERVER_ZIP)
        .ok_or_else(|| format!("The {version} release has no checksum for the server package."))?;
    let zip = (io.fetch)(&zip_url, MAX_ZIP_BYTES)
        .map_err(|e| format!("Couldn't download the server for {version}: {e}"))?;
    progress(Step::Check);
    if sha256(&zip) != expected {
        return Err(
            "The download is damaged or was changed (its checksum doesn't match). Nothing was installed. Try again."
                .to_owned(),
        );
    }
    progress(Step::Unpack);
    let parent = req
        .folder
        .parent()
        .ok_or_else(|| "Pick a folder inside another folder.".to_owned())?;
    fs::create_dir_all(parent).map_err(|e| format!("Couldn't make {}: {e}", parent.display()))?;
    let mut staging_name = req.folder.file_name().unwrap_or_default().to_os_string();
    staging_name.push(".partial");
    let staging = parent.join(staging_name);
    let _ = fs::remove_dir_all(&staging);
    fs::create_dir_all(&staging)
        .map_err(|e| format!("Couldn't make {}: {e}", staging.display()))?;
    let cleanup = |e: String| {
        let _ = fs::remove_dir_all(&staging);
        e
    };
    let zip_path = staging.join(SERVER_ZIP);
    fs::write(&zip_path, &zip).map_err(|e| cleanup(format!("Couldn't save the download: {e}")))?;
    drop(zip);
    (io.unpack)(&zip_path, &staging).map_err(|e| cleanup(format!("Couldn't unpack: {e}")))?;
    let _ = fs::remove_file(&zip_path);
    if !staging.join(SERVER_EXE).is_file() {
        return Err(cleanup(format!(
            "The package has no {SERVER_EXE}. Nothing was installed."
        )));
    }
    progress(Step::SetUp);
    (io.run_server)(&staging, &req.init_args())
        .map_err(|e| cleanup(format!("Couldn't set up the server: {e}")))?;
    if req.folder.exists() {
        // validate() saw it empty; remove the empty folder so the rename can take its place.
        let _ = fs::remove_dir(&req.folder);
    }
    fs::rename(&staging, &req.folder).map_err(|e| {
        cleanup(format!(
            "Couldn't move the server into {}: {e}",
            req.folder.display()
        ))
    })?;
    Ok(req.folder.clone())
}

// ------------------------------------------------------------------------------------------
// The running server.
//
// The server runs in its own console window, the same window a hand-started server has: the
// owner sees its start block and can type commands there, and it keeps running when the
// launcher closes (for example to join it). The launcher talks to it through its own loopback
// control panel API with the `admin_token.txt` in its folder.

/// File in the server folder with the process id the launcher started.
pub const PID_FILE: &str = ".launcher-pid";

/// A server's name and where it listens, read from its config file.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Endpoints {
    pub name: Option<String>,
    pub game_port: u16,
    /// The control panel on this PC, `None` when it is switched off.
    pub panel: Option<SocketAddr>,
}

impl Default for Endpoints {
    fn default() -> Self {
        Self {
            name: None,
            game_port: 30120,
            panel: Some(SocketAddr::from(([127, 0, 0, 1], 40120))),
        }
    }
}

/// Reads the game port and panel address from `server.toml` (when there is one, as the server
/// does) or `server.cfg`. Missing settings keep the server's defaults.
pub fn read_endpoints(folder: &Path) -> Endpoints {
    let mut out = Endpoints::default();
    let (text, toml) = match fs::read_to_string(folder.join("server.toml")) {
        Ok(t) => (t, true),
        Err(_) => (
            fs::read_to_string(folder.join("server.cfg")).unwrap_or_default(),
            false,
        ),
    };
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('#') || line.starts_with("//") {
            continue;
        }
        let (key, value) = if toml {
            match line.split_once('=') {
                Some((k, v)) => (k.trim(), v.trim()),
                None => continue,
            }
        } else {
            let line = line.strip_prefix("set ").unwrap_or(line);
            match line.split_once(char::is_whitespace) {
                Some((k, v)) => (k.trim(), v.trim()),
                None => continue,
            }
        };
        let value = value
            .split('#')
            .next()
            .unwrap_or("")
            .trim()
            .trim_matches('"');
        match key {
            "sv_hostname" | "name" if out.name.is_none() && !value.is_empty() => {
                out.name = Some(value.to_owned());
            }
            "bind" | "endpoint_add_udp" => {
                if let Some(port) = value.rsplit(':').next().and_then(|p| p.parse().ok()) {
                    out.game_port = port;
                }
            }
            "web_panel_bind" => {
                out.panel = if value.is_empty() || value.eq_ignore_ascii_case("off") {
                    None
                } else {
                    value
                        .rsplit(':')
                        .next()
                        .and_then(|p| p.parse::<u16>().ok())
                        .map(|port| SocketAddr::from(([127, 0, 0, 1], port)))
                };
            }
            _ => {}
        }
    }
    out
}

/// One request to the server's own API on this PC, as the holder of `admin_token.txt`.
fn api_call(folder: &Path, panel: SocketAddr, method: &str, path: &str) -> Option<(u16, String)> {
    if !panel.ip().is_loopback() {
        return None;
    }
    let token = fs::read_to_string(folder.join("admin_token.txt")).ok()?;
    let token = token.trim();
    let mut stream = TcpStream::connect_timeout(&panel, Duration::from_millis(400)).ok()?;
    stream
        .set_read_timeout(Some(Duration::from_millis(1500)))
        .ok()?;
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: {panel}\r\nAuthorization: Bearer {token}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    )
    .ok()?;
    let mut buf = Vec::new();
    stream.take(64 * 1024).read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf);
    let code = text.split_whitespace().nth(1)?.parse().ok()?;
    let body = text.split_once("\r\n\r\n")?.1.to_owned();
    Some((code, body))
}

/// A whole number after `"key":` in a small JSON body.
fn json_num(body: &str, key: &str) -> Option<u64> {
    let i = body.find(&format!("\"{key}\":"))? + key.len() + 3;
    body[i..]
        .trim_start()
        .chars()
        .take_while(char::is_ascii_digit)
        .collect::<String>()
        .parse()
        .ok()
}

/// What a running server says about itself.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct LiveStatus {
    pub players: u32,
    pub max_players: u32,
    pub uptime_secs: u64,
}

/// Players online and uptime, or `None` when the server doesn't answer (not running yet).
pub fn query_status(folder: &Path, panel: SocketAddr) -> Option<LiveStatus> {
    let (code, body) = api_call(folder, panel, "GET", "/v1/status")?;
    if code != 200 {
        return None;
    }
    Some(LiveStatus {
        players: u32::try_from(json_num(&body, "players")?).ok()?,
        max_players: u32::try_from(json_num(&body, "max_players")?).ok()?,
        uptime_secs: json_num(&body, "uptime_secs").unwrap_or(0),
    })
}

/// A new one-time control panel link (`http://127.0.0.1:40120/?code=...`).
pub fn request_panel_link(folder: &Path, panel: SocketAddr) -> Result<String, String> {
    let (code, body) = api_call(folder, panel, "POST", "/v1/panel/link")
        .ok_or_else(|| "The server doesn't answer yet. Wait a few seconds.".to_owned())?;
    let link = body
        .split_once("\"link\":\"")
        .and_then(|(_, rest)| rest.split('"').next())
        .filter(|l| l.starts_with("http://127.0.0.1:") && l.contains("/?code="));
    match (code, link) {
        (200, Some(link)) => Ok(link.to_owned()),
        _ => {
            Err("The server didn't give a panel link. Type panel in the server window.".to_owned())
        }
    }
}

/// Starts `americasm-server --supervise` in `folder` in its own console window and remembers
/// its process id in [`PID_FILE`].
pub fn start_server(folder: &Path) -> Result<u32, String> {
    let exe = folder.join(SERVER_EXE);
    if !exe.is_file() {
        return Err(format!("{} has no {SERVER_EXE}.", folder.display()));
    }
    let mut cmd = Command::new(&exe);
    cmd.arg("--supervise")
        .arg("--no-browser")
        .current_dir(folder);
    own_console(&mut cmd);
    let child = cmd
        .spawn()
        .map_err(|e| format!("Couldn't start the server: {e}"))?;
    let pid = child.id();
    // Not waited for: the server outlives the launcher.
    drop(child);
    let _ = fs::write(folder.join(PID_FILE), pid.to_string());
    Ok(pid)
}

/// The process id the launcher started in `folder`, if any.
pub fn started_pid(folder: &Path) -> Option<u32> {
    fs::read_to_string(folder.join(PID_FILE))
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// Stops the server the launcher started. It gets Ctrl+C in its own console, the same as
/// pressing Ctrl+C in its window, so the server saves and shuts down by itself. A plain
/// `taskkill` can't do that: Windows only ends a console program by force. Force is the
/// fallback when the console can't be reached.
pub fn stop_server(folder: &Path) -> Result<(), String> {
    let pid = started_pid(folder).ok_or_else(|| {
        "This server wasn't started from the launcher. Type quit in its window.".to_owned()
    })?;
    if !pid_is_server(pid) {
        // Already gone (closed by hand, or the PC restarted): nothing to stop.
        let _ = fs::remove_file(folder.join(PID_FILE));
        return Ok(());
    }
    if send_ctrl_c(pid) {
        let _ = fs::remove_file(folder.join(PID_FILE));
        return Ok(());
    }
    let mut cmd = Command::new("taskkill");
    cmd.args([
        "/PID",
        &pid.to_string(),
        "/T",
        "/F",
        "/FI",
        &format!("IMAGENAME eq {SERVER_EXE}"),
    ]);
    hide_window(&mut cmd);
    let out = cmd
        .output()
        .map_err(|e| format!("Couldn't stop the server: {e}"))?;
    if out.status.success() {
        let _ = fs::remove_file(folder.join(PID_FILE));
        Ok(())
    } else {
        Err("Couldn't stop the server. Type quit in its window.".to_owned())
    }
}

/// Whether `pid` is still an `americasm-server.exe` (a process id can be reused).
fn pid_is_server(pid: u32) -> bool {
    let mut cmd = Command::new("tasklist");
    cmd.args([
        "/NH",
        "/FO",
        "CSV",
        "/FI",
        &format!("PID eq {pid}"),
        "/FI",
        &format!("IMAGENAME eq {SERVER_EXE}"),
    ]);
    hide_window(&mut cmd);
    cmd.output().is_ok_and(|out| {
        String::from_utf8_lossy(&out.stdout)
            .to_ascii_lowercase()
            .contains(&SERVER_EXE.to_ascii_lowercase())
    })
}

/// Sends Ctrl+C to the console of `pid` (the launcher has no console of its own).
#[cfg(windows)]
#[allow(unsafe_code)]
fn send_ctrl_c(pid: u32) -> bool {
    use windows_sys::Win32::System::Console::{
        AttachConsole, CTRL_C_EVENT, FreeConsole, GenerateConsoleCtrlEvent, SetConsoleCtrlHandler,
    };
    // SAFETY: plain Win32 calls with no pointers. The launcher ignores Ctrl+C itself for the
    // rest of its life, so the event it sends can't close it.
    unsafe {
        FreeConsole();
        if AttachConsole(pid) == 0 {
            return false;
        }
        SetConsoleCtrlHandler(None, 1);
        let sent = GenerateConsoleCtrlEvent(CTRL_C_EVENT, 0) != 0;
        FreeConsole();
        sent
    }
}

#[cfg(not(windows))]
fn send_ctrl_c(_pid: u32) -> bool {
    false
}

/// This PC's address on the home network, for friends on the same Wi-Fi. No packet is sent.
pub fn lan_ip() -> Option<std::net::IpAddr> {
    let sock = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("192.0.2.1:9").ok()?;
    let ip = sock.local_addr().ok()?.ip();
    (!ip.is_unspecified() && !ip.is_loopback()).then_some(ip)
}

#[cfg(windows)]
fn hide_window(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
fn hide_window(_cmd: &mut Command) {}

#[cfg(windows)]
fn own_console(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
    cmd.creation_flags(CREATE_NEW_CONSOLE);
}

#[cfg(not(windows))]
fn own_console(cmd: &mut Command) {
    cmd.stdin(Stdio::null());
}

/// Unpacks a zip with Windows' own `tar.exe` (Windows 10 1803 and later), which refuses paths
/// that leave the folder.
pub fn unpack_with_tar(zip: &Path, dest: &Path) -> Result<(), String> {
    let mut cmd = Command::new("tar");
    cmd.arg("-xf").arg(zip).arg("-C").arg(dest);
    hide_window(&mut cmd);
    let out = cmd.output().map_err(|e| format!("tar: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_owned())
    }
}

/// Runs `americasm-server` with `args` in `folder` and waits (used for `--init`).
pub fn run_server_once(folder: &Path, args: &[String]) -> Result<(), String> {
    let mut cmd = Command::new(folder.join(SERVER_EXE));
    cmd.args(args).current_dir(folder).stdin(Stdio::null());
    hide_window(&mut cmd);
    let out = cmd.output().map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(())
    } else {
        let mut msg = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        if msg.is_empty() {
            msg = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        }
        Err(msg)
    }
}

/// Command that adds an inbound Windows Firewall rule for the server program (run elevated).
pub fn firewall_rule_args(exe: &Path) -> Vec<String> {
    vec![
        "advfirewall".to_owned(),
        "firewall".to_owned(),
        "add".to_owned(),
        "rule".to_owned(),
        "name=AmericasM Server".to_owned(),
        "dir=in".to_owned(),
        "action=allow".to_owned(),
        format!("program={}", exe.display()),
        "enable=yes".to_owned(),
    ]
}

// ------------------------------------------------------------------------------------------
// Servers made on this PC, remembered between launcher starts.

/// `%LOCALAPPDATA%\AmericasM\hosted-servers.txt`: one folder per line.
pub fn hosted_list_path() -> Option<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA")?;
    Some(
        PathBuf::from(base)
            .join("AmericasM")
            .join("hosted-servers.txt"),
    )
}

pub fn read_hosted(path: &Path) -> Vec<PathBuf> {
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.join(SERVER_EXE).is_file())
        .collect()
}

pub fn remember_hosted(path: &Path, folder: &Path) -> std::io::Result<()> {
    let mut list = read_hosted(path);
    if !list.iter().any(|p| p == folder) {
        list.push(folder.to_owned());
    }
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let text: String = list.iter().map(|p| format!("{}\n", p.display())).collect();
    fs::write(path, text)
}

// ------------------------------------------------------------------------------------------
// Existing server folders the player registered, and their local scripts panel.

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct HostedServer {
    pub folder: PathBuf,
    port: Option<NonZeroU16>,
}

impl HostedServer {
    pub fn scripts_link(&self) -> Option<String> {
        self.port.map(scripts_url)
    }
}

fn scripts_url(port: NonZeroU16) -> String {
    format!("http://127.0.0.1:{port}/#sc-q")
}

// Accept only an explicit, unambiguous local bind in the generated cfg/toml formats.
fn scripts_port(text: &str) -> Option<NonZeroU16> {
    let mut port = None;
    for line in text.lines() {
        let line = line.trim();
        let line = line.strip_prefix("set ").unwrap_or(line).trim_start();
        let Some((key, value)) = line.split_once([' ', '\t', '=']) else {
            continue;
        };
        if !matches!(key, "web_panel_bind" | "sv_web_panel_bind") {
            continue;
        }
        if port.is_some() {
            return None;
        }
        let value = value
            .split('#')
            .next()?
            .trim()
            .trim_start_matches('=')
            .trim();
        let value = value
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .unwrap_or(value);
        let bind = value.parse::<SocketAddrV4>().ok()?;
        if *bind.ip() != std::net::Ipv4Addr::LOCALHOST && !bind.ip().is_unspecified() {
            return None;
        }
        port = Some(NonZeroU16::new(bind.port())?);
    }
    port
}

fn read_port(folder: &Path) -> Option<NonZeroU16> {
    let toml = folder.join("server.toml");
    let config = if toml.try_exists().ok()? {
        toml
    } else {
        folder.join("server.cfg")
    };
    scripts_port(&fs::read_to_string(config).ok()?)
}

fn existing_list_path() -> Result<PathBuf, &'static str> {
    hosted_list_path().ok_or("Local app data is unavailable.")
}

fn is_local_disk_path(folder: &Path) -> bool {
    folder.is_absolute()
        && matches!(folder.components().next(), Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::Disk(_)))
}

fn folder_key(folder: &Path) -> String {
    let normalized: PathBuf = folder.components().collect();
    normalized.to_string_lossy().to_lowercase()
}

fn valid_server_folder(folder: &Path) -> bool {
    is_local_disk_path(folder)
        && folder.join("americasm-server.exe").is_file()
        && (folder.join("server.toml").is_file() || folder.join("server.cfg").is_file())
}

/// Remember a chosen existing server without starting it or authenticating to its panel.
/// Returns false when this same Windows path was already registered.
pub fn add_existing_server(folder: &Path) -> Result<bool, &'static str> {
    remember_existing(&existing_list_path()?, folder)
}

fn remember_existing(path: &Path, folder: &Path) -> Result<bool, &'static str> {
    if !valid_server_folder(folder) {
        return Err(
            "Choose a local folder containing americasm-server.exe and server.cfg or server.toml.",
        );
    }
    let folder_text = folder
        .to_str()
        .filter(|text| text.trim() == *text && !text.contains(['\r', '\n']))
        .ok_or("That folder name cannot be saved.")?;
    let write_error = "Could not save the managed server list.";
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|_| write_error)?;
    }
    // Preserve every existing line (including unavailable servers). Lock the read/append
    // sequence so simultaneous launcher instances cannot append the same folder twice.
    let mut file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .map_err(|_| write_error)?;
    file.lock().map_err(|_| write_error)?;
    let mut list = String::new();
    file.read_to_string(&mut list)
        .map_err(|_| "Could not read the managed server list.")?;
    let key = folder_key(folder);
    if list
        .lines()
        .any(|line| folder_key(Path::new(line.trim())) == key)
    {
        return Ok(false);
    }
    let separator = if list.is_empty() || list.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    file.seek(SeekFrom::End(0)).map_err(|_| write_error)?;
    writeln!(file, "{separator}{folder_text}").map_err(|_| write_error)?;
    Ok(true)
}

pub fn managed_servers() -> Result<Vec<HostedServer>, &'static str> {
    managed_servers_at(&existing_list_path()?)
}

fn managed_servers_at(path: &Path) -> Result<Vec<HostedServer>, &'static str> {
    let list = match fs::read_to_string(path) {
        Ok(list) => list,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err("Could not read the managed server list."),
    };
    let mut seen = HashSet::new();
    Ok(list
        .lines()
        .map(str::trim)
        .map(PathBuf::from)
        .filter(|p| valid_server_folder(p) && seen.insert(folder_key(p)))
        .map(|folder| HostedServer {
            port: read_port(&folder),
            folder,
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn registry_lists_each_valid_server_only_once() {
        let root = std::env::temp_dir().join(format!("am-host-registry-{}", std::process::id()));
        let folder = root.join("Alpha");
        let stale = root.join("Stale");
        fs::create_dir_all(&folder).unwrap();
        fs::create_dir_all(&stale).unwrap();
        fs::write(folder.join("americasm-server.exe"), "fixture").unwrap();
        fs::write(folder.join("server.cfg"), "web_panel_bind 127.0.0.1:41234").unwrap();
        fs::write(stale.join("americasm-server.exe"), "fixture").unwrap();
        let list = root.join("hosted-servers.txt");
        fs::write(
            &list,
            format!(
                "{}\n{}\n{}\n",
                folder.display(),
                folder.display().to_string().to_uppercase(),
                stale.display()
            ),
        )
        .unwrap();
        let servers = managed_servers_at(&list).unwrap();
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].folder, folder);
    }

    #[cfg(windows)]
    #[test]
    fn remember_preserves_previous_entries_and_skips_case_duplicates() {
        let root = std::env::temp_dir().join(format!("am-host-append-{}", std::process::id()));
        let folder = root.join("Alpha");
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("americasm-server.exe"), "fixture").unwrap();
        let list = root.join("settings").join("hosted-servers.txt");
        fs::create_dir_all(list.parent().unwrap()).unwrap();
        let existing = format!(
            "{}\r\n{}",
            root.join("Unavailable").display(),
            root.join("Other server").display()
        );
        fs::write(&list, &existing).unwrap();
        assert!(remember_existing(&list, &folder).is_err());
        assert_eq!(fs::read_to_string(&list).unwrap(), existing);
        fs::write(
            folder.join("server.toml"),
            "web_panel_bind = \"127.0.0.1:41234\"",
        )
        .unwrap();
        assert_eq!(remember_existing(&list, &folder), Ok(true));
        let expected = format!("{existing}\n{}\n", folder.display());
        assert_eq!(fs::read_to_string(&list).unwrap(), expected);
        let alternate = PathBuf::from(folder.display().to_string().to_uppercase());
        assert_eq!(remember_existing(&list, &alternate), Ok(false));
        assert_eq!(fs::read_to_string(&list).unwrap(), expected);
        let servers = managed_servers_at(&list).unwrap();
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].folder, folder);
        assert_eq!(
            servers[0].scripts_link().as_deref(),
            Some("http://127.0.0.1:41234/#sc-q")
        );
        fs::remove_file(folder.join("server.toml")).unwrap();
        assert!(managed_servers_at(&list).unwrap().is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn remember_creates_empty_registry_and_rejects_missing_executable() {
        let root = std::env::temp_dir().join(format!("am-host-first-{}", std::process::id()));
        let folder = root.join("Alpha");
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("server.cfg"), "").unwrap();
        let list = root.join("settings").join("hosted-servers.txt");
        assert!(remember_existing(&list, &folder).is_err());
        assert!(!list.exists());
        fs::write(folder.join("americasm-server.exe"), "fixture").unwrap();
        assert_eq!(remember_existing(&list, &folder), Ok(true));
        assert_eq!(managed_servers_at(&list).unwrap().len(), 1);
    }

    #[test]
    fn recognized_local_endpoints_open_only_the_scripts_section() {
        for line in [
            "web_panel_bind = \"127.0.0.1:41234\" # local",
            "set web_panel_bind \"0.0.0.0:41234\"",
            "sv_web_panel_bind 127.0.0.1:41234",
        ] {
            assert_eq!(
                scripts_port(line).map(scripts_url).as_deref(),
                Some("http://127.0.0.1:41234/#sc-q")
            );
        }
    }

    #[test]
    fn ambiguous_disabled_and_external_binds_have_no_action() {
        for text in [
            "",
            "web_panel_bind off",
            "web_panel_bind \"\"",
            "web_panel_bind 127.0.0.1:0",
            "web_panel_bind 127.0.0.2:40000",
            "web_panel_bind 192.0.2.1:40120",
            "web_panel_bind http://example.org:40120",
            "web_panel_bind 127.0.0.1:40120/?key=x",
            "web_panel_bind 127.0.0.1:40120\nweb_panel_bind off",
        ] {
            assert_eq!(scripts_port(text), None, "{text}");
        }
    }

    use std::cell::RefCell;

    fn tmp(tag: &str) -> PathBuf {
        // Only the folder name is cleaned: cleaning the whole path turned `C:\` into a
        // relative `C_\` folder inside the crate.
        let name = format!(
            "am-host-{tag}-{}-{:?}",
            std::process::id(),
            std::time::Instant::now()
        )
        .replace([':', ' '], "_");
        let d = std::env::temp_dir().join(name);
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn hex(b: &[u8; 32]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    fn req(folder: PathBuf) -> NewServer {
        NewServer {
            name: "Race Night".to_owned(),
            kind: ServerKind::Racing,
            max_players: 32,
            folder,
        }
    }

    #[test]
    fn kinds_map_to_init_arguments() {
        assert!(
            ServerKind::Roleplay
                .init_args()
                .ends_with(&["--recipe".into(), "rp".into()])
        );
        assert!(
            ServerKind::Racing
                .init_args()
                .ends_with(&["--recipe".into(), "race".into()])
        );
        assert!(
            !ServerKind::Empty
                .init_args()
                .contains(&"--recipe".to_owned())
        );
        assert!(
            ServerKind::Empty
                .init_args()
                .contains(&"blank-sandbox".to_owned())
        );
        let r = req(PathBuf::from("x"));
        let a = r.init_args();
        assert!(a.windows(2).any(|w| w == ["--name", "Race Night"]));
        assert!(a.windows(2).any(|w| w == ["--max-players", "32"]));
    }

    #[test]
    fn validation_in_plain_words() {
        let dir = tmp("val");
        let mut r = req(dir.join("new"));
        assert!(r.validate().is_ok());
        r.name = "  ".into();
        assert_eq!(r.validate().unwrap_err(), "Give your server a name.");
        r.name = "a\"b".into();
        assert!(r.validate().is_err());
        r.name = "ok".into();
        r.max_players = 0;
        assert!(r.validate().is_err());
        r.max_players = 64;
        fs::write(dir.join("file"), "x").unwrap();
        r.folder = dir.clone();
        assert!(r.validate().unwrap_err().contains("isn't empty"));
    }

    #[test]
    fn folder_names_are_safe() {
        let root = Path::new("/srv");
        assert_eq!(folder_for(root, "Race: Night?"), root.join("Race_ Night_"));
        assert_eq!(folder_for(root, "  "), root.join("My Server"));
        assert_eq!(folder_for(root, "../x"), root.join("___x"));
    }

    #[test]
    fn sums_parse() {
        let h = sha256(b"zip");
        let text = format!(
            "{}  other.txt\n{} *dist/{SERVER_ZIP}\n",
            hex(&[0; 32]),
            hex(&h)
        );
        assert_eq!(parse_sha256sums(&text, SERVER_ZIP), Some(h));
        assert_eq!(parse_sha256sums("bad", SERVER_ZIP), None);
        let (zip, sums) = release_urls("3.5.0");
        assert_eq!(
            zip,
            "https://github.com/Vonsek/AmericasM/releases/download/v3.5.0/americasm-windows-x86_64.zip"
        );
        assert!(sums.ends_with("/v3.5.0/SHA256SUMS.txt"));
    }

    struct Fake {
        zip: Vec<u8>,
        sums: String,
        ran: RefCell<Vec<String>>,
    }

    fn run_with(fake: &Fake, r: &NewServer) -> (Result<PathBuf, String>, Vec<Step>) {
        let fetch = |url: &str, _max: usize| -> Result<Vec<u8>, String> {
            if url.ends_with(SUMS_FILE) {
                Ok(fake.sums.clone().into_bytes())
            } else {
                Ok(fake.zip.clone())
            }
        };
        let unpack = |_zip: &Path, dest: &Path| -> Result<(), String> {
            fs::write(dest.join(SERVER_EXE), b"exe").map_err(|e| e.to_string())
        };
        let run = |dir: &Path, args: &[String]| -> Result<(), String> {
            fake.ran.borrow_mut().push(args.join(" "));
            fs::write(dir.join("server.cfg"), "ok").map_err(|e| e.to_string())
        };
        let io = HostIo {
            fetch: &fetch,
            unpack: &unpack,
            run_server: &run,
        };
        let mut steps = Vec::new();
        let out = create_server(r, "3.5.0", &io, &mut |s| steps.push(s));
        (out, steps)
    }

    #[test]
    fn creates_a_server_from_a_fake_release() {
        let dir = tmp("create");
        let zip = b"fake zip".to_vec();
        let fake = Fake {
            sums: format!("{}  {SERVER_ZIP}\n", hex(&sha256(&zip))),
            zip,
            ran: RefCell::new(Vec::new()),
        };
        let r = req(dir.join("Race Night"));
        let (out, steps) = run_with(&fake, &r);
        assert_eq!(out.unwrap(), r.folder);
        assert_eq!(
            steps,
            [Step::Download, Step::Check, Step::Unpack, Step::SetUp]
        );
        assert!(r.folder.join(SERVER_EXE).is_file());
        assert!(r.folder.join("server.cfg").is_file());
        assert!(!r.folder.join(SERVER_ZIP).exists(), "zip removed");
        assert!(!dir.join("Race Night.partial").exists());
        assert!(fake.ran.borrow()[0].contains("--recipe race"));
    }

    #[test]
    fn a_changed_download_installs_nothing() {
        let dir = tmp("bad");
        let fake = Fake {
            sums: format!("{}  {SERVER_ZIP}\n", hex(&sha256(b"original"))),
            zip: b"tampered".to_vec(),
            ran: RefCell::new(Vec::new()),
        };
        let r = req(dir.join("S"));
        let (out, steps) = run_with(&fake, &r);
        assert!(out.unwrap_err().contains("checksum doesn't match"));
        assert_eq!(steps, [Step::Download, Step::Check]);
        assert!(!r.folder.exists() && !dir.join("S.partial").exists());
        assert!(fake.ran.borrow().is_empty());
    }

    #[test]
    fn endpoints_are_read_from_the_config() {
        let dir = tmp("ends");
        assert_eq!(read_endpoints(&dir), Endpoints::default());
        fs::write(
            dir.join("server.cfg"),
            "sv_hostname \"Race Night\"\n# endpoint_add_udp \"0.0.0.0:1\"\nendpoint_add_udp \"0.0.0.0:30200\"\nweb_panel_bind \"127.0.0.1:40200\"\n",
        )
        .unwrap();
        let e = read_endpoints(&dir);
        assert_eq!(e.game_port, 30200);
        assert_eq!(e.name.as_deref(), Some("Race Night"));
        assert_eq!(e.panel, Some("127.0.0.1:40200".parse().unwrap()));
        fs::write(
            dir.join("server.toml"),
            "bind = \"0.0.0.0:30300\"\nweb_panel_bind = \"\"\n",
        )
        .unwrap();
        let e = read_endpoints(&dir);
        assert_eq!(e.game_port, 30300, "server.toml wins, as in the server");
        assert_eq!(e.panel, None);
    }

    #[test]
    fn api_answers_are_read() {
        assert_eq!(
            json_num(r#"{"players": 3,"max_players":64}"#, "players"),
            Some(3)
        );
        assert_eq!(
            json_num(r#"{"players":3,"max_players":64}"#, "max_players"),
            Some(64)
        );
        assert_eq!(json_num("{}", "players"), None);
        let dir = tmp("api");
        assert!(query_status(&dir, "127.0.0.1:9".parse().unwrap()).is_none());
        assert!(request_panel_link(&dir, "10.0.0.1:40120".parse().unwrap()).is_err());
    }

    #[test]
    fn hosted_list_round_trip() {
        let dir = tmp("list");
        let srv = dir.join("srv");
        fs::create_dir_all(&srv).unwrap();
        fs::write(srv.join(SERVER_EXE), "x").unwrap();
        let list = dir.join("a").join("hosted-servers.txt");
        remember_hosted(&list, &srv).unwrap();
        remember_hosted(&list, &srv).unwrap();
        assert_eq!(read_hosted(&list), [srv]);
    }
}
