//! Pure-Rust (`#![forbid(unsafe_code)]`) granular ACE permission engine with cycle-safe
//! principal DAG inheritance, wildcard object matching, explicit-deny precedence, and
//! clean separation between persistent (config/SQLite) and ephemeral resource-owned rules.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

use crate::ScriptError;

/// Maximum length of a normalized ACE principal or object identifier.
pub const MAX_ACE_TOKEN_LEN: usize = 128;

/// Maximum principal nodes visited in a single BFS evaluation (defense-in-depth cap).
const MAX_PRINCIPAL_BFS_VISITS: usize = 256;

/// Maximum ephemeral rules or principal links a single resource may register.
pub const MAX_EPHEMERAL_ACE_PER_RESOURCE: usize = 256;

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
    if trimmed
        .chars()
        .any(|c| c.is_control() || c.is_whitespace())
    {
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
    persistent_principals: BTreeMap<String, BTreeSet<String>>,
    persistent_rules: BTreeMap<(String, String), bool>,
    ephemeral_principals: HashMap<String, Vec<(String, String)>>,
    ephemeral_rules: HashMap<String, Vec<(String, String, bool)>>,
}

impl AceEngine {
    pub fn new() -> Self {
        Self::default()
    }

    /// Bulk-loads persistent principals and rules (e.g. from SQLite WAL or `server.toml`).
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
        let r_removed = self
            .ephemeral_rules
            .remove(resource)
            .map_or(0, |v| v.len());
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

    /// Returns a deterministic snapshot of all persistent `(child, parent)` principal links
    /// suitable for SQLite WAL persistence.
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
    pub fn persistent_rules(&self) -> Vec<(String, String, bool)> {
        self.persistent_rules
            .iter()
            .map(|((p, o), &allow)| (p.clone(), o.clone(), allow))
            .collect()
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
            let persistent = self.persistent_principals.get(&cur).into_iter().flatten();
            let ephemeral = self
                .ephemeral_principals
                .values()
                .flatten()
                .filter(|(child, _)| child == &cur)
                .map(|(_, parent)| parent);
            for parent in persistent.chain(ephemeral) {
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
