//! Host page state: make a server on this PC (Easy or Advanced), then start, join, open the
//! control panel, invite friends and stop it. The work itself is in
//! `americasm_installer::server_host`; this file only keeps the page's state and runs the slow
//! steps on worker threads.

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use americasm_installer::server_host::{
    self, Endpoints, HostIo, LiveStatus, NewServer, ServerKind, Step,
};
use americasm_installer::winhttp::{GITHUB_ASSET_ALLOWED_HOSTS, https_get_bytes};
use windows_sys::Win32::UI::WindowsAndMessaging::{PostMessageW, SW_SHOWNORMAL};

use super::ui::{Id, TextBox};
use super::{State, ToastKind, WM_APP_HOST, to_wide};

/// Max players offered on the Easy page.
pub const PLAYER_CHOICES: [u16; 4] = [16, 32, 64, 128];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HostMode {
    Easy,
    Advanced,
}

/// A server made on this PC.
pub struct HostedServer {
    pub folder: PathBuf,
    pub ends: Endpoints,
    /// `Some` while it answers on its control panel API.
    pub live: Option<LiveStatus>,
    /// Set when Start was pressed, until it answers (or gives up).
    pub starting: Option<Instant>,
    /// Package version: what the server reports, else what the launcher installed.
    pub version: Option<String>,
    /// Set while an update runs.
    pub updating: bool,
}

impl HostedServer {
    pub fn name(&self) -> String {
        self.ends.name.clone().unwrap_or_else(|| {
            self.folder.file_name().map_or_else(
                || "My server".to_owned(),
                |n| n.to_string_lossy().into_owned(),
            )
        })
    }
}

pub enum HostEvent {
    Step(Step),
    Made(Result<PathBuf, String>),
    Status(Vec<(PathBuf, Option<LiveStatus>)>),
    /// What the server list said a typed join code points to: name and `host:port`.
    Code(Result<(String, String), String>),
    /// An update finished: the folder and the backup folder or what went wrong.
    Updated(PathBuf, Result<PathBuf, String>),
}

pub struct HostState {
    pub mode: Option<HostMode>,
    pub name: TextBox,
    pub kind: ServerKind,
    pub players: u16,
    pub max_box: TextBox,
    pub folder_box: TextBox,
    /// The step of the server being made, while it is made.
    pub step: Option<Step>,
    pub error: Option<String>,
    pub servers: Vec<HostedServer>,
    tx: Sender<HostEvent>,
    rx: Receiver<HostEvent>,
    polling: bool,
    last_poll: Option<Instant>,
}

impl Default for HostState {
    fn default() -> Self {
        let (tx, rx) = mpsc::channel();
        let mut s = Self {
            mode: None,
            name: TextBox::new(""),
            kind: ServerKind::Freeroam,
            players: 64,
            max_box: TextBox::new("64"),
            folder_box: TextBox::new(""),
            step: None,
            error: None,
            servers: Vec::new(),
            tx,
            rx,
            polling: false,
            last_poll: None,
        };
        s.reload_list();
        s
    }
}

impl HostState {
    /// Reads the remembered servers again (keeping what is known about them).
    pub fn reload_list(&mut self) {
        let Some(list) = server_host::hosted_list_path() else {
            return;
        };
        let folders = server_host::read_hosted(&list);
        let old = std::mem::take(&mut self.servers);
        for folder in folders {
            let prev = old.iter().find(|s| s.folder == folder);
            self.servers.push(HostedServer {
                ends: server_host::read_endpoints(&folder),
                live: prev.and_then(|p| p.live.clone()),
                starting: prev.and_then(|p| p.starting),
                version: prev
                    .and_then(|p| p.version.clone())
                    .or_else(|| server_host::installed_version(&folder)),
                updating: prev.is_some_and(|p| p.updating),
                folder,
            });
        }
    }

    /// The folder a new server goes to: the Advanced box, or `Documents\AmericasM Servers\<name>`.
    pub fn target_folder(&self) -> Option<PathBuf> {
        if self.mode == Some(HostMode::Advanced) && !self.folder_box.text.trim().is_empty() {
            return Some(PathBuf::from(self.folder_box.text.trim()));
        }
        let root = server_host::default_servers_root()?;
        let name = self.name.text.trim();
        Some(server_host::folder_for(
            &root,
            if name.is_empty() { "My Server" } else { name },
        ))
    }

    pub fn request(&self) -> Result<NewServer, String> {
        let max_players = if self.mode == Some(HostMode::Advanced) {
            self.max_box
                .text
                .trim()
                .parse()
                .map_err(|_| "Max players must be a whole number from 1 to 1024.".to_owned())?
        } else {
            self.players
        };
        let req = NewServer {
            name: self.name.text.trim().to_owned(),
            kind: self.kind,
            max_players,
            folder: self
                .target_folder()
                .ok_or_else(|| "Couldn't find your Documents folder. Use Advanced.".to_owned())?,
        };
        req.validate()?;
        Ok(req)
    }

    pub fn busy(&self) -> bool {
        self.step.is_some()
    }
}

impl State {
    pub(super) fn host_box(&mut self, id: &Id) -> Option<&mut TextBox> {
        match id {
            Id::HostName => Some(&mut self.host.name),
            Id::HostMaxInput => Some(&mut self.host.max_box),
            Id::HostFolderInput => Some(&mut self.host.folder_box),
            _ => None,
        }
    }

    /// Wakes the window when a worker thread has news.
    fn host_notifier(&self) -> impl Fn() + Send + 'static {
        let hwnd = self.hwnd as usize;
        move || {
            if hwnd != 0 {
                unsafe {
                    PostMessageW(hwnd as _, WM_APP_HOST, 0, 0);
                }
            }
        }
    }

    pub(super) fn host_create(&mut self) {
        if self.host.busy() {
            return;
        }
        let req = match self.host.request() {
            Ok(r) => r,
            Err(e) => {
                self.host.error = Some(e);
                return;
            }
        };
        self.host.error = None;
        self.host.step = Some(Step::Download);
        let tx = self.host.tx.clone();
        let notify = self.host_notifier();
        let version = env!("CARGO_PKG_VERSION").to_owned();
        let spawned = std::thread::Builder::new()
            .name("host-create".to_owned())
            .spawn(move || {
                let fetch = |url: &str, max: usize| {
                    https_get_bytes(
                        url,
                        GITHUB_ASSET_ALLOWED_HOSTS,
                        "application/octet-stream",
                        max,
                        Duration::from_secs(900),
                    )
                    .map_err(|e| e.to_string())
                };
                let io = HostIo {
                    fetch: &fetch,
                    unpack: &server_host::unpack_with_tar,
                    run_server: &server_host::run_server_once,
                };
                let result = server_host::create_server(&req, &version, &io, &mut |step| {
                    let _ = tx.send(HostEvent::Step(step));
                    notify();
                });
                if let (Ok(folder), Some(list)) = (&result, server_host::hosted_list_path()) {
                    let _ = server_host::remember_hosted(&list, folder);
                }
                let _ = tx.send(HostEvent::Made(result));
                notify();
            });
        if spawned.is_err() {
            self.host.step = None;
            self.host.error = Some("Couldn't start making the server. Try again.".to_owned());
        }
    }

    /// Asks every remembered server how it is doing (on a worker thread).
    pub(super) fn host_poll(&mut self) {
        if self.host.polling || self.host.servers.is_empty() {
            return;
        }
        if self
            .host
            .last_poll
            .is_some_and(|t| t.elapsed() < Duration::from_millis(1500))
        {
            return;
        }
        self.host.polling = true;
        self.host.last_poll = Some(Instant::now());
        let targets: Vec<(PathBuf, Endpoints)> = self
            .host
            .servers
            .iter()
            .map(|s| (s.folder.clone(), s.ends.clone()))
            .collect();
        let tx = self.host.tx.clone();
        let notify = self.host_notifier();
        let spawned = std::thread::Builder::new()
            .name("host-status".to_owned())
            .spawn(move || {
                let out = targets
                    .into_iter()
                    .map(|(folder, ends)| {
                        let live = ends
                            .panel
                            .and_then(|panel| server_host::query_status(&folder, panel))
                            .map(|mut l| {
                                l.lan_address = server_host::lan_ip()
                                    .map(|ip| format!("{ip}:{}", ends.game_port));
                                l
                            });
                        (folder, live)
                    })
                    .collect();
                let _ = tx.send(HostEvent::Status(out));
                notify();
            });
        if spawned.is_err() {
            self.host.polling = false;
        }
    }

    pub(super) fn apply_host(&mut self) {
        let events: Vec<HostEvent> = self.host.rx.try_iter().collect();
        for ev in events {
            match ev {
                HostEvent::Step(step) => self.host.step = Some(step),
                HostEvent::Made(Ok(folder)) => {
                    self.host.step = None;
                    self.host.reload_list();
                    if !self.host.servers.iter().any(|s| s.folder == folder) {
                        self.host.servers.push(HostedServer {
                            ends: server_host::read_endpoints(&folder),
                            live: None,
                            starting: None,
                            version: server_host::installed_version(&folder),
                            updating: false,
                            folder: folder.clone(),
                        });
                    }
                    self.host.name = TextBox::new("");
                    self.toast("Your server is ready. Starting it now.", ToastKind::Success);
                    if let Some(i) = self.host.servers.iter().position(|s| s.folder == folder) {
                        self.host_start(i);
                    }
                }
                HostEvent::Made(Err(e)) => {
                    self.host.step = None;
                    self.host.error = Some(e);
                }
                HostEvent::Code(Ok((name, endpoint))) => {
                    self.code_lookup = false;
                    let shown = if name.is_empty() {
                        endpoint.clone()
                    } else {
                        name
                    };
                    self.toast(format!("Joining {shown}"), ToastKind::Info);
                    self.connect(&endpoint);
                    return;
                }
                HostEvent::Code(Err(e)) => {
                    self.code_lookup = false;
                    self.toast(e, ToastKind::Error);
                }
                HostEvent::Updated(folder, result) => {
                    let i = self.host.servers.iter().position(|s| s.folder == folder);
                    if let Some(s) = i.and_then(|i| self.host.servers.get_mut(i)) {
                        s.updating = false;
                        s.version = server_host::installed_version(&folder);
                    }
                    match result {
                        Ok(backup) => {
                            self.toast(
                                format!(
                                    "Updated. Files it replaced are in {}. Starting the server.",
                                    backup.display()
                                ),
                                ToastKind::Success,
                            );
                            if let Some(i) = i {
                                self.host_start(i);
                            }
                        }
                        Err(e) => self.toast(e, ToastKind::Error),
                    }
                }
                HostEvent::Status(list) => {
                    self.host.polling = false;
                    for (folder, live) in list {
                        if let Some(s) = self.host.servers.iter_mut().find(|s| s.folder == folder) {
                            let gave_up = s
                                .starting
                                .is_some_and(|t| t.elapsed() > Duration::from_secs(90));
                            if live.is_some() || gave_up {
                                s.starting = None;
                            }
                            if let Some(v) = live.as_ref().and_then(|l| l.version.clone()) {
                                s.version = Some(v);
                            }
                            s.live = live;
                        }
                    }
                }
            }
        }
        self.invalidate();
    }

    pub(super) fn host_start(&mut self, i: usize) {
        let Some(s) = self.host.servers.get_mut(i) else {
            return;
        };
        if s.live.is_some() || s.starting.is_some() {
            return;
        }
        s.ends = server_host::read_endpoints(&s.folder);
        match server_host::start_server(&s.folder) {
            Ok(_) => {
                s.starting = Some(Instant::now());
                self.toast(
                    "Starting. Its window shows what it is doing; keep it open.",
                    ToastKind::Info,
                );
            }
            Err(e) => self.toast(e, ToastKind::Error),
        }
        self.host.last_poll = None;
    }

    pub(super) fn host_stop(&mut self, i: usize) {
        let Some(s) = self.host.servers.get_mut(i) else {
            return;
        };
        match server_host::stop_server(&s.folder) {
            Ok(()) => {
                s.live = None;
                s.starting = None;
                self.toast("The server saves and stops.", ToastKind::Info);
            }
            Err(e) => self.toast(e, ToastKind::Error),
        }
        self.host.last_poll = None;
    }

    /// Updates a server to this launcher's version: stops it if it runs, waits until its files
    /// are free, downloads and checks the package, keeps a backup, then starts it again.
    pub(super) fn host_update(&mut self, i: usize) {
        let Some(s) = self.host.servers.get(i) else {
            return;
        };
        if s.updating {
            return;
        }
        let folder = s.folder.clone();
        let from = s.version.clone().unwrap_or_else(|| "old".to_owned());
        if s.live.is_some() {
            if let Err(e) = server_host::stop_server(&folder) {
                self.toast(e, ToastKind::Error);
                return;
            }
            if let Some(s) = self.host.servers.get_mut(i) {
                s.live = None;
                s.starting = None;
            }
        }
        if let Some(s) = self.host.servers.get_mut(i) {
            s.updating = true;
        }
        let version = env!("CARGO_PKG_VERSION").to_owned();
        self.toast(
            format!("Updating to {version}. The server saves and stops first."),
            ToastKind::Info,
        );
        let tx = self.host.tx.clone();
        let notify = self.host_notifier();
        let spawned = std::thread::Builder::new()
            .name("host-update".to_owned())
            .spawn(move || {
                let result = (|| {
                    server_host::wait_until_stopped(&folder, Duration::from_secs(90))?;
                    let fetch = |url: &str, max: usize| {
                        https_get_bytes(
                            url,
                            GITHUB_ASSET_ALLOWED_HOSTS,
                            "application/octet-stream",
                            max,
                            Duration::from_secs(900),
                        )
                        .map_err(|e| e.to_string())
                    };
                    let run = |_: &std::path::Path, _: &[String]| -> Result<(), String> { Ok(()) };
                    let io = HostIo {
                        fetch: &fetch,
                        unpack: &server_host::unpack_with_tar,
                        run_server: &run,
                    };
                    server_host::update_server(&folder, &from, &version, &io, &mut |_| {})
                })();
                let _ = tx.send(HostEvent::Updated(folder, result));
                notify();
            });
        if spawned.is_err()
            && let Some(s) = self.host.servers.get_mut(i)
        {
            s.updating = false;
        }
    }

    pub(super) fn host_join(&mut self, i: usize) {
        if let Some(port) = self.host.servers.get(i).map(|s| s.ends.game_port) {
            self.connect(&format!("127.0.0.1:{port}"));
        }
    }

    pub(super) fn host_panel(&mut self, i: usize) {
        let Some(s) = self.host.servers.get(i) else {
            return;
        };
        let Some(panel) = s.ends.panel else {
            self.toast(
                "The control panel is switched off in this server's config (web_panel_bind).",
                ToastKind::Error,
            );
            return;
        };
        match server_host::request_panel_link(&s.folder, panel) {
            Ok(link) => {
                if !self.shell_open("open", &link) {
                    self.toast("Couldn't open your web browser.", ToastKind::Error);
                }
            }
            Err(e) => self.toast(e, ToastKind::Error),
        }
    }

    /// Asks the server list where a join code points (worker thread), then connects.
    pub(super) fn connect_code(&mut self, code: String) {
        if self.code_lookup {
            return;
        }
        self.code_lookup = true;
        self.toast(format!("Looking up {code}..."), ToastKind::Info);
        let tx = self.host.tx.clone();
        let notify = self.host_notifier();
        let spawned = std::thread::Builder::new()
            .name("join-code".to_owned())
            .spawn(move || {
                let answer = https_get_bytes(
                    &americasm_installer::hub::catalog::join_code_url(&code),
                    americasm_installer::hub::news::NEWS_ALLOWED_HOSTS,
                    "application/json",
                    4096,
                    Duration::from_secs(10),
                );
                let result = match answer {
                    Ok(body) => americasm_installer::hub::catalog::parse_join_code_answer(
                        &String::from_utf8_lossy(&body),
                    )
                    .ok_or_else(|| {
                        format!(
                            "No server is online with the code {code}. Check it with your friend."
                        )
                    }),
                    Err(e) if e.to_string().contains("429") => {
                        Err("Too many tries. Wait a minute and try again.".to_owned())
                    }
                    Err(e) if e.to_string().contains("404") => Err(format!(
                        "No server is online with the code {code}. Check it with your friend."
                    )),
                    Err(_) => Err(
                        "Couldn't reach the server list. Check your internet connection."
                            .to_owned(),
                    ),
                };
                let _ = tx.send(HostEvent::Code(result));
                notify();
            });
        if spawned.is_err() {
            self.code_lookup = false;
        }
    }

    pub(super) fn host_invite(&mut self, i: usize) {
        let Some((port, live)) = self
            .host
            .servers
            .get(i)
            .map(|s| (s.ends.game_port, s.live.clone()))
        else {
            return;
        };
        let code = live.as_ref().and_then(|l| l.join_code.clone());
        let public = live.as_ref().and_then(|l| l.public_address.clone());
        let lan = server_host::lan_ip().map(|ip| format!("{ip}:{port}"));
        // Both the code and the address, so a friend can use either in Direct Connect.
        let mut parts = Vec::new();
        if let Some(c) = &code {
            parts.push(format!("code {c}"));
        }
        if let Some(a) = public.as_ref().or(lan.as_ref()) {
            parts.push(format!("address {a}"));
        }
        match parts.is_empty() {
            false => {
                let text = format!(
                    "Join my AmericasM server: in Direct Connect type {}",
                    parts.join(" or ")
                );
                self.copy(&text, "Invite with your join code and address");
            }
            true => self.toast(
                format!(
                    "Couldn't find this PC's network address. Friends use Direct Connect with your IP and port {port}."
                ),
                ToastKind::Error,
            ),
        }
    }

    pub(super) fn host_open_folder(&mut self, i: usize) {
        if let Some(f) = self
            .host
            .servers
            .get(i)
            .map(|s| s.folder.display().to_string())
            && !self.shell_open("open", &f)
        {
            self.toast("Couldn't open the folder.", ToastKind::Error);
        }
    }

    pub(super) fn host_edit_config(&mut self, i: usize) {
        let Some(folder) = self.host.servers.get(i).map(|s| s.folder.clone()) else {
            return;
        };
        let file = ["server.toml", "server.cfg"]
            .iter()
            .map(|n| folder.join(n))
            .find(|p| p.is_file());
        let Some(file) = file else {
            self.toast("This server has no config file yet.", ToastKind::Error);
            return;
        };
        if !self.shell_run("open", "notepad.exe", &format!("\"{}\"", file.display())) {
            self.toast("Couldn't open Notepad.", ToastKind::Error);
        }
    }

    /// Adds a Windows Firewall rule for the server program. Windows asks for permission.
    pub(super) fn host_firewall(&mut self, i: usize) {
        let Some(folder) = self.host.servers.get(i).map(|s| s.folder.clone()) else {
            return;
        };
        let args: Vec<String> =
            server_host::firewall_rule_args(&folder.join(server_host::SERVER_EXE))
                .into_iter()
                .map(|a| {
                    if a.contains(' ') {
                        format!("\"{a}\"")
                    } else {
                        a
                    }
                })
                .collect();
        if self.shell_run("runas", "netsh.exe", &args.join(" ")) {
            self.toast(
                "If Windows asked and you said yes, friends on your network can now join.",
                ToastKind::Success,
            );
        } else {
            self.toast("The firewall rule wasn't added.", ToastKind::Error);
        }
    }

    /// `ShellExecuteW(verb, file, params)`.
    fn shell_run(&mut self, verb: &str, file: &str, params: &str) -> bool {
        let verb = to_wide(verb);
        let file = to_wide(file);
        let params = to_wide(params);
        let r = unsafe {
            windows_sys::Win32::UI::Shell::ShellExecuteW(
                self.hwnd,
                verb.as_ptr(),
                file.as_ptr(),
                params.as_ptr(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            )
        };
        (r as isize) > 32
    }
}
