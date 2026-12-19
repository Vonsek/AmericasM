//! Host registry and explicit, session-only access to the selected local panel.
pub mod resources;
use std::collections::HashSet;
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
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

fn hosted_list_path() -> Result<PathBuf, &'static str> {
    let base = std::env::var_os("LOCALAPPDATA").ok_or("Local app data is unavailable.")?;
    Ok(PathBuf::from(base)
        .join("AmericasM")
        .join("hosted-servers.txt"))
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
    remember_hosted(&hosted_list_path()?, folder)
}

fn remember_hosted(path: &Path, folder: &Path) -> Result<bool, &'static str> {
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
    managed_servers_at(&hosted_list_path()?)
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
        assert!(remember_hosted(&list, &folder).is_err());
        assert_eq!(fs::read_to_string(&list).unwrap(), existing);
        fs::write(
            folder.join("server.toml"),
            "web_panel_bind = \"127.0.0.1:41234\"",
        )
        .unwrap();
        assert_eq!(remember_hosted(&list, &folder), Ok(true));
        let expected = format!("{existing}\n{}\n", folder.display());
        assert_eq!(fs::read_to_string(&list).unwrap(), expected);
        let alternate = PathBuf::from(folder.display().to_string().to_uppercase());
        assert_eq!(remember_hosted(&list, &alternate), Ok(false));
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
        assert!(remember_hosted(&list, &folder).is_err());
        assert!(!list.exists());
        fs::write(folder.join("americasm-server.exe"), "fixture").unwrap();
        assert_eq!(remember_hosted(&list, &folder), Ok(true));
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
}
