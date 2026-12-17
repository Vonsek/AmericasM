//! `doctor`: offline server-directory health checks built on `americasm-resources` APIs.

use std::fs;
use std::path::Path;

use americasm_resources::{
    MAX_FXMANIFEST_BYTES, MAX_RESOURCE_TOML_BYTES, ResourceCatalog, convert_fxmanifest_dir,
    parse_fxmanifest, validate_resource_name,
};

const MAX_GLOB_DOUBLE_STARS: usize = 4;
const MAX_WALK_DEPTH: usize = 32;
const FX_NAMES: [&str; 2] = ["fxmanifest.lua", "__resource.lua"];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Severity {
    Warn,
    Error,
}

#[derive(Debug)]
pub struct Finding {
    pub severity: Severity,
    pub path: String,
    pub message: String,
}

impl std::fmt::Display for Finding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self.severity {
            Severity::Warn => "WARN",
            Severity::Error => "ERROR",
        };
        write!(f, "{s} {}: {}", self.path, self.message)
    }
}

pub fn has_errors(findings: &[Finding]) -> bool {
    findings.iter().any(|f| f.severity == Severity::Error)
}

fn is_category(name: &str) -> bool {
    name.starts_with('[') && name.ends_with(']')
}

fn collect_dirs(dir: &Path, depth: usize, out: &mut Vec<(std::path::PathBuf, String)>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    let mut v: Vec<_> = rd.flatten().collect();
    v.sort_by_key(|e| e.file_name());
    for e in v {
        let Ok(m) = fs::symlink_metadata(e.path()) else {
            continue;
        };
        if m.file_type().is_symlink() || !m.is_dir() {
            continue;
        }
        let name = e.file_name().to_string_lossy().into_owned();
        if is_category(&name) {
            if depth < 4 {
                collect_dirs(&e.path(), depth + 1, out);
            }
        } else {
            out.push((e.path(), name));
        }
    }
}

fn find_symlinks(dir: &Path, depth: usize, out: &mut Vec<String>) {
    if depth > MAX_WALK_DEPTH {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let Ok(m) = fs::symlink_metadata(e.path()) else {
            continue;
        };
        if m.file_type().is_symlink() {
            out.push(e.path().display().to_string());
        } else if m.is_dir() {
            find_symlinks(&e.path(), depth + 1, out);
        }
    }
}

/// Quoted string literals of a Lua-ish manifest that contain more than the allowed `**` segments.
fn pathological_globs(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for q in ['"', '\''] {
        for (i, lit) in text.split(q).enumerate() {
            if i % 2 == 1 && lit.matches("**").count() > MAX_GLOB_DOUBLE_STARS {
                out.push(lit.to_owned());
            }
        }
    }
    out
}

pub fn run_doctor(server_dir: &Path) -> Vec<Finding> {
    let mut out = Vec::new();
    let mut add = |severity, path: &Path, message: String| {
        out.push(Finding {
            severity,
            path: path.display().to_string(),
            message,
        });
    };
    let root = if server_dir.join("resources").is_dir() {
        server_dir.join("resources")
    } else {
        server_dir.to_path_buf()
    };
    if !root.is_dir() {
        add(Severity::Error, &root, "not a directory".into());
        return out;
    }

    let mut dirs = Vec::new();
    collect_dirs(&root, 0, &mut dirs);
    for (path, name) in &dirs {
        if let Err(e) = validate_resource_name(name) {
            add(
                Severity::Error,
                path,
                format!("invalid resource folder name: {e}"),
            );
        }
        let mut syms = Vec::new();
        find_symlinks(path, 0, &mut syms);
        for s in syms {
            add(
                Severity::Error,
                Path::new(&s),
                "symlink inside resource folder".into(),
            );
        }
        let toml = path.join("resource.toml");
        if let Ok(m) = fs::metadata(&toml)
            && m.len() > MAX_RESOURCE_TOML_BYTES
        {
            add(
                Severity::Error,
                &toml,
                format!("manifest larger than {MAX_RESOURCE_TOML_BYTES} bytes"),
            );
        }
        for n in FX_NAMES {
            let fx = path.join(n);
            let Ok(m) = fs::metadata(&fx) else { continue };
            if m.len() > MAX_FXMANIFEST_BYTES as u64 {
                add(
                    Severity::Error,
                    &fx,
                    format!("manifest larger than {MAX_FXMANIFEST_BYTES} bytes"),
                );
                continue;
            }
            let Ok(text) = fs::read_to_string(&fx) else {
                continue;
            };
            for g in pathological_globs(&text) {
                add(
                    Severity::Error,
                    &fx,
                    format!("pathological glob (> {MAX_GLOB_DOUBLE_STARS} '**'): {g}"),
                );
            }
            if let Err(e) = parse_fxmanifest(&text) {
                add(Severity::Error, &fx, format!("fxmanifest parse error: {e}"));
            } else if let Ok(conv) = convert_fxmanifest_dir(path, name) {
                // Per-file data_file results (entries parsed, applied or not and why).
                for note in conv.notes.iter().filter(|n| n.contains("data_file")) {
                    add(Severity::Warn, &fx, note.clone());
                }
            }
        }
    }

    // Duplicate names / bad manifests come from the catalog scan; fxmanifest import is off so the
    // doctor never writes generated resource.toml files.
    let mut cat = ResourceCatalog::new(&root);
    cat.set_import_fxmanifest(false);
    let (_, errors) = cat.refresh();
    for (dir, e) in errors {
        add(Severity::Error, &root.join(dir), e.to_string());
    }
    let names: Vec<String> = cat.discovered().keys().cloned().collect();
    for n in &names {
        if let Err(e) = cat.resolve_order(std::slice::from_ref(n)) {
            add(
                Severity::Error,
                &cat.discovered()[n].root_dir,
                format!("dependency problem: {e}"),
            );
        }
    }
    out
}

/// Outcome severity for one line of `americasm-cli doctor` output.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CheckStatus {
    Ok,
    Warn,
    Fail,
}

/// One single-line diagnostic produced by [`run_server_doctor`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DoctorCheck {
    pub status: CheckStatus,
    pub name: String,
    pub detail: String,
    pub fix: Option<String>,
}

fn one_line(s: &str) -> String {
    s.replace(['\r', '\n'], " ").trim().to_owned()
}

impl std::fmt::Display for DoctorCheck {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let tag = match self.status {
            CheckStatus::Ok => "OK  ",
            CheckStatus::Warn => "WARN",
            CheckStatus::Fail => "FAIL",
        };
        let detail = one_line(&self.detail);
        match &self.fix {
            Some(fix) if !fix.trim().is_empty() => {
                write!(f, "{tag} {}: {detail} -- Fix: {}", self.name, one_line(fix))?;
            }
            _ => write!(f, "{tag} {}: {detail}", self.name)?,
        }
        if let Some(code) = self.code() {
            write!(
                f,
                " [{}: {}]",
                code.code,
                crate::friendly_errors::doc_url(code.code)
            )?;
        }
        Ok(())
    }
}

impl DoctorCheck {
    /// The server error code (`AM-101` ...) for a failed or warning check, when it is a known
    /// problem. The same codes appear in the server window and the control panel.
    pub fn code(&self) -> Option<&'static crate::friendly_errors::FriendlyError> {
        if self.status == CheckStatus::Ok {
            return None;
        }
        crate::friendly_errors::classify(&self.detail)
    }
}

/// Returns `true` if any check in `checks` reported [`CheckStatus::Fail`].
pub fn checks_have_failures(checks: &[DoctorCheck]) -> bool {
    checks.iter().any(|c| c.status == CheckStatus::Fail)
}

/// Machine-readable check list for CI (`doctor --json`).
pub fn checks_to_json(checks: &[DoctorCheck]) -> String {
    use crate::stress::json_escape as esc;
    let items: Vec<String> = checks
        .iter()
        .map(|c| {
            let status = match c.status {
                CheckStatus::Ok => "ok",
                CheckStatus::Warn => "warn",
                CheckStatus::Fail => "fail",
            };
            let fix = c
                .fix
                .as_ref()
                .map_or("null".to_owned(), |f| format!("\"{}\"", esc(f)));
            let code = c
                .code()
                .map_or("null".to_owned(), |e| format!("\"{}\"", e.code));
            format!(
                "{{\"status\":\"{status}\",\"name\":\"{}\",\"detail\":\"{}\",\"fix\":{fix},\"code\":{code}}}",
                esc(&c.name),
                esc(&c.detail)
            )
        })
        .collect();
    format!(
        "{{\"ok\":{},\"checks\":[{}]}}",
        !checks_have_failures(checks),
        items.join(",")
    )
}

#[derive(Default)]
struct ParsedServerConfig {
    bind: Option<String>,
    asset_http_bind: Option<Option<String>>,
    resources_dir: Option<String>,
    enabled_resources: Option<Vec<String>>,
    disabled_resources: Vec<String>,
    database_url: Option<String>,
    db_path: Option<String>,
}

fn strip_toml_comment(s: &str) -> &str {
    let mut in_quotes = false;
    for (idx, ch) in s.char_indices() {
        match ch {
            '"' => in_quotes = !in_quotes,
            '#' if !in_quotes => return &s[..idx],
            _ => {}
        }
    }
    s
}

fn unquote_str(s: &str) -> &str {
    s.strip_prefix('"')
        .and_then(|inner| inner.strip_suffix('"'))
        .or_else(|| {
            s.strip_prefix('\'')
                .and_then(|inner| inner.strip_suffix('\''))
        })
        .unwrap_or(s)
}

fn has_close_bracket(s: &str) -> bool {
    let mut in_double = false;
    let mut in_single = false;
    for ch in s.chars() {
        match ch {
            '"' if !in_single => in_double = !in_double,
            '\'' if !in_double => in_single = !in_single,
            ']' if !in_double && !in_single => return true,
            _ => {}
        }
    }
    false
}

fn parse_toml_list(val: &str) -> Vec<String> {
    let inner = val
        .trim()
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(val.trim());
    inner
        .split(',')
        .map(|s| unquote_str(s.trim()).trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect()
}

fn parse_server_toml_lite(text: &str) -> Result<ParsedServerConfig, String> {
    let mut cfg = ParsedServerConfig::default();
    let mut pending: Option<(String, String)> = None;
    let mut section = String::new();

    for (idx, raw) in text.trim_start_matches('\u{FEFF}').lines().enumerate() {
        let line_no = idx + 1;
        let cleaned = strip_toml_comment(raw).trim();
        if let Some((key, mut acc)) = pending.take() {
            if !cleaned.is_empty() {
                acc.push(' ');
                acc.push_str(cleaned);
            }
            if has_close_bracket(&acc) {
                apply_parsed_kv(&mut cfg, &section, &key, &acc);
            } else {
                pending = Some((key, acc));
            }
            continue;
        }
        if cleaned.is_empty() || cleaned.starts_with(';') {
            continue;
        }
        if let Some(rest) = cleaned.strip_prefix('[') {
            let Some(header) = rest.strip_suffix(']') else {
                return Err(format!(
                    "line {line_no}: malformed section header '{cleaned}'"
                ));
            };
            section = header.trim().to_ascii_lowercase();
            continue;
        }
        let Some((k, v)) = cleaned.split_once('=') else {
            return Err(format!(
                "line {line_no}: expected 'key = value' near '{cleaned}'"
            ));
        };
        let key = k.trim().to_ascii_lowercase();
        let val = v.trim();
        if val.starts_with('[') && !has_close_bracket(val) {
            pending = Some((key, val.to_owned()));
        } else {
            apply_parsed_kv(&mut cfg, &section, &key, val);
        }
    }
    if let Some((key, _)) = pending {
        return Err(format!("unterminated list '[' for '{key}'"));
    }
    Ok(cfg)
}

fn apply_parsed_kv(cfg: &mut ParsedServerConfig, section: &str, key: &str, val: &str) {
    if matches!(
        section,
        "convars" | "replicated_convars" | "server_info_convars" | "shop_zones" | "loading_screen"
    ) {
        return;
    }
    let unq = unquote_str(val).trim();
    match key {
        "bind" if !unq.is_empty() => cfg.bind = Some(unq.to_owned()),
        "asset_http_bind" | "sv_asset_http_bind" => {
            if unq.is_empty()
                || unq.eq_ignore_ascii_case("off")
                || unq.eq_ignore_ascii_case("disabled")
            {
                cfg.asset_http_bind = Some(None);
            } else {
                cfg.asset_http_bind = Some(Some(unq.to_owned()));
            }
        }
        "resources_dir" if !unq.is_empty() => cfg.resources_dir = Some(unq.to_owned()),
        "enabled_resources" => cfg.enabled_resources = Some(parse_toml_list(val)),
        "disabled_resources" => cfg.disabled_resources = parse_toml_list(val),
        "database_url" | "sv_database_url" => {
            if unq.is_empty()
                || unq.eq_ignore_ascii_case("off")
                || unq.eq_ignore_ascii_case("disabled")
            {
                cfg.database_url = None;
            } else {
                cfg.database_url = Some(unq.to_owned());
            }
        }
        "db_path" | "db_file" if !unq.is_empty() => cfg.db_path = Some(unq.to_owned()),
        _ => {}
    }
}

fn parse_port(bind: &str, fallback: u16) -> u16 {
    let trimmed = bind.trim();
    if let Ok(addr) = trimmed.parse::<std::net::SocketAddr>() {
        return addr.port();
    }
    trimmed
        .rsplit_once(':')
        .and_then(|(_, p)| p.parse::<u16>().ok())
        .filter(|&p| p > 0)
        .unwrap_or(fallback)
}

/// The product, and its default port, for a server database URL.
fn server_database(url: &str) -> Option<(&'static str, u16, &str)> {
    let (scheme, rest) = url.split_once("://")?;
    match scheme.to_ascii_lowercase().as_str() {
        "postgres" | "postgresql" => Some(("PostgreSQL", 5432, rest)),
        "mysql" => Some(("MySQL", 3306, rest)),
        "mariadb" => Some(("MariaDB", 3306, rest)),
        _ => None,
    }
}

fn parse_server_host_port(url: &str) -> Result<(&'static str, String, u16), String> {
    let (product, default_port, rest) = server_database(url)
        .ok_or_else(|| "expected a postgres://, mysql:// or mariadb:// URL".to_owned())?;
    let authority_and_path = rest.split('?').next().unwrap_or(rest);
    let authority = authority_and_path
        .split('/')
        .next()
        .unwrap_or(authority_and_path);
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, hp)| hp);
    if host_port.is_empty() {
        return Err("missing host in database_url".to_owned());
    }
    if let Some(bracketed) = host_port.strip_prefix('[') {
        let Some((host, after)) = bracketed.split_once(']') else {
            return Err("invalid IPv6 host in database_url".to_owned());
        };
        let port = if let Some(p) = after.strip_prefix(':') {
            p.parse::<u16>()
                .map_err(|_| "invalid port in database_url".to_owned())?
        } else {
            default_port
        };
        return Ok((product, host.to_owned(), port));
    }
    if let Some((host, p)) = host_port.rsplit_once(':') {
        let port = p
            .parse::<u16>()
            .map_err(|_| "invalid port in database_url".to_owned())?;
        if host.is_empty() {
            return Err("missing host in database_url".to_owned());
        }
        Ok((product, host.to_owned(), port))
    } else {
        Ok((product, host_port.to_owned(), default_port))
    }
}

fn check_database(server_dir: &Path, cfg: &ParsedServerConfig) -> DoctorCheck {
    let env_url = std::env::var("AMERICASM_DATABASE_URL")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let effective_url = cfg.database_url.as_deref().or(env_url.as_deref());

    if let Some(raw_url) = effective_url {
        let trimmed = raw_url.trim();
        if server_database(trimmed).is_some() {
            let (product, host, port) = match parse_server_host_port(trimmed) {
                Ok(hp) => hp,
                Err(reason) => {
                    return DoctorCheck {
                        status: CheckStatus::Fail,
                        name: "database".to_owned(),
                        detail: format!("invalid database_url ({reason})"),
                        fix: Some(
                            "Set database_url = \"postgres://user:pass@host:5432/db\" (or mysql:// / mariadb:// with port 3306) under [server] in server.toml or remove it to use local SQLite.".to_owned(),
                        ),
                    };
                }
            };
            let target = format!("{host}:{port}");
            let addrs: Vec<std::net::SocketAddr> = match std::net::ToSocketAddrs::to_socket_addrs(
                target.as_str(),
            ) {
                Ok(iter) => iter.collect(),
                Err(err) => {
                    return DoctorCheck {
                        status: CheckStatus::Fail,
                        name: "database".to_owned(),
                        detail: format!("cannot resolve {product} host '{target}' ({err})"),
                        fix: Some(
                            "Check the host in 'database_url' under [server] in server.toml (or AMERICASM_DATABASE_URL), or remove it to use local SQLite.".to_owned(),
                        ),
                    };
                }
            };
            let timeout = std::time::Duration::from_secs(2);
            let mut last_err = None;
            for addr in addrs {
                match std::net::TcpStream::connect_timeout(&addr, timeout) {
                    Ok(_) => {
                        return DoctorCheck {
                            status: CheckStatus::Ok,
                            name: "database".to_owned(),
                            detail: format!("{product} endpoint {target} is reachable"),
                            fix: None,
                        };
                    }
                    Err(e) => last_err = Some(e),
                }
            }
            let detail = match last_err {
                Some(e) => format!("cannot reach {product} at {target} ({e})"),
                None => format!("no addresses resolved for {product} host '{target}'"),
            };
            return DoctorCheck {
                status: CheckStatus::Fail,
                name: "database".to_owned(),
                detail,
                fix: Some(format!(
                    "Start {product} and verify 'database_url' under [server] in server.toml (or AMERICASM_DATABASE_URL), or remove it to use local SQLite."
                )),
            };
        }
        if let Some(rest) = trimmed.strip_prefix("sqlite://") {
            if rest == ":memory:" {
                return DoctorCheck {
                    status: CheckStatus::Ok,
                    name: "database".to_owned(),
                    detail: "SQLite in-memory database configured".to_owned(),
                    fix: None,
                };
            }
            let p = Path::new(rest);
            let full = if p.is_absolute() {
                p.to_path_buf()
            } else {
                server_dir.join(p)
            };
            let parent_ok = full.parent().is_none_or(Path::is_dir);
            return if parent_ok {
                DoctorCheck {
                    status: CheckStatus::Ok,
                    name: "database".to_owned(),
                    detail: format!("SQLite path '{}' is accessible", full.display()),
                    fix: None,
                }
            } else {
                DoctorCheck {
                    status: CheckStatus::Fail,
                    name: "database".to_owned(),
                    detail: format!(
                        "SQLite parent directory for '{}' does not exist",
                        full.display()
                    ),
                    fix: Some(
                        "Create the parent directory or update 'database_url' in server.toml."
                            .to_owned(),
                    ),
                }
            };
        }
        return DoctorCheck {
            status: CheckStatus::Fail,
            name: "database".to_owned(),
            detail: "unsupported database_url scheme (expected postgres://, postgresql://, mysql://, mariadb:// or sqlite://)".to_owned(),
            fix: Some(
                "Fix 'database_url' under [server] in server.toml or remove it to use local SQLite."
                    .to_owned(),
            ),
        };
    }

    let db_name = cfg.db_path.as_deref().unwrap_or("americasm.db");
    let db_full = server_dir.join(db_name);
    DoctorCheck {
        status: CheckStatus::Ok,
        name: "database".to_owned(),
        detail: format!(
            "local SQLite ({}) ready; no external database_url configured",
            db_full.display()
        ),
        fix: None,
    }
}

/// Builds the firewall check line for the given ports (Windows provides a PowerShell rule hint).
pub fn firewall_check(udp_port: u16, asset_port: Option<u16>, is_windows: bool) -> DoctorCheck {
    if is_windows {
        let ports_desc = match asset_port {
            Some(tcp) => format!("UDP {udp_port} (gameplay) and TCP {tcp} (assets)"),
            None => format!("UDP {udp_port} (gameplay)"),
        };
        let fix = match asset_port {
            Some(tcp) => format!(
                "For remote players, run in elevated PowerShell: New-NetFirewallRule -DisplayName \"AmericasM UDP\" -Direction Inbound -Protocol UDP -LocalPort {udp_port} -Action Allow; New-NetFirewallRule -DisplayName \"AmericasM Assets\" -Direction Inbound -Protocol TCP -LocalPort {tcp} -Action Allow"
            ),
            None => format!(
                "For remote players, run in elevated PowerShell: New-NetFirewallRule -DisplayName \"AmericasM UDP\" -Direction Inbound -Protocol UDP -LocalPort {udp_port} -Action Allow"
            ),
        };
        DoctorCheck {
            status: CheckStatus::Warn,
            name: "firewall".to_owned(),
            detail: format!("Windows Firewall hint: allow inbound {ports_desc}"),
            fix: Some(fix),
        }
    } else {
        let ports_desc = match asset_port {
            Some(tcp) => format!("UDP {udp_port} + TCP {tcp}"),
            None => format!("UDP {udp_port}"),
        };
        DoctorCheck {
            status: CheckStatus::Ok,
            name: "firewall".to_owned(),
            detail: format!("ensure inbound {ports_desc} is open for remote players"),
            fix: None,
        }
    }
}

/// Runs comprehensive one-line-per-check server setup diagnostics for `americasm-cli doctor`:
/// config, UDP port availability, `resources/` presence, listed resource validation, database
/// reachability when configured, and a Windows firewall rule hint.
pub fn run_server_doctor(server_dir: &Path) -> Vec<DoctorCheck> {
    let mut checks = Vec::new();
    if !server_dir.is_dir() {
        checks.push(DoctorCheck {
            status: CheckStatus::Fail,
            name: "server-dir".to_owned(),
            detail: format!("'{}' is not a directory", server_dir.display()),
            fix: Some("Pass the path to your AmericasM server folder.".to_owned()),
        });
        return checks;
    }

    let toml_path = server_dir.join("server.toml");
    let cfg_path = server_dir.join("server.cfg");
    let mut parsed = ParsedServerConfig::default();

    if toml_path.is_file() {
        match fs::read_to_string(&toml_path) {
            Ok(text) => match parse_server_toml_lite(&text) {
                Ok(p) => {
                    parsed = p;
                    checks.push(DoctorCheck {
                        status: CheckStatus::Ok,
                        name: "config".to_owned(),
                        detail: format!("loaded '{}'", toml_path.display()),
                        fix: None,
                    });
                }
                Err(err) => {
                    checks.push(DoctorCheck {
                        status: CheckStatus::Fail,
                        name: "config".to_owned(),
                        detail: format!("invalid server.toml ({err})"),
                        fix: Some(format!(
                            "Fix the syntax error in '{}'.",
                            toml_path.display()
                        )),
                    });
                }
            },
            Err(err) => {
                checks.push(DoctorCheck {
                    status: CheckStatus::Fail,
                    name: "config".to_owned(),
                    detail: format!("cannot read '{}': {err}", toml_path.display()),
                    fix: Some("Check file permissions on server.toml.".to_owned()),
                });
            }
        }
    } else if cfg_path.is_file() {
        checks.push(DoctorCheck {
            status: CheckStatus::Ok,
            name: "config".to_owned(),
            detail: format!("loaded '{}'", cfg_path.display()),
            fix: None,
        });
    } else {
        checks.push(DoctorCheck {
            status: CheckStatus::Warn,
            name: "config".to_owned(),
            detail: format!("no server.cfg or server.toml found in '{}'", server_dir.display()),
            fix: Some(
                "Run americasm-server once to create server.cfg, or 'americasm-cli init --template freeroam' for a server.toml."
                    .to_owned(),
            ),
        });
    }

    // A server already running in this folder answers on its control panel port: its own
    // checks (players, server list, port test, backups) join the report.
    let live = live_health(server_dir);

    // 1. UDP port free check
    let bind_addr = parsed
        .bind
        .clone()
        .unwrap_or_else(|| "0.0.0.0:30120".to_owned());
    let udp_port = parse_port(&bind_addr, 30120);
    match std::net::UdpSocket::bind(&bind_addr) {
        Ok(sock) => {
            drop(sock);
            checks.push(DoctorCheck {
                status: CheckStatus::Ok,
                name: "udp-port".to_owned(),
                detail: format!("UDP port {udp_port} ({bind_addr}) is free"),
                fix: None,
            });
        }
        Err(err) if err.kind() == std::io::ErrorKind::AddrInUse && live.is_some() => {
            checks.push(DoctorCheck {
                status: CheckStatus::Ok,
                name: "udp-port".to_owned(),
                detail: format!("UDP port {udp_port} is used by your running server ({err})"),
                fix: None,
            });
        }
        Err(err) if err.kind() == std::io::ErrorKind::AddrInUse => {
            checks.push(DoctorCheck {
                status: CheckStatus::Fail,
                name: "udp-port".to_owned(),
                detail: format!("UDP port {udp_port} ({bind_addr}) is already in use"),
                fix: Some(format!(
                    "Stop the program using UDP port {udp_port} or change 'bind' under [server] in server.toml."
                )),
            });
        }
        Err(err) => {
            checks.push(DoctorCheck {
                status: CheckStatus::Fail,
                name: "udp-port".to_owned(),
                detail: format!("cannot bind UDP {bind_addr} ({err})"),
                fix: Some("Check 'bind' under [server] in server.toml.".to_owned()),
            });
        }
    }

    // 2. Resources folder present check
    let explicit_empty_resources = parsed.enabled_resources.as_ref().is_some_and(Vec::is_empty);
    let res_root = match parsed.resources_dir.as_deref() {
        Some(rel) => {
            let p = Path::new(rel);
            if p.is_absolute() {
                p.to_path_buf()
            } else {
                server_dir.join(p)
            }
        }
        None => {
            let sub = server_dir.join("resources");
            if sub.is_dir() || toml_path.is_file() || cfg_path.is_file() {
                sub
            } else {
                server_dir.to_path_buf()
            }
        }
    };

    if !res_root.is_dir() {
        if explicit_empty_resources {
            checks.push(DoctorCheck {
                status: CheckStatus::Ok,
                name: "resources-dir".to_owned(),
                detail: "no resources configured (enabled_resources = [])".to_owned(),
                fix: None,
            });
            checks.push(DoctorCheck {
                status: CheckStatus::Ok,
                name: "resources".to_owned(),
                detail: "0 listed resources to validate".to_owned(),
                fix: None,
            });
        } else {
            checks.push(DoctorCheck {
                status: CheckStatus::Fail,
                name: "resources-dir".to_owned(),
                detail: format!("resources folder '{}' was not found", res_root.display()),
                fix: Some(format!(
                    "Copy the bundled 'resources/' folder into '{}', or set 'resources_dir' under [resources] in server.toml.",
                    server_dir.display()
                )),
            });
            checks.push(DoctorCheck {
                status: CheckStatus::Fail,
                name: "resources".to_owned(),
                detail: "cannot validate resources because resources folder is missing".to_owned(),
                fix: Some(
                    "Add the 'resources/' folder and re-run 'americasm-cli doctor'.".to_owned(),
                ),
            });
        }
    } else {
        let mut cat = ResourceCatalog::new(&res_root);
        cat.set_import_fxmanifest(false);
        let (discovered_count, _) = cat.refresh();
        checks.push(DoctorCheck {
            status: CheckStatus::Ok,
            name: "resources-dir".to_owned(),
            detail: format!(
                "found '{}' ({discovered_count} resource(s) discovered)",
                res_root.display()
            ),
            fix: None,
        });

        // 3. Validate structural health + every listed resource
        let mut resource_failures = 0usize;
        if let Some(listed) = parsed.enabled_resources.as_ref() {
            let active: Vec<&String> = listed
                .iter()
                .filter(|r| !parsed.disabled_resources.contains(r))
                .collect();
            for res_name in &active {
                match cat.discovered().get(*res_name) {
                    None => {
                        resource_failures += 1;
                        checks.push(DoctorCheck {
                            status: CheckStatus::Fail,
                            name: format!("resource:{res_name}"),
                            detail: format!(
                                "listed in server.toml but not found in '{}'",
                                res_root.display()
                            ),
                            fix: Some(format!(
                                "Copy '{res_name}' into '{}' or remove \"{res_name}\" from 'enabled_resources' in server.toml.",
                                res_root.display()
                            )),
                        });
                    }
                    Some(entry) => {
                        if let Err(dep_err) = cat.resolve_order(std::slice::from_ref(*res_name)) {
                            resource_failures += 1;
                            checks.push(DoctorCheck {
                                status: CheckStatus::Fail,
                                name: format!("resource:{res_name}"),
                                detail: format!("dependency problem ({dep_err})"),
                                fix: Some(format!(
                                    "Ensure all dependencies of '{res_name}' exist in '{}'.",
                                    res_root.display()
                                )),
                            });
                        } else if entry.root_dir.join("resource.toml").is_file() {
                            match crate::validate::validate_path(&entry.root_dir, Some(&res_root)) {
                                Ok(report) if report.is_ok() => {}
                                Ok(report) => {
                                    resource_failures += 1;
                                    let first = report
                                        .errors
                                        .first()
                                        .cloned()
                                        .unwrap_or_else(|| "validation failed".to_owned());
                                    checks.push(DoctorCheck {
                                        status: CheckStatus::Fail,
                                        name: format!("resource:{res_name}"),
                                        detail: format!("validation error: {first}"),
                                        fix: Some(format!(
                                            "Run 'americasm-cli validate \"{}\"' and fix the reported issue.",
                                            entry.root_dir.display()
                                        )),
                                    });
                                }
                                Err(err) => {
                                    resource_failures += 1;
                                    checks.push(DoctorCheck {
                                        status: CheckStatus::Fail,
                                        name: format!("resource:{res_name}"),
                                        detail: format!("validation error: {err}"),
                                        fix: Some(format!(
                                            "Inspect '{}' and fix resource.toml.",
                                            entry.root_dir.display()
                                        )),
                                    });
                                }
                            }
                        }
                    }
                }
            }
            if resource_failures == 0 {
                checks.push(DoctorCheck {
                    status: CheckStatus::Ok,
                    name: "resources".to_owned(),
                    detail: format!("all {} listed resource(s) validated cleanly", active.len()),
                    fix: None,
                });
            }
        } else {
            let findings = run_doctor(&res_root);
            for f in &findings {
                let status = match f.severity {
                    Severity::Warn => CheckStatus::Warn,
                    Severity::Error => CheckStatus::Fail,
                };
                checks.push(DoctorCheck {
                    status,
                    name: "resources".to_owned(),
                    detail: format!("{}: {}", f.path, f.message),
                    fix: Some(format!("Fix the issue under '{}'.", f.path)),
                });
            }
            if findings.is_empty() {
                checks.push(DoctorCheck {
                    status: CheckStatus::Ok,
                    name: "resources".to_owned(),
                    detail: format!("{discovered_count} discovered resource(s) validated cleanly"),
                    fix: None,
                });
            }
        }
    }

    // 4. Database reachability check (when configured)
    checks.push(check_database(server_dir, &parsed));

    // 5. Firewall rule hint (Windows PowerShell hint on Windows)
    let asset_port = match &parsed.asset_http_bind {
        Some(None) => None,
        Some(Some(addr)) => Some(parse_port(addr, udp_port.saturating_add(2))),
        None => Some(udp_port.saturating_add(2)),
    };
    checks.push(firewall_check(udp_port, asset_port, cfg!(windows)));

    // 6. What the running server says about itself
    match live {
        Some(body) => checks.extend(health_checks(&body)),
        None => checks.push(DoctorCheck {
            status: CheckStatus::Ok,
            name: "running-server".to_owned(),
            detail: "no server is running in this folder; start it for the live checks (server list, can players reach you, backups)".to_owned(),
            fix: None,
        }),
    }

    checks
}

/// The control panel address of the server in `server_dir` (`web_panel_bind`, default
/// `127.0.0.1:40120`), only when it is on this PC.
fn panel_addr(server_dir: &Path) -> Option<std::net::SocketAddr> {
    let (text, toml) = match fs::read_to_string(server_dir.join("server.toml")) {
        Ok(t) => (t, true),
        Err(_) => (
            fs::read_to_string(server_dir.join("server.cfg")).ok()?,
            false,
        ),
    };
    let mut port = 40120u16;
    for line in text.lines() {
        let line = line.trim();
        let (key, value) = if toml {
            match line.split_once('=') {
                Some((k, v)) => (k.trim(), v),
                None => continue,
            }
        } else {
            let line = line.strip_prefix("set ").unwrap_or(line);
            match line.split_once(char::is_whitespace) {
                Some((k, v)) => (k.trim(), v),
                None => continue,
            }
        };
        if key != "web_panel_bind" {
            continue;
        }
        let value = value
            .split('#')
            .next()
            .unwrap_or("")
            .trim()
            .trim_matches('"');
        if value.is_empty() || value.eq_ignore_ascii_case("off") {
            return None;
        }
        port = value.rsplit(':').next()?.parse().ok()?;
    }
    Some(std::net::SocketAddr::from(([127, 0, 0, 1], port)))
}

/// `GET /v1/health` from the server running in `server_dir`, as the holder of its
/// `admin_token.txt`. `None` when no server answers.
fn live_health(server_dir: &Path) -> Option<String> {
    use std::io::{Read as _, Write as _};
    let addr = panel_addr(server_dir)?;
    let token = fs::read_to_string(server_dir.join("admin_token.txt")).ok()?;
    let mut stream =
        std::net::TcpStream::connect_timeout(&addr, std::time::Duration::from_millis(400)).ok()?;
    stream
        .set_read_timeout(Some(std::time::Duration::from_millis(2000)))
        .ok()?;
    write!(
        stream,
        "GET /v1/health HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {}\r\nConnection: close\r\n\r\n",
        token.trim()
    )
    .ok()?;
    let mut buf = Vec::new();
    stream.take(256 * 1024).read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf);
    let code: u16 = text.split_whitespace().nth(1)?.parse().ok()?;
    let body = text.split_once("\r\n\r\n")?.1;
    (code == 200 && body.contains("\"lines\"")).then(|| body.to_owned())
}

/// The JSON string that starts at `s[0] == '"'`: its text and the bytes it took.
fn json_string(s: &str) -> Option<(String, usize)> {
    let mut out = String::new();
    let mut chars = s.char_indices();
    if chars.next()?.1 != '"' {
        return None;
    }
    while let Some((i, c)) = chars.next() {
        match c {
            '"' => return Some((out, i + 1)),
            '\\' => match chars.next()?.1 {
                'n' | 'r' | 't' => out.push(' '),
                'u' => {
                    let hex: String = (0..4)
                        .filter_map(|_| chars.next().map(|(_, h)| h))
                        .collect();
                    out.push(
                        u32::from_str_radix(&hex, 16)
                            .ok()
                            .and_then(char::from_u32)
                            .unwrap_or('?'),
                    );
                }
                other => out.push(other),
            },
            c => out.push(c),
        }
    }
    None
}

/// The value of `"key":` in one flat JSON object: a string, or `None` for null/missing.
fn json_field(obj: &str, key: &str) -> Option<String> {
    let at = obj.find(&format!("\"{key}\":"))? + key.len() + 3;
    json_string(obj[at..].trim_start()).map(|(v, _)| v)
}

/// Turns the server's health answer into doctor lines (`live:<key>`).
fn health_checks(body: &str) -> Vec<DoctorCheck> {
    let mut out = Vec::new();
    let Some(start) = body.find("\"lines\":[") else {
        return out;
    };
    let mut rest = &body[start + 9..];
    while let Some(open) = rest.find('{') {
        // Walk to the matching '}' skipping strings (titles can hold braces).
        let obj_start = open;
        let mut i = open + 1;
        let bytes = rest.as_bytes();
        while i < bytes.len() && bytes[i] != b'}' {
            if bytes[i] == b'"' {
                match json_string(&rest[i..]) {
                    Some((_, used)) => i += used,
                    None => return out,
                }
            } else {
                i += 1;
            }
        }
        if i >= bytes.len() {
            break;
        }
        let obj = &rest[obj_start..=i];
        let status = match json_field(obj, "level").as_deref() {
            Some("ok") => CheckStatus::Ok,
            Some("bad") => CheckStatus::Fail,
            _ => CheckStatus::Warn,
        };
        out.push(DoctorCheck {
            status,
            name: format!("live:{}", json_field(obj, "key").unwrap_or_default()),
            detail: json_field(obj, "title").unwrap_or_default(),
            fix: json_field(obj, "fix"),
        });
        rest = &rest[i + 1..];
    }
    out
}

#[cfg(test)]
mod live_tests {
    use super::*;

    #[test]
    fn health_answer_becomes_doctor_lines() {
        let body = r#"{"overall":"bad","lines":[{"key":"players","level":"ok","title":"3 of 64 players {busy}","fix":null},{"key":"listing","level":"bad","title":"The server list said \"rejected\"","fix":"Check the key \u00e9"},{"key":"reach","level":"unknown","title":"Not tested yet","fix":"Press Test"}]}"#;
        let lines = health_checks(body);
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0].status, CheckStatus::Ok);
        assert_eq!(lines[0].name, "live:players");
        assert_eq!(lines[0].detail, "3 of 64 players {busy}");
        assert_eq!(lines[0].fix, None);
        assert_eq!(lines[1].status, CheckStatus::Fail);
        assert_eq!(lines[1].detail, "The server list said \"rejected\"");
        assert_eq!(lines[1].fix.as_deref(), Some("Check the key \u{e9}"));
        assert_eq!(lines[2].status, CheckStatus::Warn);
    }

    #[test]
    fn panel_address_comes_from_the_config() {
        let dir = std::env::temp_dir().join(format!("am-doctor-panel-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("server.cfg"),
            "sv_hostname \"x\"\nset web_panel_bind \"127.0.0.1:40200\"\n",
        )
        .unwrap();
        assert_eq!(panel_addr(&dir).unwrap().port(), 40200);
        fs::write(dir.join("server.cfg"), "web_panel_bind off\n").unwrap();
        assert!(panel_addr(&dir).is_none());
        fs::write(dir.join("server.cfg"), "sv_hostname \"x\"\n").unwrap();
        assert_eq!(panel_addr(&dir).unwrap().port(), 40120);
        // No server answers there: the doctor says so instead of failing.
        assert!(live_health(&dir).is_none());
        let _ = fs::remove_dir_all(&dir);
    }
}
