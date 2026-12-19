//! Source revision recorded by the local server. This identifies the upload for
//! comparison on update/removal. It does not certify third-party code or grant a license.
use americasm_resources::{ResourceCatalog, ResourceManifest, resolve_start_order};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

impl StoreRevision {
    pub(crate) fn from_json(data: &Value) -> Option<Self> {
        Self::new(
            data["id"].as_u64()?,
            data["repo"].as_str()?,
            data["sha"].as_str()?,
        )
    }

    pub(crate) fn read(dir: &Path) -> Option<Self> {
        let path = dir.join(RECEIPT);
        let stat = fs::symlink_metadata(&path).ok()?;
        if !stat.is_file() || stat.len() > 1024 {
            return None;
        }
        Self::from_json(&serde_json::from_slice(&fs::read(path).ok()?).ok()?)
    }
}

impl StoreUpload {
    pub(crate) fn check_target(&self, target: &Path, exists: bool) -> Result<(), &'static str> {
        match (&self.previous, exists) {
            (None, false) => Ok(()),
            (Some(sha), true) if sha != &self.revision.sha => {
                let current = StoreRevision::read(target).ok_or("not a store installation")?;
                if current.id == self.revision.id
                    && current.repo == self.revision.repo
                    && current.sha == *sha
                {
                    return Ok(());
                }
                Err("the installed source changed, refresh before updating")
            }
            (Some(_), true) => Err("this revision is already installed"),
            _ => Err("installation changed, refresh before continuing"),
        }
    }

    pub(crate) fn prepare(
        &self,
        catalog: &ResourceCatalog,
        name: &str,
        staged: &Path,
        config: &crate::config::ServerConfig,
    ) -> Result<(), String> {
        let manifest = if staged.join("resource.toml").is_file() {
            ResourceManifest::load(&staged.join("resource.toml"))
        } else {
            americasm_resources::convert_fxmanifest_dir(staged, name).map(|fx| fx.manifest)
        }
        .map_err(|e| e.to_string())?;
        check_dependencies(catalog, name, Some(manifest), config)?;
        fs::write(staged.join(RECEIPT), self.revision.json().to_string())
            .map_err(|e| format!("could not save store receipt: {e}"))
    }
}

/// Check the next cold start as well as running versions. A newly installed
/// real name can shadow a provider alias even when nothing is overwritten.
pub(crate) fn check_dependencies(
    catalog: &ResourceCatalog,
    name: &str,
    candidate: Option<ResourceManifest>,
    config: &crate::config::ServerConfig,
) -> Result<(), String> {
    let mut before: BTreeMap<_, _> = catalog
        .discovered()
        .iter()
        .map(|(key, bundle)| (key.clone(), bundle.manifest.clone()))
        .collect();
    for live in [false, true] {
        if live {
            before.extend(
                catalog
                    .running()
                    .iter()
                    .map(|(k, v)| (k.clone(), v.manifest.clone())),
            );
        }
        let mut after = before.clone();
        after.remove(name);
        if let Some(new) = &candidate {
            after.insert(name.to_owned(), new.clone());
            resolve_start_order(&after, &[name.to_owned()]).map_err(|e| e.to_string())?;
        }
        let affected = |dep: &str| {
            name == dep
                || [before.get(name), candidate.as_ref()]
                    .into_iter()
                    .flatten()
                    .any(|m| m.resource.provides.iter().any(|alias| alias == dep))
        };
        for entry in config.ensured_resources.iter().chain(&config.enabled_resources) {
            if candidate.is_none() && name.eq_ignore_ascii_case(entry) {
                return Err("remove the resource from startup configuration first".into());
            }
            if affected(entry) && !before.contains_key(entry) {
                let target = std::slice::from_ref(entry);
                if resolve_start_order(&before, target).is_ok()
                    && resolve_start_order(&after, target).is_err()
                {
                    return Err(format!("startup depends on the alias {entry}"));
                }
            }
        }
        for (key, manifest) in &before {
            if key == name
                || !manifest
                    .resource
                    .dependencies
                    .iter()
                    .any(|d| affected(&d.name))
            {
                continue;
            }
            let target = std::slice::from_ref(key);
            if let Err(e) = resolve_start_order(&after, target) {
                return Err(format!("required by {key}: {e}"));
            }
            if candidate.is_none()
                && resolve_start_order(&before, target)
                    .is_ok_and(|order| order.iter().any(|dep| dep == name))
            {
                return Err(format!("required by {key}"));
            }
        }
    }
    Ok(())
}

pub(crate) const RECEIPT: &str = ".americasm-store.json";

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StoreRevision {
    pub id: u64,
    pub repo: String,
    pub sha: String,
}

fn valid_sha(s: &str) -> bool {
    s.len() == 40
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

impl StoreRevision {
    fn new(id: u64, repo: &str, sha: &str) -> Option<Self> {
        let (owner, project) = repo.split_once('/')?;
        if !(1..=9_007_199_254_740_991).contains(&id)
            || !(1..=39).contains(&owner.len())
            || !owner
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            || !(1..=100).contains(&project.len())
            || project == "."
            || project.contains("..")
            || !project
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
            || !valid_sha(sha)
        {
            return None;
        }
        Some(Self {
            id,
            repo: repo.into(),
            sha: sha.into(),
        })
    }

    pub(crate) fn json(&self) -> Value {
        json!({"id": self.id, "repo": self.repo, "sha": self.sha})
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StoreUpload {
    pub revision: StoreRevision,
    pub previous: Option<String>,
}

impl StoreUpload {
    pub(crate) fn parse(line: &str) -> Option<Self> {
        let mut words = line.split(' ');
        let id = words.next()?.parse().ok()?;
        let revision = StoreRevision::new(id, words.next()?, words.next()?)?;
        let previous = match words.next()? {
            "-" => None,
            sha if valid_sha(sha) => Some(sha.into()),
            _ => return None,
        };
        words
            .next()
            .is_none()
            .then_some(Self { revision, previous })
    }
}
