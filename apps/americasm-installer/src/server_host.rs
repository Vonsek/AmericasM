//! Host registry and explicit, session-only access to the selected local panel.
pub mod resources;
use std::fs;
use std::net::SocketAddrV4;
use std::num::NonZeroU16;
use std::path::{Component, Path, PathBuf, Prefix};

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

pub fn managed_servers() -> Result<Vec<HostedServer>, &'static str> {
    let base = std::env::var_os("LOCALAPPDATA").ok_or("Local app data is unavailable.")?;
    let path = PathBuf::from(base)
        .join("AmericasM")
        .join("hosted-servers.txt");
    let list = match fs::read_to_string(path) {
        Ok(list) => list,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err("Could not read the managed server list."),
    };
    Ok(list.lines().map(str::trim).map(PathBuf::from)
        .filter(|p| p.is_absolute() && matches!(p.components().next(), Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::Disk(_))))
        .filter(|p| p.join("americasm-server.exe").is_file())
        .map(|folder| HostedServer { port: read_port(&folder), folder })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
