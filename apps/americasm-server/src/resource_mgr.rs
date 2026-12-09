//! Server-side resource lifecycle & sandboxed Lua 5.4 script manager.
//!
//! Coordinates [`ResourceCatalog`] (`start`/`stop`/`restart`/`ensure`/`refresh`),
//! [`LuaScriptRuntime`], hot-reload BLAKE3 diffs, and tick-boundary flushing of
//! outbound script NetEvents and coalesced State Bag writes.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use americasm_proto::{
    BagTarget, BagValue, PlayerId, ShopZone, StateBagStore, decode_ed25519_pubkey_hex,
    verify_asi_file_with_sidecar,
};
use americasm_resources::{ManifestDiff, ResourceBundle, ResourceCatalog, ResourceError};
use americasm_script_js::{JsSandboxConfig, JsScriptRuntime};
use americasm_script_lua::LuaScriptRuntime;
use americasm_script_lua::sandbox::LuaSandboxConfig;
use americasm_script_wasm::{WasmSandboxConfig, WasmScriptRuntime};
use americasm_scripting::{
    AceEngine, CapabilityPolicy, DbBridge, DeferralAction, EconomyBridge, HttpBridge,
    InMemoryHostApi, OutboundEvent, ResourceMetrics, RoutingBucketOp, ScriptError, ScriptEvent,
    ScriptHostApi, ScriptRuntime, ScriptSide, ScriptValue, ServerWorldOp, decode_script_args,
};

/// Built-in reliable NetEvent name broadcast on resource hot-reload with BLAKE3 delta JSON.
pub const EVENT_RESOURCE_HOT_RELOAD: &str = "cta:resource_hot_reload";

/// Built-in reliable NetEvent name broadcast when a single resource is stopped live so
/// connected clients unload ONLY that resource without disconnecting.
pub const EVENT_RESOURCE_STOPPED: &str = "cta:resource_stopped";

/// Result of flushing script side-effects at a tick or command boundary.
#[derive(Default)]
pub struct ScriptFlush {
    pub outbound_events: Vec<OutboundEvent>,
    pub dirty_state_bags: Vec<(BagTarget, String, BagValue, bool)>,
    pub routing_bucket_ops: Vec<RoutingBucketOp>,
    pub world_ops: Vec<ServerWorldOp>,
    pub deferral_actions: Vec<DeferralAction>,
    pub replicated_convars: Vec<(String, String)>,
    pub logs: Vec<(String, String)>,
}

/// Script engine runtime selected by `[resource].runtime` in `resource.toml` (defaults to Lua).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum ResourceRuntimeKind {
    Lua,
    Js,
    Wasm,
}

fn detect_resource_runtime(bundle: &ResourceBundle) -> Result<ResourceRuntimeKind, ScriptError> {
    let manifest_path = bundle.root_dir.join("resource.toml");
    let Ok(text) = std::fs::read_to_string(&manifest_path) else {
        return Ok(ResourceRuntimeKind::Lua);
    };
    let mut in_resource_section = false;
    for raw in text.trim_start_matches('\u{FEFF}').lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            in_resource_section = line[1..line.len() - 1].trim().eq_ignore_ascii_case("resource");
            continue;
        }
        if in_resource_section
            && let Some((k, v)) = line.split_once('=')
            && k.trim().eq_ignore_ascii_case("runtime")
        {
            let cleaned = v.trim().trim_matches('"').trim_matches('\'').to_ascii_lowercase();
            return match cleaned.as_str() {
                "" | "lua" => Ok(ResourceRuntimeKind::Lua),
                "js" | "javascript" => Ok(ResourceRuntimeKind::Js),
                "wasm" | "webassembly" => Ok(ResourceRuntimeKind::Wasm),
                other => Err(ScriptError::Runtime {
                    resource: bundle.name().to_owned(),
                    message: format!("unsupported resource runtime '{other}' (expected lua, js, or wasm)"),
                }),
            };
        }
    }
    Ok(ResourceRuntimeKind::Lua)
}

/// Manages discovered/running server resources and their sandboxed Lua 5.4, JS, and WASM VMs.
pub struct ResourceManager {
    catalog: ResourceCatalog,
    runtime: LuaScriptRuntime,
    js_runtime: JsScriptRuntime,
    wasm_runtime: WasmScriptRuntime,
    resource_runtimes: HashMap<String, ResourceRuntimeKind>,
    host: InMemoryHostApi,
    require_signed_resources: bool,
    trusted_signing_pubkeys: Vec<[u8; 32]>,
}

impl ResourceManager {
    pub fn new(resources_dir: impl Into<PathBuf>, sandbox: LuaSandboxConfig) -> Self {
        Self {
            catalog: ResourceCatalog::new(resources_dir),
            runtime: LuaScriptRuntime::new(ScriptSide::Server, sandbox),
            js_runtime: JsScriptRuntime::new(ScriptSide::Server, JsSandboxConfig::default()),
            wasm_runtime: WasmScriptRuntime::new(ScriptSide::Server, WasmSandboxConfig::default()),
            resource_runtimes: HashMap::new(),
            host: InMemoryHostApi::new(),
            require_signed_resources: false,
            trusted_signing_pubkeys: Vec::new(),
        }
    }

    /// Returns the runtime language backing a currently loaded resource, if any.
    pub fn resource_runtime_kind(&self, name: &str) -> Option<ResourceRuntimeKind> {
        self.resource_runtimes.get(name).copied()
    }

    fn dispatch_event_all(&mut self, ev: &ScriptEvent) -> Result<(), ScriptError> {
        let mut first_err: Option<ScriptError> = None;
        if let Err(e) = self.runtime.dispatch_event(ev, &self.host) {
            first_err = Some(e);
        }

        {
            let lua_rt = &mut self.runtime;
            let wasm_rt = &mut self.wasm_runtime;
            let host = &self.host;
            let runtimes = &self.resource_runtimes;
            let mut bridge = |target_res: &str, export_name: &str, args: Vec<ScriptValue>| {
                match runtimes.get(target_res).copied().unwrap_or(ResourceRuntimeKind::Lua) {
                    ResourceRuntimeKind::Lua => lua_rt.call_export(target_res, export_name, args, host),
                    ResourceRuntimeKind::Wasm => {
                        wasm_rt.call_export(target_res, export_name, args, host)
                    }
                    ResourceRuntimeKind::Js => Err(ScriptError::ExportNotFound {
                        resource: target_res.to_owned(),
                        export: export_name.to_owned(),
                    }),
                }
            };
            if let Err(e) =
                self.js_runtime
                    .dispatch_event_with_bridge(ev, host, Some(&mut bridge))
                && first_err.is_none()
            {
                first_err = Some(e);
            }
        }

        {
            let lua_rt = &mut self.runtime;
            let js_rt = &mut self.js_runtime;
            let host = &self.host;
            let runtimes = &self.resource_runtimes;
            let mut bridge = |target_res: &str, export_name: &str, args: Vec<ScriptValue>| {
                match runtimes.get(target_res).copied().unwrap_or(ResourceRuntimeKind::Lua) {
                    ResourceRuntimeKind::Lua => lua_rt.call_export(target_res, export_name, args, host),
                    ResourceRuntimeKind::Js => {
                        js_rt.call_export(target_res, export_name, args, host)
                    }
                    ResourceRuntimeKind::Wasm => Err(ScriptError::ExportNotFound {
                        resource: target_res.to_owned(),
                        export: export_name.to_owned(),
                    }),
                }
            };
            if let Err(e) =
                self.wasm_runtime
                    .dispatch_event_with_bridge(ev, host, Some(&mut bridge))
                && first_err.is_none()
            {
                first_err = Some(e);
            }
        }

        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    fn load_into_runtime(&mut self, bundle: &ResourceBundle) -> Result<ResourceRuntimeKind, ScriptError> {
        let kind = detect_resource_runtime(bundle)?;
        match kind {
            ResourceRuntimeKind::Lua => self.runtime.load_resource(bundle, &self.host)?,
            ResourceRuntimeKind::Js => {
                let lua_rt = &mut self.runtime;
                let wasm_rt = &mut self.wasm_runtime;
                let host = &self.host;
                let runtimes = &self.resource_runtimes;
                let mut bridge = |target_res: &str, export_name: &str, args: Vec<ScriptValue>| {
                    match runtimes.get(target_res).copied().unwrap_or(ResourceRuntimeKind::Lua) {
                        ResourceRuntimeKind::Lua => {
                            lua_rt.call_export(target_res, export_name, args, host)
                        }
                        ResourceRuntimeKind::Wasm => {
                            wasm_rt.call_export(target_res, export_name, args, host)
                        }
                        ResourceRuntimeKind::Js => Err(ScriptError::ExportNotFound {
                            resource: target_res.to_owned(),
                            export: export_name.to_owned(),
                        }),
                    }
                };
                self.js_runtime
                    .load_resource_with_bridge(bundle, host, Some(&mut bridge))?;
            }
            ResourceRuntimeKind::Wasm => {
                self.wasm_runtime
                    .load_resource_with_bridge(bundle, &self.host, None)?;
            }
        }
        self.resource_runtimes.insert(bundle.name().to_owned(), kind);
        Ok(kind)
    }

    fn unload_from_runtime(&mut self, name: &str) {
        let kind = self
            .resource_runtimes
            .remove(name)
            .unwrap_or(ResourceRuntimeKind::Lua);
        match kind {
            ResourceRuntimeKind::Lua => {
                if self.runtime.unload_resource_with_host(name, &self.host).is_err() {
                    let _ = self.host.dispose_resource(name);
                }
            }
            ResourceRuntimeKind::Js => {
                let _ = self.js_runtime.unload_resource(name);
                let _ = self.host.dispose_resource(name);
            }
            ResourceRuntimeKind::Wasm => {
                let _ = self.wasm_runtime.unload_resource(name);
                let _ = self.host.dispose_resource(name);
            }
        }
    }

    /// Configures optional Ed25519 `.sig.json` resource pack signature enforcement.
    /// Defaults to `require_signed = false` for 100% V2 backward compatibility.
    pub fn set_signed_resource_policy(
        &mut self,
        require_signed: bool,
        trusted_hex_pubkeys: &[String],
    ) {
        self.require_signed_resources = require_signed;
        self.trusted_signing_pubkeys = trusted_hex_pubkeys
            .iter()
            .filter_map(|hex| decode_ed25519_pubkey_hex(hex.trim()))
            .collect();
    }

    /// Verifies a resource bundle's `resource.toml` against its detached Ed25519
    /// `resource.toml.sig.json` sidecar when `require_signed_resources` is enabled.
    fn verify_bundle_signature(
        &self,
        root_dir: &std::path::Path,
        name: &str,
    ) -> Result<(), ScriptError> {
        if !self.require_signed_resources {
            return Ok(());
        }
        if self.trusted_signing_pubkeys.is_empty() {
            return Err(ScriptError::Runtime {
                resource: name.to_owned(),
                message: "require_signed_resources=true but no valid resource_signing_pubkeys configured".to_owned(),
            });
        }
        let manifest_path = root_dir.join("resource.toml");
        let mut last_err = String::new();
        for pk in &self.trusted_signing_pubkeys {
            match verify_asi_file_with_sidecar(&manifest_path, None, None, pk) {
                Ok(_) => return Ok(()),
                Err(e) => last_err = e.to_string(),
            }
        }
        Err(ScriptError::Runtime {
            resource: name.to_owned(),
            message: format!("failed Ed25519 .sig.json signature verification: {last_err}"),
        })
    }

    pub fn catalog(&self) -> &ResourceCatalog {
        &self.catalog
    }

    pub fn runtime(&self) -> &LuaScriptRuntime {
        &self.runtime
    }

    pub fn host(&self) -> &InMemoryHostApi {
        &self.host
    }

    /// Returns the shared [`AceEngine`] used for command/script/admin permission checks.
    pub fn ace(&self) -> Arc<Mutex<AceEngine>> {
        self.host.ace()
    }

    /// Configures server-level capability allowlists enforced on `api_version >= 2` resources.
    pub fn set_capability_policy(&self, policy: CapabilityPolicy) {
        self.host.set_capability_policy(policy);
    }

    /// Evaluates whether a connected player's verified Ed25519 identity is allowed `object`.
    pub fn is_player_ace_allowed(&self, player_id: PlayerId, object: &str) -> bool {
        self.host.is_player_ace_allowed(player_id, object)
    }

    /// Dispatches a client->server RPC request (`__am:rpc:req`) to the registered server callback.
    pub fn dispatch_server_callback(
        &mut self,
        sender: PlayerId,
        req_id: u32,
        name: &str,
        args: Vec<ScriptValue>,
    ) -> Result<(bool, ScriptValue), ScriptError> {
        if self.catalog.running().is_empty() {
            return Ok((
                false,
                ScriptValue::Str(format!("unknown server callback '{name}'")),
            ));
        }
        self.runtime
            .dispatch_server_callback(sender, req_id, name, args, &self.host)
    }

    /// Attaches (or clears) a host SQLite [`DbBridge`] for server-side Lua `DbQuery` / `DbExecute`.
    pub fn set_db_bridge(&self, bridge: Option<Arc<dyn DbBridge>>) {
        self.host.set_db_bridge(bridge.clone());
        self.runtime.set_db_bridge(bridge);
    }

    /// Attaches (or clears) an SSRF-safe outbound [`HttpBridge`] for server-side `PerformHttpRequest`.
    pub fn set_http_bridge(&self, bridge: Option<Arc<dyn HttpBridge>>) {
        self.host.set_http_bridge(bridge.clone());
        self.runtime.set_http_bridge(bridge);
    }

    /// Attaches (or clears) a server-authoritative [`EconomyBridge`] for server-side Lua economy natives.
    pub fn set_economy_bridge(&self, bridge: Option<Arc<dyn EconomyBridge>>) {
        self.host.set_economy_bridge(bridge.clone());
        self.runtime.set_economy_bridge(bridge);
    }

    /// Seeds or updates a ConVar in the shared host [`americasm_scripting::ConvarStore`].
    pub fn set_convar(&self, name: &str, value: &str, replicated: bool) -> Result<(), ScriptError> {
        self.host.set_convar("server", name, value, replicated)
    }

    /// Reads a ConVar string value from the shared host [`americasm_scripting::ConvarStore`].
    pub fn get_convar(&self, name: &str) -> Option<String> {
        self.host.get_convar(name)
    }

    /// Returns a snapshot of all `(key, value, replicated)` ConVars.
    pub fn convars_snapshot(&self) -> Vec<(String, String, bool)> {
        self.host.convars_snapshot()
    }

    /// Dispatches the server-originated `playerDropped(src, reason)` event to all running server Lua VMs
    /// (uses `source: None` so untrusted clients cannot spoof `playerDropped` via `RegisterNetEvent`).
    pub fn dispatch_player_dropped(&mut self, player_id: PlayerId, reason: &str) {
        if self.catalog.running().is_empty() {
            return;
        }
        let _ = self.dispatch_event_all(&ScriptEvent {
            name: "playerDropped".to_owned(),
            source: None,
            args: vec![
                ScriptValue::Int(i64::from(player_id.raw())),
                ScriptValue::Str(reason.to_owned()),
            ],
        });
    }

    pub fn metrics(&self, resource: &str) -> Option<ResourceMetrics> {
        match self.resource_runtimes.get(resource).copied() {
            Some(ResourceRuntimeKind::Js) => self.js_runtime.metrics(resource),
            Some(ResourceRuntimeKind::Wasm) => self.wasm_runtime.metrics(resource),
            _ => self.runtime.metrics(resource),
        }
    }

    /// Scans `resources_dir` for valid `resource.toml` directories.
    pub fn refresh(&mut self) -> (usize, Vec<(String, ResourceError)>) {
        self.catalog.refresh()
    }

    /// Starts `name` and any missing dependencies in topological order.
    pub fn start(&mut self, name: &str) -> Result<Vec<String>, ScriptError> {
        if !self.catalog.discovered().contains_key(name) {
            let _ = self.catalog.refresh();
        }
        let bundles = self.catalog.start_with_deps(name)?;
        let mut started_names = Vec::with_capacity(bundles.len());
        for bundle in bundles {
            let rname = bundle.name().to_owned();
            if let Err(err) = self.verify_bundle_signature(&bundle.root_dir, &rname) {
                self.catalog.stop(&rname);
                return Err(err);
            }
            self.host.register_resource_capabilities(
                &rname,
                bundle.manifest.resource.api_version,
                bundle.manifest.capabilities,
            );
            if let Err(err) = self.load_into_runtime(&bundle) {
                let _ = self.host.dispose_resource(&rname);
                self.catalog.stop(&rname);
                return Err(err);
            }
            let _ = self.dispatch_event_all(&ScriptEvent {
                name: "onResourceStart".to_owned(),
                source: None,
                args: vec![ScriptValue::Str(rname.clone())],
            });
            started_names.push(rname);
        }
        Ok(started_names)
    }

    /// Ensures `name` is running (idempotent if already running; starts with deps if stopped).
    pub fn ensure(&mut self, name: &str) -> Result<Vec<String>, ScriptError> {
        if self.catalog.is_running(name) {
            return Ok(Vec::new());
        }
        self.start(name)
    }

    /// Stops a running resource, unloads its isolated Lua 5.4 VM, and deterministically disposes all handles.
    pub fn stop(&mut self, name: &str) -> Result<bool, ScriptError> {
        if !self.catalog.is_running(name) {
            return Ok(false);
        }
        let _ = self.dispatch_event_all(&ScriptEvent {
            name: "onResourceStop".to_owned(),
            source: None,
            args: vec![ScriptValue::Str(name.to_owned())],
        });
        self.unload_from_runtime(name);
        self.catalog.stop(name);
        Ok(true)
    }

    /// Hot-reloads `name` from disk, computes the BLAKE3 [`ManifestDiff`], restarts its Lua VM,
    /// and returns the diff so the server can notify connected clients without disconnecting them!
    pub fn restart(&mut self, name: &str) -> Result<ManifestDiff, ScriptError> {
        if !self.catalog.discovered().contains_key(name) && !self.catalog.is_running(name) {
            let _ = self.catalog.refresh();
        }
        if self.catalog.is_running(name) {
            let _ = self.dispatch_event_all(&ScriptEvent {
                name: "onResourceStop".to_owned(),
                source: None,
                args: vec![ScriptValue::Str(name.to_owned())],
            });
            self.unload_from_runtime(name);
        }
        let (bundle, diff) = self.catalog.reload_resource(name)?;
        self.host.register_resource_capabilities(
            name,
            bundle.manifest.resource.api_version,
            bundle.manifest.capabilities,
        );
        if let Err(err) = self.load_into_runtime(&bundle) {
            let _ = self.host.dispose_resource(name);
            self.catalog.stop(name);
            return Err(err);
        }
        let _ = self.dispatch_event_all(&ScriptEvent {
            name: "onResourceStart".to_owned(),
            source: None,
            args: vec![ScriptValue::Str(name.to_owned())],
        });
        Ok(diff)
    }

    /// Refreshes the read-only host snapshot (player coords, routing buckets, State Bags, ShopZones) for Lua VMs.
    pub fn sync_snapshot(
        &self,
        players: BTreeMap<PlayerId, [f32; 3]>,
        routing_buckets: BTreeMap<PlayerId, u32>,
        state_bags: &StateBagStore,
        shop_zones: Vec<ShopZone>,
    ) {
        let player_map: HashMap<PlayerId, [f32; 3]> =
            players.iter().map(|(&id, &p)| (id, p)).collect();
        let bucket_map: HashMap<PlayerId, u32> =
            routing_buckets.iter().map(|(&id, &b)| (id, b)).collect();
        self.host.set_player_snapshot(players);
        self.host.set_player_routing_buckets(routing_buckets);
        self.host.set_shop_zones(shop_zones);
        self.host.sync_state_bags_from(state_bags);

        // Sync ALL State Bags (including `replicated == false` server-private bags) so server Lua VMs
        // never lose private state on tick refresh (`P1-02`).
        let bag_entries: Vec<(BagTarget, String, BagValue)> = state_bags
            .all_entries_snapshot()
            .into_iter()
            .map(|d| (d.target, d.key, d.value))
            .collect();
        self.runtime.sync_host_cache(player_map, bag_entries);
        self.runtime.sync_routing_buckets(bucket_map);
    }

    /// Synchronizes the monotonic next entity ID hint into the scripting host so `SpawnServerVehicle`
    /// allocates collision-free `NetEntityId`s synchronously.
    pub fn sync_next_entity_id(&self, next_id: u32) {
        self.host.set_next_entity_id_hint(next_id);
    }

    /// Synchronizes connected players' verified Ed25519 `cta:<hex>` identities into server Lua VMs
    /// for `GetPlayerIdentifier(playerId)` (`SEC-05`).
    pub fn sync_player_identities(&self, identities: BTreeMap<PlayerId, String>) {
        let id_map: HashMap<PlayerId, String> = identities
            .iter()
            .map(|(&pid, id)| (pid, id.clone()))
            .collect();
        self.host.set_player_identifiers(identities);
        self.runtime.sync_player_identifiers(id_map);
    }

    /// Synchronizes connected players' verified federated identity tokens (`discord:...`, `steam:...`,
    /// `github:...`, `sso:...`) into server Lua VMs for `GetPlayerIdentifiers(playerId)`.
    pub fn sync_player_federated_identities(&self, federated: BTreeMap<PlayerId, Vec<String>>) {
        let fed_map: HashMap<PlayerId, Vec<String>> = federated
            .iter()
            .map(|(&pid, toks)| (pid, toks.clone()))
            .collect();
        self.host.set_player_federated_identities(federated);
        self.runtime.sync_player_federated_identities(fed_map);
    }

    /// Dispatches a Lua command registered via `RegisterCommand`, enforcing `restricted = true`
    /// against `(source == PlayerId::SERVER || is_admin)` (`SEC-07`).
    pub fn dispatch_command_checked(
        &mut self,
        source: PlayerId,
        is_admin: bool,
        command: &str,
        args: &[String],
        raw: &str,
    ) -> Result<bool, ScriptError> {
        if self.catalog.running().is_empty() {
            return Ok(false);
        }
        self.runtime
            .dispatch_command_checked(source, is_admin, command, args, raw, &self.host)
    }

    /// Dispatches a client->server NetEvent to all loaded Lua VMs listening via `RegisterNetEvent`.
    pub fn dispatch_client_net_event(
        &mut self,
        sender_id: PlayerId,
        name: &str,
        payload: &[u8],
    ) -> Result<(), ScriptError> {
        let args = match decode_script_args(payload) {
            Ok(decoded) => decoded,
            Err(_) => {
                if payload.is_empty() {
                    Vec::new()
                } else if let Ok(s) = std::str::from_utf8(payload) {
                    vec![ScriptValue::Str(s.to_owned())]
                } else {
                    vec![ScriptValue::Bytes(payload.to_vec())]
                }
            }
        };
        self.dispatch_event_all(&ScriptEvent {
            name: name.to_owned(),
            source: Some(sender_id),
            args,
        })
    }

    /// Dispatches a server-side hook event (such as `OnSuspiciousAction`, `OnEntityCreating`,
    /// `OnWeaponDamage`, or `playerConnecting`) and returns `true` if any Lua handler called
    /// `CancelEvent()`. Fast-paths cleanly with zero allocations if no resources are running.
    pub fn dispatch_server_hook(
        &mut self,
        name: &str,
        source: Option<PlayerId>,
        args: Vec<ScriptValue>,
    ) -> Result<bool, ScriptError> {
        if self.catalog.running().is_empty() {
            return Ok(false);
        }
        self.runtime.dispatch_event_cancellable(
            &ScriptEvent {
                name: name.to_owned(),
                source,
                args,
            },
            &self.host,
        )
    }

    /// Ticks all running Lua resources (with watchdog isolation & bounded incremental GC).
    pub fn tick(&mut self, dt_ms: u32) -> Result<(), ScriptError> {
        if self.catalog.running().is_empty() {
            return Ok(());
        }
        self.runtime.tick(dt_ms, &self.host)
    }

    /// Calls an exported Lua, JS, or WASM function directly (enabling cross-language calls).
    pub fn call_export(
        &mut self,
        resource: &str,
        export: &str,
        args: Vec<ScriptValue>,
    ) -> Result<ScriptValue, ScriptError> {
        let kind = self
            .resource_runtimes
            .get(resource)
            .copied()
            .unwrap_or(ResourceRuntimeKind::Lua);
        match kind {
            ResourceRuntimeKind::Lua => self.runtime.call_export(resource, export, args, &self.host),
            ResourceRuntimeKind::Js => {
                let lua_rt = &mut self.runtime;
                let wasm_rt = &mut self.wasm_runtime;
                let host = &self.host;
                let runtimes = &self.resource_runtimes;
                let mut bridge = |target_res: &str, export_name: &str, cb_args: Vec<ScriptValue>| {
                    match runtimes.get(target_res).copied().unwrap_or(ResourceRuntimeKind::Lua) {
                        ResourceRuntimeKind::Lua => {
                            lua_rt.call_export(target_res, export_name, cb_args, host)
                        }
                        ResourceRuntimeKind::Wasm => {
                            wasm_rt.call_export(target_res, export_name, cb_args, host)
                        }
                        ResourceRuntimeKind::Js => Err(ScriptError::ExportNotFound {
                            resource: target_res.to_owned(),
                            export: export_name.to_owned(),
                        }),
                    }
                };
                self.js_runtime
                    .call_export_with_bridge(resource, export, args, host, Some(&mut bridge))
            }
            ResourceRuntimeKind::Wasm => {
                let lua_rt = &mut self.runtime;
                let js_rt = &mut self.js_runtime;
                let host = &self.host;
                let runtimes = &self.resource_runtimes;
                let mut bridge = |target_res: &str, export_name: &str, cb_args: Vec<ScriptValue>| {
                    match runtimes.get(target_res).copied().unwrap_or(ResourceRuntimeKind::Lua) {
                        ResourceRuntimeKind::Lua => {
                            lua_rt.call_export(target_res, export_name, cb_args, host)
                        }
                        ResourceRuntimeKind::Js => {
                            js_rt.call_export(target_res, export_name, cb_args, host)
                        }
                        ResourceRuntimeKind::Wasm => Err(ScriptError::ExportNotFound {
                            resource: target_res.to_owned(),
                            export: export_name.to_owned(),
                        }),
                    }
                };
                self.wasm_runtime
                    .call_export_with_bridge(resource, export, args, host, Some(&mut bridge))
            }
        }
    }

    /// Drains queued script logs, outbound events, and coalesced dirty State Bag writes.
    pub fn drain_flush(&mut self) -> ScriptFlush {
        let logs = self.host.drain_logs();
        let mut outbound_events = self.host.drain_outbound_events();
        // Dispatch queued Local events across all loaded runtimes (up to 4 bounded hops so
        // cross-language event chains like WASM -> JS -> Lua complete deterministically without cycles).
        let mut remaining_outbound = Vec::new();
        for _hop in 0..4 {
            let mut local_hop = Vec::new();
            for ev in outbound_events.drain(..) {
                if let OutboundEvent::Local { name, args, .. } = ev {
                    local_hop.push((name, args));
                } else {
                    remaining_outbound.push(ev);
                }
            }
            if local_hop.is_empty() {
                break;
            }
            for (name, args) in local_hop {
                let _ = self.dispatch_event_all(&ScriptEvent {
                    name,
                    source: None,
                    args,
                });
            }
            outbound_events = self.host.drain_outbound_events();
        }
        remaining_outbound.extend(
            outbound_events
                .into_iter()
                .filter(|e| !matches!(e, OutboundEvent::Local { .. })),
        );
        let dirty_state_bags = self.host.drain_dirty_state_bags();
        let routing_bucket_ops = self.host.drain_routing_bucket_ops();
        let world_ops = self.host.drain_world_ops();
        let deferral_actions = self.host.drain_deferral_actions();
        let replicated_convars: Vec<(String, String)> = self
            .host
            .convars_snapshot()
            .into_iter()
            .filter_map(|(k, v, rep)| rep.then_some((k, v)))
            .collect();
        let mut all_logs = logs;
        all_logs.extend(self.host.drain_logs());
        ScriptFlush {
            outbound_events: remaining_outbound,
            dirty_state_bags,
            routing_bucket_ops,
            world_ops,
            deferral_actions,
            replicated_convars,
            logs: all_logs,
        }
    }
}
