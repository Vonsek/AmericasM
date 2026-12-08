//! resource-based replicated State Bags (`Global`, `Player(id)`, `Entity(id)`).
//!
//! Server maintains canonical revisions and enforces owner/admin write authorization;
//! clients apply updates monotonically by revision and query bags locally in O(log N).

use std::collections::BTreeMap;

use thiserror::Error;

use crate::types::{NetEntityId, PlayerId};

/// Maximum UTF-8 byte length of a State Bag key.
pub const MAX_BAG_KEY_LEN: usize = 128;

/// Maximum UTF-8 byte length of a `BagValue::Str`.
pub const MAX_BAG_STR_LEN: usize = 256;

/// Maximum byte length of a `BagValue::Bytes` payload.
pub const MAX_BAG_BYTES_LEN: usize = 512;

/// Maximum server-authoritative keys stored in a [`StateBagStore`] (dedicated pool never starved
/// by untrusted client writes).
pub const MAX_STATE_BAG_ENTRIES: usize = 4096;

/// Default maximum client-written replicated State Bag keys per connected player.
pub const MAX_CLIENT_KEYS_PER_PLAYER: usize = 32;

/// Default maximum serialized byte size of a single client-written State Bag value.
pub const MAX_CLIENT_BAG_VALUE_BYTES: usize = 256;

/// Global cap on total client-written State Bag entries across all connected players.
pub const MAX_CLIENT_STATE_BAG_ENTRIES: usize = 1024;

/// Errors returned by quota-enforced client State Bag writes.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Error)]
pub enum StateBagError {
    #[error("state bag key is empty or exceeds {limit} bytes")]
    InvalidKey { limit: usize },
    #[error("state bag value exceeds {limit_bytes} bytes or contains non-finite float")]
    ValueTooLarge { limit_bytes: usize },
    #[error("player {owner:?} exceeded client state bag quota ({limit} keys)")]
    QuotaExceeded { owner: PlayerId, limit: usize },
    #[error("global client state bag pool is full ({limit} keys)")]
    GlobalClientPoolFull { limit: usize },
}

/// Entity or scope owning a State Bag key-value pair.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum BagTarget {
    Global,
    Player(PlayerId),
    Entity(NetEntityId),
}

/// Typed value stored inside a State Bag.
#[derive(Clone, Debug, PartialEq)]
pub enum BagValue {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    Bytes(Vec<u8>),
}

/// Single replicated (or local-only) State Bag mutation.
#[derive(Clone, Debug, PartialEq)]
pub struct StateBagDelta {
    pub target: BagTarget,
    pub key: String,
    pub value: BagValue,
    pub revision: u64,
    pub replicated: bool,
}

#[derive(Clone, Debug)]
struct StoredEntry {
    value: BagValue,
    revision: u64,
    replicated: bool,
    /// `Some(pid)` when created/owned by an unprivileged client write; `None` for
    /// server-authoritative keys (which draw from the dedicated server pool).
    client_owner: Option<PlayerId>,
}

/// Maximum delete tombstones retained to block stale packet resurrection.
const MAX_TOMBSTONES: usize = MAX_STATE_BAG_ENTRIES;

/// Canonical key-value State Bag store shared by both `americasm-server` and `ClientTransport`.
///
/// Indexed by `BagTarget -> (key -> StoredEntry)` so `&str` reads allocate zero heap memory
/// and per-player / per-entity teardown is O(log N) instead of a full-table scan.
///
/// Server-authoritative entries draw from a dedicated [`MAX_STATE_BAG_ENTRIES`] pool isolated
/// from untrusted client-written keys ([`MAX_CLIENT_KEYS_PER_PLAYER`] per player /
/// [`MAX_CLIENT_STATE_BAG_ENTRIES`] global) so a client can never starve server bags.
#[derive(Clone, Debug, Default)]
pub struct StateBagStore {
    next_revision: u64,
    total_entries: usize,
    total_server_entries: usize,
    total_client_entries: usize,
    client_entry_counts: BTreeMap<PlayerId, usize>,
    entries: BTreeMap<BagTarget, BTreeMap<String, StoredEntry>>,
    tombstones: BTreeMap<(BagTarget, String), u64>,
}

impl StateBagStore {
    pub fn new() -> Self {
        Self {
            next_revision: 1,
            total_entries: 0,
            total_server_entries: 0,
            total_client_entries: 0,
            client_entry_counts: BTreeMap::new(),
            entries: BTreeMap::new(),
            tombstones: BTreeMap::new(),
        }
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.tombstones.clear();
        self.client_entry_counts.clear();
        self.total_entries = 0;
        self.total_server_entries = 0;
        self.total_client_entries = 0;
        self.next_revision = 1;
    }

    fn decrement_owner_counters(&mut self, owner: Option<PlayerId>) {
        match owner {
            Some(pid) => {
                self.total_client_entries = self.total_client_entries.saturating_sub(1);
                if let Some(count) = self.client_entry_counts.get_mut(&pid) {
                    *count = count.saturating_sub(1);
                    if *count == 0 {
                        self.client_entry_counts.remove(&pid);
                    }
                }
            }
            None => {
                self.total_server_entries = self.total_server_entries.saturating_sub(1);
            }
        }
    }

    fn increment_owner_counters(&mut self, owner: Option<PlayerId>) {
        match owner {
            Some(pid) => {
                self.total_client_entries = self.total_client_entries.saturating_add(1);
                *self.client_entry_counts.entry(pid).or_insert(0) += 1;
            }
            None => {
                self.total_server_entries = self.total_server_entries.saturating_add(1);
            }
        }
    }

    /// Number of client-owned State Bag keys currently held by `owner`.
    pub fn client_key_count(&self, owner: PlayerId) -> usize {
        self.client_entry_counts.get(&owner).copied().unwrap_or(0)
    }

    fn record_tombstone(&mut self, target: BagTarget, key: String, revision: u64) {
        let map_key = (target, key);
        if let Some(prev) = self.tombstones.get_mut(&map_key) {
            if revision > *prev {
                *prev = revision;
            }
            return;
        }
        if self.tombstones.len() >= MAX_TOMBSTONES
            && let Some(oldest_key) = self
                .tombstones
                .iter()
                .min_by_key(|&(_, &rev)| rev)
                .map(|(k, _)| k.clone())
        {
            self.tombstones.remove(&oldest_key);
        }
        self.tombstones.insert(map_key, revision);
    }

    pub fn len(&self) -> usize {
        self.total_entries
    }

    pub fn is_empty(&self) -> bool {
        self.total_entries == 0
    }

    /// Reads the current value for `(target, key)`, if present and non-null. Zero allocations.
    #[inline]
    pub fn get(&self, target: BagTarget, key: &str) -> Option<&BagValue> {
        let entry = self.entries.get(&target)?.get(key)?;
        if matches!(entry.value, BagValue::Null) {
            None
        } else {
            Some(&entry.value)
        }
    }

    /// Reads `(value, revision)` for `(target, key)`. Zero allocations.
    #[inline]
    pub fn get_with_revision(&self, target: BagTarget, key: &str) -> Option<(&BagValue, u64)> {
        let entry = self.entries.get(&target)?.get(key)?;
        Some((&entry.value, entry.revision))
    }

    /// Server-authoritative mutation that skips unchanged writes (byte/value-equality dedup).
    ///
    /// Returns `None` when `(target, key)` already holds the exact same `(value, replicated)`
    /// state (or is already absent for `BagValue::Null`), eliminating redundant revisions and
    /// network broadcasts.
    pub fn apply_authoritative_if_changed(
        &mut self,
        target: BagTarget,
        key: impl Into<String>,
        value: BagValue,
        replicated: bool,
    ) -> Option<StateBagDelta> {
        let key = key.into();
        if matches!(value, BagValue::Null) {
            let exists = self
                .entries
                .get(&target)
                .is_some_and(|bag| bag.contains_key(key.as_str()));
            if !exists {
                return None;
            }
        } else if let Some(existing) = self
            .entries
            .get(&target)
            .and_then(|bag| bag.get(key.as_str()))
            && existing.value == value
            && existing.replicated == replicated
        {
            return None;
        }
        self.try_apply_authoritative(target, key, value, replicated)
    }

    /// Capacity-checked server-authoritative mutation that skips unchanged writes.
    ///
    /// Draws from the dedicated server-authoritative pool ([`MAX_STATE_BAG_ENTRIES`]) and is
    /// never starved by untrusted client-owned keys.
    pub fn try_apply_authoritative_if_changed(
        &mut self,
        target: BagTarget,
        key: impl Into<String>,
        value: BagValue,
        replicated: bool,
    ) -> Option<StateBagDelta> {
        self.apply_authoritative_if_changed(target, key, value, replicated)
    }

    /// Capacity-checked server-authoritative mutation.
    ///
    /// Returns `None` without advancing the revision counter or emitting a delta when
    /// server-authoritative entries reach [`MAX_STATE_BAG_ENTRIES`] and `(target, key)` is not
    /// already a server-authoritative key, eliminating server/client cap desync while ensuring
    /// client-owned keys can never block server writes.
    pub fn try_apply_authoritative(
        &mut self,
        target: BagTarget,
        key: impl Into<String>,
        value: BagValue,
        replicated: bool,
    ) -> Option<StateBagDelta> {
        let key = key.into();
        if !matches!(value, BagValue::Null) {
            let is_existing_server_key = self
                .entries
                .get(&target)
                .and_then(|bag| bag.get(key.as_str()))
                .is_some_and(|e| e.client_owner.is_none());
            if !is_existing_server_key && self.total_server_entries >= MAX_STATE_BAG_ENTRIES {
                return None;
            }
        }
        Some(self.apply_authoritative(target, key, value, replicated))
    }

    /// Server-authoritative mutation: assigns the next canonical monotonic revision,
    /// updates storage, and returns the resulting [`StateBagDelta`] ready for replication.
    pub fn apply_authoritative(
        &mut self,
        target: BagTarget,
        key: impl Into<String>,
        value: BagValue,
        replicated: bool,
    ) -> StateBagDelta {
        let key = key.into();
        let revision = self.next_revision;
        self.next_revision = self.next_revision.wrapping_add(1).max(1);

        if matches!(value, BagValue::Null) {
            let mut removed_owner = None;
            let mut was_removed = false;
            if let Some(bag) = self.entries.get_mut(&target) {
                if let Some(old) = bag.remove(key.as_str()) {
                    removed_owner = old.client_owner;
                    was_removed = true;
                    self.total_entries = self.total_entries.saturating_sub(1);
                }
                if bag.is_empty() {
                    self.entries.remove(&target);
                }
            }
            if was_removed {
                self.decrement_owner_counters(removed_owner);
            }
            self.record_tombstone(target, key.clone(), revision);
        } else {
            let existing_owner = self
                .entries
                .get(&target)
                .and_then(|bag| bag.get(key.as_str()))
                .map(|e| e.client_owner);
            let can_write = matches!(existing_owner, Some(None))
                || self.total_server_entries < MAX_STATE_BAG_ENTRIES;
            if can_write {
                self.tombstones.remove(&(target, key.clone()));
                if let Some(prev_owner) = existing_owner {
                    if let Some(prev_pid) = prev_owner {
                        // Promote client-owned key to server-authoritative pool.
                        self.decrement_owner_counters(Some(prev_pid));
                        self.increment_owner_counters(None);
                    }
                    if let Some(existing) = self
                        .entries
                        .get_mut(&target)
                        .and_then(|bag| bag.get_mut(key.as_str()))
                    {
                        existing.value = value.clone();
                        existing.revision = revision;
                        existing.replicated = replicated;
                        existing.client_owner = None;
                    }
                } else {
                    self.entries.entry(target).or_default().insert(
                        key.clone(),
                        StoredEntry {
                            value: value.clone(),
                            revision,
                            replicated,
                            client_owner: None,
                        },
                    );
                    self.total_entries += 1;
                    self.increment_owner_counters(None);
                }
            }
        }

        StateBagDelta {
            target,
            key,
            value,
            revision,
            replicated,
        }
    }

    /// Quota-enforced client-initiated replicated State Bag mutation.
    ///
    /// Enforces key length (`<= MAX_BAG_KEY_LEN`), value byte length (`<= max_value_bytes`),
    /// per-player key count (`<= max_per_player`), and the global client pool
    /// ([`MAX_CLIENT_STATE_BAG_ENTRIES`]), ensuring untrusted client writes can never starve
    /// server-authoritative State Bags.
    pub fn apply_client_write_with_quota(
        &mut self,
        owner: PlayerId,
        target: BagTarget,
        key: String,
        value: BagValue,
        max_per_player: usize,
        max_value_bytes: usize,
    ) -> Result<Option<StateBagDelta>, StateBagError> {
        if key.is_empty() || key.len() > MAX_BAG_KEY_LEN {
            return Err(StateBagError::InvalidKey {
                limit: MAX_BAG_KEY_LEN,
            });
        }
        let val_bytes = match &value {
            BagValue::Null => 0,
            BagValue::Bool(_) => 1,
            BagValue::Int(_) => 8,
            BagValue::Float(f) => {
                if !f.is_finite() {
                    return Err(StateBagError::ValueTooLarge {
                        limit_bytes: max_value_bytes,
                    });
                }
                8
            }
            BagValue::Str(s) => s.len(),
            BagValue::Bytes(b) => b.len(),
        };
        if val_bytes > max_value_bytes {
            return Err(StateBagError::ValueTooLarge {
                limit_bytes: max_value_bytes,
            });
        }

        if matches!(value, BagValue::Null) {
            let mut removed_owner = None;
            let mut was_removed = false;
            if let Some(bag) = self.entries.get_mut(&target) {
                if let Some(old) = bag.remove(key.as_str()) {
                    removed_owner = old.client_owner;
                    was_removed = true;
                    self.total_entries = self.total_entries.saturating_sub(1);
                }
                if bag.is_empty() {
                    self.entries.remove(&target);
                }
            }
            if !was_removed {
                return Ok(None);
            }
            self.decrement_owner_counters(removed_owner);
            let revision = self.next_revision;
            self.next_revision = self.next_revision.wrapping_add(1).max(1);
            self.record_tombstone(target, key.clone(), revision);
            return Ok(Some(StateBagDelta {
                target,
                key,
                value: BagValue::Null,
                revision,
                replicated: true,
            }));
        }

        let existing_info = self
            .entries
            .get(&target)
            .and_then(|bag| bag.get(key.as_str()))
            .map(|e| (e.client_owner, e.value == value && e.replicated));

        if let Some((prev_owner, unchanged)) = existing_info {
            if unchanged && prev_owner == Some(owner) {
                return Ok(None);
            }
            let needs_new_player_slot = prev_owner != Some(owner);
            let needs_new_global_slot = prev_owner.is_none();
            if needs_new_player_slot && self.client_key_count(owner) >= max_per_player {
                return Err(StateBagError::QuotaExceeded {
                    owner,
                    limit: max_per_player,
                });
            }
            if needs_new_global_slot && self.total_client_entries >= MAX_CLIENT_STATE_BAG_ENTRIES {
                return Err(StateBagError::GlobalClientPoolFull {
                    limit: MAX_CLIENT_STATE_BAG_ENTRIES,
                });
            }
            if prev_owner != Some(owner) {
                self.decrement_owner_counters(prev_owner);
                self.increment_owner_counters(Some(owner));
            }
            let revision = self.next_revision;
            self.next_revision = self.next_revision.wrapping_add(1).max(1);
            if let Some(existing) = self
                .entries
                .get_mut(&target)
                .and_then(|bag| bag.get_mut(key.as_str()))
            {
                existing.value = value.clone();
                existing.revision = revision;
                existing.replicated = true;
                existing.client_owner = Some(owner);
            }
            return Ok(Some(StateBagDelta {
                target,
                key,
                value,
                revision,
                replicated: true,
            }));
        }

        if self.client_key_count(owner) >= max_per_player {
            return Err(StateBagError::QuotaExceeded {
                owner,
                limit: max_per_player,
            });
        }
        if self.total_client_entries >= MAX_CLIENT_STATE_BAG_ENTRIES {
            return Err(StateBagError::GlobalClientPoolFull {
                limit: MAX_CLIENT_STATE_BAG_ENTRIES,
            });
        }

        let revision = self.next_revision;
        self.next_revision = self.next_revision.wrapping_add(1).max(1);
        self.tombstones.remove(&(target, key.clone()));
        self.entries.entry(target).or_default().insert(
            key.clone(),
            StoredEntry {
                value: value.clone(),
                revision,
                replicated: true,
                client_owner: Some(owner),
            },
        );
        self.total_entries += 1;
        self.increment_owner_counters(Some(owner));
        Ok(Some(StateBagDelta {
            target,
            key,
            value,
            revision,
            replicated: true,
        }))
    }

    /// Removes every client-owned key written by `owner` across all targets (e.g. on disconnect),
    /// returning deletion deltas suitable for replication.
    pub fn remove_client_owned_keys(&mut self, owner: PlayerId) -> Vec<StateBagDelta> {
        let mut to_remove: Vec<(BagTarget, String)> = Vec::new();
        for (&target, bag) in &self.entries {
            for (k, entry) in bag {
                if entry.client_owner == Some(owner) {
                    to_remove.push((target, k.clone()));
                }
            }
        }
        let mut deltas = Vec::with_capacity(to_remove.len());
        for (target, key) in to_remove {
            let removed = if let Some(bag) = self.entries.get_mut(&target) {
                let old = bag.remove(key.as_str());
                if bag.is_empty() {
                    self.entries.remove(&target);
                }
                old
            } else {
                None
            };
            if let Some(old) = removed {
                self.total_entries = self.total_entries.saturating_sub(1);
                self.decrement_owner_counters(old.client_owner);
                let revision = self.next_revision;
                self.next_revision = self.next_revision.wrapping_add(1).max(1);
                self.record_tombstone(target, key.clone(), revision);
                if old.replicated {
                    deltas.push(StateBagDelta {
                        target,
                        key,
                        value: BagValue::Null,
                        revision,
                        replicated: true,
                    });
                }
            }
        }
        deltas
    }

    /// Client-side application of a server-stamped delta. Ignores stale revisions and
    /// prevents stale packets from resurrecting keys deleted at a newer revision.
    /// Returns `true` if the delta updated local state.
    pub fn apply_remote(&mut self, delta: &StateBagDelta) -> bool {
        if let Some(existing) = self
            .entries
            .get(&delta.target)
            .and_then(|bag| bag.get(delta.key.as_str()))
            && delta.revision < existing.revision
        {
            return false;
        }
        if let Some(&deleted_rev) = self
            .tombstones
            .get(&(delta.target, delta.key.clone()))
            && delta.revision <= deleted_rev
        {
            return false;
        }
        if delta.revision >= self.next_revision {
            self.next_revision = delta.revision.wrapping_add(1).max(1);
        }
        if matches!(delta.value, BagValue::Null) {
            let mut removed_owner = None;
            let mut was_removed = false;
            if let Some(bag) = self.entries.get_mut(&delta.target) {
                if let Some(old) = bag.remove(delta.key.as_str()) {
                    removed_owner = old.client_owner;
                    was_removed = true;
                    self.total_entries = self.total_entries.saturating_sub(1);
                }
                if bag.is_empty() {
                    self.entries.remove(&delta.target);
                }
            }
            if was_removed {
                self.decrement_owner_counters(removed_owner);
            }
            self.record_tombstone(delta.target, delta.key.clone(), delta.revision);
        } else {
            let exists = self
                .entries
                .get(&delta.target)
                .is_some_and(|bag| bag.contains_key(delta.key.as_str()));
            if !exists
                && self.total_entries >= MAX_STATE_BAG_ENTRIES + MAX_CLIENT_STATE_BAG_ENTRIES
            {
                return false;
            }
            self.tombstones.remove(&(delta.target, delta.key.clone()));
            let bag = self.entries.entry(delta.target).or_default();
            if let Some(existing) = bag.get_mut(delta.key.as_str()) {
                existing.value = delta.value.clone();
                existing.revision = delta.revision;
                existing.replicated = delta.replicated;
            } else {
                bag.insert(
                    delta.key.clone(),
                    StoredEntry {
                        value: delta.value.clone(),
                        revision: delta.revision,
                        replicated: delta.replicated,
                        client_owner: None,
                    },
                );
                self.total_entries += 1;
                self.total_server_entries += 1;
            }
        }
        true
    }

    /// Returns all entries (both replicated and server-private) as [`StateBagDelta`]s for
    /// server-side Lua host synchronization.
    pub fn all_entries_snapshot(&self) -> Vec<StateBagDelta> {
        let mut out = Vec::with_capacity(self.total_entries);
        for (&target, bag) in &self.entries {
            for (key, e) in bag {
                out.push(StateBagDelta {
                    target,
                    key: key.clone(),
                    value: e.value.clone(),
                    revision: e.revision,
                    replicated: e.replicated,
                });
            }
        }
        out
    }

    /// Returns all replicated entries as [`StateBagDelta`]s for full-sync on `PlayerJoin`.
    pub fn replicated_snapshot(&self) -> Vec<StateBagDelta> {
        let mut out = Vec::with_capacity(self.total_entries);
        for (&target, bag) in &self.entries {
            for (key, e) in bag {
                if e.replicated {
                    out.push(StateBagDelta {
                        target,
                        key: key.clone(),
                        value: e.value.clone(),
                        revision: e.revision,
                        replicated: true,
                    });
                }
            }
        }
        out
    }

    /// Removes all keys belonging to a disconnected player in O(log N).
    pub fn remove_player(&mut self, player_id: PlayerId) {
        let target = BagTarget::Player(player_id);
        if let Some(removed) = self.entries.remove(&target) {
            self.total_entries = self.total_entries.saturating_sub(removed.len());
            for entry in removed.values() {
                self.decrement_owner_counters(entry.client_owner);
            }
        }
        self.tombstones.retain(|(t, _), _| *t != target);
    }

    /// Removes all keys belonging to a despawned networked entity in O(log N).
    pub fn remove_entity(&mut self, entity_id: NetEntityId) {
        let target = BagTarget::Entity(entity_id);
        if let Some(removed) = self.entries.remove(&target) {
            self.total_entries = self.total_entries.saturating_sub(removed.len());
            for entry in removed.values() {
                self.decrement_owner_counters(entry.client_owner);
            }
        }
        self.tombstones.retain(|(t, _), _| *t != target);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_quota_exhaustion_never_blocks_server_authoritative_bags() {
        let mut store = StateBagStore::new();
        let p1 = PlayerId(1);

        // Player 1 writes up to MAX_CLIENT_KEYS_PER_PLAYER (32) keys cleanly.
        for i in 0..MAX_CLIENT_KEYS_PER_PLAYER {
            let delta = store
                .apply_client_write_with_quota(
                    p1,
                    BagTarget::Player(p1),
                    format!("player:custom:k{i}"),
                    BagValue::Str("ok".to_owned()),
                    MAX_CLIENT_KEYS_PER_PLAYER,
                    MAX_CLIENT_BAG_VALUE_BYTES,
                )
                .expect("within per-player quota");
            assert!(delta.is_some());
        }
        assert_eq!(store.client_key_count(p1), MAX_CLIENT_KEYS_PER_PLAYER);

        // Oversized value rejected.
        assert_eq!(
            store.apply_client_write_with_quota(
                p1,
                BagTarget::Player(p1),
                "player:custom:k0".to_owned(),
                BagValue::Str("x".repeat(MAX_CLIENT_BAG_VALUE_BYTES + 1)),
                MAX_CLIENT_KEYS_PER_PLAYER,
                MAX_CLIENT_BAG_VALUE_BYTES,
            ),
            Err(StateBagError::ValueTooLarge {
                limit_bytes: MAX_CLIENT_BAG_VALUE_BYTES,
            })
        );

        // Writes 33..100 MUST fail with QuotaExceeded.
        for i in MAX_CLIENT_KEYS_PER_PLAYER..100 {
            assert_eq!(
                store.apply_client_write_with_quota(
                    p1,
                    BagTarget::Player(p1),
                    format!("player:custom:k{i}"),
                    BagValue::Int(i as i64),
                    MAX_CLIENT_KEYS_PER_PLAYER,
                    MAX_CLIENT_BAG_VALUE_BYTES,
                ),
                Err(StateBagError::QuotaExceeded {
                    owner: p1,
                    limit: MAX_CLIENT_KEYS_PER_PLAYER,
                })
            );
        }

        // Fill the entire global client pool across 32 distinct players.
        for pid in 2u16..=33u16 {
            let owner = PlayerId(pid);
            for i in 0..MAX_CLIENT_KEYS_PER_PLAYER {
                let res = store.apply_client_write_with_quota(
                    owner,
                    BagTarget::Player(owner),
                    format!("player:custom:k{i}"),
                    BagValue::Int(1),
                    MAX_CLIENT_KEYS_PER_PLAYER,
                    MAX_CLIENT_BAG_VALUE_BYTES,
                );
                if pid == 33 {
                    assert_eq!(
                        res,
                        Err(StateBagError::GlobalClientPoolFull {
                            limit: MAX_CLIENT_STATE_BAG_ENTRIES,
                        })
                    );
                } else {
                    assert!(res.is_ok());
                }
            }
        }

        // Server-authoritative writes MUST continue succeeding even when client pool is 100% full!
        let auth_global = store.try_apply_authoritative_if_changed(
            BagTarget::Global,
            "convar:sv_hostname",
            BagValue::Str("AmericasM".to_owned()),
            true,
        );
        assert!(auth_global.is_some());
        let auth_econ = store.try_apply_authoritative_if_changed(
            BagTarget::Player(p1),
            "economy:balance",
            BagValue::Int(5000),
            true,
        );
        assert!(auth_econ.is_some());

        // Disconnect cleanup removes all client-owned keys for Player 1 without touching server bags.
        let removed = store.remove_client_owned_keys(p1);
        assert_eq!(removed.len(), MAX_CLIENT_KEYS_PER_PLAYER);
        assert_eq!(store.client_key_count(p1), 0);
        assert_eq!(
            store.get(BagTarget::Player(p1), "economy:balance"),
            Some(&BagValue::Int(5000))
        );
    }
}
