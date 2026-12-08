//! Sandboxed **Lua 5.4** [`ScriptRuntime`] implementation powered by vendored `mlua`.
//!
//! Features:
//! - Isolated Lua 5.4 VM per resource with strict sandbox (`os.execute`/`io`/`package`/`debug`/`loadfile`/`dofile` stripped).
//! - Hard per-VM memory limit (`16 MiB` default) + `LUA_MASKCOUNT` CPU watchdog (`0.5 ms` warn / `2.0 ms` hard abort).
//! - Generational + bounded incremental GC step per tick (zero stop-the-world hitches).
//! - resource-based API: `RegisterNetEvent`, `AddEventHandler`, `TriggerEvent`, `TriggerServerEvent`,
//!   `TriggerClientEvent`, `exports`, `RegisterCommand`, `RegisterKeyMapping`, `GlobalState`,
//!   `GetStateBag`/`SetStateBag`, `GetPlayersCount`, `GetPlayerCoords`, `GetShopZones`, `OnTick`.
//!
//! Contains **zero** unsafe code.

#![forbid(unsafe_code)]

pub mod convert;
pub mod sandbox;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};

use americasm_resources::ResourceBundle;
use americasm_scripting::{
    ConvarStore, DbBridge, DbRow, DbValue, DeferralAction, DeferralKind, EconomyBridge, HttpBridge,
    LocalPlayerSnapshot, MAX_BLIPS_PER_RESOURCE, MAX_DB_CELL_BYTES, MAX_DB_PARAMS, OutboundEvent,
    ResourceMetrics, RoutingBucketOp, ScriptError, ScriptEvent, ScriptHostApi, ScriptRuntime,
    ScriptSide, ScriptValue, validate_convar_key, validate_economy_account_name,
    validate_resource_sql,
};
use americasm_proto::{BagTarget, BagValue, EventTarget, NetEntityId, PlayerId, ShopZone};
use mlua::{Function, Lua, MultiValue, RegistryKey, Table, Thread, ThreadStatus, Value};

use crate::convert::{
    bag_to_lua_value, lua_to_bag_value, lua_to_script_value, parse_bag_target, script_to_lua_value,
};
use crate::sandbox::{LuaSandboxConfig, WatchdogState, create_sandboxed_vm};

pub use sandbox::{
    DEFAULT_HARD_BUDGET_US, DEFAULT_MEMORY_LIMIT_BYTES, DEFAULT_WARN_BUDGET_US,
    WATCHDOG_INSTRUCTION_INTERVAL,
};

/// Maximum queued events/logs buffered inside a single VM execution turn.
const MAX_PENDING_OPS: usize = 512;

/// Hard cap on concurrent cooperative threads (`CreateThread` + pending `SetTimeout`) per resource VM.
pub const MAX_THREADS_PER_VM: usize = 64;

/// Hard cap on `OnTick` callback registrations per resource VM (`SEC-04`).
pub const MAX_TICK_HANDLERS_PER_VM: usize = 8;

/// Hard cap on `AddEventHandler` / `RegisterNetEvent` handler registrations per resource VM (`SEC-04`).
pub const MAX_EVENT_HANDLERS_PER_VM: usize = 128;

/// Hard cap on synchronous `DbQuery` / `DbExecute` calls per resource per execution turn (`SEC-03`).
pub const MAX_DB_CALLS_PER_TURN: usize = 8;

/// Generous startup DB call allowance during `load_resource` (schema init + preload).
const MAX_DB_CALLS_ON_LOAD: usize = 64;

/// Maximum sleep/timeout duration accepted by `Wait(ms)` and `SetTimeout(ms, fn)` (24 hours).
const MAX_WAIT_MS: u64 = 86_400_000;

/// Internal yield sentinel emitted by the `Wait(ms)` Lua shim.
const WAIT_SENTINEL: &str = "__cta_wait__";

/// Lua shim for `Wait(ms)` capturing genuine `coroutine.yield` & `coroutine.running` as upvalues.
const WAIT_SHIM_LUA: &str = r#"
local _yield = coroutine.yield
local _running = coroutine.running
local _tonumber = tonumber
local _floor = math.floor
local _error = error
return function(ms)
    local _, is_main = _running()
    if is_main then
        _error("Wait() can only be called inside CreateThread / SetTimeout", 2)
    end
    local n = _tonumber(ms) or 0
    if n ~= n or n < 0 then
        n = 0
    elseif n > 86400000 then
        n = 86400000
    end
    _yield("__cta_wait__", _floor(n))
end
"#;

/// Rolling telemetry window size (64 ticks per `performance design guidelines` §3.3).
const METRICS_WINDOW: usize = 64;
const METRICS_MASK: usize = METRICS_WINDOW - 1;
const _: () = assert!(METRICS_WINDOW.is_power_of_two());

/// Minimum memory growth (bytes) that triggers an immediate incremental GC step on tick.
const GC_MEM_GROWTH_THRESHOLD: usize = 4_096;

/// Maximum ticks between periodic incremental GC steps even when memory is flat.
const GC_MAX_IDLE_TICKS: u32 = 8;

/// Generous startup budget (50 ms) for initial chunk load while still aborting infinite loops!
const LOAD_BUDGET_MULTIPLIER: u64 = 10;

enum BlipOp {
    Add {
        id: u32,
        resource: Arc<str>,
        pos: [f32; 3],
        label: String,
    },
    Remove {
        resource: Arc<str>,
        id: u32,
    },
}

struct BridgeState {
    // Snapshot of host state refreshed before every VM entry:
    player_count: usize,
    player_positions: HashMap<PlayerId, [f32; 3]>,
    player_identifiers: HashMap<PlayerId, String>,
    player_headings: HashMap<PlayerId, f32>,
    player_healths: HashMap<PlayerId, f32>,
    player_in_vehicle: HashSet<PlayerId>,
    player_buckets: HashMap<PlayerId, u32>,
    local_player: Option<LocalPlayerSnapshot>,
    shop_zones: Arc<[ShopZone]>,
    shop_zones_version: Option<u64>,
    bag_cache: BTreeMap<BagTarget, HashMap<String, (BagValue, bool)>>,
    convars: ConvarStore,
    blips: BTreeMap<u32, Arc<str>>,
    next_blip_id: u32,
    db_bridge: Option<Arc<dyn DbBridge>>,
    http_bridge: Option<Arc<dyn HttpBridge>>,
    economy_bridge: Option<Arc<dyn EconomyBridge>>,
    event_canceled: bool,

    // Outbound queues flushed back into `host: &dyn ScriptHostApi` after VM exit:
    outbound_events: Vec<OutboundEvent>,
    bag_writes: Vec<(Arc<str>, BagTarget, String, BagValue, bool)>,
    convar_writes: Vec<(Arc<str>, String, String, bool)>,
    commands: Vec<(Arc<str>, String, bool)>,
    key_mappings: Vec<(Arc<str>, String, String, String, String)>,
    blip_ops: Vec<BlipOp>,
    hud_notices: Vec<(Arc<str>, String, bool)>,
    routing_bucket_ops: Vec<(Arc<str>, RoutingBucketOp)>,
    deferral_actions: Vec<DeferralAction>,
    logs: Vec<(Arc<str>, String)>,
}

impl Default for BridgeState {
    fn default() -> Self {
        Self {
            player_count: 0,
            player_positions: HashMap::new(),
            player_identifiers: HashMap::new(),
            player_headings: HashMap::new(),
            player_healths: HashMap::new(),
            player_in_vehicle: HashSet::new(),
            player_buckets: HashMap::new(),
            local_player: None,
            shop_zones: Arc::from([]),
            shop_zones_version: None,
            bag_cache: BTreeMap::new(),
            convars: ConvarStore::new(),
            blips: BTreeMap::new(),
            next_blip_id: 1,
            db_bridge: None,
            http_bridge: None,
            economy_bridge: None,
            event_canceled: false,
            outbound_events: Vec::new(),
            bag_writes: Vec::new(),
            convar_writes: Vec::new(),
            commands: Vec::new(),
            key_mappings: Vec::new(),
            blip_ops: Vec::new(),
            hud_notices: Vec::new(),
            routing_bucket_ops: Vec::new(),
            deferral_actions: Vec::new(),
            logs: Vec::new(),
        }
    }
}

impl BridgeState {
    fn sync_from_host(&mut self, host: &dyn ScriptHostApi) {
        self.player_count = host.player_count();
        self.local_player = host.local_player_snapshot();
        if let Some(local) = &self.local_player
            && local.player_id.is_valid()
        {
            self.player_positions.insert(local.player_id, local.pos);
            self.player_headings.insert(local.player_id, local.heading);
            self.player_healths.insert(local.player_id, local.health);
            if local.in_vehicle {
                self.player_in_vehicle.insert(local.player_id);
            } else {
                self.player_in_vehicle.remove(&local.player_id);
            }
        }
        match host.shop_zones_version() {
            Some(ver) if self.shop_zones_version == Some(ver) => {}
            Some(ver) => {
                self.shop_zones = Arc::from(host.shop_zones());
                self.shop_zones_version = Some(ver);
            }
            None => {
                self.shop_zones = Arc::from(host.shop_zones());
                self.shop_zones_version = None;
            }
        }
        if let Some(db) = host.db_bridge() {
            self.db_bridge = Some(db);
        }
        if let Some(http) = host.http_bridge() {
            self.http_bridge = Some(http);
        }
        if let Some(econ) = host.economy_bridge() {
            self.economy_bridge = Some(econ);
        }
        self.next_blip_id = self.next_blip_id.max(host.next_blip_id_hint().max(1));
        if let Some(snapshot) = host.synced_state_bags_snapshot() {
            // Preserve local client synthetic telemetry keys (`__cta_lp_*`) while replacing all
            // canonical State Bag entries so deleted keys are pruned and `replicated == false`
            // server-private entries survive every tick.
            for (target, map) in &mut self.bag_cache {
                if *target == BagTarget::Global {
                    map.retain(|k, _| k.starts_with("__cta_lp_"));
                } else {
                    map.clear();
                }
            }
            for (target, key, val, rep) in snapshot {
                if !matches!(val, BagValue::Null) {
                    self.bag_cache
                        .entry(target)
                        .or_default()
                        .insert(key, (val, rep));
                }
            }
            self.bag_cache.retain(|_, map| !map.is_empty());
        }
        for (key, val, replicated) in host.convars_snapshot() {
            let _ = self.convars.set(&key, &val, replicated);
        }
        let ids = host.player_identifiers_snapshot();
        if !ids.is_empty() {
            self.player_identifiers.clear();
            for (pid, cta_id) in ids {
                self.player_identifiers.insert(pid, cta_id);
            }
        }
    }

    fn write_convar(
        &mut self,
        res: &Arc<str>,
        name: &str,
        value: &str,
        replicated: bool,
    ) -> Result<(), ScriptError> {
        let norm_key = validate_convar_key(name)?;
        self.convars.set(&norm_key, value, replicated)?;
        if let Some(existing) = self
            .convar_writes
            .iter_mut()
            .find(|(_, k, _, _)| *k == norm_key)
        {
            existing.0 = Arc::clone(res);
            existing.2 = value.to_owned();
            existing.3 = replicated;
        } else {
            self.convar_writes
                .push((Arc::clone(res), norm_key, value.to_owned(), replicated));
        }
        Ok(())
    }

    #[inline]
    fn get_bag(&self, target: BagTarget, key: &str) -> Option<&BagValue> {
        self.bag_cache
            .get(&target)
            .and_then(|m| m.get(key))
            .map(|(v, _)| v)
    }

    /// Writes a State Bag entry with zero-allocation equality dedup & in-place per-tick coalescing.
    fn write_bag(
        &mut self,
        res: &Arc<str>,
        target: BagTarget,
        key: &str,
        val: BagValue,
        rep: bool,
    ) {
        if matches!(val, BagValue::Null) {
            let existed = self
                .bag_cache
                .get_mut(&target)
                .is_some_and(|map| map.remove(key).is_some());
            if let Some(map) = self.bag_cache.get(&target)
                && map.is_empty()
            {
                self.bag_cache.remove(&target);
            }
            let pending_idx = self
                .bag_writes
                .iter()
                .position(|(_, t, k, _, _)| *t == target && k == key);
            if let Some(idx) = pending_idx {
                self.bag_writes[idx].0 = Arc::clone(res);
                self.bag_writes[idx].3 = BagValue::Null;
                self.bag_writes[idx].4 = rep;
            } else if existed {
                self.bag_writes
                    .push((Arc::clone(res), target, key.to_owned(), BagValue::Null, rep));
            }
            return;
        }

        if let Some(map) = self.bag_cache.get_mut(&target)
            && let Some(cached) = map.get_mut(key)
        {
            if cached.0 == val && cached.1 == rep {
                // Value and replication flag are unchanged -> pure no-op, 0 allocs!
                return;
            }
            cached.0 = val.clone();
            cached.1 = rep;
        } else {
            self.bag_cache
                .entry(target)
                .or_default()
                .insert(key.to_owned(), (val.clone(), rep));
        }

        // Coalesce repeated writes to the same `(target, key)` within a single tick in place!
        if let Some(existing) = self
            .bag_writes
            .iter_mut()
            .find(|(_, t, k, _, _)| *t == target && k == key)
        {
            existing.0 = Arc::clone(res);
            existing.3 = val;
            existing.4 = rep;
        } else {
            self.bag_writes
                .push((Arc::clone(res), target, key.to_owned(), val, rep));
        }
    }

    fn flush_to_host(&mut self, host: &dyn ScriptHostApi) -> Result<(), ScriptError> {
        if self.logs.is_empty()
            && self.commands.is_empty()
            && self.key_mappings.is_empty()
            && self.bag_writes.is_empty()
            && self.convar_writes.is_empty()
            && self.blip_ops.is_empty()
            && self.hud_notices.is_empty()
            && self.routing_bucket_ops.is_empty()
            && self.deferral_actions.is_empty()
            && self.outbound_events.is_empty()
        {
            return Ok(());
        }
        for (res, msg) in self.logs.drain(..) {
            host.log(&res, &msg);
        }
        for (res, name, restricted) in self.commands.drain(..) {
            host.register_command(&res, &name, restricted)?;
        }
        for (res, cmd, desc, mapper, key) in self.key_mappings.drain(..) {
            host.register_key_mapping(&res, &cmd, &desc, &mapper, &key)?;
        }
        for (res, target, key, val, rep) in self.bag_writes.drain(..) {
            host.set_state_bag(&res, target, &key, val, rep)?;
        }
        for (res, key, val, rep) in self.convar_writes.drain(..) {
            host.set_convar(&res, &key, &val, rep)?;
        }
        for op in self.blip_ops.drain(..) {
            match op {
                BlipOp::Add {
                    id,
                    resource,
                    pos,
                    label,
                } => {
                    let _ = host.add_blip_for_coord_with_id(&resource, id, pos, &label)?;
                }
                BlipOp::Remove { resource, id } => {
                    let _ = host.remove_blip(&resource, id);
                }
            }
        }
        for (res, text, is_help) in self.hud_notices.drain(..) {
            if is_help {
                host.show_help_text(&res, &text)?;
            } else {
                host.show_notification(&res, &text)?;
            }
        }
        for (res, op) in self.routing_bucket_ops.drain(..) {
            match op {
                RoutingBucketOp::Player(pid, bucket) => {
                    host.set_player_routing_bucket(&res, pid, bucket)?;
                }
                RoutingBucketOp::Entity(nid, bucket) => {
                    host.set_entity_routing_bucket(&res, nid, bucket)?;
                }
            }
        }
        for action in self.deferral_actions.drain(..) {
            host.push_deferral_action(action);
        }
        for ev in self.outbound_events.drain(..) {
            match ev {
                OutboundEvent::Server {
                    resource,
                    name,
                    args,
                } => host.trigger_server_event(&resource, &name, args)?,
                OutboundEvent::Client {
                    resource,
                    name,
                    target,
                    args,
                } => host.trigger_client_event(&resource, &name, target, args)?,
                OutboundEvent::Local {
                    resource,
                    name,
                    args,
                } => host.trigger_local_event(&resource, &name, args)?,
            }
        }
        Ok(())
    }
}

struct ResourceVm {
    name: String,
    lua: Lua,
    watchdog: Arc<WatchdogState>,
    regs: Arc<Mutex<LocalReg>>,
    recent_ticks_us: [u64; METRICS_WINDOW],
    recent_len: usize,
    recent_head: usize,
    last_source: Option<i64>,
    last_gc_mem: usize,
    ticks_since_gc: u32,
    metrics: ResourceMetrics,
}

impl ResourceVm {
    /// Records one execution timing sample with **zero heap allocations** and zero per-tick sort.
    #[inline]
    fn record_sample(&mut self, elapsed_us: u64, warned: bool, tripped: bool) {
        self.metrics.last_tick_us = elapsed_us;
        if self.metrics.tick_ema_us == 0.0 {
            self.metrics.tick_ema_us = elapsed_us as f64;
        } else {
            self.metrics.tick_ema_us =
                self.metrics.tick_ema_us * 0.85 + (elapsed_us as f64) * 0.15;
        }
        self.recent_ticks_us[self.recent_head] = elapsed_us;
        self.recent_head = (self.recent_head + 1) & METRICS_MASK;
        if self.recent_len < METRICS_WINDOW {
            self.recent_len += 1;
        }
        if warned {
            self.metrics.warnings = self.metrics.warnings.saturating_add(1);
        }
        if tripped {
            self.metrics.throttled_ticks = self.metrics.throttled_ticks.saturating_add(1);
        }
    }

    /// Builds a complete [`ResourceMetrics`] snapshot (computing p99 on a stack buffer).
    fn metrics_snapshot(&mut self) -> ResourceMetrics {
        if self.recent_len > 0 {
            let mut buf = [0u64; METRICS_WINDOW];
            let n = self.recent_len;
            buf[..n].copy_from_slice(&self.recent_ticks_us[..n]);
            let idx = ((n * 99) / 100).min(n - 1);
            let (_, nth, _) = buf[..n].select_nth_unstable(idx);
            self.metrics.tick_p99_us = *nth;
        }
        self.metrics.memory_bytes = self.lua.used_memory();
        self.metrics.clone()
    }

    fn call_registered_export(
        &mut self,
        export_name: &str,
        args: &[ScriptValue],
    ) -> Result<ScriptValue, ScriptError> {
        let func: Function = {
            let reg = self.regs.lock().expect("local reg lock");
            let key = reg
                .exports
                .get(export_name)
                .ok_or_else(|| ScriptError::ExportNotFound {
                    resource: self.name.clone(),
                    export: export_name.to_owned(),
                })?;
            self.lua
                .registry_value(key)
                .map_err(|e| ScriptError::Runtime {
                    resource: self.name.clone(),
                    message: e.to_string(),
                })?
        };
        let mut lua_args = MultiValue::new();
        for a in args {
            let lv = script_to_lua_value(&self.lua, a).map_err(|e| ScriptError::Runtime {
                resource: self.name.clone(),
                message: e.to_string(),
            })?;
            lua_args.push_back(lv);
        }

        let res = {
            let _guard = self.watchdog.arm(None);
            func.call::<Value>(lua_args)
        };
        let elapsed = self.watchdog.last_elapsed_us();
        let warned = self.watchdog.warned();
        let tripped = self.watchdog.tripped();
        self.record_sample(elapsed, warned, tripped);

        match res {
            Ok(v) => lua_to_script_value(v, 0).map_err(|e| ScriptError::Runtime {
                resource: self.name.clone(),
                message: e.to_string(),
            }),
            Err(_e) if tripped => Err(ScriptError::WatchdogTimeout {
                resource: self.name.clone(),
                elapsed_us: elapsed,
                budget_us: self.watchdog.hard_us(),
            }),
            Err(e) => Err(ScriptError::Runtime {
                resource: self.name.clone(),
                message: e.to_string(),
            }),
        }
    }
}

type SharedVmMap = Arc<Mutex<BTreeMap<String, Arc<Mutex<ResourceVm>>>>>;

/// Sandboxed Lua 5.4 multi-resource runtime implementing [`ScriptRuntime`].
pub struct LuaScriptRuntime {
    side: ScriptSide,
    config: LuaSandboxConfig,
    vms: SharedVmMap,
    quarantined: Mutex<HashMap<String, ResourceMetrics>>,
    bridge: Arc<Mutex<BridgeState>>,
    scratch_vms: Vec<Arc<Mutex<ResourceVm>>>,
}

impl LuaScriptRuntime {
    pub fn new(side: ScriptSide, config: LuaSandboxConfig) -> Self {
        Self {
            side,
            config,
            vms: Arc::new(Mutex::new(BTreeMap::new())),
            quarantined: Mutex::new(HashMap::new()),
            bridge: Arc::new(Mutex::new(BridgeState::default())),
            scratch_vms: Vec::new(),
        }
    }

    /// Attaches (or clears) a host SQLite [`DbBridge`] for server-side `DbQuery` / `DbExecute`.
    pub fn set_db_bridge(&self, bridge: Option<Arc<dyn DbBridge>>) {
        self.bridge.lock().expect("bridge lock").db_bridge = bridge;
    }

    /// Attaches (or clears) an SSRF-safe outbound [`HttpBridge`] for server-side `PerformHttpRequest`.
    pub fn set_http_bridge(&self, bridge: Option<Arc<dyn HttpBridge>>) {
        self.bridge.lock().expect("bridge lock").http_bridge = bridge;
    }

    /// Attaches (or clears) a server-authoritative [`EconomyBridge`] for server-side Lua economy natives.
    pub fn set_economy_bridge(&self, bridge: Option<Arc<dyn EconomyBridge>>) {
        self.bridge.lock().expect("bridge lock").economy_bridge = bridge;
    }

    /// Stops and quarantines a runaway resource after a watchdog abort so it can no longer
    /// consume tick/event CPU until explicitly reloaded, while retaining its last metrics snapshot.
    fn quarantine_resource(&self, name: &str) {
        let removed = self.vms.lock().expect("vms lock").remove(name);
        let final_metrics = removed
            .map(|arc| {
                let mut vm = arc.lock().expect("vm lock");
                // Stop GC before dropping a quarantined VM so unguarded finalizers can never hang (`SEC-04`).
                vm.lua.gc_stop();
                vm.metrics_snapshot()
            })
            .unwrap_or(ResourceMetrics {
                throttled_ticks: 1,
                ..ResourceMetrics::default()
            });
        self.quarantined
            .lock()
            .expect("quarantined lock")
            .insert(name.to_owned(), final_metrics);
        self.bridge
            .lock()
            .expect("bridge lock")
            .blips
            .retain(|_, owner| owner.as_ref() != name);
        tracing::error!(
            resource = %name,
            "quarantined runaway Lua resource after watchdog abort"
        );
    }

    /// Returns true if `resource` was stopped & quarantined after tripping the CPU watchdog.
    pub fn is_quarantined(&self, resource: &str) -> bool {
        self.quarantined
            .lock()
            .expect("quarantined lock")
            .contains_key(resource)
    }

    /// Returns the sorted list of currently quarantined resource names.
    pub fn quarantined_resources(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .quarantined
            .lock()
            .expect("quarantined lock")
            .keys()
            .cloned()
            .collect();
        out.sort();
        out
    }

    fn collect_vms_into_scratch(&mut self) {
        self.scratch_vms.clear();
        let guard = self.vms.lock().expect("vms lock");
        self.scratch_vms.extend(guard.values().cloned());
    }

    /// Pre-populates cached player positions & State Bag entries for synchronous Lua reads.
    ///
    /// Applies incremental upserts and explicitly deletes any key mapped to [`BagValue::Null`],
    /// preserving existing server-private (`replicated == false`) and untouched entries.
    pub fn sync_host_cache(
        &self,
        players: HashMap<PlayerId, [f32; 3]>,
        bags: impl IntoIterator<Item = (BagTarget, String, BagValue)>,
    ) {
        let mut br = self.bridge.lock().expect("bridge lock");
        br.player_count = players.len();
        br.player_positions = players;
        for (t, k, v) in bags {
            if matches!(v, BagValue::Null) {
                if let Some(map) = br.bag_cache.get_mut(&t) {
                    map.remove(&k);
                }
            } else {
                br.bag_cache.entry(t).or_default().insert(k, (v, true));
            }
        }
        br.bag_cache.retain(|_, map| !map.is_empty());
    }

    /// Replaces all replicated entries in the Lua State Bag cache from a full snapshot (pruning
    /// deleted keys) while preserving server-private (`replicated == false`) entries.
    pub fn replace_host_cache(
        &self,
        players: HashMap<PlayerId, [f32; 3]>,
        bags: impl IntoIterator<Item = (BagTarget, String, BagValue)>,
    ) {
        let mut br = self.bridge.lock().expect("bridge lock");
        br.player_count = players.len();
        br.player_positions = players;
        for map in br.bag_cache.values_mut() {
            map.retain(|_, (_, rep)| !*rep);
        }
        for (t, k, v) in bags {
            if matches!(v, BagValue::Null) {
                if let Some(map) = br.bag_cache.get_mut(&t) {
                    map.remove(&k);
                }
            } else {
                br.bag_cache.entry(t).or_default().insert(k, (v, true));
            }
        }
        br.bag_cache.retain(|_, map| !map.is_empty());
    }

    /// Updates cached player routing buckets for synchronous `GetPlayerRoutingBucket` reads.
    pub fn sync_routing_buckets(&self, buckets: HashMap<PlayerId, u32>) {
        self.bridge.lock().expect("bridge lock").player_buckets = buckets;
    }

    /// Updates cached connected player cryptographic `cta:<hex>` identities for `GetPlayerIdentifier`.
    pub fn sync_player_identifiers(&self, identifiers: HashMap<PlayerId, String>) {
        self.bridge.lock().expect("bridge lock").player_identifiers = identifiers;
    }

    /// Pre-populates cached ConVars for synchronous `GetConvar` / `GetConvarInt` reads.
    pub fn sync_convars(&self, convars: impl IntoIterator<Item = (String, String, bool)>) {
        let mut br = self.bridge.lock().expect("bridge lock");
        for (key, val, replicated) in convars {
            let _ = br.convars.set(&key, &val, replicated);
        }
    }

    /// Updates the local client player's live telemetry snapshot for 0-arg client Lua natives.
    pub fn sync_local_player_snapshot(&self, snapshot: LocalPlayerSnapshot) {
        let mut br = self.bridge.lock().expect("bridge lock");
        if snapshot.player_id.is_valid() {
            br.player_positions.insert(snapshot.player_id, snapshot.pos);
            br.player_headings
                .insert(snapshot.player_id, snapshot.heading);
            br.player_healths
                .insert(snapshot.player_id, snapshot.health);
            if snapshot.in_vehicle {
                br.player_in_vehicle.insert(snapshot.player_id);
            } else {
                br.player_in_vehicle.remove(&snapshot.player_id);
            }
        }
        br.local_player = Some(snapshot);
    }

    /// Returns names of all currently loaded Lua resources.
    pub fn loaded_resources(&self) -> Vec<String> {
        self.vms
            .lock()
            .expect("vms lock")
            .keys()
            .cloned()
            .collect()
    }

    /// Invokes a Lua command handler registered via `RegisterCommand`, enforcing `restricted = true`
    /// fail-closed (only `PlayerId::SERVER` passes restricted checks; use [`Self::dispatch_command_checked`]
    /// to pass an explicit `is_admin` authorization flag).
    pub fn dispatch_command(
        &mut self,
        source: PlayerId,
        command: &str,
        args: &[String],
        raw: &str,
        host: &dyn ScriptHostApi,
    ) -> Result<bool, ScriptError> {
        self.dispatch_command_checked(source, source == PlayerId::SERVER, command, args, raw, host)
    }

    /// Invokes a Lua command handler registered via `RegisterCommand`, rejecting `restricted = true`
    /// commands with [`ScriptError::PermissionDenied`] when `source != PlayerId::SERVER && !is_admin` (`SEC-07`).
    pub fn dispatch_command_checked(
        &mut self,
        source: PlayerId,
        is_admin: bool,
        command: &str,
        args: &[String],
        raw: &str,
        host: &dyn ScriptHostApi,
    ) -> Result<bool, ScriptError> {
        self.bridge.lock().expect("bridge lock").sync_from_host(host);
        let cmd_key = command.trim().to_ascii_lowercase();
        self.collect_vms_into_scratch();

        let mut handled = false;
        let mut first_err: Option<ScriptError> = None;
        let mut to_quarantine: Vec<String> = Vec::new();
        for idx in 0..self.scratch_vms.len() {
            let vm_arc = self.scratch_vms[idx].clone();
            let mut vm = vm_arc.lock().expect("vm lock");
            let entry: Option<(Function, bool)> = {
                let mut reg = vm.regs.lock().expect("local reg lock");
                reg.db_calls_remaining = MAX_DB_CALLS_PER_TURN;
                match reg.command_handlers.get(&cmd_key) {
                    Some((reg_key, restricted)) => vm
                        .lua
                        .registry_value::<Function>(reg_key)
                        .ok()
                        .map(|f| (f, *restricted)),
                    None => None,
                }
            };
            let Some((func, restricted)) = entry else {
                continue;
            };
            if restricted && source != PlayerId::SERVER && !is_admin {
                if first_err.is_none() {
                    first_err = Some(ScriptError::PermissionDenied(format!(
                        "command '/{cmd_key}' in resource '{}' requires administrator privilege",
                        vm.name
                    )));
                }
                continue;
            }
            let Ok(args_tbl) = vm.lua.create_table() else {
                continue;
            };
            for (i, a) in args.iter().enumerate() {
                let _ = args_tbl.set(i + 1, a.as_str());
            }
            let res = {
                let _guard = vm.watchdog.arm(None);
                func.call::<()>((i64::from(source.0), args_tbl, raw))
            };
            let elapsed = vm.watchdog.last_elapsed_us();
            let warned = vm.watchdog.warned();
            let tripped = vm.watchdog.tripped();
            vm.record_sample(elapsed, warned, tripped);
            handled = true;
            if let Err(e) = res {
                let name = vm.name.clone();
                let budget = vm.watchdog.hard_us();
                let err = if tripped {
                    to_quarantine.push(name.clone());
                    ScriptError::WatchdogTimeout {
                        resource: name,
                        elapsed_us: elapsed,
                        budget_us: budget,
                    }
                } else {
                    ScriptError::Runtime {
                        resource: name,
                        message: e.to_string(),
                    }
                };
                if first_err.is_none() {
                    first_err = Some(err);
                }
            }
        }
        self.scratch_vms.clear();
        for q in to_quarantine {
            self.quarantine_resource(&q);
        }
        self.bridge.lock().expect("bridge lock").flush_to_host(host)?;
        if let Some(err) = first_err {
            return Err(err);
        }
        Ok(handled)
    }

    fn install_bindings(
        &self,
        resource_name: &str,
        lua: &Lua,
        local_handlers: Arc<Mutex<LocalReg>>,
        watchdog: &Arc<WatchdogState>,
    ) -> Result<(), mlua::Error> {
        let globals = lua.globals();
        let res_arc: Arc<str> = Arc::from(resource_name);

        // 1. `print(...)` -> host.log(resource, line)
        {
            let res = Arc::clone(&res_arc);
            let bridge = self.bridge.clone();
            globals.set(
                "print",
                lua.create_function(move |_, args: MultiValue| {
                    let parts: Vec<String> = args.into_iter().map(format_lua_val).collect();
                    let mut br = bridge.lock().expect("bridge lock");
                    if br.logs.len() < MAX_PENDING_OPS {
                        br.logs.push((Arc::clone(&res), parts.join("\t")));
                    }
                    Ok(())
                })?,
            )?;
        }

        // 2. `RegisterNetEvent(name, [handler])`
        {
            let regs = local_handlers.clone();
            globals.set(
                "RegisterNetEvent",
                lua.create_function(move |lua, (name, handler): (String, Option<Function>)| {
                    let mut r = regs.lock().expect("local reg lock");
                    r.net_events.insert(name.clone());
                    if let Some(f) = handler {
                        if r.total_event_handlers >= MAX_EVENT_HANDLERS_PER_VM {
                            return Err(mlua::Error::RuntimeError(format!(
                                "maximum event handlers per resource ({MAX_EVENT_HANDLERS_PER_VM}) exceeded"
                            )));
                        }
                        let key = lua.create_registry_value(f)?;
                        r.event_handlers.entry(name).or_default().push(key);
                        r.total_event_handlers += 1;
                    }
                    Ok(())
                })?,
            )?;
        }

        // 3. `AddEventHandler(name, handler)`
        {
            let regs = local_handlers.clone();
            globals.set(
                "AddEventHandler",
                lua.create_function(move |lua, (name, handler): (String, Function)| {
                    let mut r = regs.lock().expect("local reg lock");
                    if r.total_event_handlers >= MAX_EVENT_HANDLERS_PER_VM {
                        return Err(mlua::Error::RuntimeError(format!(
                            "maximum event handlers per resource ({MAX_EVENT_HANDLERS_PER_VM}) exceeded"
                        )));
                    }
                    let key = lua.create_registry_value(handler)?;
                    r.event_handlers.entry(name).or_default().push(key);
                    r.total_event_handlers += 1;
                    Ok(())
                })?,
            )?;
        }

        // 4. `TriggerEvent(name, ...)`
        {
            let res = resource_name.to_owned();
            let bridge = self.bridge.clone();
            globals.set(
                "TriggerEvent",
                lua.create_function(move |_, (name, args): (String, MultiValue)| {
                    let mut svs = Vec::with_capacity(args.len());
                    for a in args {
                        svs.push(lua_to_script_value(a, 0)?);
                    }
                    let mut br = bridge.lock().expect("bridge lock");
                    if br.outbound_events.len() < MAX_PENDING_OPS {
                        br.outbound_events.push(OutboundEvent::Local {
                            resource: res.clone(),
                            name,
                            args: svs,
                        });
                    }
                    Ok(())
                })?,
            )?;
        }

        // 5. `TriggerServerEvent(name, ...)`
        {
            let res = resource_name.to_owned();
            let bridge = self.bridge.clone();
            globals.set(
                "TriggerServerEvent",
                lua.create_function(move |_, (name, args): (String, MultiValue)| {
                    let mut svs = Vec::with_capacity(args.len());
                    for a in args {
                        svs.push(lua_to_script_value(a, 0)?);
                    }
                    let mut br = bridge.lock().expect("bridge lock");
                    if br.outbound_events.len() < MAX_PENDING_OPS {
                        br.outbound_events.push(OutboundEvent::Server {
                            resource: res.clone(),
                            name,
                            args: svs,
                        });
                    }
                    Ok(())
                })?,
            )?;
        }

        // 6. `TriggerClientEvent(name, target, ...)`
        {
            let res = resource_name.to_owned();
            let bridge = self.bridge.clone();
            globals.set(
                "TriggerClientEvent",
                lua.create_function(
                    move |_, (name, target_id, args): (String, i64, MultiValue)| {
                        let target = if target_id < 0 {
                            EventTarget::Broadcast
                        } else {
                            let pid = u16::try_from(target_id).map_err(|_| {
                                mlua::Error::RuntimeError(format!(
                                    "invalid player target '{target_id}'"
                                ))
                            })?;
                            EventTarget::Player(PlayerId(pid))
                        };
                        let mut svs = Vec::with_capacity(args.len());
                        for a in args {
                            svs.push(lua_to_script_value(a, 0)?);
                        }
                        let mut br = bridge.lock().expect("bridge lock");
                        if br.outbound_events.len() < MAX_PENDING_OPS {
                            br.outbound_events.push(OutboundEvent::Client {
                                resource: res.clone(),
                                name,
                                target,
                                args: svs,
                            });
                        }
                        Ok(())
                    },
                )?,
            )?;
        }

        // 7. `RegisterCommand(name, handler, [restricted])`
        {
            let res = Arc::clone(&res_arc);
            let bridge = self.bridge.clone();
            let regs = local_handlers.clone();
            globals.set(
                "RegisterCommand",
                lua.create_function(
                    move |lua, (name, handler, restricted): (String, Function, Option<bool>)| {
                        let key = lua.create_registry_value(handler)?;
                        let cmd_lc = name.trim().to_ascii_lowercase();
                        let is_restricted = restricted.unwrap_or(false);
                        regs.lock()
                            .expect("local reg lock")
                            .command_handlers
                            .insert(cmd_lc, (key, is_restricted));
                        bridge.lock().expect("bridge lock").commands.push((
                            Arc::clone(&res),
                            name,
                            is_restricted,
                        ));
                        Ok(())
                    },
                )?,
            )?;
        }

        // 8. `RegisterKeyMapping(cmd, description, mapper, key)`
        {
            let res = Arc::clone(&res_arc);
            let bridge = self.bridge.clone();
            globals.set(
                "RegisterKeyMapping",
                lua.create_function(
                    move |_, (cmd, desc, mapper, key): (String, String, String, String)| {
                        bridge.lock().expect("bridge lock").key_mappings.push((
                            Arc::clone(&res),
                            cmd,
                            desc,
                            mapper,
                            key,
                        ));
                        Ok(())
                    },
                )?,
            )?;
        }

        // 9. `OnTick(handler)` (hard-capped at `MAX_TICK_HANDLERS_PER_VM` per resource)
        {
            let regs = local_handlers.clone();
            globals.set(
                "OnTick",
                lua.create_function(move |lua, handler: Function| {
                    let mut r = regs.lock().expect("local reg lock");
                    if r.tick_handlers.len() >= MAX_TICK_HANDLERS_PER_VM {
                        return Err(mlua::Error::RuntimeError(format!(
                            "maximum OnTick handlers per resource ({MAX_TICK_HANDLERS_PER_VM}) exceeded"
                        )));
                    }
                    let key = lua.create_registry_value(handler)?;
                    r.tick_handlers.push(key);
                    Ok(())
                })?,
            )?;
        }

        // 9b. Cooperative Lua 5.4 coroutine scheduler:
        //     `CreateThread(fn)`, `Wait(ms)`, `SetTimeout(ms, fn)` + `Citizen.*` aliases.
        {
            let wait_fn: Function = lua
                .load(WAIT_SHIM_LUA)
                .set_name("=@cta_wait_shim")
                .set_mode(mlua::ChunkMode::Text)
                .eval()?;
            globals.set("Wait", wait_fn.clone())?;

            let create_thread_fn = {
                let regs = local_handlers.clone();
                let wd = Arc::clone(watchdog);
                lua.create_function(move |lua, func: Function| {
                    let mut r = regs.lock().expect("local reg lock");
                    if r.active_thread_count() >= MAX_THREADS_PER_VM {
                        return Err(mlua::Error::RuntimeError(format!(
                            "maximum active threads per resource ({MAX_THREADS_PER_VM}) exceeded"
                        )));
                    }
                    let thread = lua.create_thread(func)?;
                    crate::sandbox::attach_watchdog_hook(&thread, &wd);
                    let key = lua.create_registry_value(thread)?;
                    let seq = r.alloc_seq();
                    let wake_at_ms = r.now_ms;
                    r.threads.push(ScheduledThread {
                        key,
                        wake_at_ms,
                        seq,
                    });
                    Ok(())
                })?
            };
            globals.set("CreateThread", create_thread_fn.clone())?;

            let set_timeout_fn = {
                let regs = local_handlers.clone();
                let wd = Arc::clone(watchdog);
                lua.create_function(move |lua, (raw_ms, func): (Value, Function)| {
                    let delay_ms = parse_lua_delay_ms(raw_ms)?;
                    let mut r = regs.lock().expect("local reg lock");
                    if r.active_thread_count() >= MAX_THREADS_PER_VM {
                        return Err(mlua::Error::RuntimeError(format!(
                            "maximum active threads per resource ({MAX_THREADS_PER_VM}) exceeded"
                        )));
                    }
                    let thread = lua.create_thread(func)?;
                    crate::sandbox::attach_watchdog_hook(&thread, &wd);
                    let key = lua.create_registry_value(thread)?;
                    let seq = r.alloc_seq();
                    let wake_at_ms = r.now_ms.saturating_add(delay_ms);
                    r.threads.push(ScheduledThread {
                        key,
                        wake_at_ms,
                        seq,
                    });
                    Ok(())
                })?
            };
            globals.set("SetTimeout", set_timeout_fn.clone())?;

            let citizen_tbl = lua.create_table_with_capacity(0, 3)?;
            citizen_tbl.set("CreateThread", create_thread_fn)?;
            citizen_tbl.set("Wait", wait_fn)?;
            citizen_tbl.set("SetTimeout", set_timeout_fn)?;
            globals.set("Citizen", citizen_tbl)?;
        }

        // 9c. ConVars API:
        //     `GetConvar(name, default)` & `GetConvarInt(name, default)` (shared)
        //     `SetConvar(name, value)` & `SetConvarReplicated(name, value)` (server-only; nil on client!)
        {
            let bridge = self.bridge.clone();
            globals.set(
                "GetConvar",
                lua.create_function(move |_, (name, default): (String, Option<Value>)| {
                    let fallback = parse_lua_default_str(default);
                    let br = bridge.lock().expect("bridge lock");
                    Ok(br
                        .convars
                        .get(&name)
                        .map_or(fallback, str::to_owned))
                })?,
            )?;
        }
        {
            let bridge = self.bridge.clone();
            globals.set(
                "GetConvarInt",
                lua.create_function(move |_, (name, default): (String, Option<Value>)| {
                    let fallback = parse_lua_default_int(default);
                    let br = bridge.lock().expect("bridge lock");
                    Ok(br.convars.get_int(&name).unwrap_or(fallback))
                })?,
            )?;
        }
        if self.side == ScriptSide::Server {
            {
                let res = Arc::clone(&res_arc);
                let bridge = self.bridge.clone();
                globals.set(
                    "SetConvar",
                    lua.create_function(move |_, (name, raw_val): (String, Value)| {
                        let val_str = parse_lua_convar_value(raw_val)?;
                        bridge
                            .lock()
                            .expect("bridge lock")
                            .write_convar(&res, &name, &val_str, false)
                            .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                        Ok(())
                    })?,
                )?;
            }
            {
                let res = Arc::clone(&res_arc);
                let bridge = self.bridge.clone();
                globals.set(
                    "SetConvarReplicated",
                    lua.create_function(move |_, (name, raw_val): (String, Value)| {
                        let val_str = parse_lua_convar_value(raw_val)?;
                        bridge
                            .lock()
                            .expect("bridge lock")
                            .write_convar(&res, &name, &val_str, true)
                            .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                        Ok(())
                    })?,
                )?;
            }
        }

        // 10. `GetStateBag(bagName, key)` & `SetStateBag(bagName, key, val, [replicated])` + `GlobalState` proxy
        //     Uses borrowed `mlua::String` so reads and unchanged writes allocate ZERO Rust `String`s!
        {
            let bridge = self.bridge.clone();
            globals.set(
                "GetStateBag",
                lua.create_function(move |lua, (bag_spec, key): (mlua::String, mlua::String)| {
                    let bag_s = bag_spec.to_str()?;
                    let key_s = key.to_str()?;
                    let target = parse_bag_target(&bag_s)
                        .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                    let br = bridge.lock().expect("bridge lock");
                    match br.get_bag(target, &key_s) {
                        None | Some(BagValue::Null) => Ok(Value::Nil),
                        Some(BagValue::Bool(b)) => Ok(Value::Boolean(*b)),
                        Some(BagValue::Int(i)) => Ok(Value::Integer(*i)),
                        Some(BagValue::Float(f)) => Ok(Value::Number(*f)),
                        Some(v) => {
                            let owned = v.clone();
                            drop(br);
                            bag_to_lua_value(lua, &owned)
                        }
                    }
                })?,
            )?;
        }
        {
            let res = Arc::clone(&res_arc);
            let bridge = self.bridge.clone();
            globals.set(
                "SetStateBag",
                lua.create_function(
                    move |_,
                          (bag_spec, key, val, replicated): (
                        mlua::String,
                        mlua::String,
                        Value,
                        Option<bool>,
                    )| {
                        let bag_s = bag_spec.to_str()?;
                        let key_s = key.to_str()?;
                        let target = parse_bag_target(&bag_s)
                            .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                        let bv = lua_to_bag_value(val)?;
                        let rep = replicated.unwrap_or(true);
                        bridge
                            .lock()
                            .expect("bridge lock")
                            .write_bag(&res, target, &key_s, bv, rep);
                        Ok(())
                    },
                )?,
            )?;
        }
        {
            let res = Arc::clone(&res_arc);
            let bridge_r = self.bridge.clone();
            let bridge_w = self.bridge.clone();
            let gs = lua.create_table()?;
            let gs_mt = lua.create_table()?;
            gs_mt.set(
                "__index",
                lua.create_function(move |lua, (_t, key): (Table, mlua::String)| {
                    let key_s = key.to_str()?;
                    let br = bridge_r.lock().expect("bridge lock");
                    match br.get_bag(BagTarget::Global, &key_s) {
                        None | Some(BagValue::Null) => Ok(Value::Nil),
                        Some(BagValue::Bool(b)) => Ok(Value::Boolean(*b)),
                        Some(BagValue::Int(i)) => Ok(Value::Integer(*i)),
                        Some(BagValue::Float(f)) => Ok(Value::Number(*f)),
                        Some(v) => {
                            let owned = v.clone();
                            drop(br);
                            bag_to_lua_value(lua, &owned)
                        }
                    }
                })?,
            )?;
            gs_mt.set(
                "__newindex",
                lua.create_function(move |_, (_t, key, val): (Table, mlua::String, Value)| {
                    let key_s = key.to_str()?;
                    let bv = lua_to_bag_value(val)?;
                    bridge_w.lock().expect("bridge lock").write_bag(
                        &res,
                        BagTarget::Global,
                        &key_s,
                        bv,
                        true,
                    );
                    Ok(())
                })?,
            )?;
            gs.set_metatable(Some(gs_mt));
            globals.set("GlobalState", gs)?;
        }

        // 11. `GetPlayersCount()`, `GetPlayerCoords([id])`, `GetPlayerHeading([id])`,
        //     `GetPlayerHealth([id])`, `IsPlayerInVehicle([id])`, `GetShopZones()`,
        //     `GetCurrentShopZone()`, `AddBlipForCoord(...)`, `RemoveBlip(id)`,
        //     `ShowNotification(text)`, `ShowHelpText(text)`
        {
            let bridge = self.bridge.clone();
            globals.set(
                "GetPlayersCount",
                lua.create_function(move |_, ()| {
                    Ok(bridge.lock().expect("bridge lock").player_count as i64)
                })?,
            )?;
        }
        {
            let bridge = self.bridge.clone();
            globals.set(
                "GetPlayerCoords",
                lua.create_function(move |_, pid: Option<i64>| {
                    let br = bridge.lock().expect("bridge lock");
                    let pos = match pid {
                        Some(raw) => u16::try_from(raw).ok().and_then(|id| {
                            let p = PlayerId(id);
                            br.player_positions.get(&p).copied().or_else(|| {
                                br.local_player
                                    .as_ref()
                                    .filter(|l| l.player_id == p)
                                    .map(|l| l.pos)
                            })
                        }),
                        None => br.local_player.as_ref().map(|l| l.pos),
                    };
                    let mut out = MultiValue::new();
                    if let Some([x, y, z]) = pos {
                        out.push_back(Value::Number(f64::from(x)));
                        out.push_back(Value::Number(f64::from(y)));
                        out.push_back(Value::Number(f64::from(z)));
                    }
                    Ok(out)
                })?,
            )?;
        }
        {
            let bridge = self.bridge.clone();
            globals.set(
                "GetPlayerHeading",
                lua.create_function(move |_, pid: Option<i64>| {
                    let br = bridge.lock().expect("bridge lock");
                    let hdg = match pid {
                        Some(raw) => u16::try_from(raw).ok().and_then(|id| {
                            let p = PlayerId(id);
                            br.player_headings.get(&p).copied().or_else(|| {
                                br.local_player
                                    .as_ref()
                                    .filter(|l| l.player_id == p)
                                    .map(|l| l.heading)
                            })
                        }),
                        None => br.local_player.as_ref().map(|l| l.heading),
                    };
                    Ok(hdg.map(f64::from))
                })?,
            )?;
        }
        {
            let bridge = self.bridge.clone();
            globals.set(
                "GetPlayerHealth",
                lua.create_function(move |_, pid: Option<i64>| {
                    let br = bridge.lock().expect("bridge lock");
                    let hp = match pid {
                        Some(raw) => u16::try_from(raw).ok().and_then(|id| {
                            let p = PlayerId(id);
                            br.player_healths.get(&p).copied().or_else(|| {
                                br.local_player
                                    .as_ref()
                                    .filter(|l| l.player_id == p)
                                    .map(|l| l.health)
                            })
                        }),
                        None => br.local_player.as_ref().map(|l| l.health),
                    };
                    Ok(hp.map(f64::from))
                })?,
            )?;
        }
        {
            let bridge = self.bridge.clone();
            globals.set(
                "IsPlayerInVehicle",
                lua.create_function(move |_, pid: Option<i64>| {
                    let br = bridge.lock().expect("bridge lock");
                    let in_veh = match pid {
                        Some(raw) => u16::try_from(raw).ok().is_some_and(|id| {
                            let p = PlayerId(id);
                            br.player_in_vehicle.contains(&p)
                                || br
                                    .local_player
                                    .as_ref()
                                    .is_some_and(|l| l.player_id == p && l.in_vehicle)
                        }),
                        None => br.local_player.as_ref().is_some_and(|l| l.in_vehicle),
                    };
                    Ok(in_veh)
                })?,
            )?;
        }
        {
            let bridge = self.bridge.clone();
            globals.set(
                "GetShopZones",
                lua.create_function(move |lua, ()| {
                    let zones = Arc::clone(&bridge.lock().expect("bridge lock").shop_zones);
                    let tbl = lua.create_table_with_capacity(zones.len(), 0)?;
                    for (idx, z) in zones.iter().enumerate() {
                        let entry = lua.create_table_with_capacity(0, 7)?;
                        entry.set("id", z.id.as_str())?;
                        entry.set("name", z.name.as_str())?;
                        entry.set("kind", z.kind.as_str())?;
                        entry.set("x", f64::from(z.pos[0]))?;
                        entry.set("y", f64::from(z.pos[1]))?;
                        entry.set("z", f64::from(z.pos[2]))?;
                        entry.set("radius", f64::from(z.radius))?;
                        tbl.set(idx + 1, entry)?;
                    }
                    Ok(tbl)
                })?,
            )?;
        }
        {
            let bridge = self.bridge.clone();
            globals.set(
                "GetCurrentShopZone",
                lua.create_function(move |lua, ()| {
                    let zone = bridge
                        .lock()
                        .expect("bridge lock")
                        .local_player
                        .as_ref()
                        .and_then(|l| l.current_shop_zone.clone());
                    let Some(z) = zone else {
                        return Ok(Value::Nil);
                    };
                    let entry = lua.create_table_with_capacity(0, 7)?;
                    entry.set("id", z.id.as_str())?;
                    entry.set("name", z.name.as_str())?;
                    entry.set("kind", z.kind.as_str())?;
                    entry.set("x", f64::from(z.pos[0]))?;
                    entry.set("y", f64::from(z.pos[1]))?;
                    entry.set("z", f64::from(z.pos[2]))?;
                    entry.set("radius", f64::from(z.radius))?;
                    Ok(Value::Table(entry))
                })?,
            )?;
        }
        {
            let res = Arc::clone(&res_arc);
            let bridge = self.bridge.clone();
            globals.set(
                "AddBlipForCoord",
                lua.create_function(
                    move |_, (x, y, z, label): (f64, f64, f64, Option<String>)| {
                        let pos = [x as f32, y as f32, z as f32];
                        if !pos.iter().all(|v| v.is_finite()) {
                            return Ok(0i64);
                        }
                        let mut br = bridge.lock().expect("bridge lock");
                        let count = br.blips.values().filter(|owner| **owner == res).count();
                        if count >= MAX_BLIPS_PER_RESOURCE {
                            return Ok(0i64);
                        }
                        let id = br.next_blip_id.max(1);
                        br.next_blip_id = id.wrapping_add(1).max(1);
                        br.blips.insert(id, Arc::clone(&res));
                        if br.blip_ops.len() < MAX_PENDING_OPS {
                            br.blip_ops.push(BlipOp::Add {
                                id,
                                resource: Arc::clone(&res),
                                pos,
                                label: label.unwrap_or_default(),
                            });
                        }
                        Ok(i64::from(id))
                    },
                )?,
            )?;
        }
        {
            let res = Arc::clone(&res_arc);
            let bridge = self.bridge.clone();
            globals.set(
                "RemoveBlip",
                lua.create_function(move |_, raw_id: i64| {
                    let Ok(id) = u32::try_from(raw_id) else {
                        return Ok(false);
                    };
                    let mut br = bridge.lock().expect("bridge lock");
                    let owned = br.blips.get(&id).is_some_and(|owner| *owner == res);
                    if !owned {
                        return Ok(false);
                    }
                    br.blips.remove(&id);
                    if br.blip_ops.len() < MAX_PENDING_OPS {
                        br.blip_ops.push(BlipOp::Remove {
                            resource: Arc::clone(&res),
                            id,
                        });
                    }
                    Ok(true)
                })?,
            )?;
        }
        {
            let res = Arc::clone(&res_arc);
            let bridge = self.bridge.clone();
            globals.set(
                "ShowNotification",
                lua.create_function(move |_, text: String| {
                    let mut br = bridge.lock().expect("bridge lock");
                    if br.hud_notices.len() < MAX_PENDING_OPS {
                        br.hud_notices.push((Arc::clone(&res), text, false));
                    }
                    Ok(())
                })?,
            )?;
        }
        {
            let res = Arc::clone(&res_arc);
            let bridge = self.bridge.clone();
            globals.set(
                "ShowHelpText",
                lua.create_function(move |_, text: String| {
                    let mut br = bridge.lock().expect("bridge lock");
                    if br.hud_notices.len() < MAX_PENDING_OPS {
                        br.hud_notices.push((Arc::clone(&res), text, true));
                    }
                    Ok(())
                })?,
            )?;
        }
        {
            let bridge = self.bridge.clone();
            globals.set(
                "GetPlayerRoutingBucket",
                lua.create_function(move |_, raw_pid: i64| {
                    let Ok(pid) = u16::try_from(raw_pid) else {
                        return Ok(0i64);
                    };
                    let bucket = bridge
                        .lock()
                        .expect("bridge lock")
                        .player_buckets
                        .get(&PlayerId(pid))
                        .copied()
                        .unwrap_or(0);
                    Ok(i64::from(bucket))
                })?,
            )?;
        }

        // 11b. Server-only bindings: routing bucket mutations (`SEC-25`), verified player identity
        //      (`SEC-05`), parameterized SQLite (`SEC-03`), webhooks, and server-authoritative economy.
        if self.side == ScriptSide::Server {
            {
                let res = Arc::clone(&res_arc);
                let bridge = self.bridge.clone();
                globals.set(
                    "SetPlayerRoutingBucket",
                    lua.create_function(move |_, (raw_pid, raw_bucket): (i64, i64)| {
                        let Ok(pid) = u16::try_from(raw_pid) else {
                            return Ok(());
                        };
                        let Ok(bucket) = u32::try_from(raw_bucket) else {
                            return Ok(());
                        };
                        let player_id = PlayerId(pid);
                        if !player_id.is_valid() {
                            return Ok(());
                        }
                        let mut br = bridge.lock().expect("bridge lock");
                        br.player_buckets.insert(player_id, bucket);
                        if br.routing_bucket_ops.len() < MAX_PENDING_OPS {
                            br.routing_bucket_ops.push((
                                Arc::clone(&res),
                                RoutingBucketOp::Player(player_id, bucket),
                            ));
                        }
                        Ok(())
                    })?,
                )?;
            }
            {
                let res = Arc::clone(&res_arc);
                let bridge = self.bridge.clone();
                globals.set(
                    "SetEntityRoutingBucket",
                    lua.create_function(move |_, (raw_nid, raw_bucket): (i64, i64)| {
                        let Ok(nid) = u32::try_from(raw_nid) else {
                            return Ok(());
                        };
                        let Ok(bucket) = u32::try_from(raw_bucket) else {
                            return Ok(());
                        };
                        let net_id = NetEntityId(nid);
                        if !net_id.is_valid() {
                            return Ok(());
                        }
                        let mut br = bridge.lock().expect("bridge lock");
                        if br.routing_bucket_ops.len() < MAX_PENDING_OPS {
                            br.routing_bucket_ops.push((
                                Arc::clone(&res),
                                RoutingBucketOp::Entity(net_id, bucket),
                            ));
                        }
                        Ok(())
                    })?,
                )?;
            }
            {
                let bridge = self.bridge.clone();
                globals.set(
                    "GetPlayerIdentifier",
                    lua.create_function(move |lua, raw_pid: Value| {
                        let Ok(pid) = parse_lua_player_id(raw_pid) else {
                            return Ok(Value::Nil);
                        };
                        let id_opt = bridge
                            .lock()
                            .expect("bridge lock")
                            .player_identifiers
                            .get(&pid)
                            .cloned();
                        match id_opt {
                            Some(id) if !id.is_empty() => Ok(Value::String(lua.create_string(id)?)),
                            _ => Ok(Value::Nil),
                        }
                    })?,
                )?;
            }
            {
                let res = Arc::clone(&res_arc);
                let bridge = self.bridge.clone();
                let regs = local_handlers.clone();
                let wd = Arc::clone(watchdog);
                globals.set(
                    "DbQuery",
                    lua.create_function(move |lua, (sql, params): (String, Option<Table>)| {
                        wd.check_budget()?;
                        {
                            let mut r = regs.lock().expect("local reg lock");
                            if r.db_calls_remaining == 0 {
                                return Err(mlua::Error::RuntimeError(format!(
                                    "maximum DB calls per tick ({MAX_DB_CALLS_PER_TURN}) exceeded"
                                )));
                            }
                            r.db_calls_remaining -= 1;
                        }
                        let bound = lua_table_to_db_params(params)?;
                        validate_resource_sql(&res, &sql, bound.len(), true)
                            .map_err(mlua::Error::RuntimeError)?;
                        let db = bridge
                            .lock()
                            .expect("bridge lock")
                            .db_bridge
                            .clone()
                            .ok_or_else(|| {
                                mlua::Error::RuntimeError(
                                    "database bridge is not available on this server".to_owned(),
                                )
                            })?;
                        let rows = db
                            .query(&res, &sql, &bound)
                            .map_err(mlua::Error::RuntimeError)?;
                        wd.check_budget()?;
                        db_rows_to_lua_table(lua, rows)
                    })?,
                )?;
            }
            {
                let res = Arc::clone(&res_arc);
                let bridge = self.bridge.clone();
                let regs = local_handlers.clone();
                let wd = Arc::clone(watchdog);
                globals.set(
                    "DbExecute",
                    lua.create_function(move |_, (sql, params): (String, Option<Table>)| {
                        wd.check_budget()?;
                        {
                            let mut r = regs.lock().expect("local reg lock");
                            if r.db_calls_remaining == 0 {
                                return Err(mlua::Error::RuntimeError(format!(
                                    "maximum DB calls per tick ({MAX_DB_CALLS_PER_TURN}) exceeded"
                                )));
                            }
                            r.db_calls_remaining -= 1;
                        }
                        let bound = lua_table_to_db_params(params)?;
                        validate_resource_sql(&res, &sql, bound.len(), false)
                            .map_err(mlua::Error::RuntimeError)?;
                        let db = bridge
                            .lock()
                            .expect("bridge lock")
                            .db_bridge
                            .clone()
                            .ok_or_else(|| {
                                mlua::Error::RuntimeError(
                                    "database bridge is not available on this server".to_owned(),
                                )
                            })?;
                        let affected = db
                            .execute(&res, &sql, &bound)
                            .map_err(mlua::Error::RuntimeError)?;
                        wd.check_budget()?;
                        Ok(i64::try_from(affected).unwrap_or(i64::MAX))
                    })?,
                )?;
            }
            {
                let res = Arc::clone(&res_arc);
                let bridge = self.bridge.clone();
                globals.set(
                    "PerformHttpRequest",
                    lua.create_function(
                        move |_,
                              (url, method, body, headers): (
                            String,
                            Option<String>,
                            Option<String>,
                            Option<Table>,
                        )| {
                            let http = bridge.lock().expect("bridge lock").http_bridge.clone();
                            let Some(http) = http else {
                                return Ok((
                                    false,
                                    "outbound webhooks are disabled on this server".to_owned(),
                                ));
                            };
                            let method_str = method.unwrap_or_else(|| "POST".to_owned());
                            let body_str = body.unwrap_or_default();
                            let mut hdrs: Vec<(String, String)> = Vec::new();
                            if let Some(tbl) = headers {
                                for pair in tbl.pairs::<String, String>() {
                                    if hdrs.len() >= 16 {
                                        return Ok((
                                            false,
                                            "too many webhook headers (max 16)".to_owned(),
                                        ));
                                    }
                                    match pair {
                                        Ok((k, v)) => hdrs.push((k, v)),
                                        Err(_) => {
                                            return Ok((
                                                false,
                                                "webhook headers must be string key/value pairs"
                                                    .to_owned(),
                                            ));
                                        }
                                    }
                                }
                            }
                            match http.perform_request(&res, &url, &method_str, &body_str, &hdrs) {
                                Ok(msg) => Ok((true, msg)),
                                Err(err) => Ok((false, err)),
                            }
                        },
                    )?,
                )?;
            }
            // Server-only native Economy bindings (`GetPlayerMoney`, `SetPlayerMoney`,
            // `AddPlayerMoney`, `RemovePlayerMoney`, `TransferPlayerMoney`).
            {
                let bridge = self.bridge.clone();
                globals.set(
                    "GetPlayerMoney",
                    lua.create_function(move |lua, (raw_src, account): (Value, String)| {
                        let pid = match parse_lua_player_id(raw_src) {
                            Ok(p) => p,
                            Err(err) => {
                                return Ok((Value::Nil, Value::String(lua.create_string(err)?)));
                            }
                        };
                        let acct = match validate_economy_account_name(&account) {
                            Ok(a) => a,
                            Err(err) => {
                                return Ok((Value::Nil, Value::String(lua.create_string(err)?)));
                            }
                        };
                        let Some(econ) = bridge.lock().expect("bridge lock").economy_bridge.clone()
                        else {
                            return Ok((
                                Value::Nil,
                                Value::String(
                                    lua.create_string("economy bridge is not available on this server")?,
                                ),
                            ));
                        };
                        match econ.get_money(pid, &acct) {
                            Ok(bal) => Ok((Value::Integer(bal), Value::Nil)),
                            Err(err) => Ok((Value::Nil, Value::String(lua.create_string(err)?))),
                        }
                    })?,
                )?;
            }
            {
                let bridge = self.bridge.clone();
                globals.set(
                    "SetPlayerMoney",
                    lua.create_function(
                        move |lua, (raw_src, account, raw_amt): (Value, String, Value)| {
                            let pid = match parse_lua_player_id(raw_src) {
                                Ok(p) => p,
                                Err(err) => {
                                    return Ok((false, Value::String(lua.create_string(err)?)));
                                }
                            };
                            let acct = match validate_economy_account_name(&account) {
                                Ok(a) => a,
                                Err(err) => {
                                    return Ok((false, Value::String(lua.create_string(err)?)));
                                }
                            };
                            let amt = match parse_lua_non_neg_int(raw_amt) {
                                Ok(v) => v,
                                Err(err) => {
                                    return Ok((false, Value::String(lua.create_string(err)?)));
                                }
                            };
                            let Some(econ) =
                                bridge.lock().expect("bridge lock").economy_bridge.clone()
                            else {
                                return Ok((
                                    false,
                                    Value::String(
                                        lua.create_string(
                                            "economy bridge is not available on this server",
                                        )?,
                                    ),
                                ));
                            };
                            match econ.set_money(pid, &acct, amt) {
                                Ok(bal) => Ok((true, Value::Integer(bal))),
                                Err(err) => Ok((false, Value::String(lua.create_string(err)?))),
                            }
                        },
                    )?,
                )?;
            }
            {
                let bridge = self.bridge.clone();
                globals.set(
                    "AddPlayerMoney",
                    lua.create_function(
                        move |lua, (raw_src, account, raw_delta): (Value, String, Value)| {
                            let pid = match parse_lua_player_id(raw_src) {
                                Ok(p) => p,
                                Err(err) => {
                                    return Ok((false, Value::String(lua.create_string(err)?)));
                                }
                            };
                            let acct = match validate_economy_account_name(&account) {
                                Ok(a) => a,
                                Err(err) => {
                                    return Ok((false, Value::String(lua.create_string(err)?)));
                                }
                            };
                            let delta = match parse_lua_non_neg_int(raw_delta) {
                                Ok(v) => v,
                                Err(err) => {
                                    return Ok((false, Value::String(lua.create_string(err)?)));
                                }
                            };
                            let Some(econ) =
                                bridge.lock().expect("bridge lock").economy_bridge.clone()
                            else {
                                return Ok((
                                    false,
                                    Value::String(
                                        lua.create_string(
                                            "economy bridge is not available on this server",
                                        )?,
                                    ),
                                ));
                            };
                            match econ.add_money(pid, &acct, delta) {
                                Ok(bal) => Ok((true, Value::Integer(bal))),
                                Err(err) => Ok((false, Value::String(lua.create_string(err)?))),
                            }
                        },
                    )?,
                )?;
            }
            {
                let bridge = self.bridge.clone();
                globals.set(
                    "RemovePlayerMoney",
                    lua.create_function(
                        move |lua, (raw_src, account, raw_delta): (Value, String, Value)| {
                            let pid = match parse_lua_player_id(raw_src) {
                                Ok(p) => p,
                                Err(err) => {
                                    return Ok((false, Value::String(lua.create_string(err)?)));
                                }
                            };
                            let acct = match validate_economy_account_name(&account) {
                                Ok(a) => a,
                                Err(err) => {
                                    return Ok((false, Value::String(lua.create_string(err)?)));
                                }
                            };
                            let delta = match parse_lua_non_neg_int(raw_delta) {
                                Ok(v) => v,
                                Err(err) => {
                                    return Ok((false, Value::String(lua.create_string(err)?)));
                                }
                            };
                            let Some(econ) =
                                bridge.lock().expect("bridge lock").economy_bridge.clone()
                            else {
                                return Ok((
                                    false,
                                    Value::String(
                                        lua.create_string(
                                            "economy bridge is not available on this server",
                                        )?,
                                    ),
                                ));
                            };
                            match econ.remove_money(pid, &acct, delta) {
                                Ok(bal) => Ok((true, Value::Integer(bal))),
                                Err(err) => Ok((false, Value::String(lua.create_string(err)?))),
                            }
                        },
                    )?,
                )?;
            }
            {
                let bridge = self.bridge.clone();
                globals.set(
                    "TransferPlayerMoney",
                    lua.create_function(
                        move |lua,
                              (raw_from, raw_to, account, raw_amt): (
                            Value,
                            Value,
                            String,
                            Value,
                        )| {
                            let from = match parse_lua_player_id(raw_from) {
                                Ok(p) => p,
                                Err(err) => {
                                    return Ok((
                                        false,
                                        Value::String(lua.create_string(err)?),
                                        Value::Nil,
                                    ));
                                }
                            };
                            let to = match parse_lua_player_id(raw_to) {
                                Ok(p) => p,
                                Err(err) => {
                                    return Ok((
                                        false,
                                        Value::String(lua.create_string(err)?),
                                        Value::Nil,
                                    ));
                                }
                            };
                            let acct = match validate_economy_account_name(&account) {
                                Ok(a) => a,
                                Err(err) => {
                                    return Ok((
                                        false,
                                        Value::String(lua.create_string(err)?),
                                        Value::Nil,
                                    ));
                                }
                            };
                            let amt = match parse_lua_non_neg_int(raw_amt) {
                                Ok(v) if v > 0 => v,
                                Ok(_) => {
                                    return Ok((
                                        false,
                                        Value::String(
                                            lua.create_string("transfer amount must be positive")?,
                                        ),
                                        Value::Nil,
                                    ));
                                }
                                Err(err) => {
                                    return Ok((
                                        false,
                                        Value::String(lua.create_string(err)?),
                                        Value::Nil,
                                    ));
                                }
                            };
                            let Some(econ) =
                                bridge.lock().expect("bridge lock").economy_bridge.clone()
                            else {
                                return Ok((
                                    false,
                                    Value::String(
                                        lua.create_string(
                                            "economy bridge is not available on this server",
                                        )?,
                                    ),
                                    Value::Nil,
                                ));
                            };
                            match econ.transfer_money(from, to, &acct, amt) {
                                Ok((from_bal, to_bal)) => {
                                    Ok((true, Value::Integer(from_bal), Value::Integer(to_bal)))
                                }
                                Err(err) => Ok((
                                    false,
                                    Value::String(lua.create_string(err)?),
                                    Value::Nil,
                                )),
                            }
                        },
                    )?,
                )?;
            }
        }

        // 11c. Cancellable event hooks (`CancelEvent`, `WasEventCanceled`).
        {
            let bridge = self.bridge.clone();
            globals.set(
                "CancelEvent",
                lua.create_function(move |_, ()| {
                    bridge.lock().expect("bridge lock").event_canceled = true;
                    Ok(())
                })?,
            )?;
        }
        {
            let bridge = self.bridge.clone();
            globals.set(
                "WasEventCanceled",
                lua.create_function(move |_, ()| {
                    Ok(bridge.lock().expect("bridge lock").event_canceled)
                })?,
            )?;
        }

        // 12. resource-based `exports`:
        //     - `exports("myFn", function(...) ... end)` registers an export on this resource.
        //     - `exports["other_res"]:fn(...)` or `exports.other_res.fn(...)` calls another resource!
        {
            let self_res = resource_name.to_owned();
            let vms_ref = self.vms.clone();
            let regs_for_call = local_handlers.clone();
            let regs_for_self_export = local_handlers;
            let caller_wd = Arc::clone(watchdog);

            let exports_tbl = lua.create_table()?;
            let exports_mt = lua.create_table()?;

            // `exports(name, fn)`
            exports_mt.set(
                "__call",
                lua.create_function(move |lua, (_self_tbl, name, func): (Table, String, Function)| {
                    let key = lua.create_registry_value(func)?;
                    regs_for_call
                        .lock()
                        .expect("local reg lock")
                        .exports
                        .insert(name, key);
                    Ok(())
                })?,
            )?;

            // `exports["target_resource"]` -> proxy table supporting both `.fn(...)` and `:fn(...)`!
            exports_mt.set(
                "__index",
                lua.create_function(move |lua, (_tbl, target_res): (Table, String)| {
                    let proxy = lua.create_table()?;
                    let proxy_mt = lua.create_table()?;
                    let self_res_inner = self_res.clone();
                    let vms_inner = vms_ref.clone();
                    let self_regs_inner = regs_for_self_export.clone();
                    let wd_outer = Arc::clone(&caller_wd);
                    proxy_mt.set(
                        "__index",
                        lua.create_function(move |lua, (proxy_tbl, export_name): (Table, String)| {
                            let target_res = target_res.clone();
                            let self_res = self_res_inner.clone();
                            let vms = vms_inner.clone();
                            let self_regs = self_regs_inner.clone();
                            let wd_call = Arc::clone(&wd_outer);
                            let proxy_ptr = proxy_tbl.to_pointer() as usize;
                            lua.create_function(move |lua, args: MultiValue| {
                                wd_call.check_budget()?;
                                let mut iter = args.into_iter().peekable();
                                // Support colon syntax `exports["res"]:fn(a, b)` by dropping leading `self` proxy!
                                if let Some(Value::Table(t)) = iter.peek()
                                    && (t.to_pointer() as usize) == proxy_ptr
                                {
                                    let _ = iter.next();
                                }
                                let mut sv_args = Vec::new();
                                for a in iter {
                                    sv_args.push(lua_to_script_value(a, 0)?);
                                }

                                if target_res == self_res {
                                    // Same-resource export call executes directly on active Lua state.
                                    let func: Function = {
                                        let r = self_regs.lock().expect("local reg lock");
                                        let key = r.exports.get(&export_name).ok_or_else(|| {
                                            mlua::Error::RuntimeError(format!(
                                                "export '{target_res}:{export_name}' not found"
                                            ))
                                        })?;
                                        lua.registry_value(key)?
                                    };
                                    let mut mv = MultiValue::new();
                                    for a in &sv_args {
                                        mv.push_back(script_to_lua_value(lua, a)?);
                                    }
                                    let out = func.call::<Value>(mv)?;
                                    wd_call.check_budget()?;
                                    return Ok(out);
                                }

                                let target_vm = {
                                    let guard = vms.lock().expect("vms lock");
                                    guard.get(&target_res).cloned()
                                }
                                .ok_or_else(|| {
                                    mlua::Error::RuntimeError(format!(
                                        "export target resource '{target_res}' is not loaded"
                                    ))
                                })?;

                                let mut locked = target_vm.try_lock().map_err(|_| {
                                    mlua::Error::RuntimeError(format!(
                                        "re-entrant cross-resource export cycle calling '{target_res}:{export_name}'"
                                    ))
                                })?;
                                let result = locked
                                    .call_registered_export(&export_name, &sv_args)
                                    .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                                drop(locked);
                                wd_call.check_budget()?;
                                script_to_lua_value(lua, &result)
                            })
                        })?,
                    )?;
                    proxy.set_metatable(Some(proxy_mt));
                    Ok(proxy)
                })?,
            )?;
            exports_tbl.set_metatable(Some(exports_mt));
            globals.set("exports", exports_tbl)?;
        }

        Ok(())
    }
}

struct ScheduledThread {
    key: RegistryKey,
    wake_at_ms: u64,
    seq: u64,
}

#[derive(Default)]
struct LocalReg {
    net_events: HashSet<String>,
    event_handlers: HashMap<String, Vec<RegistryKey>>,
    total_event_handlers: usize,
    command_handlers: HashMap<String, (RegistryKey, bool)>,
    exports: HashMap<String, RegistryKey>,
    tick_handlers: Vec<RegistryKey>,
    threads: Vec<ScheduledThread>,
    now_ms: u64,
    next_thread_seq: u64,
    in_flight_threads: usize,
    db_calls_remaining: usize,
}

impl LocalReg {
    #[inline]
    fn active_thread_count(&self) -> usize {
        self.threads.len().saturating_add(self.in_flight_threads)
    }

    #[inline]
    fn alloc_seq(&mut self) -> u64 {
        let seq = self.next_thread_seq;
        self.next_thread_seq = self.next_thread_seq.wrapping_add(1);
        seq
    }
}

impl LuaScriptRuntime {
    /// Dispatches an event to all matching Lua VMs and returns BOTH `(canceled, errors)` so a
    /// failing sibling resource can never hide or discard `CancelEvent()` from another resource.
    pub fn dispatch_event_cancellable_detailed(
        &mut self,
        ev: &ScriptEvent,
        host: &dyn ScriptHostApi,
    ) -> Result<(bool, Vec<ScriptError>), ScriptError> {
        {
            let mut br = self.bridge.lock().expect("bridge lock");
            br.sync_from_host(host);
            br.event_canceled = false;
        }
        self.collect_vms_into_scratch();

        let is_network = ev.source.is_some();
        let source_int = ev.source.map_or(0i64, |p| i64::from(p.0));
        // Only local server-originated (`!is_network`) `playerConnecting` events receive deferral
        // callbacks so untrusted remote clients can NEVER spoof `playerConnecting` (`SEC-25`).
        let connecting_deferral = if self.side == ScriptSide::Server
            && !is_network
            && ev.name == "playerConnecting"
            && ev.args.len() == 3
            && let (
                ScriptValue::Str(player_name),
                ScriptValue::Str(cta_id),
                ScriptValue::Int(token_i64),
            ) = (&ev.args[0], &ev.args[1], &ev.args[2])
            && let Ok(token) = u64::try_from(*token_i64)
        {
            Some((player_name.clone(), cta_id.clone(), token))
        } else {
            None
        };

        let mut errors: Vec<ScriptError> = Vec::new();
        let mut to_quarantine: Vec<String> = Vec::new();
        for idx in 0..self.scratch_vms.len() {
            let vm_arc = self.scratch_vms[idx].clone();
            let mut vm = vm_arc.lock().expect("vm lock");

            // Fast-path 0 or 1 registered event handler without heap-allocating a `Vec<Function>`!
            enum EventFuncs {
                None,
                One(Function),
                Many(Vec<Function>),
            }
            let funcs = {
                let mut reg = vm.regs.lock().expect("local reg lock");
                reg.db_calls_remaining = MAX_DB_CALLS_PER_TURN;
                if is_network && !reg.net_events.contains(&ev.name) {
                    EventFuncs::None
                } else if let Some(keys) = reg.event_handlers.get(&ev.name) {
                    match keys.as_slice() {
                        [] => EventFuncs::None,
                        [single] => match vm.lua.registry_value::<Function>(single) {
                            Ok(f) => EventFuncs::One(f),
                            Err(_) => EventFuncs::None,
                        },
                        many => EventFuncs::Many(
                            many.iter()
                                .filter_map(|k| vm.lua.registry_value::<Function>(k).ok())
                                .collect(),
                        ),
                    }
                } else {
                    EventFuncs::None
                }
            };
            if matches!(funcs, EventFuncs::None) {
                continue;
            }

            if vm.last_source != Some(source_int) {
                let _ = vm.lua.globals().set("source", source_int);
                vm.last_source = Some(source_int);
            }

            let bridge_ref = self.bridge.clone();
            let call_one = |vm: &mut ResourceVm, func: Function| -> Result<(), ScriptError> {
                let res = if let Some((ref player_name, ref cta_id, token)) = connecting_deferral {
                    let mv = build_connecting_deferral_args(
                        &vm.lua,
                        player_name,
                        cta_id,
                        token,
                        &bridge_ref,
                    )
                    .map_err(|e| ScriptError::Runtime {
                        resource: vm.name.clone(),
                        message: e.to_string(),
                    })?;
                    let _guard = vm.watchdog.arm(None);
                    func.call::<()>(mv)
                } else if ev.args.is_empty() {
                    let _guard = vm.watchdog.arm(None);
                    func.call::<()>(())
                } else {
                    let mut mv = MultiValue::new();
                    for arg in &ev.args {
                        let lv =
                            script_to_lua_value(&vm.lua, arg).map_err(|e| ScriptError::Runtime {
                                resource: vm.name.clone(),
                                message: e.to_string(),
                            })?;
                        mv.push_back(lv);
                    }
                    let _guard = vm.watchdog.arm(None);
                    func.call::<()>(mv)
                };
                let elapsed = vm.watchdog.last_elapsed_us();
                let warned = vm.watchdog.warned();
                let tripped = vm.watchdog.tripped();
                vm.record_sample(elapsed, warned, tripped);
                if let Err(e) = res {
                    if tripped {
                        return Err(ScriptError::WatchdogTimeout {
                            resource: vm.name.clone(),
                            elapsed_us: elapsed,
                            budget_us: vm.watchdog.hard_us(),
                        });
                    }
                    return Err(ScriptError::Runtime {
                        resource: vm.name.clone(),
                        message: e.to_string(),
                    });
                }
                Ok(())
            };

            let dispatch_res = match funcs {
                EventFuncs::None => Ok(()),
                EventFuncs::One(f) => call_one(&mut vm, f),
                EventFuncs::Many(list) => {
                    let mut r = Ok(());
                    for f in list {
                        if let Err(err) = call_one(&mut vm, f) {
                            r = Err(err);
                            break;
                        }
                    }
                    r
                }
            };
            if let Err(err) = dispatch_res {
                if matches!(err, ScriptError::WatchdogTimeout { .. }) {
                    to_quarantine.push(vm.name.clone());
                }
                tracing::warn!(resource = %vm.name, event = %ev.name, %err, "isolated Lua dispatch_event error");
                errors.push(err);
                // Isolate failing VM: continue delivering the event to ALL remaining healthy VMs!
            }
        }
        self.scratch_vms.clear();
        for q in to_quarantine {
            self.quarantine_resource(&q);
        }
        let canceled = {
            let mut br = self.bridge.lock().expect("bridge lock");
            let c = br.event_canceled;
            br.flush_to_host(host)?;
            c
        };
        Ok((canceled, errors))
    }
}

impl ScriptRuntime for LuaScriptRuntime {
    fn language(&self) -> &'static str {
        "lua"
    }

    fn load_resource(
        &mut self,
        res: &ResourceBundle,
        host: &dyn ScriptHostApi,
    ) -> Result<(), ScriptError> {
        let name = res.name().to_owned();
        let sources = match self.side {
            ScriptSide::Server => res.load_server_script_sources()?,
            ScriptSide::Client => res.load_client_script_sources()?,
        };

        self.bridge.lock().expect("bridge lock").sync_from_host(host);

        let (lua, watchdog) = create_sandboxed_vm(self.config).map_err(|e| ScriptError::Runtime {
            resource: name.clone(),
            message: e.to_string(),
        })?;
        let local_reg = Arc::new(Mutex::new(LocalReg {
            db_calls_remaining: MAX_DB_CALLS_ON_LOAD,
            ..LocalReg::default()
        }));
        self.install_bindings(&name, &lua, local_reg.clone(), &watchdog)
            .map_err(|e| ScriptError::Runtime {
                resource: name.clone(),
                message: e.to_string(),
            })?;

        let load_budget = self
            .config
            .hard_budget_us
            .saturating_mul(LOAD_BUDGET_MULTIPLIER);

        for (rel_path, src) in sources {
            let exec_res = {
                let _guard = watchdog.arm(Some(load_budget));
                // Force text-only mode (`set_mode(ChunkMode::Text)`) so compiled binary Lua
                // bytecode can NEVER bypass source inspection or exploit the Lua VM!
                lua.load(&src)
                    .set_name(format!("@{name}/{rel_path}"))
                    .set_mode(mlua::ChunkMode::Text)
                    .exec()
            };
            let tripped = watchdog.tripped();
            let elapsed = watchdog.last_elapsed_us();
            if let Err(e) = exec_res {
                let _ = self.bridge.lock().expect("bridge lock").flush_to_host(host);
                if tripped {
                    self.quarantine_resource(&name);
                    return Err(ScriptError::WatchdogTimeout {
                        resource: name,
                        elapsed_us: elapsed,
                        budget_us: load_budget,
                    });
                }
                return Err(ScriptError::Runtime {
                    resource: name,
                    message: e.to_string(),
                });
            }
        }

        let memory_bytes = lua.used_memory();
        let vm = ResourceVm {
            name: name.clone(),
            lua,
            watchdog,
            regs: local_reg,
            recent_ticks_us: [0; METRICS_WINDOW],
            recent_len: 0,
            recent_head: 0,
            last_source: None,
            last_gc_mem: memory_bytes,
            ticks_since_gc: 0,
            metrics: ResourceMetrics {
                memory_bytes,
                ..ResourceMetrics::default()
            },
        };
        self.quarantined
            .lock()
            .expect("quarantined lock")
            .remove(&name);
        self.vms
            .lock()
            .expect("vms lock")
            .insert(name, Arc::new(Mutex::new(vm)));
        self.bridge.lock().expect("bridge lock").flush_to_host(host)?;
        Ok(())
    }

    fn unload_resource(&mut self, name: &str) -> Result<(), ScriptError> {
        let removed = self.vms.lock().expect("vms lock").remove(name);
        let Some(vm_arc) = removed else {
            return Err(ScriptError::ResourceNotLoaded(name.to_owned()));
        };
        // Stop GC before dropping the VM so unguarded finalizers can never hang host teardown (`SEC-04`).
        vm_arc.lock().expect("vm lock").lua.gc_stop();
        self.bridge
            .lock()
            .expect("bridge lock")
            .blips
            .retain(|_, owner| owner.as_ref() != name);
        Ok(())
    }

    fn dispatch_event(
        &mut self,
        ev: &ScriptEvent,
        host: &dyn ScriptHostApi,
    ) -> Result<(), ScriptError> {
        let (_canceled, errors) = self.dispatch_event_cancellable_detailed(ev, host)?;
        match errors.into_iter().next() {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    fn dispatch_event_cancellable(
        &mut self,
        ev: &ScriptEvent,
        host: &dyn ScriptHostApi,
    ) -> Result<bool, ScriptError> {
        let (canceled, errors) = self.dispatch_event_cancellable_detailed(ev, host)?;
        if canceled {
            // Never allow a sibling resource's isolated error to swallow `CancelEvent()`!
            return Ok(true);
        }
        match errors.into_iter().next() {
            Some(err) => Err(err),
            None => Ok(false),
        }
    }

    fn call_export(
        &mut self,
        resource: &str,
        export: &str,
        args: Vec<ScriptValue>,
        host: &dyn ScriptHostApi,
    ) -> Result<ScriptValue, ScriptError> {
        self.bridge.lock().expect("bridge lock").sync_from_host(host);
        let vm_arc = self
            .vms
            .lock()
            .expect("vms lock")
            .get(resource)
            .cloned()
            .ok_or_else(|| ScriptError::ResourceNotLoaded(resource.to_owned()))?;
        let res = {
            let mut vm = vm_arc.lock().expect("vm lock");
            vm.regs.lock().expect("local reg lock").db_calls_remaining = MAX_DB_CALLS_PER_TURN;
            vm.call_registered_export(export, &args)
        };
        if matches!(res, Err(ScriptError::WatchdogTimeout { .. })) {
            self.quarantine_resource(resource);
        }
        self.bridge.lock().expect("bridge lock").flush_to_host(host)?;
        res
    }

    fn tick(&mut self, dt_ms: u32, host: &dyn ScriptHostApi) -> Result<(), ScriptError> {
        self.bridge.lock().expect("bridge lock").sync_from_host(host);
        self.collect_vms_into_scratch();

        let mut first_err: Option<ScriptError> = None;
        let mut to_quarantine: Vec<String> = Vec::new();
        for idx in 0..self.scratch_vms.len() {
            let vm_arc = self.scratch_vms[idx].clone();
            let mut vm = vm_arc.lock().expect("vm lock");

            // Fast-path 0 or 1 tick handler without allocating a `Vec<Function>` per VM per tick!
            enum TickFuncs {
                None,
                One(Function),
                Many(Vec<Function>),
            }
            let funcs = {
                let mut reg = vm.regs.lock().expect("local reg lock");
                reg.db_calls_remaining = MAX_DB_CALLS_PER_TURN;
                match reg.tick_handlers.as_slice() {
                    [] => TickFuncs::None,
                    [single] => match vm.lua.registry_value::<Function>(single) {
                        Ok(f) => TickFuncs::One(f),
                        Err(_) => TickFuncs::None,
                    },
                    many => TickFuncs::Many(
                        many.iter()
                            .filter_map(|k| vm.lua.registry_value::<Function>(k).ok())
                            .collect(),
                    ),
                }
            };

            // Single cumulative per-tick CPU budget shared across ALL OnTick callbacks,
            // ALL CreateThread/SetTimeout resumes, and incremental GC (`SEC-04`).
            let hard_budget_us = vm.watchdog.hard_us();
            let mut spent_us: u64 = 0;

            let run_one =
                |vm: &mut ResourceVm, func: Function, spent: &mut u64| -> Option<ScriptError> {
                    if *spent >= hard_budget_us {
                        return Some(ScriptError::WatchdogTimeout {
                            resource: vm.name.clone(),
                            elapsed_us: *spent,
                            budget_us: hard_budget_us,
                        });
                    }
                    let remaining = hard_budget_us.saturating_sub(*spent).max(1);
                    let res = {
                        let _guard = vm.watchdog.arm(Some(remaining));
                        func.call::<()>(i64::from(dt_ms))
                    };
                    let elapsed = vm.watchdog.last_elapsed_us();
                    *spent = spent.saturating_add(elapsed);
                    let warned = vm.watchdog.warned();
                    let tripped = vm.watchdog.tripped() || *spent >= hard_budget_us;
                    vm.record_sample(elapsed, warned, tripped);
                    if warned {
                        tracing::warn!(
                            resource = %vm.name,
                            elapsed_us = elapsed,
                            cumulative_us = *spent,
                            "Lua resource exceeded 0.5 ms tick warning budget"
                        );
                    }
                    if let Err(e) = res {
                        let err = if tripped {
                            ScriptError::WatchdogTimeout {
                                resource: vm.name.clone(),
                                elapsed_us: *spent,
                                budget_us: hard_budget_us,
                            }
                        } else {
                            ScriptError::Runtime {
                                resource: vm.name.clone(),
                                message: e.to_string(),
                            }
                        };
                        tracing::warn!(resource = %vm.name, %err, "isolated Lua tick error");
                        return Some(err);
                    }
                    if tripped {
                        let err = ScriptError::WatchdogTimeout {
                            resource: vm.name.clone(),
                            elapsed_us: *spent,
                            budget_us: hard_budget_us,
                        };
                        tracing::warn!(resource = %vm.name, %err, "isolated Lua cumulative tick watchdog abort");
                        return Some(err);
                    }
                    None
                };

            let mut vm_quarantined = false;
            match funcs {
                TickFuncs::None => {}
                TickFuncs::One(f) => {
                    if let Some(err) = run_one(&mut vm, f, &mut spent_us) {
                        if matches!(err, ScriptError::WatchdogTimeout { .. }) {
                            to_quarantine.push(vm.name.clone());
                            vm_quarantined = true;
                        }
                        if first_err.is_none() {
                            first_err = Some(err);
                        }
                    }
                }
                TickFuncs::Many(list) => {
                    for f in list {
                        if let Some(err) = run_one(&mut vm, f, &mut spent_us) {
                            if matches!(err, ScriptError::WatchdogTimeout { .. }) {
                                to_quarantine.push(vm.name.clone());
                                vm_quarantined = true;
                            }
                            if first_err.is_none() {
                                first_err = Some(err);
                            }
                            // Isolate rogue resource: break out of THIS VM's tick, keep ticking healthy VMs!
                            break;
                        }
                    }
                }
            }

            // Advance cooperative scheduler clock and step due `CreateThread` / `SetTimeout` coroutines.
            // Anti-spin invariant: each due thread resumes AT MOST ONCE per `tick()` call, sharing the
            // same cumulative per-tick `hard_budget_us` deadline (`SEC-04`).
            if !vm_quarantined {
                let (now_ms, mut due) = {
                    let mut reg = vm.regs.lock().expect("local reg lock");
                    reg.now_ms = reg.now_ms.saturating_add(u64::from(dt_ms));
                    let now = reg.now_ms;
                    let mut ready = Vec::new();
                    let mut i = 0;
                    while i < reg.threads.len() {
                        if reg.threads[i].wake_at_ms <= now {
                            ready.push(reg.threads.swap_remove(i));
                        } else {
                            i += 1;
                        }
                    }
                    reg.in_flight_threads = ready.len();
                    (now, ready)
                };

                if !due.is_empty() {
                    due.sort_by_key(|t| (t.wake_at_ms, t.seq));
                    for st in due {
                        if spent_us >= hard_budget_us {
                            let _ = vm.lua.remove_registry_value(st.key);
                            vm.regs.lock().expect("local reg lock").in_flight_threads = 0;
                            let err = ScriptError::WatchdogTimeout {
                                resource: vm.name.clone(),
                                elapsed_us: spent_us,
                                budget_us: hard_budget_us,
                            };
                            tracing::warn!(resource = %vm.name, %err, "isolated Lua cumulative coroutine watchdog abort");
                            to_quarantine.push(vm.name.clone());
                            vm_quarantined = true;
                            if first_err.is_none() {
                                first_err = Some(err);
                            }
                            break;
                        }

                        let thread_res = vm.lua.registry_value::<Thread>(&st.key);
                        let Ok(thread) = thread_res else {
                            let _ = vm.lua.remove_registry_value(st.key);
                            let mut reg = vm.regs.lock().expect("local reg lock");
                            reg.in_flight_threads = reg.in_flight_threads.saturating_sub(1);
                            continue;
                        };

                        let remaining = hard_budget_us.saturating_sub(spent_us).max(1);
                        let resume_res = {
                            let _guard = vm.watchdog.arm(Some(remaining));
                            thread.resume::<MultiValue>(())
                        };
                        let elapsed = vm.watchdog.last_elapsed_us();
                        spent_us = spent_us.saturating_add(elapsed);
                        let warned = vm.watchdog.warned();
                        let tripped = vm.watchdog.tripped() || spent_us >= hard_budget_us;
                        vm.record_sample(elapsed, warned, tripped);
                        if warned {
                            tracing::warn!(
                                resource = %vm.name,
                                elapsed_us = elapsed,
                                cumulative_us = spent_us,
                                "Lua coroutine thread exceeded 0.5 ms tick warning budget"
                            );
                        }

                        if tripped {
                            let _ = vm.lua.remove_registry_value(st.key);
                            vm.regs.lock().expect("local reg lock").in_flight_threads = 0;
                            let err = ScriptError::WatchdogTimeout {
                                resource: vm.name.clone(),
                                elapsed_us: spent_us,
                                budget_us: hard_budget_us,
                            };
                            tracing::warn!(resource = %vm.name, %err, "isolated Lua coroutine watchdog abort");
                            to_quarantine.push(vm.name.clone());
                            vm_quarantined = true;
                            if first_err.is_none() {
                                first_err = Some(err);
                            }
                            break;
                        }

                        match resume_res {
                            Ok(yielded) => {
                                if thread.status() == ThreadStatus::Resumable {
                                    let delay_ms = extract_wait_delay_ms(&yielded);
                                    let mut reg = vm.regs.lock().expect("local reg lock");
                                    reg.in_flight_threads = reg.in_flight_threads.saturating_sub(1);
                                    let seq = reg.alloc_seq();
                                    reg.threads.push(ScheduledThread {
                                        key: st.key,
                                        wake_at_ms: now_ms.saturating_add(delay_ms),
                                        seq,
                                    });
                                } else {
                                    let _ = vm.lua.remove_registry_value(st.key);
                                    let mut reg = vm.regs.lock().expect("local reg lock");
                                    reg.in_flight_threads = reg.in_flight_threads.saturating_sub(1);
                                }
                            }
                            Err(e) => {
                                let _ = vm.lua.remove_registry_value(st.key);
                                let mut reg = vm.regs.lock().expect("local reg lock");
                                reg.in_flight_threads = reg.in_flight_threads.saturating_sub(1);
                                let err = ScriptError::Runtime {
                                    resource: vm.name.clone(),
                                    message: e.to_string(),
                                };
                                tracing::warn!(resource = %vm.name, %err, "isolated Lua coroutine runtime error");
                                if first_err.is_none() {
                                    first_err = Some(err);
                                }
                            }
                        }
                    }
                }
            }

            // Bounded incremental GC step guarded by the CPU watchdog (`SEC-04`): triggers on
            // >=4 KiB allocation growth or every `GC_MAX_IDLE_TICKS` ticks (skipped if quarantined).
            if !vm_quarantined {
                vm.ticks_since_gc = vm.ticks_since_gc.saturating_add(1);
                let used = vm.lua.used_memory();
                if used >= vm.last_gc_mem.saturating_add(GC_MEM_GROWTH_THRESHOLD)
                    || vm.ticks_since_gc >= GC_MAX_IDLE_TICKS
                {
                    let gc_budget = hard_budget_us.saturating_sub(spent_us).max(250);
                    let _guard = vm.watchdog.arm(Some(gc_budget));
                    let _ = vm.lua.gc_step_kbytes(self.config.gc_step_kb);
                    drop(_guard);
                    if vm.watchdog.tripped() {
                        to_quarantine.push(vm.name.clone());
                    }
                    vm.last_gc_mem = vm.lua.used_memory();
                    vm.ticks_since_gc = 0;
                }
            }
        }

        self.scratch_vms.clear();
        for q in to_quarantine {
            self.quarantine_resource(&q);
        }
        self.bridge.lock().expect("bridge lock").flush_to_host(host)?;
        match first_err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    fn metrics(&self, resource: &str) -> Option<ResourceMetrics> {
        if let Some(vm_arc) = self.vms.lock().expect("vms lock").get(resource).cloned() {
            let m = vm_arc.lock().expect("vm lock").metrics_snapshot();
            return Some(m);
        }
        self.quarantined
            .lock()
            .expect("quarantined lock")
            .get(resource)
            .cloned()
    }
}

fn format_lua_val(v: Value) -> String {
    match v {
        Value::Nil => "nil".to_owned(),
        Value::Boolean(b) => b.to_string(),
        Value::Integer(i) => i.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.to_string_lossy().to_string(),
        _ => format!("{v:?}"),
    }
}

fn lua_table_to_db_params(params: Option<Table>) -> mlua::Result<Vec<DbValue>> {
    let Some(tbl) = params else {
        return Ok(Vec::new());
    };
    let mut max_idx = tbl.raw_len();
    for pair in tbl.pairs::<Value, Value>() {
        let (k, _) = pair?;
        let idx = match k {
            Value::Integer(i) if i >= 1 => usize::try_from(i).unwrap_or(usize::MAX),
            _ => {
                return Err(mlua::Error::RuntimeError(
                    "DbQuery/DbExecute params must be a 1-indexed positional array".to_owned(),
                ));
            }
        };
        if idx > MAX_DB_PARAMS {
            return Err(mlua::Error::RuntimeError(format!(
                "too many SQL parameters ({idx} > {MAX_DB_PARAMS})"
            )));
        }
        if idx > max_idx {
            max_idx = idx;
        }
    }
    if max_idx > MAX_DB_PARAMS {
        return Err(mlua::Error::RuntimeError(format!(
            "too many SQL parameters ({max_idx} > {MAX_DB_PARAMS})"
        )));
    }
    let mut out = Vec::with_capacity(max_idx);
    for i in 1..=max_idx {
        let v: Value = tbl.raw_get(i)?;
        let db_v = match v {
            Value::Nil => DbValue::Null,
            Value::Boolean(b) => DbValue::Int(i64::from(b)),
            Value::Integer(n) => DbValue::Int(n),
            Value::Number(f) => {
                if !f.is_finite() {
                    return Err(mlua::Error::RuntimeError(
                        "non-finite float SQL parameter is forbidden".to_owned(),
                    ));
                }
                DbValue::Float(f)
            }
            Value::String(s) => {
                let bytes = s.as_bytes();
                if bytes.len() > MAX_DB_CELL_BYTES {
                    return Err(mlua::Error::RuntimeError(format!(
                        "SQL parameter byte length {} exceeds limit {MAX_DB_CELL_BYTES}",
                        bytes.len()
                    )));
                }
                match std::str::from_utf8(&bytes) {
                    Ok(text) => DbValue::Text(text.to_owned()),
                    Err(_) => DbValue::Blob(bytes.to_vec()),
                }
            }
            _ => {
                return Err(mlua::Error::RuntimeError(
                    "unsupported Lua value type in SQL params".to_owned(),
                ));
            }
        };
        out.push(db_v);
    }
    Ok(out)
}

fn db_rows_to_lua_table(lua: &Lua, rows: Vec<DbRow>) -> mlua::Result<Table> {
    let out = lua.create_table_with_capacity(rows.len(), 0)?;
    for (idx, row) in rows.into_iter().enumerate() {
        let row_tbl = lua.create_table_with_capacity(0, row.len())?;
        for (col, val) in row {
            let lv = match val {
                DbValue::Null => Value::Nil,
                DbValue::Int(i) => Value::Integer(i),
                DbValue::Float(f) => Value::Number(f),
                DbValue::Text(s) => Value::String(lua.create_string(s.as_bytes())?),
                DbValue::Blob(b) => Value::String(lua.create_string(&b)?),
            };
            row_tbl.raw_set(col, lv)?;
        }
        out.raw_set(idx + 1, row_tbl)?;
    }
    Ok(out)
}

fn build_connecting_deferral_args(
    lua: &Lua,
    player_name: &str,
    cta_id: &str,
    token: u64,
    bridge: &Arc<Mutex<BridgeState>>,
) -> mlua::Result<MultiValue> {
    let mut mv = MultiValue::new();
    mv.push_back(Value::String(lua.create_string(player_name.as_bytes())?));

    // Arg 2: `setKickReason(reason)`
    let br_kick = Arc::clone(bridge);
    let set_kick_reason = lua.create_function(move |_, reason: String| {
        let mut br = br_kick.lock().expect("bridge lock");
        if br.deferral_actions.len() < MAX_PENDING_OPS {
            let trimmed = truncate_str_bytes(&reason, 512).to_owned();
            br.deferral_actions.push(DeferralAction {
                token,
                kind: DeferralKind::Done(Some(trimmed)),
            });
        }
        Ok(())
    })?;
    mv.push_back(Value::Function(set_kick_reason));

    // Arg 3: `deferrals` table (`defer()`, `update(msg)`, `done(reason?)`)
    let def_tbl = lua.create_table_with_capacity(0, 3)?;
    {
        let br = Arc::clone(bridge);
        def_tbl.set(
            "defer",
            lua.create_function(move |_, ()| {
                let mut st = br.lock().expect("bridge lock");
                if st.deferral_actions.len() < MAX_PENDING_OPS {
                    st.deferral_actions.push(DeferralAction {
                        token,
                        kind: DeferralKind::Defer,
                    });
                }
                Ok(())
            })?,
        )?;
    }
    {
        let br = Arc::clone(bridge);
        def_tbl.set(
            "update",
            lua.create_function(move |_, msg: String| {
                let mut st = br.lock().expect("bridge lock");
                if st.deferral_actions.len() < MAX_PENDING_OPS {
                    let trimmed = truncate_str_bytes(&msg, 512).to_owned();
                    st.deferral_actions.push(DeferralAction {
                        token,
                        kind: DeferralKind::Update(trimmed),
                    });
                }
                Ok(())
            })?,
        )?;
    }
    {
        let br = Arc::clone(bridge);
        def_tbl.set(
            "done",
            lua.create_function(move |_, reason: Option<String>| {
                let mut st = br.lock().expect("bridge lock");
                if st.deferral_actions.len() < MAX_PENDING_OPS {
                    let clean = reason
                        .map(|r| truncate_str_bytes(r.trim(), 512).to_owned())
                        .filter(|r| !r.is_empty());
                    st.deferral_actions.push(DeferralAction {
                        token,
                        kind: DeferralKind::Done(clean),
                    });
                }
                Ok(())
            })?,
        )?;
    }
    mv.push_back(Value::Table(def_tbl));

    // Arg 4: verified Ed25519 `cta:...` identity string
    mv.push_back(Value::String(lua.create_string(cta_id.as_bytes())?));
    Ok(mv)
}

fn truncate_str_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn parse_lua_player_id(v: Value) -> Result<PlayerId, String> {
    match v {
        Value::Integer(n) => u16::try_from(n)
            .ok()
            .filter(|&p| p > 0)
            .map(PlayerId)
            .ok_or_else(|| "player ID must be an integer in 1..=65535".to_owned()),
        Value::Number(f) => {
            if f.is_finite() && f.fract() == 0.0 && (1.0..=65535.0).contains(&f) {
                Ok(PlayerId(f as u16))
            } else {
                Err("player ID must be a finite integer in 1..=65535".to_owned())
            }
        }
        _ => Err("player ID must be an integer in 1..=65535".to_owned()),
    }
}

fn parse_lua_non_neg_int(v: Value) -> Result<i64, String> {
    const MAX_SAFE_F64_INT: f64 = 9_007_199_254_740_991.0; // 2^53 - 1
    match v {
        Value::Integer(n) if n >= 0 => Ok(n),
        Value::Integer(_) => Err("amount must be a non-negative integer".to_owned()),
        Value::Number(f) => {
            if f.is_finite() && f.fract() == 0.0 && (0.0..=MAX_SAFE_F64_INT).contains(&f) {
                Ok(f as i64)
            } else {
                Err("amount must be a finite non-negative integer".to_owned())
            }
        }
        _ => Err("amount must be a finite non-negative integer".to_owned()),
    }
}

fn parse_lua_delay_ms(v: Value) -> mlua::Result<u64> {
    match v {
        Value::Nil => Ok(0),
        Value::Integer(n) => Ok(if n <= 0 {
            0
        } else {
            (n as u64).min(MAX_WAIT_MS)
        }),
        Value::Number(f) => {
            if !f.is_finite() || f <= 0.0 {
                Ok(0)
            } else {
                Ok((f.floor() as u64).min(MAX_WAIT_MS))
            }
        }
        _ => Err(mlua::Error::RuntimeError(
            "delay milliseconds must be a number".to_owned(),
        )),
    }
}

fn extract_wait_delay_ms(yielded: &MultiValue) -> u64 {
    let mut iter = yielded.iter();
    let Some(Value::String(tag)) = iter.next() else {
        return 0;
    };
    if tag.as_bytes() != WAIT_SENTINEL.as_bytes() {
        return 0;
    }
    match iter.next() {
        Some(Value::Integer(n)) if *n > 0 => (*n as u64).min(MAX_WAIT_MS),
        Some(Value::Number(f)) if f.is_finite() && *f > 0.0 => (f.floor() as u64).min(MAX_WAIT_MS),
        _ => 0,
    }
}

fn parse_lua_convar_value(v: Value) -> mlua::Result<String> {
    match v {
        Value::String(s) => Ok(s.to_str()?.to_owned()),
        Value::Integer(i) => Ok(i.to_string()),
        Value::Number(f) if f.is_finite() => Ok(f.to_string()),
        Value::Boolean(b) => Ok(if b { "true" } else { "false" }.to_owned()),
        _ => Err(mlua::Error::RuntimeError(
            "convar value must be a string, finite number, or boolean".to_owned(),
        )),
    }
}

fn parse_lua_default_str(v: Option<Value>) -> String {
    match v {
        Some(Value::String(s)) => s.to_string_lossy().to_string(),
        Some(Value::Integer(i)) => i.to_string(),
        Some(Value::Number(f)) if f.is_finite() => f.to_string(),
        Some(Value::Boolean(b)) => if b { "true" } else { "false" }.to_owned(),
        _ => String::new(),
    }
}

fn parse_lua_default_int(v: Option<Value>) -> i64 {
    match v {
        Some(Value::Integer(i)) => i,
        Some(Value::Number(f)) if f.is_finite() && f >= (i64::MIN as f64) && f <= (i64::MAX as f64) => {
            f.trunc() as i64
        }
        Some(Value::String(s)) => s
            .to_str()
            .ok()
            .and_then(|txt| txt.trim().parse::<i64>().ok())
            .unwrap_or(0),
        _ => 0,
    }
}
