//! Explicit operations against a single managed local server. No DNS, proxy or redirects.
use super::{HostedServer, managed_servers};
use crate::hub::community_store::{CatalogItem, Category, download_pack, fetch_catalog};
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddrV4, TcpStream};
use std::num::NonZeroU16;
use std::time::Duration;

const INVALID: &str = "The local server returned an invalid response.";
const CHANGED: &str = "The installed resources changed. Refresh before trying again.";
const VERIFY: &str = "Couldn't verify the change. Check the local panel before retrying.";
const MAX_RESPONSE: usize = 2 * 1024 * 1024;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Package {
    pub name: String,
    pub version: String,
    pub dependencies: Vec<String>,
    id: u64,
    repo: String,
    sha: String,
}

impl Package {
    fn removal(&self) -> Value {
        json!({"resource":self.name, "id":self.id, "repo":self.repo, "sha":self.sha})
    }
}

pub struct Inventory {
    names: Vec<String>,
    installed: Vec<Package>,
}

impl Inventory {
    pub fn parse(data: &Value) -> Result<Self, String> {
        let packages = data["packages"].as_object().ok_or(INVALID)?;
        let mut installed = Vec::new();
        for (name, entry) in packages {
            let Some(origin) = entry.get("store") else {
                continue;
            };
            let sha = origin["sha"]
                .as_str()
                .filter(|s| {
                    s.len() == 40
                        && s.bytes()
                            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                })
                .ok_or(INVALID)?;
            installed.push(Package {
                name: name.clone(),
                version: entry["version"].as_str().ok_or(INVALID)?.to_owned(),
                dependencies: entry["dependencies"]
                    .as_array()
                    .ok_or(INVALID)?
                    .iter()
                    .map(|d| d.as_str().map(str::to_owned).ok_or(INVALID))
                    .collect::<Result<_, _>>()?,
                id: origin["id"].as_u64().filter(|i| *i > 0).ok_or(INVALID)?,
                repo: origin["repo"].as_str().ok_or(INVALID)?.to_owned(),
                sha: sha.to_owned(),
            });
        }
        Ok(Self {
            names: packages.keys().cloned().collect(),
            installed,
        })
    }

    pub fn lookup(&self, id: u64, repo: &str) -> Result<Option<&Package>, &'static str> {
        let mut matched = None;
        for package in &self.installed {
            let same_repo = package.repo.eq_ignore_ascii_case(repo);
            if package.id == id || same_repo {
                if matched.is_some() || package.repo != repo || package.id != id {
                    return Err("The installed source differs from this listing.");
                }
                matched = Some(package);
            }
        }
        Ok(matched)
    }

    fn verify(
        &self,
        name: &str,
        id: u64,
        repo: &str,
        new_sha: Option<&str>,
    ) -> Result<(), &'static str> {
        let current = self.lookup(id, repo)?;
        if current.map(|p| p.sha.as_str()) != new_sha || self.check_name(name, current).is_err() {
            return Err(VERIFY);
        }
        Ok(())
    }

    fn check_name(&self, name: &str, old: Option<&Package>) -> Result<(), &'static str> {
        let mut matches = self
            .names
            .iter()
            .filter(|key| key.eq_ignore_ascii_case(name));
        match old {
            None if matches.next().is_none() => Ok(()),
            None => Err("A resource with that name already exists."),
            Some(p)
                if p.name == name
                    && matches.next() == Some(&p.name)
                    && matches.next().is_none() =>
            {
                Ok(())
            }
            Some(_) => Err(CHANGED),
        }
    }
}

fn valid_token(token: &str) -> bool {
    !token.is_empty() && token.len() <= 1024 && token.bytes().all(|b| b.is_ascii_graphic())
}

fn response_json(response: &[u8]) -> Result<Value, String> {
    let (headers, body) = std::str::from_utf8(response)
        .map_err(|_| INVALID)?
        .split_once("\r\n\r\n")
        .ok_or(INVALID)?;
    let mut lines = headers.lines();
    let mut status = lines.next().ok_or(INVALID)?.split_whitespace();
    if status.next() != Some("HTTP/1.1") {
        return Err(INVALID.into());
    }
    match status.next() {
        Some("200") => {}
        Some("401" | "403") => {
            return Err("Access denied. Check the admin token and panel permissions.".into());
        }
        Some("409") => {
            return Err(
                "Resource conflict. Refresh and check dependencies and startup settings.".into(),
            );
        }
        _ => return Err("The server declined this request. Check the scripts panel.".into()),
    }
    let mut length = None;
    for line in lines {
        let (key, value) = line.split_once(':').ok_or(INVALID)?;
        if key.eq_ignore_ascii_case("transfer-encoding") {
            return Err(INVALID.into());
        }
        if key.eq_ignore_ascii_case("content-length")
            && length
                .replace(value.trim().parse::<usize>().map_err(|_| INVALID)?)
                .is_some()
        {
            return Err(INVALID.into());
        }
    }
    if length != Some(body.len()) {
        return Err(INVALID.into());
    }
    serde_json::from_str(body).map_err(|_| INVALID.into())
}

enum Request<'a> {
    List,
    Upload(&'a [u8]),
    Remove(&'a [u8]),
}

impl HostedServer {
    pub fn panel_port(&self) -> Option<NonZeroU16> {
        self.port
    }

    fn endpoint(&self, servers: &[Self]) -> Result<SocketAddrV4, &'static str> {
        let changed =
            "Host selection changed or the panel port is shared. Check Host and select again.";
        let port = self.port.ok_or(changed)?;
        let mut matches = servers.iter().filter(|s| s.port == Some(port));
        if matches.next() != Some(self) || matches.next().is_some() {
            return Err(changed);
        }
        Ok(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port.get()))
    }

    fn request(&self, token: &str, request: Request<'_>) -> Result<Value, String> {
        if !valid_token(token) {
            return Err("Enter the admin token for this Host.".into());
        }
        // Verify the exact folder and port again after any time spent downloading.
        let endpoint = self.endpoint(&managed_servers()?)?;
        let (route, content_type, body) = match request {
            Request::List => ("GET /v1/resources", "application/json", &[][..]),
            Request::Upload(bytes) => (
                "POST /v1/resources/upload",
                "application/octet-stream",
                bytes,
            ),
            Request::Remove(bytes) => ("POST /v1/resources/remove", "application/json", bytes),
        };
        let request = format!(
            "{route} HTTP/1.1\r\nHost: {endpoint}\r\nConnection: close\r\nAuthorization: Bearer {token}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        let mut stream = TcpStream::connect_timeout(&endpoint.into(), Duration::from_secs(3))
            .map_err(|_| "Start this Host and check its panel port.")?;
        let timeout = Some(Duration::from_secs(30));
        let mut response = Vec::new();
        stream
            .set_read_timeout(timeout)
            .and_then(|_| stream.set_write_timeout(timeout))
            .and_then(|_| stream.write_all(request.as_bytes()))
            .and_then(|_| stream.write_all(body))
            .and_then(|_| {
                stream
                    .take(MAX_RESPONSE as u64 + 1)
                    .read_to_end(&mut response)
            })
            .map_err(|_| VERIFY)?;
        if response.len() > MAX_RESPONSE {
            return Err(INVALID.into());
        }
        response_json(&response)
    }
}

pub struct Listing {
    pub item: CatalogItem,
    pub category: Category,
    pub page: u32,
}

impl Listing {
    fn check(&self) -> Result<&str, String> {
        let stale = "This listing changed. Refresh the catalog.";
        let repo = self.item.repo.as_deref().ok_or(stale)?;
        let current = fetch_catalog(self.category, self.page)
            .map_err(|_| "Couldn't verify this listing. Refresh the catalog.")?;
        if current.page != self.page
            || !current.items.iter().any(|i| {
                i.id == self.item.id
                    && i.repo == self.item.repo
                    && i.version == self.item.version
                    && i.title == self.item.title
            })
        {
            return Err(stale.into());
        }
        Ok(repo)
    }
}

pub enum Job {
    Refresh,
    Install(Listing),
    Update(Listing, Package),
    Remove(Package),
}

pub struct Receipt {
    pub inventory: Inventory,
    pub message: &'static str,
}

impl HostedServer {
    fn inventory(&self, token: &str) -> Result<Inventory, String> {
        Inventory::parse(&self.request(token, Request::List)?)
    }

    pub fn run(&self, token: &str, job: Job) -> Result<Receipt, String> {
        let inventory = self.inventory(token)?;
        match job {
            Job::Refresh => Ok(Receipt {
                inventory,
                message: "Connected to the local Host.",
            }),
            Job::Remove(p) => {
                inventory
                    .verify(&p.name, p.id, &p.repo, Some(&p.sha))
                    .map_err(|_| CHANGED)?;
                let body = p.removal().to_string();
                let reply = self.request(token, Request::Remove(body.as_bytes()))?;
                verify_reply(&reply, &p.name)?;
                let inventory = self.inventory(token).map_err(|_| VERIFY)?;
                inventory.verify(&p.name, p.id, &p.repo, None)?;
                Ok(Receipt {
                    inventory,
                    message: "Resource moved to the recovery archive.",
                })
            }
            Job::Install(listing) => self.upload(token, inventory, listing, None),
            Job::Update(listing, p) => self.upload(token, inventory, listing, Some(p)),
        }
    }

    fn upload(
        &self,
        token: &str,
        before: Inventory,
        listing: Listing,
        old: Option<Package>,
    ) -> Result<Receipt, String> {
        let repo = listing.check()?;
        let id = listing.item.id;
        if before.lookup(id, repo)? != old.as_ref() {
            return Err(CHANGED.into());
        }
        let revision = old.as_ref().map(|p| (p.name.as_str(), p.sha.as_str()));
        let bytes = download_pack(&listing.item, revision)?;
        let (name, sha) = pack_identity(&bytes)?;
        let current = self.inventory(token)?;
        if current.lookup(id, repo)? != old.as_ref() {
            return Err(CHANGED.into());
        }
        current.check_name(name, old.as_ref())?;
        let reply = self.request(token, Request::Upload(&bytes))?;
        verify_upload(&reply, name, old.is_some())?;
        let inventory = self.inventory(token).map_err(|_| VERIFY)?;
        inventory.verify(name, id, repo, Some(sha))?;
        Ok(Receipt {
            inventory,
            message: if old.is_some() {
                "Resource updated."
            } else {
                "Resource installed."
            },
        })
    }
}

fn verify_upload(reply: &Value, name: &str, replaced: bool) -> Result<(), String> {
    verify_reply(reply, name)?;
    if reply["started"] != true || reply["replaced"] != replaced {
        return Err(VERIFY.into());
    }
    Ok(())
}

fn verify_reply(reply: &Value, name: &str) -> Result<(), String> {
    if reply["ok"] != true || reply["resource"] != name {
        return Err(VERIFY.into());
    }
    Ok(())
}

fn pack_identity(bytes: &[u8]) -> Result<(&str, &str), String> {
    let mut lines = bytes
        .split(|&b| b == b'\n')
        .take(5)
        .map(std::str::from_utf8);
    let name = lines
        .nth(1)
        .and_then(Result::ok)
        .and_then(|line| line.strip_prefix("name "))
        .ok_or(INVALID)?;
    let sha = lines
        .nth(2)
        .and_then(Result::ok)
        .and_then(|line| line.strip_prefix("store "))
        .and_then(|s| s.split_ascii_whitespace().nth(2))
        .ok_or(INVALID)?;
    Ok((name, sha))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn upload_verifies_new_source_and_removal_requires_absence() {
        let listing = Inventory::parse(&json!({"packages":{"shop":package(3)}})).unwrap();
        let package = listing.lookup(3, "org/shop").unwrap().unwrap();
        let empty = Inventory::parse(&json!({"packages":{}})).unwrap();
        assert!(listing.verify("shop", 3, "org/shop", Some(SHA)).is_ok());
        assert!(listing.verify("shop", 3, "org/shop", Some("new")).is_err());
        assert!(listing.verify("shop", 3, "org/shop", None).is_err());
        assert!(empty.verify("shop", 3, "org/shop", None).is_ok());
        assert!(empty.verify("shop", 3, "org/shop", Some(SHA)).is_err());
        assert!(empty.check_name("shop", Some(package)).is_err());
    }

    #[test]
    fn read_downloaded_pack_and_require_matching_server_acknowledgement() {
        let bytes = format!(
            "AMPACK1\nname shop\noverwrite 0\nstart 1\nstore 3 org/shop {SHA} -\nfile 2 x\n"
        );
        assert_eq!(pack_identity(bytes.as_bytes()).unwrap(), ("shop", SHA));
        assert!(pack_identity(b"AMPACK1\nname shop\n").is_err());
        assert!(verify_reply(&json!({"ok":true,"resource":"shop"}), "shop").is_ok());
        assert!(verify_reply(&json!({"ok":false,"resource":"shop"}), "shop").is_err());
        assert!(verify_reply(&json!({"ok":true,"resource":"other"}), "shop").is_err());
    }

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    fn package(id: u64) -> Value {
        json!({"version":"2.0","dependencies":["base"],"store":{"id":id,"repo":"org/shop","sha":SHA}})
    }

    #[test]
    fn only_a_unique_unchanged_store_identity_can_update_or_remove() {
        let listing = Inventory::parse(&json!({"packages":{"shop":package(3)}})).unwrap();
        assert!(listing.lookup(3, "ORG/shop").is_err());
        let package_ref = listing.lookup(3, "org/shop").unwrap().unwrap();
        assert_eq!(package_ref.name, "shop");
        assert_eq!(package_ref.version, "2.0");
        assert_eq!(package_ref.dependencies, ["base"]);
        assert_eq!(
            package_ref.removal(),
            json!({"resource":"shop","id":3,"repo":"org/shop","sha":SHA})
        );
        assert!(listing.lookup(4, "org/shop").is_err());
        assert!(listing.lookup(3, "other/repo").is_err());
        let ambiguous =
            Inventory::parse(&json!({"packages":{"shop":package(3),"shop2":package(3)}})).unwrap();
        assert!(ambiguous.lookup(3, "org/shop").is_err());
        assert!(Inventory::parse(&json!({"packages":{"shop":package(0)}})).is_err());
        assert!(Inventory::parse(&json!({})).is_err());
    }

    #[test]
    fn upload_acknowledgement_must_confirm_start_and_the_requested_overwrite_policy() {
        let response = json!({"ok":true,"resource":"shop","started":true,"replaced":false});
        assert!(verify_upload(&response, "shop", false).is_ok());
        assert!(verify_upload(&response, "shop", true).is_err());
        let stopped = json!({"ok":true,"resource":"shop","started":false,"replaced":false});
        assert!(verify_upload(&stopped, "shop", false).is_err());
    }

    #[test]
    fn install_does_not_replace_a_local_package_even_on_case_collision() {
        let listing =
            Inventory::parse(&json!({"packages":{"Shop":{"version":"1","dependencies":[]}}}))
                .unwrap();
        assert!(listing.check_name("shop", None).is_err());
        assert!(listing.check_name("other", None).is_ok());
    }

    #[test]
    fn only_the_selected_unique_managed_loopback_endpoint_is_eligible() {
        let server = HostedServer {
            folder: "a".into(),
            port: NonZeroU16::new(40120),
        };
        let other = HostedServer {
            folder: "b".into(),
            ..server.clone()
        };
        assert_eq!(
            server
                .endpoint(std::slice::from_ref(&server))
                .unwrap()
                .to_string(),
            "127.0.0.1:40120"
        );
        assert!(server.endpoint(std::slice::from_ref(&other)).is_err());
        assert!(server.endpoint(&[server.clone(), other]).is_err());
        assert!(server.endpoint(&[]).is_err());
    }

    #[test]
    fn never_accept_a_redirect_partial_reply_or_echo_an_error_body() {
        for status in ["201", "302", "401", "500", "2000"] {
            let response = format!("HTTP/1.1 {status} X\r\nContent-Length: 6\r\n\r\nsecret");
            let err = response_json(response.as_bytes()).unwrap_err();
            assert!(!err.contains("secret"));
        }
        assert!(response_json(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\n{}").is_err());
        assert_eq!(
            response_json(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}").unwrap(),
            json!({})
        );
        assert!(!valid_token("bad\r\nHost: example.org"));
        assert!(!valid_token(""));
        assert!(valid_token("example-value"));
    }
}
