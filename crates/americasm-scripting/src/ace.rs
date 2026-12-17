//! Pure-Rust (`#![forbid(unsafe_code)]`) granular ACE permission engine with cycle-safe
//! principal DAG inheritance, wildcard object matching, explicit-deny precedence, and
//! strict provenance separation between config-derived (`server.toml` / built-in defaults),
//! persistent (SQLite WAL / runtime admin commands), and ephemeral resource-owned rules.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

use crate::ScriptError;

/// Maximum length of a normalized ACE principal or object identifier.
pub const MAX_ACE_TOKEN_LEN: usize = 128;

/// Maximum principal nodes visited in a single BFS evaluation (defense-in-depth cap).
const MAX_PRINCIPAL_BFS_VISITS: usize = 256;

/// Maximum ephemeral rules or principal links a single resource may register.
pub const MAX_EPHEMERAL_ACE_PER_RESOURCE: usize = 256;

/// Provenance of an ACE principal link or rule.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum AceOrigin {
    /// Loaded from `server.toml` (`[ace]` / `admin_identities`) or built-in defaults.
    /// Evaluated at runtime, NEVER serialized into the persistent SQLite store.
    Config,
    /// Loaded from SQLite WAL or granted via runtime admin/console ACE commands.
    /// Preserved across restarts and serialized by `persistent_principals()` / `persistent_rules()`.
    Persistent,
    /// Ephemeral grant owned by a running resource; revoked automatically on resource stop.
    Resource(String),
}

/// Principal inheritance link tagged with its provenance.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct AcePrincipalGrant {
    pub child: String,
    pub parent: String,
    pub origin: AceOrigin,
}

/// ACE rule tagged with its provenance.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct AceRuleGrant {
    pub principal: String,
    pub object: String,
    pub allow: bool,
    pub origin: AceOrigin,
}

/// Effective permission evaluation result with full provenance for operator diagnostics.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EffectivePermissionView {
    pub allowed: bool,
    pub truncated: bool,
    pub reachable_principals: Vec<String>,
    pub matching_rules: Vec<AceRuleGrant>,
    pub principal_grants: Vec<AcePrincipalGrant>,
}

/// Single ACE rule record (`principal`, `object`, `allow`, optional owning resource).
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct AceRule {
    pub principal: String,
    pub object: String,
    pub allow: bool,
    pub owner_resource: Option<String>,
}

/// Validates and normalizes an ACE principal or object token (lowercase, trimmed, 1..=128 bytes,
/// no control characters or whitespace).
pub fn normalize_ace_token(raw: &str) -> Result<String, ScriptError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_ACE_TOKEN_LEN {
        return Err(ScriptError::InvalidPayload(format!(
            "ACE token '{raw}' must be 1..={MAX_ACE_TOKEN_LEN} bytes"
        )));
    }
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(ScriptError::InvalidPayload(format!(
            "ACE token '{raw}' cannot contain whitespace or control characters"
        )));
    }
    Ok(trimmed.to_ascii_lowercase())
}

/// Matches a normalized ACE object pattern (`"*"`, `"command.*"`, `"admin.*"`, `"prefix*"`, or exact)
/// against a normalized target `object`.
pub fn ace_object_matches(pattern: &str, object: &str) -> bool {
    if pattern == "*" {
        return true;
    }
    if pattern == object {
        return true;
    }
    if let Some(prefix) = pattern.strip_suffix(".*") {
        if object == prefix {
            return true;
        }
        return object
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('.'));
    }
    if let Some(prefix) = pattern.strip_suffix('*') {
        return object.starts_with(prefix);
    }
    false
}

/// Parses a principal link string from `server.toml` `[ace].principals`, accepting either
/// `"identifier.cta:abc -> group.admin"` or `"identifier.cta:abc group.admin"`.
pub fn parse_ace_principal_spec(raw: &str) -> Option<(String, String)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (lhs, rhs) = if let Some((a, b)) = trimmed.split_once("->") {
        (a.trim(), b.trim())
    } else {
        let mut parts = trimmed.split_whitespace();
        let a = parts.next()?;
        let b = parts.next()?;
        if parts.next().is_some() {
            return None;
        }
        (a, b)
    };
    let child = normalize_ace_token(lhs).ok()?;
    let parent = normalize_ace_token(rhs).ok()?;
    if child == parent {
        return None;
    }
    Some((child, parent))
}

/// Parses an ACE rule string from `server.toml` `[ace].rules`, accepting either
/// `"group.mod command.kick allow"` or `"group.vip admin.* deny"`.
pub fn parse_ace_rule_spec(raw: &str) -> Option<(String, String, bool)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parts: Vec<&str> = trimmed.split_whitespace().collect();
    if parts.len() != 3 {
        return None;
    }
    let principal = normalize_ace_token(parts[0]).ok()?;
    let object = normalize_ace_token(parts[1]).ok()?;
    let allow = match parts[2].to_ascii_lowercase().as_str() {
        "allow" | "true" | "1" => true,
        "deny" | "false" | "0" => false,
        _ => return None,
    };
    Some((principal, object, allow))
}

/// Cycle-safe principal inheritance DAG and explicit-deny ACE policy engine.
#[derive(Clone, Debug, Default)]
pub struct AceEngine {
    config_principals: BTreeMap<String, BTreeSet<String>>,
    config_rules: BTreeMap<(String, String), bool>,
    persistent_principals: BTreeMap<String, BTreeSet<String>>,
    persistent_rules: BTreeMap<(String, String), bool>,
    ephemeral_principals: HashMap<String, Vec<(String, String)>>,
    ephemeral_rules: HashMap<String, Vec<(String, String, bool)>>,
}

impl AceEngine {
    pub fn new() -> Self {
        Self::default()
    }

    /// Loads built-in group defaults (`group.owner -> *`, `group.admin -> command.* / admin.*`)
    /// into the config-derived layer so they are evaluated without polluting persistent SQLite rows.
    pub fn load_builtin_defaults(&mut self) {
        let _ = self.add_config_ace("group.owner", "*", true);
        let _ = self.add_config_ace("group.admin", "command.*", true);
        let _ = self.add_config_ace("group.admin", "admin.*", true);
    }

    /// Bulk-loads config-derived principals and rules (e.g. from `server.toml` `[ace]`).
    ///
    /// Config-derived entries are evaluated alongside persistent and resource grants,
    /// but are NEVER returned by [`Self::persistent_principals`] or [`Self::persistent_rules`].
    /// Removing an entry from `server.toml` therefore revokes it cleanly on restart without
    /// altering independently persisted grants.
    pub fn load_config(
        &mut self,
        principals: &[(String, String)],
        rules: &[(String, String, bool)],
    ) {
        for (child, parent) in principals {
            let _ = self.add_config_principal(child, parent);
        }
        for (principal, object, allow) in rules {
            let _ = self.add_config_ace(principal, object, *allow);
        }
    }

    /// Loads configured `admin_identities` from `server.toml` into the config-derived layer
    /// as `identifier.<id> -> group.owner`, keeping them out of the persistent SQLite store.
    pub fn load_config_admin_identities(&mut self, admin_identities: &[String]) {
        for raw_id in admin_identities {
            let norm = raw_id.trim().to_ascii_lowercase();
            if norm.is_empty() {
                continue;
            }
            let principal = if norm.starts_with("identifier.") {
                norm
            } else {
                format!("identifier.{norm}")
            };
            let _ = self.add_config_principal(&principal, "group.owner");
        }
    }

    /// Adds a config-derived principal inheritance edge `child -> parent` (never persisted to SQLite).
    pub fn add_config_principal(
        &mut self,
        child: &str,
        parent: &str,
    ) -> Result<bool, ScriptError> {
        let norm_child = normalize_ace_token(child)?;
        let norm_parent = normalize_ace_token(parent)?;
        if norm_child == norm_parent {
            return Ok(false);
        }
        Ok(self
            .config_principals
            .entry(norm_child)
            .or_default()
            .insert(norm_parent))
    }

    /// Removes a config-derived principal inheritance edge `child -> parent`.
    pub fn remove_config_principal(&mut self, child: &str, parent: &str) -> bool {
        let (Ok(norm_child), Ok(norm_parent)) =
            (normalize_ace_token(child), normalize_ace_token(parent))
        else {
            return false;
        };
        let removed = self
            .config_principals
            .get_mut(&norm_child)
            .is_some_and(|set| set.remove(&norm_parent));
        if self
            .config_principals
            .get(&norm_child)
            .is_some_and(BTreeSet::is_empty)
        {
            self.config_principals.remove(&norm_child);
        }
        removed
    }

    /// Adds or updates a config-derived ACE rule `(principal, object) -> allow|deny`
    /// (never persisted to SQLite).
    pub fn add_config_ace(
        &mut self,
        principal: &str,
        object: &str,
        allow: bool,
    ) -> Result<(), ScriptError> {
        let norm_principal = normalize_ace_token(principal)?;
        let norm_object = normalize_ace_token(object)?;
        self.config_rules
            .insert((norm_principal, norm_object), allow);
        Ok(())
    }

    /// Removes a config-derived ACE rule `(principal, object)`.
    pub fn remove_config_ace(&mut self, principal: &str, object: &str) -> bool {
        let (Ok(norm_principal), Ok(norm_object)) =
            (normalize_ace_token(principal), normalize_ace_token(object))
        else {
            return false;
        };
        self.config_rules
            .remove(&(norm_principal, norm_object))
            .is_some()
    }

    /// Bulk-loads persistent principals and rules (e.g. from SQLite WAL, including legacy
    /// stored grants without origin metadata).
    pub fn load_persistent(
        &mut self,
        principals: &[(String, String)],
        rules: &[(String, String, bool)],
    ) {
        for (child, parent) in principals {
            let _ = self.add_principal(child, parent, None);
        }
        for (principal, object, allow) in rules {
            let _ = self.add_ace(principal, object, *allow, None);
        }
    }

    /// Adds a principal inheritance edge `child -> parent` (so `child` inherits all ACEs of `parent`).
    ///
    /// Returns `Ok(true)` if newly added, `Ok(false)` if already present or a self-loop (`child == parent`).
    /// Graph evaluation is strictly cycle-safe via visited-set BFS.
    pub fn add_principal(
        &mut self,
        child: &str,
        parent: &str,
        owner_resource: Option<&str>,
    ) -> Result<bool, ScriptError> {
        let norm_child = normalize_ace_token(child)?;
        let norm_parent = normalize_ace_token(parent)?;
        if norm_child == norm_parent {
            return Ok(false);
        }
        match owner_resource {
            None => Ok(self
                .persistent_principals
                .entry(norm_child)
                .or_default()
                .insert(norm_parent)),
            Some(res) => {
                let list = self.ephemeral_principals.entry(res.to_owned()).or_default();
                if list.len() >= MAX_EPHEMERAL_ACE_PER_RESOURCE {
                    return Err(ScriptError::SandboxViolation(format!(
                        "resource '{res}' exceeded max ephemeral ACE principal limit ({MAX_EPHEMERAL_ACE_PER_RESOURCE})"
                    )));
                }
                let pair = (norm_child, norm_parent);
                if list.contains(&pair) {
                    return Ok(false);
                }
                list.push(pair);
                Ok(true)
            }
        }
    }

    /// Removes a principal inheritance edge `child -> parent`.
    pub fn remove_principal(
        &mut self,
        child: &str,
        parent: &str,
        owner_resource: Option<&str>,
    ) -> bool {
        let (Ok(norm_child), Ok(norm_parent)) =
            (normalize_ace_token(child), normalize_ace_token(parent))
        else {
            return false;
        };
        match owner_resource {
            None => {
                let removed = self
                    .persistent_principals
                    .get_mut(&norm_child)
                    .is_some_and(|set| set.remove(&norm_parent));
                if self
                    .persistent_principals
                    .get(&norm_child)
                    .is_some_and(BTreeSet::is_empty)
                {
                    self.persistent_principals.remove(&norm_child);
                }
                removed
            }
            Some(res) => {
                if let Some(list) = self.ephemeral_principals.get_mut(res) {
                    let before = list.len();
                    list.retain(|(c, p)| !(*c == norm_child && *p == norm_parent));
                    let removed = list.len() != before;
                    if list.is_empty() {
                        self.ephemeral_principals.remove(res);
                    }
                    removed
                } else {
                    false
                }
            }
        }
    }

    /// Returns `true` if adding `child -> parent` would introduce a cycle in the principal graph.
    pub fn would_create_cycle(&self, child: &str, parent: &str) -> bool {
        let (Ok(norm_child), Ok(norm_parent)) =
            (normalize_ace_token(child), normalize_ace_token(parent))
        else {
            return false;
        };
        if norm_child == norm_parent {
            return true;
        }
        let (ancestors_of_parent, _) = self.collect_principals_for(&[norm_parent]);
        ancestors_of_parent.contains(&norm_child)
    }

    /// Adds or updates an ACE rule `(principal, object) -> allow|deny`.
    pub fn add_ace(
        &mut self,
        principal: &str,
        object: &str,
        allow: bool,
        owner_resource: Option<&str>,
    ) -> Result<(), ScriptError> {
        let norm_principal = normalize_ace_token(principal)?;
        let norm_object = normalize_ace_token(object)?;
        match owner_resource {
            None => {
                self.persistent_rules
                    .insert((norm_principal, norm_object), allow);
                Ok(())
            }
            Some(res) => {
                let list = self.ephemeral_rules.entry(res.to_owned()).or_default();
                if let Some(existing) = list
                    .iter_mut()
                    .find(|(p, o, _)| *p == norm_principal && *o == norm_object)
                {
                    existing.2 = allow;
                    return Ok(());
                }
                if list.len() >= MAX_EPHEMERAL_ACE_PER_RESOURCE {
                    return Err(ScriptError::SandboxViolation(format!(
                        "resource '{res}' exceeded max ephemeral ACE rule limit ({MAX_EPHEMERAL_ACE_PER_RESOURCE})"
                    )));
                }
                list.push((norm_principal, norm_object, allow));
                Ok(())
            }
        }
    }

    /// Removes an ACE rule `(principal, object)`.
    pub fn remove_ace(
        &mut self,
        principal: &str,
        object: &str,
        owner_resource: Option<&str>,
    ) -> bool {
        let (Ok(norm_principal), Ok(norm_object)) =
            (normalize_ace_token(principal), normalize_ace_token(object))
        else {
            return false;
        };
        match owner_resource {
            None => self
                .persistent_rules
                .remove(&(norm_principal, norm_object))
                .is_some(),
            Some(res) => {
                if let Some(list) = self.ephemeral_rules.get_mut(res) {
                    let before = list.len();
                    list.retain(|(p, o, _)| !(*p == norm_principal && *o == norm_object));
                    let removed = list.len() != before;
                    if list.is_empty() {
                        self.ephemeral_rules.remove(res);
                    }
                    removed
                } else {
                    false
                }
            }
        }
    }

    /// Revokes every ephemeral principal link and ACE rule owned by `resource`,
    /// preserving all persistent (`server.toml` / SQLite) rules untouched.
    pub fn revoke_resource(&mut self, resource: &str) -> usize {
        let p_removed = self
            .ephemeral_principals
            .remove(resource)
            .map_or(0, |v| v.len());
        let r_removed = self.ephemeral_rules.remove(resource).map_or(0, |v| v.len());
        p_removed.saturating_add(r_removed)
    }

    /// Evaluates whether `principal` is allowed `object` across all inherited principals.
    ///
    /// Precedence:
    /// 1. Explicit `deny` on any matching rule (direct or inherited) ALWAYS wins -> `false`.
    /// 2. Explicit `allow` on any matching rule (direct or inherited) -> `true`.
    /// 3. Default fail-closed -> `false`.
    pub fn is_principal_allowed(&self, principal: &str, object: &str) -> bool {
        let Ok(norm_principal) = normalize_ace_token(principal) else {
            return false;
        };
        let Ok(norm_object) = normalize_ace_token(object) else {
            return false;
        };
        let (reachable, truncated) = self.collect_principals_for(&[norm_principal]);
        // A truncated graph may hide an inherited deny: fail closed.
        !truncated && self.evaluate_reachable(&reachable, &norm_object)
    }

    /// Evaluates whether a verified Ed25519 `cta:<hex>` identity is allowed `object`.
    ///
    /// Automatically checks both `"identifier.<cta_id>"` and raw `"<cta_id>"` principal seeds
    /// (plus `"builtin.everyone"`).
    pub fn is_identity_allowed(&self, cta_id: &str, object: &str) -> bool {
        let Ok(norm_id) = normalize_ace_token(cta_id) else {
            return false;
        };
        let Ok(norm_object) = normalize_ace_token(object) else {
            return false;
        };
        let seeds = if norm_id.starts_with("identifier.") {
            vec![norm_id]
        } else {
            vec![format!("identifier.{norm_id}"), norm_id]
        };
        let (reachable, truncated) = self.collect_principals_for(&seeds);
        // A truncated graph may hide an inherited deny: fail closed.
        !truncated && self.evaluate_reachable(&reachable, &norm_object)
    }

    /// Returns `true` when `cta_id` has an explicit ACE `deny` rule matching `object` (directly
    /// or via any inherited principal) or when principal BFS was truncated (fail-closed).
    ///
    /// Used by Lua permission layers (`americasm-permissions` / `lib.isAllowed`) so native ACE
    /// explicit `deny` ALWAYS overrides Lua-side group grants (`SEC-MED-05`).
    pub fn is_identity_explicitly_denied(&self, cta_id: &str, object: &str) -> bool {
        let view = self.effective_permissions_for_identity(cta_id, object);
        view.truncated || view.matching_rules.iter().any(|r| !r.allow)
    }

    /// Returns a deterministic snapshot of all config-derived `(child, parent)` principal links.
    pub fn config_principals(&self) -> Vec<(String, String)> {
        let mut out = Vec::new();
        for (child, parents) in &self.config_principals {
            for parent in parents {
                out.push((child.clone(), parent.clone()));
            }
        }
        out
    }

    /// Returns a deterministic snapshot of all config-derived `(principal, object, allow)` rules.
    pub fn config_rules(&self) -> Vec<(String, String, bool)> {
        self.config_rules
            .iter()
            .map(|((p, o), &allow)| (p.clone(), o.clone(), allow))
            .collect()
    }

    /// Returns a deterministic snapshot of all persistent `(child, parent)` principal links
    /// suitable for SQLite WAL persistence.
    ///
    /// Config-derived and ephemeral resource-owned links are strictly excluded.
    pub fn persistent_principals(&self) -> Vec<(String, String)> {
        let mut out = Vec::new();
        for (child, parents) in &self.persistent_principals {
            for parent in parents {
                out.push((child.clone(), parent.clone()));
            }
        }
        out
    }

    /// Returns a deterministic snapshot of all persistent `(principal, object, allow)` rules
    /// suitable for SQLite WAL persistence.
    ///
    /// Config-derived and ephemeral resource-owned rules are strictly excluded.
    pub fn persistent_rules(&self) -> Vec<(String, String, bool)> {
        self.persistent_rules
            .iter()
            .map(|((p, o), &allow)| (p.clone(), o.clone(), allow))
            .collect()
    }

    /// Returns every principal link currently loaded across config, persistent, and resource
    /// layers, tagged with its [`AceOrigin`].
    pub fn all_principals_with_origin(&self) -> Vec<AcePrincipalGrant> {
        let mut out = Vec::new();
        for (child, parents) in &self.config_principals {
            for parent in parents {
                out.push(AcePrincipalGrant {
                    child: child.clone(),
                    parent: parent.clone(),
                    origin: AceOrigin::Config,
                });
            }
        }
        for (child, parents) in &self.persistent_principals {
            for parent in parents {
                out.push(AcePrincipalGrant {
                    child: child.clone(),
                    parent: parent.clone(),
                    origin: AceOrigin::Persistent,
                });
            }
        }
        let mut resources: Vec<&String> = self.ephemeral_principals.keys().collect();
        resources.sort();
        for res in resources {
            if let Some(list) = self.ephemeral_principals.get(res) {
                for (child, parent) in list {
                    out.push(AcePrincipalGrant {
                        child: child.clone(),
                        parent: parent.clone(),
                        origin: AceOrigin::Resource(res.clone()),
                    });
                }
            }
        }
        out
    }

    /// Returns every ACE rule currently loaded across config, persistent, and resource
    /// layers, tagged with its [`AceOrigin`].
    pub fn all_rules_with_origin(&self) -> Vec<AceRuleGrant> {
        let mut out = Vec::new();
        for ((principal, object), &allow) in &self.config_rules {
            out.push(AceRuleGrant {
                principal: principal.clone(),
                object: object.clone(),
                allow,
                origin: AceOrigin::Config,
            });
        }
        for ((principal, object), &allow) in &self.persistent_rules {
            out.push(AceRuleGrant {
                principal: principal.clone(),
                object: object.clone(),
                allow,
                origin: AceOrigin::Persistent,
            });
        }
        let mut resources: Vec<&String> = self.ephemeral_rules.keys().collect();
        resources.sort();
        for res in resources {
            if let Some(list) = self.ephemeral_rules.get(res) {
                for (principal, object, allow) in list {
                    out.push(AceRuleGrant {
                        principal: principal.clone(),
                        object: object.clone(),
                        allow: *allow,
                        origin: AceOrigin::Resource(res.clone()),
                    });
                }
            }
        }
        out
    }

    /// Identifies persistent entries that duplicate currently active config-derived entries
    /// (for example, legacy SQLite rows persisted prior to O01 provenance separation).
    ///
    /// This method is strictly read-only so independently stored legacy grants are never
    /// deleted automatically without operator review.
    pub fn find_persisted_config_overlaps(
        &self,
    ) -> (Vec<(String, String)>, Vec<(String, String, bool)>) {
        let mut dup_principals = Vec::new();
        for (child, parents) in &self.persistent_principals {
            if let Some(cfg_parents) = self.config_principals.get(child) {
                for parent in parents {
                    if cfg_parents.contains(parent) {
                        dup_principals.push((child.clone(), parent.clone()));
                    }
                }
            }
        }
        let mut dup_rules = Vec::new();
        for ((principal, object), &allow) in &self.persistent_rules {
            if self.config_rules.get(&(principal.clone(), object.clone())) == Some(&allow) {
                dup_rules.push((principal.clone(), object.clone(), allow));
            }
        }
        (dup_principals, dup_rules)
    }

    /// Evaluates effective permissions for `principal` on `object` and returns the full
    /// provenance breakdown (reachable principals, contributing principal links, matching rules).
    pub fn effective_permissions_for_principal(
        &self,
        principal: &str,
        object: &str,
    ) -> EffectivePermissionView {
        let (Ok(norm_principal), Ok(norm_object)) =
            (normalize_ace_token(principal), normalize_ace_token(object))
        else {
            return EffectivePermissionView {
                allowed: false,
                truncated: false,
                reachable_principals: Vec::new(),
                matching_rules: Vec::new(),
                principal_grants: Vec::new(),
            };
        };
        self.build_effective_view(&[norm_principal], &norm_object)
    }

    /// Evaluates effective permissions for a verified `cta:<hex>` identity on `object` and
    /// returns the full provenance breakdown.
    pub fn effective_permissions_for_identity(
        &self,
        cta_id: &str,
        object: &str,
    ) -> EffectivePermissionView {
        let (Ok(norm_id), Ok(norm_object)) =
            (normalize_ace_token(cta_id), normalize_ace_token(object))
        else {
            return EffectivePermissionView {
                allowed: false,
                truncated: false,
                reachable_principals: Vec::new(),
                matching_rules: Vec::new(),
                principal_grants: Vec::new(),
            };
        };
        let seeds = if norm_id.starts_with("identifier.") {
            vec![norm_id]
        } else {
            vec![format!("identifier.{norm_id}"), norm_id]
        };
        self.build_effective_view(&seeds, &norm_object)
    }

    fn build_effective_view(
        &self,
        seeds: &[String],
        norm_object: &str,
    ) -> EffectivePermissionView {
        let (reachable, truncated) = self.collect_principals_for(seeds);
        let allowed = !truncated && self.evaluate_reachable(&reachable, norm_object);
        let mut reachable_principals: Vec<String> = reachable.iter().cloned().collect();
        reachable_principals.sort();

        let principal_grants = self
            .all_principals_with_origin()
            .into_iter()
            .filter(|g| reachable.contains(&g.child) && reachable.contains(&g.parent))
            .collect();

        let matching_rules = self
            .all_rules_with_origin()
            .into_iter()
            .filter(|r| {
                reachable.contains(&r.principal) && ace_object_matches(&r.object, norm_object)
            })
            .collect();

        EffectivePermissionView {
            allowed,
            truncated,
            reachable_principals,
            matching_rules,
            principal_grants,
        }
    }

    /// Total ephemeral rules + principal links currently owned by `resource`.
    pub fn ephemeral_count_for(&self, resource: &str) -> usize {
        self.ephemeral_principals.get(resource).map_or(0, Vec::len)
            + self.ephemeral_rules.get(resource).map_or(0, Vec::len)
    }

    /// Returns every principal reachable from `seeds`, and `true` if the BFS hit
    /// [`MAX_PRINCIPAL_BFS_VISITS`] and left some reachable principal out.
    fn collect_principals_for(&self, seeds: &[String]) -> (HashSet<String>, bool) {
        let mut visited: HashSet<String> = HashSet::new();
        let mut queue: VecDeque<String> = VecDeque::new();

        for seed in seeds {
            if visited.insert(seed.clone()) {
                queue.push_back(seed.clone());
            }
        }
        if visited.insert("builtin.everyone".to_owned()) {
            queue.push_back("builtin.everyone".to_owned());
        }

        while let Some(cur) = queue.pop_front() {
            let config = self.config_principals.get(&cur).into_iter().flatten();
            let persistent = self.persistent_principals.get(&cur).into_iter().flatten();
            let ephemeral = self
                .ephemeral_principals
                .values()
                .flatten()
                .filter(|(child, _)| child == &cur)
                .map(|(_, parent)| parent);
            for parent in config.chain(persistent).chain(ephemeral) {
                if visited.contains(parent) {
                    continue;
                }
                if visited.len() >= MAX_PRINCIPAL_BFS_VISITS {
                    return (visited, true);
                }
                visited.insert(parent.clone());
                queue.push_back(parent.clone());
            }
        }
        (visited, false)
    }

    fn evaluate_reachable(&self, reachable: &HashSet<String>, norm_object: &str) -> bool {
        let mut allowed = false;

        for ((principal, pattern), &allow) in &self.config_rules {
            if reachable.contains(principal) && ace_object_matches(pattern, norm_object) {
                if !allow {
                    return false;
                }
                allowed = true;
            }
        }
        for ((principal, pattern), &allow) in &self.persistent_rules {
            if reachable.contains(principal) && ace_object_matches(pattern, norm_object) {
                if !allow {
                    return false;
                }
                allowed = true;
            }
        }
        for rules in self.ephemeral_rules.values() {
            for (principal, pattern, allow) in rules {
                if reachable.contains(principal) && ace_object_matches(pattern, norm_object) {
                    if !*allow {
                        return false;
                    }
                    allowed = true;
                }
            }
        }
        allowed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn o01_config_only_admin_does_not_leak_into_persistent_store_across_restarts() {
        // Boot 1: configure temp admin + builtin defaults; independent mod role lives in persistent store.
        let mut persisted_principals = vec![(
            "identifier.cta:independent_mod".to_owned(),
            "group.mod".to_owned(),
        )];
        let mut persisted_rules = vec![(
            "group.mod".to_owned(),
            "command.kick".to_owned(),
            true,
        )];

        {
            let mut ace = AceEngine::new();
            ace.load_builtin_defaults();
            ace.load_persistent(&persisted_principals, &persisted_rules);
            ace.load_config(
                &[(
                    "identifier.cta:temp_cfg_admin".to_owned(),
                    "group.admin".to_owned(),
                )],
                &[(
                    "group.cfg_special".to_owned(),
                    "admin.audit".to_owned(),
                    true,
                )],
            );
            ace.load_config_admin_identities(&["cta:temp_owner".to_owned()]);

            assert!(ace.is_identity_allowed("cta:temp_owner", "admin.shutdown"));
            assert!(ace.is_identity_allowed("cta:temp_cfg_admin", "admin.ban"));
            assert!(ace.is_identity_allowed("cta:independent_mod", "command.kick"));

            // Unrelated persistent admin operation triggers a full persistence snapshot.
            ace.add_principal("identifier.cta:vip_user", "group.vip", None)
                .unwrap();
            ace.add_ace("group.vip", "vip.lounge", true, None).unwrap();

            persisted_principals = ace.persistent_principals();
            persisted_rules = ace.persistent_rules();

            // Neither config admin nor built-in defaults may leak into the persistent snapshot.
            assert!(!persisted_principals
                .iter()
                .any(|(c, _)| c.contains("temp_owner") || c.contains("temp_cfg_admin")));
            assert!(!persisted_rules
                .iter()
                .any(|(p, _, _)| p == "group.owner" || p == "group.admin" || p == "group.cfg_special"));
        }

        // Boot 2 & Boot 3: temp admins removed from server.toml; reload from persisted snapshot twice.
        for _restart in 0..2 {
            let mut ace = AceEngine::new();
            ace.load_builtin_defaults();
            ace.load_persistent(&persisted_principals, &persisted_rules);
            ace.load_config(&[], &[]);
            ace.load_config_admin_identities(&[]);

            assert!(
                !ace.is_identity_allowed("cta:temp_owner", "admin.shutdown"),
                "removed config owner must have zero authority after restart"
            );
            assert!(
                !ace.is_identity_allowed("cta:temp_cfg_admin", "admin.ban"),
                "removed config admin must have zero authority after restart"
            );
            assert!(
                ace.is_identity_allowed("cta:independent_mod", "command.kick"),
                "independently persisted mod role must survive"
            );
            assert!(
                ace.is_identity_allowed("cta:vip_user", "vip.lounge"),
                "unrelated persisted runtime grant must survive"
            );

            // Persist again on second restart to prove stability.
            persisted_principals = ace.persistent_principals();
            persisted_rules = ace.persistent_rules();
        }
    }

    #[test]
    fn o01_preserves_legacy_stored_grants_without_origin_and_reports_overlaps() {
        // Legacy SQLite database before origin separation contains both an independently stored
        // grant and a legacy copy of a configured principal.
        let legacy_principals = vec![
            (
                "identifier.cta:alice".to_owned(),
                "group.mod".to_owned(),
            ),
            (
                "identifier.cta:alice".to_owned(),
                "group.owner".to_owned(),
            ),
        ];
        let legacy_rules = vec![("group.mod".to_owned(), "command.kick".to_owned(), true)];

        let mut ace = AceEngine::new();
        ace.load_builtin_defaults();
        ace.load_persistent(&legacy_principals, &legacy_rules);
        ace.load_config_admin_identities(&["cta:alice".to_owned()]);

        // Overlap detection reports the duplicate without deleting legacy rows automatically.
        let (dup_p, dup_r) = ace.find_persisted_config_overlaps();
        assert_eq!(
            dup_p,
            vec![("identifier.cta:alice".to_owned(), "group.owner".to_owned())]
        );
        assert!(dup_r.is_empty());
        assert_eq!(ace.persistent_principals().len(), 2);

        // Effective view exposes both Config and Persistent provenances.
        let view = ace.effective_permissions_for_identity("cta:alice", "command.kick");
        assert!(view.allowed);
        assert!(view
            .principal_grants
            .iter()
            .any(|g| g.parent == "group.owner" && g.origin == AceOrigin::Config));
        assert!(view
            .principal_grants
            .iter()
            .any(|g| g.parent == "group.owner" && g.origin == AceOrigin::Persistent));
        assert!(view
            .principal_grants
            .iter()
            .any(|g| g.parent == "group.mod" && g.origin == AceOrigin::Persistent));

        // Explicit operator removal of the legacy persisted copy keeps the independent mod role
        // while config grant remains governed strictly by server.toml.
        assert!(ace.remove_principal("identifier.cta:alice", "group.owner", None));
        assert_eq!(
            ace.persistent_principals(),
            vec![("identifier.cta:alice".to_owned(), "group.mod".to_owned())]
        );
        // Still allowed in current run because server.toml still lists cta:alice.
        assert!(ace.is_identity_allowed("cta:alice", "admin.shutdown"));
    }

    #[test]
    fn o01_explicit_deny_across_layers_always_wins() {
        let mut ace = AceEngine::new();
        ace.load_builtin_defaults();
        ace.load_config_admin_identities(&["cta:alice".to_owned()]);
        ace.add_ace("identifier.cta:alice", "admin.dangerous", false, None)
            .unwrap();

        assert!(ace.is_identity_allowed("cta:alice", "admin.ban"));
        assert!(!ace.is_identity_allowed("cta:alice", "admin.dangerous"));

        let view = ace.effective_permissions_for_identity("cta:alice", "admin.dangerous");
        assert!(!view.allowed);
        assert!(view
            .matching_rules
            .iter()
            .any(|r| !r.allow && r.origin == AceOrigin::Persistent));
        assert!(view
            .matching_rules
            .iter()
            .any(|r| r.allow && r.origin == AceOrigin::Config));
    }
}
