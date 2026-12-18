//! Checked player identifiers for server scripts (`GetPlayerIdentifiers` and friends).
//!
//! A player's `cta:` identity comes from the connection handshake and `ip:` from the address
//! the server receives the player's packets from; neither needs anything here. This module adds
//! the two the server has to ask someone else about, each through its own
//! [`IdentityProvider`]:
//!
//! - `steam:<hex SteamID64>`: the player's game sends a Steam login ticket; the server asks the
//!   Steam Web API, with the owner's `steam_webApiKey`, whose ticket it is.
//! - `discord:<user id>`: the game connects to the player's own Discord app over its local pipe,
//!   under the built-in AmericasM Discord application, and sends the account logged in there.
//!   Discord's servers are not asked, so it is what the game reports.
//!
//! Both are optional and never block a connection: without Steam, Discord, a key, or with the
//! service down, the identifier is simply not listed. Checks run one at a time on a worker
//! thread with a timeout, never on the server tick.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use americasm_proto::PlayerId;

/// Client -> server: `[Str(ticket_hex)]`, a Steam login ticket for app [`STEAM_APP_ID`].
pub const EVENT_STEAM: &str = "__americasm:identity:steam";
/// Client -> server: `[Str(user_id)]`, the Discord account the player's Discord app reports.
/// Not confirmed by Discord's servers.
pub const EVENT_DISCORD_APP: &str = "__americasm:identity:discord_app";
/// Server -> client: `[Str(kind), Bool(ok), Str(message)]` once a check ends.
pub const EVENT_RESULT: &str = "__americasm:identity:result";
/// Replicated convar telling games this server checks Steam tickets (`"true"`).
pub const CONVAR_STEAM: &str = "identity_steam";
/// Replicated convar telling games to read the Discord account from the player's Discord app:
/// `app:<application id>`, always [`DISCORD_APP_ID`].
pub const CONVAR_DISCORD: &str = "identity_discord";
/// The AmericasM Discord application games connect to the player's Discord app under.
pub const DISCORD_APP_ID: &str = "1582400241007726684";
/// The Steam app the game runs as while connected (shown to friends as playing it).
pub const STEAM_APP_ID: u32 = 215;

const MAX_TICKET_HEX: usize = 4096;
/// Checks one player may ask for per identifier type and session (a retry after "not yet
/// valid" included).
const MAX_ATTEMPTS: u8 = 3;
/// Jobs waiting for the worker at most; more are refused instead of queueing without end.
const MAX_QUEUED: usize = 256;
const HTTP_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_RESPONSE_BYTES: usize = 64 * 1024;

/// True for a Steam Web API key: 32 hexadecimal characters.
pub fn is_steam_web_api_key(key: &str) -> bool {
    key.len() == 32 && key.bytes().all(|b| b.is_ascii_hexdigit())
}

/// True for a Discord id (a "snowflake"): 17 to 20 digits.
pub fn is_discord_snowflake(id: &str) -> bool {
    (17..=20).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_digit())
}

/// `steam:<hex>` for the SteamID64 of an individual account in the public universe
/// (`76561197960265729` -> `steam:110000100000001`); `None` for anything else.
pub fn steam_identifier(steam_id64: u64) -> Option<String> {
    let universe = steam_id64 >> 56;
    let account_type = (steam_id64 >> 52) & 0xF;
    let account = steam_id64 & 0xFFFF_FFFF;
    (universe == 1 && account_type == 1 && account != 0).then(|| format!("steam:{steam_id64:x}"))
}

/// Which identifier a check is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IdentityKind {
    Steam,
    Discord,
}

impl IdentityKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Steam => "steam",
            Self::Discord => "discord",
        }
    }
}

/// What a player's game sent to prove an account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Proof {
    SteamTicket(String),
    /// The user id the player's Discord app reported to the game.
    DiscordReported(String),
}

impl Proof {
    pub fn kind(&self) -> IdentityKind {
        match self {
            Self::SteamTicket(_) => IdentityKind::Steam,
            Self::DiscordReported(_) => IdentityKind::Discord,
        }
    }

    /// Reads a proof from a client event, or `None` when it is malformed (wrong shape, too
    /// long, not hex, not a Discord id).
    pub fn from_event(name: &str, args: &[americasm_scripting::ScriptValue]) -> Option<Self> {
        use americasm_scripting::ScriptValue as V;
        match (name, args) {
            (EVENT_STEAM, [V::Str(ticket), ..]) => {
                let ticket = ticket.trim().to_ascii_lowercase();
                (!ticket.is_empty()
                    && ticket.len() <= MAX_TICKET_HEX
                    && ticket.len() % 2 == 0
                    && ticket.bytes().all(|b| b.is_ascii_hexdigit()))
                .then_some(Self::SteamTicket(ticket))
            }
            (EVENT_DISCORD_APP, [V::Str(id), ..]) => {
                let id = id.trim();
                is_discord_snowflake(id).then(|| Self::DiscordReported(id.to_owned()))
            }
            _ => None,
        }
    }
}

/// Why a check gave no identifier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckError {
    /// The proof may become good a moment later (a Steam ticket not registered yet).
    Retry(String),
    /// The proof was refused (wrong, expired, for another app, not an individual account).
    Rejected(String),
    /// The service refused the server's own key or secret.
    ServerCredentialRejected,
    /// The service could not be reached or answered nonsense.
    Unavailable(String),
}

impl CheckError {
    pub fn message(&self) -> String {
        match self {
            Self::Retry(m) => format!("retry: {m}"),
            Self::Rejected(m) => format!("rejected: {m}"),
            Self::ServerCredentialRejected => "the server's key was refused".to_owned(),
            Self::Unavailable(m) => format!("unavailable: {m}"),
        }
    }
}

/// One HTTPS request a provider makes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpsRequest {
    pub method: &'static str,
    pub host: &'static str,
    pub path: String,
    pub headers: Vec<(&'static str, String)>,
    pub body: Option<String>,
}

/// Sends [`HttpsRequest`]s: the real client in the server, a fake one in tests.
pub trait HttpsClient: Send + Sync {
    /// The status code and body, or why there was no answer.
    fn send(&self, req: &HttpsRequest) -> Result<(u16, String), String>;
}

/// Turns a [`Proof`] into an identifier. One provider per identifier type; a new type is one
/// more implementation registered with [`IdentityChecker::start`].
pub trait IdentityProvider: Send {
    fn kind(&self) -> IdentityKind;
    /// The identifier (`steam:...`, `discord:...`) the proof belongs to. Blocking: runs on the
    /// checker's worker thread only.
    fn check(&self, proof: &Proof) -> Result<String, CheckError>;
}

/// `steam:` through `ISteamUserAuth/AuthenticateUserTicket` of the Steam Web API.
pub struct SteamProvider {
    key: String,
    app_id: u32,
    http: Arc<dyn HttpsClient>,
}

impl SteamProvider {
    pub fn new(key: String, http: Arc<dyn HttpsClient>) -> Self {
        Self {
            key,
            app_id: STEAM_APP_ID,
            http,
        }
    }
}

impl IdentityProvider for SteamProvider {
    fn kind(&self) -> IdentityKind {
        IdentityKind::Steam
    }

    fn check(&self, proof: &Proof) -> Result<String, CheckError> {
        let Proof::SteamTicket(ticket) = proof else {
            return Err(CheckError::Rejected("not a Steam ticket".to_owned()));
        };
        let req = HttpsRequest {
            method: "GET",
            host: "api.steampowered.com",
            path: format!(
                "/ISteamUserAuth/AuthenticateUserTicket/v1/?key={}&appid={}&ticket={ticket}",
                self.key, self.app_id
            ),
            headers: Vec::new(),
            body: None,
        };
        let (status, body) = self.http.send(&req).map_err(CheckError::Unavailable)?;
        parse_steam_answer(status, &body)
    }
}

/// Reads an `AuthenticateUserTicket` answer.
pub fn parse_steam_answer(status: u16, body: &str) -> Result<String, CheckError> {
    if status == 401 || status == 403 {
        return Err(CheckError::ServerCredentialRejected);
    }
    if status == 429 || status >= 500 {
        return Err(CheckError::Unavailable(format!("Steam answered HTTP {status}")));
    }
    let json: serde_json::Value = serde_json::from_str(body)
        .map_err(|_| CheckError::Unavailable(format!("Steam answered HTTP {status} without JSON")))?;
    let response = &json["response"];
    if let Some(err) = response.get("error") {
        let code = err["errorcode"].as_i64().unwrap_or(0);
        let desc = err["errordesc"].as_str().unwrap_or("").chars().take(120).collect::<String>();
        // 101: invalid ticket (also one Steam has not registered yet), 102: ticket for another
        // app, 103: the ticket was cancelled or has expired.
        return Err(match code {
            101 => CheckError::Retry(format!("Steam error {code} {desc}")),
            _ => CheckError::Rejected(format!("Steam error {code} {desc}")),
        });
    }
    let params = &response["params"];
    if params["result"].as_str() != Some("OK") {
        return Err(CheckError::Rejected("Steam did not accept the ticket".to_owned()));
    }
    let id = params["steamid"]
        .as_str()
        .and_then(|s| s.parse::<u64>().ok())
        .ok_or_else(|| CheckError::Unavailable("Steam sent no account id".to_owned()))?;
    steam_identifier(id)
        .ok_or_else(|| CheckError::Rejected("not an individual Steam account".to_owned()))
}

/// `discord:` as the player's Discord app reports it to the game. Nothing asks Discord's
/// servers, so a changed game could report
/// another account: fine for display and stats, not as proof for permissions.
pub struct DiscordAppProvider;

impl IdentityProvider for DiscordAppProvider {
    fn kind(&self) -> IdentityKind {
        IdentityKind::Discord
    }

    fn check(&self, proof: &Proof) -> Result<String, CheckError> {
        match proof {
            Proof::DiscordReported(id) if is_discord_snowflake(id) => Ok(format!("discord:{id}")),
            _ => Err(CheckError::Rejected(
                "not a Discord account id".to_owned(),
            )),
        }
    }
}

/// Ties a check to one connection of one player, so an answer for a player who left (or whose
/// slot someone else took) is thrown away.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    pub cta: String,
    pub session_id: u64,
}

struct Job {
    player: PlayerId,
    session: Session,
    proof: Proof,
}

/// The end of one check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checked {
    pub player: PlayerId,
    pub session: Session,
    pub kind: IdentityKind,
    pub result: Result<String, CheckError>,
}

/// What [`IdentityChecker::submit`] did with a proof.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Submitted {
    Queued,
    /// This server does not check this identifier type.
    Off,
    /// A check for this player and type is already running.
    AlreadyChecking,
    /// The player used up the checks of this session.
    TooMany,
    /// The worker has too much to do; try later.
    Busy,
}

/// Runs identifier checks on one worker thread and hands back what they found.
pub struct IdentityChecker {
    jobs: Option<mpsc::SyncSender<Job>>,
    done: mpsc::Receiver<Checked>,
    kinds: Vec<IdentityKind>,
    running: HashMap<(PlayerId, IdentityKind), Session>,
    attempts: HashMap<(PlayerId, IdentityKind), u8>,
}

impl IdentityChecker {
    /// A checker with no providers: every proof is [`Submitted::Off`].
    pub fn off() -> Self {
        let (_tx, done) = mpsc::channel();
        Self {
            jobs: None,
            done,
            kinds: Vec::new(),
            running: HashMap::new(),
            attempts: HashMap::new(),
        }
    }

    /// Starts the worker for `providers`; with none, the same as [`Self::off`].
    pub fn start(providers: Vec<Box<dyn IdentityProvider>>) -> Self {
        if providers.is_empty() {
            return Self::off();
        }
        let kinds = providers.iter().map(|p| p.kind()).collect();
        let (jobs, rx) = mpsc::sync_channel::<Job>(MAX_QUEUED);
        let (tx, done) = mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("am-identity-check".to_owned())
            .spawn(move || worker(providers, rx, tx));
        if let Err(e) = spawned {
            tracing::warn!(error = %e, "could not start the identifier checks; Steam and Discord identifiers are off");
            return Self::off();
        }
        Self {
            jobs: Some(jobs),
            done,
            kinds,
            running: HashMap::new(),
            attempts: HashMap::new(),
        }
    }

    /// Whether this server checks `kind`.
    pub fn checks(&self, kind: IdentityKind) -> bool {
        self.jobs.is_some() && self.kinds.contains(&kind)
    }

    /// Queues a check of `proof` for `player` in `session`.
    pub fn submit(&mut self, player: PlayerId, session: Session, proof: Proof) -> Submitted {
        let kind = proof.kind();
        let Some(jobs) = self.jobs.as_ref().filter(|_| self.kinds.contains(&kind)) else {
            return Submitted::Off;
        };
        if self.running.contains_key(&(player, kind)) {
            return Submitted::AlreadyChecking;
        }
        let tries = self.attempts.entry((player, kind)).or_insert(0);
        if *tries >= MAX_ATTEMPTS {
            return Submitted::TooMany;
        }
        match jobs.try_send(Job {
            player,
            session: session.clone(),
            proof,
        }) {
            Ok(()) => {
                *tries += 1;
                self.running.insert((player, kind), session);
                Submitted::Queued
            }
            Err(_) => Submitted::Busy,
        }
    }

    /// Forgets `player` (left, or a new session in the same slot): running checks are thrown
    /// away when they end and the attempt count starts again.
    pub fn forget(&mut self, player: PlayerId) {
        self.running.retain(|(p, _), _| *p != player);
        self.attempts.retain(|(p, _), _| *p != player);
    }

    /// Checks that ended since the last call, only those still wanted (the player has not been
    /// forgotten since). Never blocks.
    pub fn drain(&mut self) -> Vec<Checked> {
        let mut out = Vec::new();
        while let Ok(c) = self.done.try_recv() {
            if self.running.get(&(c.player, c.kind)) == Some(&c.session) {
                self.running.remove(&(c.player, c.kind));
                out.push(c);
            }
        }
        out
    }
}

fn worker(
    providers: Vec<Box<dyn IdentityProvider>>,
    jobs: mpsc::Receiver<Job>,
    done: mpsc::Sender<Checked>,
) {
    let warned_credentials = AtomicBool::new(false);
    for job in jobs {
        let kind = job.proof.kind();
        let result = match providers.iter().find(|p| p.kind() == kind) {
            Some(p) => std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| p.check(&job.proof)))
                .unwrap_or_else(|_| Err(CheckError::Unavailable("check failed".to_owned()))),
            None => Err(CheckError::Unavailable("no provider".to_owned())),
        };
        if result == Err(CheckError::ServerCredentialRejected)
            && !warned_credentials.swap(true, Ordering::Relaxed)
        {
            tracing::warn!(
                kind = kind.as_str(),
                "the {} service refused this server's key; check steam_webApiKey",
                kind.as_str()
            );
        }
        if done
            .send(Checked {
                player: job.player,
                session: job.session,
                kind,
                result,
            })
            .is_err()
        {
            return;
        }
    }
}

/// The checker for this server's settings: Steam with a `steam_web_api_key`, Discord always
/// (see [`crate::config::ServerConfig::prepare_identity_checks`]).
pub fn checker_for(config: &crate::config::ServerConfig) -> IdentityChecker {
    let http: Arc<dyn HttpsClient> = Arc::new(RustlsHttps);
    let mut providers: Vec<Box<dyn IdentityProvider>> = Vec::new();
    if let Some(key) = config.steam_web_api_key.clone() {
        providers.push(Box::new(SteamProvider::new(key, Arc::clone(&http))));
    }
    if config.replicated_convars.contains_key(CONVAR_DISCORD) {
        providers.push(Box::new(DiscordAppProvider));
    }
    IdentityChecker::start(providers)
}

/// The server's HTTPS client: one request per connection, rustls with the bundled roots.
pub struct RustlsHttps;

impl HttpsClient for RustlsHttps {
    fn send(&self, req: &HttpsRequest) -> Result<(u16, String), String> {
        let addr = (req.host, 443)
            .to_socket_addrs()
            .map_err(|e| format!("could not look up {}: {e}", req.host))?
            .next()
            .ok_or_else(|| format!("no address for {}", req.host))?;
        let tcp = TcpStream::connect_timeout(&addr, HTTP_TIMEOUT)
            .map_err(|e| format!("could not reach {}: {e}", req.host))?;
        tcp.set_read_timeout(Some(HTTP_TIMEOUT))
            .and_then(|()| tcp.set_write_timeout(Some(HTTP_TIMEOUT)))
            .map_err(|e| format!("socket setup failed: {e}"))?;
        let name = rustls::pki_types::ServerName::try_from(req.host)
            .map_err(|e| format!("bad host name: {e}"))?;
        let roots =
            rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        // Same provider as the server's other TLS clients (see websocket.rs).
        #[allow(deprecated)]
        let config = rustls::ClientConfig::builder_with_provider(
            rustls::crypto::ring::default_provider().into(),
        )
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("TLS setup failed: {e}"))?
        .with_root_certificates(roots)
        .with_no_client_auth();
        let conn = rustls::ClientConnection::new(Arc::new(config), name)
            .map_err(|e| format!("TLS setup failed: {e}"))?;
        let mut stream = rustls::StreamOwned::new(conn, tcp);
        stream
            .write_all(request_bytes(req).as_bytes())
            .map_err(|e| format!("could not send to {}: {e}", req.host))?;
        let mut raw = Vec::new();
        let mut buf = [0u8; 8192];
        loop {
            match stream.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    raw.extend_from_slice(&buf[..n]);
                    if raw.len() > MAX_RESPONSE_BYTES {
                        return Err(format!("{} answered too much", req.host));
                    }
                }
                // Servers that close without a TLS close_notify still sent a whole answer.
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
                Err(e) => return Err(format!("no answer from {}: {e}", req.host)),
            }
        }
        parse_http_response(&raw)
    }
}

fn request_bytes(req: &HttpsRequest) -> String {
    let mut out = format!(
        "{} {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: AmericasM-Server\r\nAccept: application/json\r\nConnection: close\r\n",
        req.method, req.path, req.host
    );
    for (k, v) in &req.headers {
        out.push_str(&format!("{k}: {v}\r\n"));
    }
    if let Some(body) = &req.body {
        out.push_str(&format!("Content-Length: {}\r\n\r\n{body}", body.len()));
    } else {
        out.push_str("\r\n");
    }
    out
}

/// Status and body of a whole HTTP/1.1 answer (plain or chunked body).
pub fn parse_http_response(raw: &[u8]) -> Result<(u16, String), String> {
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or("answer without headers")?;
    let head = std::str::from_utf8(&raw[..split]).map_err(|_| "headers are not text")?;
    let mut body = raw[split + 4..].to_vec();
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .and_then(|l| l.split(' ').nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or("answer without a status")?;
    let chunked = lines.any(|l| {
        l.split_once(':').is_some_and(|(k, v)| {
            k.trim().eq_ignore_ascii_case("transfer-encoding")
                && v.to_ascii_lowercase().contains("chunked")
        })
    });
    if chunked {
        body = dechunk(&body).ok_or("broken chunked body")?;
    }
    Ok((status, String::from_utf8_lossy(&body).into_owned()))
}

fn dechunk(mut data: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let eol = data.windows(2).position(|w| w == b"\r\n")?;
        let size_text = std::str::from_utf8(&data[..eol]).ok()?;
        let size = usize::from_str_radix(size_text.split(';').next()?.trim(), 16).ok()?;
        data = &data[eol + 2..];
        if size == 0 {
            return Some(out);
        }
        if data.len() < size + 2 {
            return None;
        }
        out.extend_from_slice(&data[..size]);
        data = &data[size + 2..];
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use americasm_scripting::ScriptValue as V;
    use std::sync::Mutex;
    use std::time::Instant;

    const STEAM_OK: &str = r#"{"response":{"params":{"result":"OK","steamid":"76561198012345678","ownersteamid":"76561198012345678","vacbanned":false,"publisherbanned":false}}}"#;

    /// Answers in order and records every request.
    struct FakeHttp {
        answers: Mutex<Vec<Result<(u16, String), String>>>,
        seen: Mutex<Vec<HttpsRequest>>,
    }

    impl FakeHttp {
        fn new(answers: Vec<Result<(u16, &str), &str>>) -> Arc<Self> {
            Arc::new(Self {
                answers: Mutex::new(
                    answers
                        .into_iter()
                        .rev()
                        .map(|a| a.map(|(s, b)| (s, b.to_owned())).map_err(str::to_owned))
                        .collect(),
                ),
                seen: Mutex::new(Vec::new()),
            })
        }
    }

    impl HttpsClient for FakeHttp {
        fn send(&self, req: &HttpsRequest) -> Result<(u16, String), String> {
            self.seen.lock().unwrap().push(req.clone());
            self.answers
                .lock()
                .unwrap()
                .pop()
                .unwrap_or(Err("no more answers".to_owned()))
        }
    }

    fn session(id: u64) -> Session {
        Session {
            cta: "cta:781102fde72001a654b472d8e19c6922".to_owned(),
            session_id: id,
        }
    }

    fn wait_for(checker: &mut IdentityChecker, n: usize) -> Vec<Checked> {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut out = Vec::new();
        while out.len() < n && Instant::now() < deadline {
            out.extend(checker.drain());
            std::thread::sleep(Duration::from_millis(5));
        }
        out
    }

    #[test]
    fn steam_ids_become_hex_identifiers_for_individual_accounts_only() {
        assert_eq!(
            steam_identifier(76_561_197_960_265_729).as_deref(),
            Some("steam:110000100000001")
        );
        assert_eq!(
            steam_identifier(76_561_198_012_345_678).as_deref(),
            Some("steam:1100001031aad4e")
        );
        // Account 0, a group (type 7), another universe.
        assert_eq!(steam_identifier(76_561_197_960_265_728), None);
        assert_eq!(steam_identifier(103_582_791_429_521_412), None);
        assert_eq!(steam_identifier(0x0210_0001_0000_0001), None);
    }

    #[test]
    fn steam_answers_map_to_identifier_retry_rejection_or_outage() {
        assert_eq!(parse_steam_answer(200, STEAM_OK).as_deref(), Ok("steam:1100001031aad4e"));
        let invalid = r#"{"response":{"error":{"errorcode":101,"errordesc":"Invalid ticket"}}}"#;
        assert!(matches!(parse_steam_answer(200, invalid), Err(CheckError::Retry(_))));
        let other_app = r#"{"response":{"error":{"errorcode":102,"errordesc":"Ticket for other app"}}}"#;
        assert!(matches!(parse_steam_answer(200, other_app), Err(CheckError::Rejected(_))));
        assert_eq!(
            parse_steam_answer(403, "<html>Forbidden</html>"),
            Err(CheckError::ServerCredentialRejected)
        );
        assert!(matches!(parse_steam_answer(503, ""), Err(CheckError::Unavailable(_))));
        assert!(matches!(parse_steam_answer(429, ""), Err(CheckError::Unavailable(_))));
        assert!(matches!(parse_steam_answer(200, "not json"), Err(CheckError::Unavailable(_))));
        let group = r#"{"response":{"params":{"result":"OK","steamid":"103582791429521412"}}}"#;
        assert!(matches!(parse_steam_answer(200, group), Err(CheckError::Rejected(_))));
    }

    #[test]
    fn steam_provider_asks_the_web_api_with_key_app_and_ticket() {
        let http = FakeHttp::new(vec![Ok((200, STEAM_OK))]);
        let p = SteamProvider::new("0123456789abcdef0123456789ABCDEF".to_owned(), http.clone());
        assert_eq!(
            p.check(&Proof::SteamTicket("14000000aabb".to_owned())).as_deref(),
            Ok("steam:1100001031aad4e")
        );
        let seen = http.seen.lock().unwrap();
        assert_eq!(seen[0].host, "api.steampowered.com");
        assert_eq!(
            seen[0].path,
            "/ISteamUserAuth/AuthenticateUserTicket/v1/?key=0123456789abcdef0123456789ABCDEF&appid=215&ticket=14000000aabb"
        );
    }

    #[test]
    fn client_events_are_read_strictly() {
        let ok = Proof::from_event(EVENT_STEAM, &[V::Str("14000000AABB".to_owned())]);
        assert_eq!(ok, Some(Proof::SteamTicket("14000000aabb".to_owned())));
        for bad in ["", "xyz", "abc", &"a".repeat(MAX_TICKET_HEX + 2)] {
            assert_eq!(Proof::from_event(EVENT_STEAM, &[V::Str(bad.to_owned())]), None, "{bad:.10}");
        }
        assert_eq!(Proof::from_event(EVENT_STEAM, &[V::Int(5)]), None);
        assert_eq!(Proof::from_event(EVENT_STEAM, &[]), None);
        // The old code event of a removed flow is not a proof.
        assert_eq!(
            Proof::from_event("__americasm:identity:discord", &[V::Str("abc".to_owned())]),
            None
        );
        assert_eq!(Proof::from_event("other", &[V::Str("aa".to_owned())]), None);
    }

    #[test]
    fn discord_from_the_app_takes_a_reported_id_and_nothing_else() {
        assert_eq!(
            Proof::from_event(EVENT_DISCORD_APP, &[V::Str("123456789012345678".to_owned())]),
            Some(Proof::DiscordReported("123456789012345678".to_owned()))
        );
        assert_eq!(Proof::from_event(EVENT_DISCORD_APP, &[V::Str("12".to_owned())]), None);
        assert_eq!(Proof::from_event(EVENT_DISCORD_APP, &[]), None);
        let p = DiscordAppProvider;
        assert_eq!(
            p.check(&Proof::DiscordReported("123456789012345678".to_owned())).as_deref(),
            Ok("discord:123456789012345678")
        );
        assert!(matches!(
            p.check(&Proof::DiscordReported("12".to_owned())),
            Err(CheckError::Rejected(_))
        ));
        assert!(matches!(
            p.check(&Proof::SteamTicket("aa".to_owned())),
            Err(CheckError::Rejected(_))
        ));
    }

    #[test]
    fn checker_runs_off_the_caller_and_returns_results() {
        let http = FakeHttp::new(vec![Ok((200, STEAM_OK))]);
        let mut c = IdentityChecker::start(vec![Box::new(SteamProvider::new(
            "0123456789abcdef0123456789abcdef".to_owned(),
            http,
        ))]);
        assert!(c.checks(IdentityKind::Steam));
        assert!(!c.checks(IdentityKind::Discord));
        let pid = PlayerId(3);
        assert_eq!(
            c.submit(pid, session(1), Proof::SteamTicket("aa".to_owned())),
            Submitted::Queued
        );
        let done = wait_for(&mut c, 1);
        assert_eq!(done.len(), 1);
        assert_eq!(done[0].player, pid);
        assert_eq!(done[0].result.as_deref(), Ok("steam:1100001031aad4e"));
        // This checker has no Discord provider.
        assert_eq!(
            c.submit(
                pid,
                session(1),
                Proof::DiscordReported("123456789012345678".to_owned())
            ),
            Submitted::Off
        );
    }

    #[test]
    fn off_checker_takes_nothing() {
        let mut c = IdentityChecker::start(Vec::new());
        assert_eq!(
            c.submit(PlayerId(1), session(1), Proof::SteamTicket("aa".to_owned())),
            Submitted::Off
        );
        assert!(c.drain().is_empty());
    }

    /// Blocks until released, so tests can hold a check "in flight".
    struct Gate(Mutex<mpsc::Receiver<()>>);

    impl IdentityProvider for Gate {
        fn kind(&self) -> IdentityKind {
            IdentityKind::Steam
        }
        fn check(&self, _: &Proof) -> Result<String, CheckError> {
            let _ = self.0.lock().unwrap().recv_timeout(Duration::from_secs(5));
            Ok("steam:110000100000001".to_owned())
        }
    }

    #[test]
    fn one_check_per_player_at_a_time_and_a_cap_per_session() {
        let (release, rx) = mpsc::channel();
        let mut c = IdentityChecker::start(vec![Box::new(Gate(Mutex::new(rx)))]);
        let pid = PlayerId(1);
        let t = || Proof::SteamTicket("aa".to_owned());
        assert_eq!(c.submit(pid, session(1), t()), Submitted::Queued);
        assert_eq!(c.submit(pid, session(1), t()), Submitted::AlreadyChecking);
        // Another player is not held up by the first one's check.
        assert_eq!(c.submit(PlayerId(2), session(2), t()), Submitted::Queued);
        for _ in 0..2 {
            release.send(()).unwrap();
        }
        assert_eq!(wait_for(&mut c, 2).len(), 2);
        for _ in 0..(MAX_ATTEMPTS - 1) {
            assert_eq!(c.submit(pid, session(1), t()), Submitted::Queued);
            release.send(()).unwrap();
            assert_eq!(wait_for(&mut c, 1).len(), 1);
        }
        assert_eq!(c.submit(pid, session(1), t()), Submitted::TooMany);
        // A new session starts the count again.
        c.forget(pid);
        assert_eq!(c.submit(pid, session(9), t()), Submitted::Queued);
        release.send(()).unwrap();
        assert_eq!(wait_for(&mut c, 1).len(), 1);
    }

    #[test]
    fn a_check_for_a_player_who_left_is_thrown_away() {
        let (release, rx) = mpsc::channel();
        let mut c = IdentityChecker::start(vec![Box::new(Gate(Mutex::new(rx)))]);
        let pid = PlayerId(4);
        assert_eq!(
            c.submit(pid, session(1), Proof::SteamTicket("aa".to_owned())),
            Submitted::Queued
        );
        c.forget(pid);
        release.send(()).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        assert!(c.drain().is_empty());
        // The same slot, a new connection: its own check comes through.
        assert_eq!(
            c.submit(pid, session(2), Proof::SteamTicket("bb".to_owned())),
            Submitted::Queued
        );
        release.send(()).unwrap();
        let done = wait_for(&mut c, 1);
        assert_eq!(done.len(), 1);
        assert_eq!(done[0].session, session(2));
    }

    #[test]
    fn outages_and_timeouts_give_no_identifier_and_no_panic() {
        let http = FakeHttp::new(vec![Err("timed out")]);
        let p = SteamProvider::new("0123456789abcdef0123456789abcdef".to_owned(), http);
        assert_eq!(
            p.check(&Proof::SteamTicket("aa".to_owned())),
            Err(CheckError::Unavailable("timed out".to_owned()))
        );
    }

    #[test]
    fn http_answers_plain_and_chunked() {
        let plain = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{\"a\":1}";
        assert_eq!(parse_http_response(plain), Ok((200, "{\"a\":1}".to_owned())));
        let chunked =
            b"HTTP/1.1 403 Forbidden\r\nTransfer-Encoding: chunked\r\n\r\n4\r\n{\"a\"\r\n3;x=y\r\n:1}\r\n0\r\n\r\n";
        assert_eq!(parse_http_response(chunked), Ok((403, "{\"a\":1}".to_owned())));
        assert!(parse_http_response(b"garbage").is_err());
        assert!(parse_http_response(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n").is_err());
    }

    #[test]
    fn requests_carry_the_body_length_and_close() {
        let req = HttpsRequest {
            method: "POST",
            host: "discord.com",
            path: "/x".to_owned(),
            headers: vec![("Content-Type", "text/plain".to_owned())],
            body: Some("hi".to_owned()),
        };
        let text = request_bytes(&req);
        assert!(text.starts_with("POST /x HTTP/1.1\r\nHost: discord.com\r\n"));
        assert!(text.contains("Connection: close\r\n"));
        assert!(text.ends_with("Content-Type: text/plain\r\nContent-Length: 2\r\n\r\nhi"));
    }

    #[test]
    fn key_and_id_shapes() {
        assert!(is_steam_web_api_key("0123456789abcdef0123456789ABCDEF"));
        assert!(!is_steam_web_api_key("YOUR_STEAM_WEB_API_KEY"));
        assert!(!is_steam_web_api_key(""));
        assert!(is_discord_snowflake("123456789012345678"));
        assert!(!is_discord_snowflake("1234"));
        assert!(!is_discord_snowflake("12345678901234567x"));
    }
}
