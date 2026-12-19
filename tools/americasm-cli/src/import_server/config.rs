//! Flatten includes in FiveM order, carrying only resource commands and data,
//! never the old host's listener, credential, privilege or database settings.
use super::check_entry;
use americasm_resources::fxmanifest::alias_for_dependency;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::{Component, Path},
};

#[derive(Default)]
pub(super) struct Config {
    pub text: String,
    pub skipped: usize,
    pub mysql: bool,
    bytes: u64,
    pub aliases: Vec<&'static str>,
}

fn tokens(line: &str) -> io::Result<Vec<String>> {
    let mut args = Vec::new();
    let mut value = String::new();
    let mut quoted = false;
    let mut started = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if !quoted && (c == '#' || (c == '/' && !started && chars.peek() == Some(&'/'))) {
            break;
        }
        if c == '"' {
            quoted = !quoted;
            started = true;
        } else if c.is_whitespace() && !quoted {
            if started {
                args.push(std::mem::take(&mut value));
                started = false;
            }
        } else {
            value.push(c);
            started = true;
        }
    }
    if quoted {
        return Err(io::Error::other("unterminated quote in cfg"));
    }
    if started {
        args.push(value);
    }
    Ok(args)
}

impl Config {
    pub fn read(root: &Path) -> io::Result<Self> {
        let mut cfg = Self::default();
        cfg.include(root, Path::new("server.cfg"), 0)?;
        Ok(cfg)
    }

    /// Replaced resources move out of their category and into the adapter root.
    /// Keep the category itself so the server still discovers all other members.
    pub fn include_group_adapters(&mut self, resources: &Path, report: &crate::ImportFivemReport) {
        let mut groups = BTreeMap::<&str, BTreeSet<&str>>::new();
        for res in &report.resources {
            let Some(adapter) = alias_for_dependency(&res.name) else {
                continue;
            };
            let Some(parent) = res.dir.strip_prefix(resources).ok().and_then(Path::parent) else {
                continue;
            };
            for folder in parent.iter().filter_map(|part| part.to_str()) {
                if americasm_resources::is_category_dir_name(folder) {
                    groups.entry(folder).or_default().insert(adapter);
                }
            }
        }
        if groups.is_empty() {
            return;
        }
        let original = std::mem::take(&mut self.text);
        for line in original.lines() {
            if let Some((cmd @ ("start" | "restart" | "stop" | "ensure"), group)) =
                line.split_once(' ')
                && let Some(adapters) = groups.get(group.trim_matches('"'))
            {
                for name in adapters {
                    self.text.push_str(&format!("{cmd} {name}\n"));
                }
            }
            self.text.push_str(line);
            self.text.push('\n');
        }
    }

    fn include(&mut self, root: &Path, file: &Path, depth: usize) -> io::Result<()> {
        if depth > 8 {
            return Err(io::Error::other("cfg cycle or excessive exec depth"));
        }
        let mut path = root.to_owned();
        for part in file.components() {
            match part {
                Component::Normal(name) => path.push(name),
                Component::CurDir => continue,
                _ => {
                    return Err(io::Error::other(
                        "exec must stay inside the server directory",
                    ));
                }
            }
            check_entry(&path)?;
        }
        let size = fs::metadata(&path)?.len();
        if size > 4 * 1024 * 1024 - self.bytes {
            return Err(io::Error::other("combined cfg exceeds 4 MiB"));
        }
        self.bytes += size;
        let contents = fs::read_to_string(path)?;
        for line in contents.trim_start_matches('\u{feff}').lines() {
            let args = tokens(line)?;
            let Some(cmd) = args.first() else { continue };
            let cmd = cmd.to_ascii_lowercase();
            let key = args.get(1).map(String::as_str).unwrap_or_default();
            if key.is_empty() {
                return Err(io::Error::other("missing cfg argument"));
            }
            match cmd.as_str() {
                "exec" => self.include(root, Path::new(key), depth + 1)?,
                "start" | "restart" | "stop" | "ensure" => {
                    let resource = alias_for_dependency(key)
                        .inspect(|name| self.aliases.push(name))
                        .unwrap_or(key);
                    if resource.contains(char::is_whitespace) || resource.contains('#') {
                        self.text.push_str(&format!("{cmd} \"{resource}\"\n"));
                    } else {
                        self.text.push_str(&format!("{cmd} {resource}\n"));
                    }
                }
                "set" | "sets" | "setr" => {
                    let lower = key.to_ascii_lowercase();
                    if lower == "mysql_connection_string" {
                        self.mysql = true;
                    }
                    if args.len() < 3
                        || key.contains(char::is_whitespace)
                        || [
                            "connection_string",
                            "database_url",
                            "password",
                            "secret",
                            "token",
                            "licensekey",
                            "api_key",
                            "apikey",
                            "webhook",
                        ]
                        .iter()
                        .any(|k| lower.contains(k))
                    {
                        self.skipped += 1;
                    } else {
                        self.text
                            .push_str(&format!("{cmd} {key} \"{}\"\n", args[2..].join(" ")));
                    }
                }
                "sv_hostname" | "sv_maxclients" => self
                    .text
                    .push_str(&format!("{cmd} \"{}\"\n", args[1..].join(" "))),
                _ => {
                    self.mysql |= cmd == "mysql_connection_string";
                    self.skipped += 1;
                }
            }
        }
        Ok(())
    }
}
