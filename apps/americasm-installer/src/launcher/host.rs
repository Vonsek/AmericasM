//! Host page state: make a server on this PC (Easy or Advanced), then start, join, open the
//! control panel, invite friends and stop it. The work itself is in
//! `americasm_installer::server_host`; this file only keeps the page's state and runs the slow
//! steps on worker threads.

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use americasm_installer::host_i18n::{self, HostLang, tr, trf, tx};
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
}

pub struct HostState {
    pub mode: Option<HostMode>,
    /// The language the page is shown in.
    pub lang: HostLang,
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

/// Windows' display language, for the Host page until the player picks one.
fn windows_display_language() -> HostLang {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetUserDefaultUILanguage() -> u16;
    }
    // SAFETY: takes no arguments and returns a LANGID.
    HostLang::from_langid(unsafe { GetUserDefaultUILanguage() })
}

impl Default for HostState {
    fn default() -> Self {
        let (tx, rx) = mpsc::channel();
        let mut s = Self {
            mode: None,
            lang: host_i18n::current(windows_display_language()),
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
                live: prev.and_then(|p| p.live),
                starting: prev.and_then(|p| p.starting),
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
                            .and_then(|panel| server_host::query_status(&folder, panel));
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
                            folder: folder.clone(),
                        });
                    }
                    self.host.name = TextBox::new("");
                    self.toast(
                        tr(self.host.lang, "Your server is ready. Starting it now."),
                        ToastKind::Success,
                    );
                    if let Some(i) = self.host.servers.iter().position(|s| s.folder == folder) {
                        self.host_start(i);
                    }
                }
                HostEvent::Made(Err(e)) => {
                    self.host.step = None;
                    self.host.error = Some(e);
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
                    tr(
                        self.host.lang,
                        "Starting. Its window shows what it is doing; keep it open.",
                    ),
                    ToastKind::Info,
                );
            }
            Err(e) => self.toast(tx(self.host.lang, &e), ToastKind::Error),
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
                self.toast(
                    tr(self.host.lang, "The server saves and stops."),
                    ToastKind::Info,
                );
            }
            Err(e) => self.toast(tx(self.host.lang, &e), ToastKind::Error),
        }
        self.host.last_poll = None;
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
                tr(
                    self.host.lang,
                    "The control panel is switched off in this server's config (web_panel_bind).",
                ),
                ToastKind::Error,
            );
            return;
        };
        match server_host::request_panel_link(&s.folder, panel) {
            Ok(link) => {
                // The panel opens in the language picked here.
                let link = format!("{link}&lang={}", self.host.lang.tag());
                if !self.shell_open("open", &link) {
                    self.toast(
                        tr(self.host.lang, "Couldn't open your web browser."),
                        ToastKind::Error,
                    );
                }
            }
            Err(e) => self.toast(tx(self.host.lang, &e), ToastKind::Error),
        }
    }

    pub(super) fn host_invite(&mut self, i: usize) {
        let Some(port) = self.host.servers.get(i).map(|s| s.ends.game_port) else {
            return;
        };
        match server_host::lan_ip() {
            Some(ip) => {
                let addr = format!("{ip}:{port}");
                let lang = self.host.lang;
                if super::super::copy_text_to_clipboard(self.hwnd, &addr) {
                    self.toast(
                        tr(lang, "Copied your server's address for friends on your network."),
                        ToastKind::Success,
                    );
                } else {
                    self.toast(tr(lang, "Couldn't copy to the clipboard."), ToastKind::Error);
                }
            }
            None => self.toast(
                trf(
                    self.host.lang,
                    "Couldn't find this PC's network address. Friends use Direct Connect with your IP and port {0}.",
                    &[&port],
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
            self.toast(
                tr(self.host.lang, "Couldn't open the folder."),
                ToastKind::Error,
            );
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
            self.toast(
                tr(self.host.lang, "This server has no config file yet."),
                ToastKind::Error,
            );
            return;
        };
        if !self.shell_run("open", "notepad.exe", &format!("\"{}\"", file.display())) {
            self.toast(
                tr(self.host.lang, "Couldn't open Notepad."),
                ToastKind::Error,
            );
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
                tr(
                    self.host.lang,
                    "If Windows asked and you said yes, friends on your network can now join.",
                ),
                ToastKind::Success,
            );
        } else {
            self.toast(
                tr(self.host.lang, "The firewall rule wasn't added."),
                ToastKind::Error,
            );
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
