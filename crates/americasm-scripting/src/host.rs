//! Host-side event/command/keybind queues, per-tick coalesced State Bag queue (fixing
//! AmericasM's `#TODO` unthrottled write storm per `performance design guidelines` §3.1), and `InMemoryHostApi`.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use americasm_proto::{BagTarget, BagValue, EventTarget, NetEntityId, PlayerId, ShopZone, StateBagStore};

use crate::{
    ConvarStore, DbBridge, EconomyBridge, HttpBridge, ScriptError, ScriptHostApi, ScriptValue,
    validate_script_args,
};

/// Maximum buffered script log entries retained per tick in [`InMemoryHostApi`].
pub const MAX_LOGS_PER_TICK: usize = 256;

/// Maximum byte length of a single script log line in [`InMemoryHostApi`].
pub const MAX_LOG_LINE_BYTES: usize = 512;

/// Queued outbound event emitted by a script during a tick.
#[derive(Clone, Debug, PartialEq)]
pub enum OutboundEvent {
    Server {
        resource: String,
        name: String,
        args: Vec<ScriptValue>,
    },
    Client {
        resource: String,
        name: String,
        target: EventTarget,
        args: Vec<ScriptValue>,
    },
    Local {
        resource: String,
        name: String,
        args: Vec<ScriptValue>,
    },
}

/// Registered script command (`RegisterCommand`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScriptCommand {
    pub resource: String,
    pub name: String,
    pub restricted: bool,
}

/// Maximum active coordinate blips a single script resource may register simultaneously.
pub const MAX_BLIPS_PER_RESOURCE: usize = 64;

/// Maximum UTF-8 byte length accepted for `ShowNotification` / `ShowHelpText`.
pub const MAX_HUD_TEXT_BYTES: usize = 256;

/// Snapshot of the local client player's live engine state exposed to client Lua 5.4 natives.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LocalPlayerSnapshot {
    pub player_id: PlayerId,
    pub pos: [f32; 3],
    pub heading: f32,
    pub health: f32,
    pub in_vehicle: bool,
    pub current_shop_zone: Option<ShopZone>,
}

/// Resource-owned coordinate blip registered via `AddBlipForCoord`.
#[derive(Clone, Debug, PartialEq)]
pub struct ScriptBlip {
    pub id: u32,
    pub resource: String,
    pub pos: [f32; 3],
    pub label: String,
}

/// Queued HUD toast notification or help prompt emitted by `ShowNotification` / `ShowHelpText`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScriptHudNotice {
    pub resource: String,
    pub text: String,
    pub is_help: bool,
}

/// Queued resource-based routing bucket mutation emitted by Lua server scripts.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum RoutingBucketOp {
    Player(PlayerId, u32),
    Entity(NetEntityId, u32),
}

/// Lifecycle action emitted by a `playerConnecting` deferral handler.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DeferralKind {
    Defer,
    Update(String),
    Done(Option<String>),
}

/// Connection deferral action bound to a server-issued connecting queue token.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DeferralAction {
    pub token: u64,
    pub kind: DeferralKind,
}

/// Registered key mapping (`RegisterKeyMapping`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScriptKeyMapping {
    pub resource: String,
    pub command: String,
    pub description: String,
    pub mapper: String,
    pub key: String,
}

/// Coalesced per-tick State Bag write queue with equality deduplication.
///
/// Multiple writes to the same `(target, key)` within a single tick collapse into one wire delta,
/// and writing an identical value to what is already stored emits **zero** network traffic!
#[derive(Default)]
pub struct CoalescedBagQueue {
    pending: BTreeMap<BagTarget, HashMap<String, (BagValue, bool)>>,
    committed_replicated: BTreeMap<BagTarget, HashMap<String, bool>>,
    count: usize,
}

impl CoalescedBagQueue {
    pub fn new() -> Self {
        Self::default()
    }

    /// Records the replication flag of a committed entry in `store` so `replicated` flips
    /// (`false -> true` or `true -> false`) with an unchanged value are never deduplicated away.
    pub fn record_committed(&mut self, target: BagTarget, key: &str, value: &BagValue, replicated: bool) {
        if matches!(value, BagValue::Null) {
            if let Some(m) = self.committed_replicated.get_mut(&target) {
                m.remove(key);
                if m.is_empty() {
                    self.committed_replicated.remove(&target);
                }
            }
        } else {
            self.committed_replicated
                .entry(target)
                .or_default()
                .insert(key.to_owned(), replicated);
        }
    }

    /// Replaces tracked committed replication flags from a full [`StateBagStore`] snapshot.
    pub fn reset_committed_from(&mut self, store: &StateBagStore) {
        self.committed_replicated.clear();
        for delta in store.all_entries_snapshot() {
            self.committed_replicated
                .entry(delta.target)
                .or_default()
                .insert(delta.key, delta.replicated);
        }
    }

    #[inline]
    fn committed_matches(
        &self,
        store: &StateBagStore,
        target: BagTarget,
        key: &str,
        value: &BagValue,
        replicated: bool,
    ) -> bool {
        if matches!(value, BagValue::Null) {
            return store.get(target, key).is_none();
        }
        if store.get(target, key) != Some(value) {
            return false;
        }
        self.committed_replicated
            .get(&target)
            .and_then(|m| m.get(key))
            .copied()
            .unwrap_or(true)
            == replicated
    }

    /// Looks up a pending dirty value without allocating a `String` key.
    #[inline]
    pub fn get_pending(&self, target: BagTarget, key: &str) -> Option<&(BagValue, bool)> {
        self.pending.get(&target).and_then(|m| m.get(key))
    }

    /// Enqueues a write if it differs from the currently committed `(value, replicated)` in `store`.
    /// Returns `true` if the write was queued as dirty, `false` if deduplicated as a no-op.
    pub fn enqueue_if_changed(
        &mut self,
        store: &StateBagStore,
        target: BagTarget,
        key: String,
        value: BagValue,
        replicated: bool,
    ) -> bool {
        if let Some(map) = self.pending.get_mut(&target)
            && let Some(existing) = map.get_mut(key.as_str())
        {
            if existing.0 == value && existing.1 == replicated {
                return false;
            }
            *existing = (value, replicated);
            return true;
        }
        if self.committed_matches(store, target, &key, &value, replicated) {
            return false;
        }
        self.pending
            .entry(target)
            .or_default()
            .insert(key, (value, replicated));
        self.count += 1;
        true
    }

    /// Zero-allocation-on-noop variant accepting borrowed `&str` and `&BagValue`.
    pub fn enqueue_str_if_changed(
        &mut self,
        store: &StateBagStore,
        target: BagTarget,
        key: &str,
        value: &BagValue,
        replicated: bool,
    ) -> bool {
        if let Some(map) = self.pending.get_mut(&target)
            && let Some(existing) = map.get_mut(key)
        {
            if existing.0 == *value && existing.1 == replicated {
                return false;
            }
            existing.0 = value.clone();
            existing.1 = replicated;
            return true;
        }
        if self.committed_matches(store, target, key, value, replicated) {
            return false;
        }
        self.pending
            .entry(target)
            .or_default()
            .insert(key.to_owned(), (value.clone(), replicated));
        self.count += 1;
        true
    }

    /// Drains all coalesced dirty State Bag writes ready for end-of-tick flush.
    pub fn drain(&mut self) -> Vec<(BagTarget, String, BagValue, bool)> {
        if self.count == 0 {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(self.count);
        for (&target, map) in &mut self.pending {
            for (k, (v, r)) in map.drain() {
                out.push((target, k, v, r));
            }
        }
        self.count = 0;
        out
    }

    pub fn len(&self) -> usize {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }
}

struct HostState {
    outbound_events: Vec<OutboundEvent>,
    commands: BTreeMap<String, ScriptCommand>,
    key_mappings: Vec<ScriptKeyMapping>,
    state_bags: StateBagStore,
    state_bags_synced_from_store: bool,
    dirty_bags: CoalescedBagQueue,
    players: BTreeMap<PlayerId, [f32; 3]>,
    player_identifiers: BTreeMap<PlayerId, String>,
    player_headings: BTreeMap<PlayerId, f32>,
    player_healths: BTreeMap<PlayerId, f32>,
    player_in_vehicle: BTreeMap<PlayerId, bool>,
    player_buckets: BTreeMap<PlayerId, u32>,
    routing_bucket_ops: Vec<RoutingBucketOp>,
    deferral_actions: Vec<DeferralAction>,
    local_player: Option<LocalPlayerSnapshot>,
    blips: BTreeMap<u32, ScriptBlip>,
    next_blip_id: u32,
    hud_notices: Vec<ScriptHudNotice>,
    shop_zones: Vec<ShopZone>,
    shop_zones_version: u64,
    db_bridge: Option<Arc<dyn DbBridge>>,
    http_bridge: Option<Arc<dyn HttpBridge>>,
    economy_bridge: Option<Arc<dyn EconomyBridge>>,
    convars: ConvarStore,
    logs: Vec<(String, String)>,
}

/// Thread-safe, pure-Rust [`ScriptHostApi`] implementation used both by `americasm-server`
/// (bridging into `Server` at tick boundaries) and by standalone unit tests.
pub struct InMemoryHostApi {
    inner: Mutex<HostState>,
}

impl Default for InMemoryHostApi {
    fn default() -> Self {
        Self::new()
    }
}

impl InMemoryHostApi {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(HostState {
                outbound_events: Vec::new(),
                commands: BTreeMap::new(),
                key_mappings: Vec::new(),
                state_bags: StateBagStore::new(),
                state_bags_synced_from_store: false,
                dirty_bags: CoalescedBagQueue::new(),
                players: BTreeMap::new(),
                player_identifiers: BTreeMap::new(),
                player_headings: BTreeMap::new(),
                player_healths: BTreeMap::new(),
                player_in_vehicle: BTreeMap::new(),
                player_buckets: BTreeMap::new(),
                routing_bucket_ops: Vec::new(),
                deferral_actions: Vec::new(),
                local_player: None,
                blips: BTreeMap::new(),
                next_blip_id: 1,
                hud_notices: Vec::new(),
                shop_zones: Vec::new(),
                shop_zones_version: 1,
                db_bridge: None,
                http_bridge: None,
                economy_bridge: None,
                convars: ConvarStore::new(),
                logs: Vec::new(),
            }),
        }
    }

    /// Attaches (or clears) a host SQLite [`DbBridge`] exposed to server-side Lua scripts.
    pub fn set_db_bridge(&self, bridge: Option<Arc<dyn DbBridge>>) {
        self.inner.lock().expect("host lock").db_bridge = bridge;
    }

    /// Attaches (or clears) an SSRF-safe outbound [`HttpBridge`] for server-side `PerformHttpRequest`.
    pub fn set_http_bridge(&self, bridge: Option<Arc<dyn HttpBridge>>) {
        self.inner.lock().expect("host lock").http_bridge = bridge;
    }

    /// Attaches (or clears) a server-authoritative [`EconomyBridge`] for server-side Lua economy natives.
    pub fn set_economy_bridge(&self, bridge: Option<Arc<dyn EconomyBridge>>) {
        self.inner.lock().expect("host lock").economy_bridge = bridge;
    }

    /// Sets a ConVar directly on the host store (useful for server config & tests).
    pub fn set_convar_value(
        &self,
        name: &str,
        value: &str,
        replicated: bool,
    ) -> Result<(), ScriptError> {
        self.inner
            .lock()
            .expect("host lock")
            .convars
            .set(name, value, replicated)
    }

    /// Reads a ConVar value directly from the host store.
    pub fn get_convar_value(&self, name: &str) -> Option<String> {
        self.inner
            .lock()
            .expect("host lock")
            .convars
            .get(name)
            .map(str::to_owned)
    }

    /// Returns all replicated `(name, value)` ConVars from the host store.
    pub fn replicated_convars(&self) -> Vec<(String, String)> {
        self.inner
            .lock()
            .expect("host lock")
            .convars
            .replicated_snapshot()
    }

    /// Drains queued `playerConnecting` deferral actions emitted during the last event/tick.
    pub fn drain_deferral_actions(&self) -> Vec<DeferralAction> {
        std::mem::take(&mut self.inner.lock().expect("host lock").deferral_actions)
    }

    pub fn set_player_snapshot(&self, players: BTreeMap<PlayerId, [f32; 3]>) {
        self.inner.lock().expect("host lock").players = players;
    }

    /// Replaces the connected `PlayerId -> cta:<hex>` identity map exposed to server Lua `GetPlayerIdentifier`.
    pub fn set_player_identifiers(&self, ids: BTreeMap<PlayerId, String>) {
        self.inner.lock().expect("host lock").player_identifiers = ids;
    }

    /// Binds a single connected player's cryptographic `cta:<hex>` identity.
    pub fn set_player_identifier(&self, player_id: PlayerId, cta_id: String) {
        self.inner
            .lock()
            .expect("host lock")
            .player_identifiers
            .insert(player_id, cta_id);
    }

    pub fn set_player_routing_buckets(&self, buckets: BTreeMap<PlayerId, u32>) {
        self.inner.lock().expect("host lock").player_buckets = buckets;
    }

    pub fn drain_routing_bucket_ops(&self) -> Vec<RoutingBucketOp> {
        std::mem::take(&mut self.inner.lock().expect("host lock").routing_bucket_ops)
    }

    /// Updates optional per-player heading, health, and vehicle occupancy telemetry.
    pub fn set_player_telemetry(
        &self,
        player_id: PlayerId,
        heading: f32,
        health: f32,
        in_vehicle: bool,
    ) {
        let mut st = self.inner.lock().expect("host lock");
        if heading.is_finite() {
            st.player_headings.insert(player_id, heading);
        }
        if health.is_finite() {
            st.player_healths.insert(player_id, health);
        }
        st.player_in_vehicle.insert(player_id, in_vehicle);
    }

    /// Updates the local client player telemetry snapshot used by 0-arg client Lua natives.
    pub fn set_local_player_snapshot(&self, snapshot: LocalPlayerSnapshot) {
        let mut st = self.inner.lock().expect("host lock");
        if snapshot.player_id.is_valid() {
            st.players.insert(snapshot.player_id, snapshot.pos);
            st.player_headings
                .insert(snapshot.player_id, snapshot.heading);
            st.player_healths
                .insert(snapshot.player_id, snapshot.health);
            st.player_in_vehicle
                .insert(snapshot.player_id, snapshot.in_vehicle);
        }
        st.local_player = Some(snapshot);
    }

    pub fn blips(&self) -> Vec<ScriptBlip> {
        self.inner
            .lock()
            .expect("host lock")
            .blips
            .values()
            .cloned()
            .collect()
    }

    pub fn drain_hud_notices(&self) -> Vec<ScriptHudNotice> {
        std::mem::take(&mut self.inner.lock().expect("host lock").hud_notices)
    }

    pub fn set_shop_zones(&self, zones: Vec<ShopZone>) {
        let mut st = self.inner.lock().expect("host lock");
        if st.shop_zones != zones {
            st.shop_zones = zones;
            st.shop_zones_version = st.shop_zones_version.wrapping_add(1).max(1);
        }
    }

    pub fn sync_state_bags_from(&self, store: &StateBagStore) {
        let mut st = self.inner.lock().expect("host lock");
        let HostState {
            state_bags,
            state_bags_synced_from_store,
            dirty_bags,
            ..
        } = &mut *st;
        state_bags.clear();
        for delta in store.all_entries_snapshot() {
            state_bags.apply_remote(&delta);
        }
        *state_bags_synced_from_store = true;
        dirty_bags.reset_committed_from(state_bags);
    }

    pub fn drain_outbound_events(&self) -> Vec<OutboundEvent> {
        std::mem::take(&mut self.inner.lock().expect("host lock").outbound_events)
    }

    pub fn drain_dirty_state_bags(&self) -> Vec<(BagTarget, String, BagValue, bool)> {
        self.inner.lock().expect("host lock").dirty_bags.drain()
    }

    pub fn commands(&self) -> Vec<ScriptCommand> {
        self.inner
            .lock()
            .expect("host lock")
            .commands
            .values()
            .cloned()
            .collect()
    }

    pub fn key_mappings(&self) -> Vec<ScriptKeyMapping> {
        self.inner.lock().expect("host lock").key_mappings.clone()
    }

    pub fn drain_logs(&self) -> Vec<(String, String)> {
        std::mem::take(&mut self.inner.lock().expect("host lock").logs)
    }

    pub fn clear_resource_registrations(&self, resource: &str) {
        let mut st = self.inner.lock().expect("host lock");
        st.commands.retain(|_, c| c.resource != resource);
        st.key_mappings.retain(|k| k.resource != resource);
        st.blips.retain(|_, b| b.resource != resource);
    }
}

impl ScriptHostApi for InMemoryHostApi {
    fn trigger_server_event(
        &self,
        resource: &str,
        name: &str,
        args: Vec<ScriptValue>,
    ) -> Result<(), ScriptError> {
        // Validate bounded payload size upfront with zero heap allocations!
        let _ = validate_script_args(&args)?;
        self.inner
            .lock()
            .expect("host lock")
            .outbound_events
            .push(OutboundEvent::Server {
                resource: resource.to_owned(),
                name: name.to_owned(),
                args,
            });
        Ok(())
    }

    fn trigger_client_event(
        &self,
        resource: &str,
        name: &str,
        target: EventTarget,
        args: Vec<ScriptValue>,
    ) -> Result<(), ScriptError> {
        let _ = validate_script_args(&args)?;
        self.inner
            .lock()
            .expect("host lock")
            .outbound_events
            .push(OutboundEvent::Client {
                resource: resource.to_owned(),
                name: name.to_owned(),
                target,
                args,
            });
        Ok(())
    }

    fn trigger_local_event(
        &self,
        resource: &str,
        name: &str,
        args: Vec<ScriptValue>,
    ) -> Result<(), ScriptError> {
        let _ = validate_script_args(&args)?;
        self.inner
            .lock()
            .expect("host lock")
            .outbound_events
            .push(OutboundEvent::Local {
                resource: resource.to_owned(),
                name: name.to_owned(),
                args,
            });
        Ok(())
    }

    fn register_command(
        &self,
        resource: &str,
        name: &str,
        restricted: bool,
    ) -> Result<(), ScriptError> {
        let trimmed = name.trim();
        if trimmed.is_empty() || trimmed.len() > 64 {
            return Err(ScriptError::InvalidPayload(format!(
                "invalid command name '{name}'"
            )));
        }
        self.inner.lock().expect("host lock").commands.insert(
            trimmed.to_ascii_lowercase(),
            ScriptCommand {
                resource: resource.to_owned(),
                name: trimmed.to_owned(),
                restricted,
            },
        );
        Ok(())
    }

    fn register_key_mapping(
        &self,
        resource: &str,
        command: &str,
        description: &str,
        mapper: &str,
        key: &str,
    ) -> Result<(), ScriptError> {
        self.inner
            .lock()
            .expect("host lock")
            .key_mappings
            .push(ScriptKeyMapping {
                resource: resource.to_owned(),
                command: command.to_owned(),
                description: description.to_owned(),
                mapper: mapper.to_owned(),
                key: key.to_owned(),
            });
        Ok(())
    }

    fn get_state_bag(&self, target: BagTarget, key: &str) -> Option<BagValue> {
        let st = self.inner.lock().expect("host lock");
        if let Some((pending_val, _)) = st.dirty_bags.get_pending(target, key) {
            return if matches!(pending_val, BagValue::Null) {
                None
            } else {
                Some(pending_val.clone())
            };
        }
        st.state_bags.get(target, key).cloned()
    }

    fn set_state_bag(
        &self,
        _resource: &str,
        target: BagTarget,
        key: &str,
        value: BagValue,
        replicated: bool,
    ) -> Result<(), ScriptError> {
        let mut st = self.inner.lock().expect("host lock");
        let HostState {
            state_bags,
            dirty_bags,
            ..
        } = &mut *st;
        if dirty_bags.enqueue_str_if_changed(state_bags, target, key, &value, replicated) {
            dirty_bags.record_committed(target, key, &value, replicated);
            state_bags.apply_authoritative(target, key, value, replicated);
        }
        Ok(())
    }

    fn player_count(&self) -> usize {
        self.inner.lock().expect("host lock").players.len()
    }

    fn player_pos(&self, player_id: PlayerId) -> Option<[f32; 3]> {
        self.inner
            .lock()
            .expect("host lock")
            .players
            .get(&player_id)
            .copied()
    }

    fn local_player_snapshot(&self) -> Option<LocalPlayerSnapshot> {
        self.inner.lock().expect("host lock").local_player.clone()
    }

    fn player_heading(&self, player_id: PlayerId) -> Option<f32> {
        self.inner
            .lock()
            .expect("host lock")
            .player_headings
            .get(&player_id)
            .copied()
    }

    fn player_health(&self, player_id: PlayerId) -> Option<f32> {
        self.inner
            .lock()
            .expect("host lock")
            .player_healths
            .get(&player_id)
            .copied()
    }

    fn is_player_in_vehicle(&self, player_id: PlayerId) -> bool {
        self.inner
            .lock()
            .expect("host lock")
            .player_in_vehicle
            .get(&player_id)
            .copied()
            .unwrap_or(false)
    }

    fn add_blip_for_coord(
        &self,
        resource: &str,
        pos: [f32; 3],
        label: &str,
    ) -> Result<u32, ScriptError> {
        if !pos.iter().all(|v| v.is_finite()) {
            return Err(ScriptError::InvalidPayload(
                "AddBlipForCoord coordinates must be finite".to_owned(),
            ));
        }
        let mut st = self.inner.lock().expect("host lock");
        let existing_for_res = st
            .blips
            .values()
            .filter(|b| b.resource == resource)
            .count();
        if existing_for_res >= MAX_BLIPS_PER_RESOURCE {
            return Ok(0);
        }
        let id = st.next_blip_id.max(1);
        st.next_blip_id = id.wrapping_add(1).max(1);
        let clean_label = truncate_utf8(label.trim(), 64).to_owned();
        st.blips.insert(
            id,
            ScriptBlip {
                id,
                resource: resource.to_owned(),
                pos,
                label: clean_label,
            },
        );
        Ok(id)
    }

    fn add_blip_for_coord_with_id(
        &self,
        resource: &str,
        blip_id: u32,
        pos: [f32; 3],
        label: &str,
    ) -> Result<u32, ScriptError> {
        if blip_id == 0 {
            return self.add_blip_for_coord(resource, pos, label);
        }
        if !pos.iter().all(|v| v.is_finite()) {
            return Err(ScriptError::InvalidPayload(
                "AddBlipForCoord coordinates must be finite".to_owned(),
            ));
        }
        let mut st = self.inner.lock().expect("host lock");
        let existing_for_res = st
            .blips
            .values()
            .filter(|b| b.resource == resource)
            .count();
        if !st.blips.contains_key(&blip_id) && existing_for_res >= MAX_BLIPS_PER_RESOURCE {
            return Ok(0);
        }
        let clean_label = truncate_utf8(label.trim(), 64).to_owned();
        st.blips.insert(
            blip_id,
            ScriptBlip {
                id: blip_id,
                resource: resource.to_owned(),
                pos,
                label: clean_label,
            },
        );
        st.next_blip_id = st.next_blip_id.max(blip_id.wrapping_add(1).max(1));
        Ok(blip_id)
    }

    fn next_blip_id_hint(&self) -> u32 {
        self.inner.lock().expect("host lock").next_blip_id.max(1)
    }

    fn remove_blip(&self, resource: &str, blip_id: u32) -> bool {
        let mut st = self.inner.lock().expect("host lock");
        if st
            .blips
            .get(&blip_id)
            .is_some_and(|b| b.resource == resource)
        {
            st.blips.remove(&blip_id).is_some()
        } else {
            false
        }
    }

    fn show_notification(&self, resource: &str, text: &str) -> Result<(), ScriptError> {
        let clean = truncate_utf8(text.trim(), MAX_HUD_TEXT_BYTES);
        if clean.is_empty() {
            return Ok(());
        }
        let mut st = self.inner.lock().expect("host lock");
        if st.hud_notices.len() < 128 {
            st.hud_notices.push(ScriptHudNotice {
                resource: resource.to_owned(),
                text: clean.to_owned(),
                is_help: false,
            });
        }
        Ok(())
    }

    fn show_help_text(&self, resource: &str, text: &str) -> Result<(), ScriptError> {
        let clean = truncate_utf8(text.trim(), MAX_HUD_TEXT_BYTES);
        if clean.is_empty() {
            return Ok(());
        }
        let mut st = self.inner.lock().expect("host lock");
        if st.hud_notices.len() < 128 {
            st.hud_notices.push(ScriptHudNotice {
                resource: resource.to_owned(),
                text: clean.to_owned(),
                is_help: true,
            });
        }
        Ok(())
    }

    fn get_player_routing_bucket(&self, player_id: PlayerId) -> u32 {
        self.inner
            .lock()
            .expect("host lock")
            .player_buckets
            .get(&player_id)
            .copied()
            .unwrap_or(0)
    }

    fn set_player_routing_bucket(
        &self,
        _resource: &str,
        player_id: PlayerId,
        bucket: u32,
    ) -> Result<(), ScriptError> {
        let mut st = self.inner.lock().expect("host lock");
        st.player_buckets.insert(player_id, bucket);
        if st.routing_bucket_ops.len() < 256 {
            st.routing_bucket_ops
                .push(RoutingBucketOp::Player(player_id, bucket));
        }
        Ok(())
    }

    fn set_entity_routing_bucket(
        &self,
        _resource: &str,
        net_id: NetEntityId,
        bucket: u32,
    ) -> Result<(), ScriptError> {
        let mut st = self.inner.lock().expect("host lock");
        if st.routing_bucket_ops.len() < 256 {
            st.routing_bucket_ops
                .push(RoutingBucketOp::Entity(net_id, bucket));
        }
        Ok(())
    }

    fn shop_zones(&self) -> Vec<ShopZone> {
        self.inner.lock().expect("host lock").shop_zones.clone()
    }

    fn shop_zones_version(&self) -> Option<u64> {
        Some(self.inner.lock().expect("host lock").shop_zones_version)
    }

    fn db_bridge(&self) -> Option<Arc<dyn DbBridge>> {
        self.inner.lock().expect("host lock").db_bridge.clone()
    }

    fn http_bridge(&self) -> Option<Arc<dyn HttpBridge>> {
        self.inner.lock().expect("host lock").http_bridge.clone()
    }

    fn economy_bridge(&self) -> Option<Arc<dyn EconomyBridge>> {
        self.inner.lock().expect("host lock").economy_bridge.clone()
    }

    fn push_deferral_action(&self, action: DeferralAction) {
        let mut st = self.inner.lock().expect("host lock");
        if st.deferral_actions.len() < 512 {
            st.deferral_actions.push(action);
        }
    }

    fn get_convar(&self, name: &str) -> Option<String> {
        self.inner
            .lock()
            .expect("host lock")
            .convars
            .get(name)
            .map(str::to_owned)
    }

    fn set_convar(
        &self,
        _resource: &str,
        name: &str,
        value: &str,
        replicated: bool,
    ) -> Result<(), ScriptError> {
        self.inner
            .lock()
            .expect("host lock")
            .convars
            .set(name, value, replicated)
    }

    fn convars_snapshot(&self) -> Vec<(String, String, bool)> {
        self.inner.lock().expect("host lock").convars.snapshot()
    }

    fn synced_state_bags_snapshot(&self) -> Option<Vec<(BagTarget, String, BagValue, bool)>> {
        let st = self.inner.lock().expect("host lock");
        if !st.state_bags_synced_from_store {
            return None;
        }
        Some(
            st.state_bags
                .all_entries_snapshot()
                .into_iter()
                .map(|d| (d.target, d.key, d.value, d.replicated))
                .collect(),
        )
    }

    fn player_identifier(&self, player_id: PlayerId) -> Option<String> {
        self.inner
            .lock()
            .expect("host lock")
            .player_identifiers
            .get(&player_id)
            .cloned()
    }

    fn player_identifiers_snapshot(&self) -> Vec<(PlayerId, String)> {
        self.inner
            .lock()
            .expect("host lock")
            .player_identifiers
            .iter()
            .map(|(&pid, id)| (pid, id.clone()))
            .collect()
    }

    fn log(&self, resource: &str, message: &str) {
        let mut st = self.inner.lock().expect("host lock");
        if st.logs.len() >= MAX_LOGS_PER_TICK {
            return;
        }
        let clean = truncate_utf8(message, MAX_LOG_LINE_BYTES).to_owned();
        st.logs.push((resource.to_owned(), clean));
    }
}

fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}
