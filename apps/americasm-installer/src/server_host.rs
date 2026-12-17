//! Host a server from the launcher (the Host page).
//!
//! "Start your own server" in three clicks: the launcher downloads the server package of its own
//! version from the GitHub release, checks it against the release's `SHA256SUMS.txt`, unpacks it
//! into a folder, sets it up with `americasm-server --init` (name, kind, max players), and runs it
//! without a console window. The server's own start block (see the server's `main.rs`) is the
//! source for the join address and the one-click control panel link.
//!
//! The steps that touch the network, the archive tool or a process go through [`HostIo`], so the
//! whole flow is unit tested on any OS with a fake release.
//!
//! Trust: the server zip has no Ed25519 signature yet (only the client files and Setup are
//! signed), so it is checked by SHA-256 from the same release. The page says so.

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::time::{Duration, Instant};

/// The Windows server package in every release.
pub const SERVER_ZIP: &str = "americasm-windows-x86_64.zip";
/// Checksums file in every release.
pub const SUMS_FILE: &str = "SHA256SUMS.txt";
/// The server program inside the package.
pub const SERVER_EXE: &str = "americasm-server.exe";
/// Log file the launcher writes the server's output to, in the server folder.
pub const LOG_FILE: &str = "server-log.txt";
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
            Self::Racing => "Racing",
            Self::Empty => "Empty",
        }
    }

    pub fn sentence(self) -> &'static str {
        match self {
            Self::Freeroam => "Drive, explore and chat.",
            Self::Roleplay => "Characters, jobs, money, houses and cars.",
            Self::Racing => "Checkpoint races with a leaderboard.",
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

/// What the server's start block says (read from its log).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct StartInfo {
    pub name: Option<String>,
    /// `127.0.0.1:30120`
    pub local_join: Option<String>,
    /// `192.168.1.20:30120`
    pub lan_join: Option<String>,
    /// Newest one-time panel link.
    pub panel_link: Option<String>,
    /// The newest problem code (`AM-101`) printed, with its line.
    pub problem: Option<String>,
}

/// Reads the start block and later `panel` answers out of the server's log text.
pub fn parse_start_info(log: &str) -> StartInfo {
    let mut info = StartInfo::default();
    for line in log.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_suffix(" is running") {
            info.name = Some(rest.trim().to_owned());
        } else if let Some(rest) = t.strip_prefix("Join from this PC:") {
            info.local_join = Some(rest.trim().to_owned());
        } else if let Some(rest) = t.strip_prefix("Players on your network join:") {
            info.lan_join = Some(rest.trim().to_owned());
        } else if let Some(rest) = t.strip_prefix("Your control panel:") {
            let url = rest.trim();
            if url.starts_with("http://") && url.contains("?code=") {
                info.panel_link = Some(url.to_owned());
            }
        } else if t.starts_with("[AM-") {
            info.problem = Some(t.to_owned());
        }
    }
    info
}

/// The panel address (`127.0.0.1:40120`) of a panel link.
pub fn panel_addr(link: &str) -> Option<SocketAddr> {
    let rest = link.strip_prefix("http://")?;
    let host_port = rest.split('/').next()?;
    host_port.parse().ok()
}

/// Players online and uptime from the server's own API, using `admin_token.txt` in its folder.
pub fn query_status(folder: &Path, panel: SocketAddr) -> Option<(u32, u32, u64)> {
    if !panel.ip().is_loopback() {
        return None;
    }
    let token = fs::read_to_string(folder.join("admin_token.txt")).ok()?;
    let token = token.trim();
    let mut stream = TcpStream::connect_timeout(&panel, Duration::from_millis(400)).ok()?;
    stream
        .set_read_timeout(Some(Duration::from_millis(800)))
        .ok()?;
    write!(
        stream,
        "GET /v1/status HTTP/1.1\r\nHost: {panel}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
    )
    .ok()?;
    let mut buf = Vec::new();
    stream.take(64 * 1024).read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf);
    let body = text.split_once("\r\n\r\n")?.1;
    let num = |key: &str| -> Option<u64> {
        let i = body.find(&format!("\"{key}\":"))? + key.len() + 3;
        body[i..]
            .chars()
            .take_while(char::is_ascii_digit)
            .collect::<String>()
            .parse()
            .ok()
    };
    Some((
        u32::try_from(num("players")?).ok()?,
        u32::try_from(num("max_players")?).ok()?,
        num("uptime_secs").unwrap_or(0),
    ))
}

/// A server the launcher started.
pub struct RunningServer {
    pub folder: PathBuf,
    child: Child,
    stdin: Option<ChildStdin>,
    pub started: Instant,
}

impl RunningServer {
    /// Starts `americasm-server --supervise` in `folder` with no console window. Output goes to
    /// [`LOG_FILE`] in the folder (replaced each start).
    pub fn start(folder: &Path) -> Result<Self, String> {
        let exe = folder.join(SERVER_EXE);
        if !exe.is_file() {
            return Err(format!("{} has no {SERVER_EXE}.", folder.display()));
        }
        let log = fs::File::create(folder.join(LOG_FILE))
            .map_err(|e| format!("Couldn't write the server log: {e}"))?;
        let log2 = log
            .try_clone()
            .map_err(|e| format!("Couldn't write the server log: {e}"))?;
        let mut cmd = Command::new(&exe);
        cmd.arg("--supervise")
            .arg("--no-browser")
            .current_dir(folder)
            .stdin(Stdio::piped())
            .stdout(log)
            .stderr(log2);
        hide_window(&mut cmd);
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("Couldn't start the server: {e}"))?;
        let stdin = child.stdin.take();
        Ok(Self {
            folder: folder.to_owned(),
            child,
            stdin,
            started: Instant::now(),
        })
    }

    /// Sends one console command (`panel`, `quit` ...).
    pub fn command(&mut self, line: &str) -> bool {
        self.stdin
            .as_mut()
            .is_some_and(|s| writeln!(s, "{line}").and_then(|()| s.flush()).is_ok())
    }

    /// `None` while running, else the exit code.
    pub fn exited(&mut self) -> Option<Option<i32>> {
        match self.child.try_wait() {
            Ok(Some(status)) => Some(status.code()),
            Ok(None) => None,
            Err(_) => Some(None),
        }
    }

    pub fn log_text(&self) -> String {
        fs::read(self.folder.join(LOG_FILE))
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .unwrap_or_default()
    }

    /// Asks the server to stop, waits up to `grace`, then ends it. Leaves no server process.
    pub fn stop(&mut self, grace: Duration) {
        self.command("quit");
        // Closing the console also tells the supervisor its launcher is gone.
        self.stdin = None;
        let deadline = Instant::now() + grace;
        while Instant::now() < deadline {
            if self.exited().is_some() {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for RunningServer {
    fn drop(&mut self) {
        if self.exited().is_none() {
            self.stop(Duration::from_secs(8));
        }
    }
}

#[cfg(windows)]
fn hide_window(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
fn hide_window(_cmd: &mut Command) {}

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

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "am-host-{tag}-{}-{:?}",
            std::process::id(),
            Instant::now()
        ));
        let d = PathBuf::from(d.to_string_lossy().replace([':', ' '], "_"));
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
    fn start_block_is_read_from_the_log() {
        let log = "\
INFO something\n\
========\n\
  Race Night is running\n\
\n\
  Join from this PC:            127.0.0.1:30120\n\
  Players on your network join: 192.168.1.20:30120\n\
  Your control panel:           http://127.0.0.1:40120/?code=AAAA-BBBB\n\
Your control panel: http://127.0.0.1:40120/?code=CCCC-DDDD\n\
  (works once, for 10 minutes)\n";
        let info = parse_start_info(log);
        assert_eq!(info.name.as_deref(), Some("Race Night"));
        assert_eq!(info.local_join.as_deref(), Some("127.0.0.1:30120"));
        assert_eq!(info.lan_join.as_deref(), Some("192.168.1.20:30120"));
        assert_eq!(
            info.panel_link.as_deref(),
            Some("http://127.0.0.1:40120/?code=CCCC-DDDD"),
            "newest link wins"
        );
        assert_eq!(
            panel_addr(info.panel_link.as_deref().unwrap()),
            Some("127.0.0.1:40120".parse().unwrap())
        );
        let bad = parse_start_info("[AM-101] Another program already uses the server's port.\n");
        assert!(bad.problem.unwrap().starts_with("[AM-101]"));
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
