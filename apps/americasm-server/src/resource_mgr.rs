//! Server-side resource lifecycle & sandboxed Lua 5.4 script manager.
//!
//! Coordinates [`ResourceCatalog`] (`start`/`stop`/`restart`/`ensure`/`refresh`),
//! [`LuaScriptRuntime`], hot-reload BLAKE3 diffs, and tick-boundary flushing of
//! outbound script NetEvents and coalesced State Bag writes.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use americasm_proto::{
    AsiReleaseSignature, BagTarget, BagValue, PlayerId, PlayerIdentity, ShopZone, StateBagStore,
    decode_ed25519_pubkey_hex, sign_asi_bytes, verify_asi_bytes,
};
use americasm_resources::{
    ManifestDiff, ResourceBundle, ResourceCatalog, ResourceError, Semver, parse_resource_toml,
};
use americasm_script_js::{JsSandboxConfig, JsScriptRuntime};
use americasm_script_lua::LuaScriptRuntime;
use americasm_script_lua::sandbox::LuaSandboxConfig;
use americasm_script_wasm::{WasmSandboxConfig, WasmScriptRuntime};
use americasm_scripting::{
    AceEngine, CapabilityPolicy, DbBridge, DeferralAction, EconomyBridge, HttpBridge,
    InMemoryHostApi, OutboundEvent, ResourceMetrics, RoutingBucketOp, ScriptError, ScriptEvent,
    ScriptHostApi, ScriptRuntime, ScriptSide, ScriptValue, ServerWorldOp, decode_script_args,
    resource_db_table_prefix,
};

pub use americasm_resources::bundle_tree::compute_bundle_tree_manifest_bytes;
use americasm_resources::bundle_tree::{collect_bundle_tree_hashes, encode_bundle_tree_entries};

/// Signs the full resource bundle tree in `root_dir` and writes `resource.toml.sig.json`.
#[cfg_attr(not(test), allow(dead_code))]
pub fn sign_resource_bundle(
    root_dir: &Path,
    version: &str,
    signer: &PlayerIdentity,
) -> Result<AsiReleaseSignature, String> {
    let tree_bytes = compute_bundle_tree_manifest_bytes(root_dir)
        .map_err(|e| format!("bundle hash failed: {e}"))?;
    let sig = sign_asi_bytes(&tree_bytes, "resource.toml", version, signer)
        .map_err(|e| format!("bundle sign failed: {e}"))?;
    let sidecar_path = root_dir.join("resource.toml.sig.json");
    sig.save_json(&sidecar_path)
        .map_err(|e| format!("failed to write sidecar: {e}"))?;
    Ok(sig)
}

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
            in_resource_section = line[1..line.len() - 1]
                .trim()
                .eq_ignore_ascii_case("resource");
            continue;
        }
        if in_resource_section
            && let Some((k, v)) = line.split_once('=')
            && k.trim().eq_ignore_ascii_case("runtime")
        {
            let cleaned = v
                .trim()
                .trim_matches('"')
                .trim_matches('\'')
                .to_ascii_lowercase();
            return match cleaned.as_str() {
                "" | "lua" => Ok(ResourceRuntimeKind::Lua),
                "js" | "javascript" => Ok(ResourceRuntimeKind::Js),
                "wasm" | "webassembly" => Ok(ResourceRuntimeKind::Wasm),
                other => Err(ScriptError::Runtime {
                    resource: bundle.name().to_owned(),
                    message: format!(
                        "unsupported resource runtime '{other}' (expected lua, js, or wasm)"
                    ),
                }),
            };
        }
    }
    Ok(ResourceRuntimeKind::Lua)
}

/// Name a Lua export sees as `GetInvokingResource()` for a cross-runtime call: the calling
/// JS/WASM resource, or the runtime tag (`@js` / `@wasm`) if the runtime did not name one.
fn bridge_invoker<'a>(caller: &'a str, runtime_tag: &'a str) -> &'a str {
    if caller.is_empty() {
        runtime_tag
    } else {
        caller
    }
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
    /// Highest signed version started per resource (audit sig-03 rollback floor).
    signed_version_floor: BTreeMap<String, Semver>,
    /// Where the floor is persisted; `None` keeps it in memory only.
    signed_version_floor_path: Option<PathBuf>,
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
            signed_version_floor: BTreeMap::new(),
            signed_version_floor_path: None,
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
            let mut bridge =
                |caller: &str, target_res: &str, export_name: &str, args: Vec<ScriptValue>| {
                    match runtimes
                        .get(target_res)
                        .copied()
                        .unwrap_or(ResourceRuntimeKind::Lua)
                    {
                        ResourceRuntimeKind::Lua => lua_rt.call_export_from(
                            Some(bridge_invoker(caller, "@js")),
                            target_res,
                            export_name,
                            args,
                            host,
                        ),
                        ResourceRuntimeKind::Wasm => {
                            wasm_rt.call_export(target_res, export_name, args, host)
                        }
                        ResourceRuntimeKind::Js => Err(ScriptError::ExportNotFound {
                            resource: target_res.to_owned(),
                            export: export_name.to_owned(),
                        }),
                    }
                };
            if let Err(e) = self
                .js_runtime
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
            let mut bridge =
                |caller: &str, target_res: &str, export_name: &str, args: Vec<ScriptValue>| {
                    match runtimes
                        .get(target_res)
                        .copied()
                        .unwrap_or(ResourceRuntimeKind::Lua)
                    {
                        ResourceRuntimeKind::Lua => lua_rt.call_export_from(
                            Some(bridge_invoker(caller, "@wasm")),
                            target_res,
                            export_name,
                            args,
                            host,
                        ),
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

    fn load_into_runtime(
        &mut self,
        bundle: &ResourceBundle,
    ) -> Result<ResourceRuntimeKind, ScriptError> {
        let kind = detect_resource_runtime(bundle)?;
        match kind {
            ResourceRuntimeKind::Lua => self.runtime.load_resource(bundle, &self.host)?,
            ResourceRuntimeKind::Js => {
                let lua_rt = &mut self.runtime;
                let wasm_rt = &mut self.wasm_runtime;
                let host = &self.host;
                let runtimes = &self.resource_runtimes;
                let mut bridge =
                    |caller: &str, target_res: &str, export_name: &str, args: Vec<ScriptValue>| {
                        match runtimes
                            .get(target_res)
                            .copied()
                            .unwrap_or(ResourceRuntimeKind::Lua)
                        {
                            ResourceRuntimeKind::Lua => lua_rt.call_export_from(
                                Some(bridge_invoker(caller, "@js")),
                                target_res,
                                export_name,
                                args,
                                host,
                            ),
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
        self.resource_runtimes
            .insert(bundle.name().to_owned(), kind);
        Ok(kind)
    }

    fn unload_from_runtime(&mut self, name: &str) {
        let kind = self
            .resource_runtimes
            .remove(name)
            .unwrap_or(ResourceRuntimeKind::Lua);
        match kind {
            ResourceRuntimeKind::Lua => {
                if self
                    .runtime
                    .unload_resource_with_host(name, &self.host)
                    .is_err()
                {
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

    /// Verifies a resource bundle's full canonical BLAKE3 file tree (`resource.toml` plus every
    /// script, NUI, and stream file in `root_dir`) against its detached Ed25519
    /// `resource.toml.sig.json` sidecar when `require_signed_resources` is enabled.
    fn verify_bundle_signature(
        &self,
        bundle: &ResourceBundle,
        name: &str,
    ) -> Result<(), ScriptError> {
        if !self.require_signed_resources {
            return Ok(());
        }
        let fail = |message: String| ScriptError::Runtime {
            resource: name.to_owned(),
            message,
        };
        if self.trusted_signing_pubkeys.is_empty() {
            return Err(fail(
                "require_signed_resources=true but no valid resource_signing_pubkeys configured"
                    .to_owned(),
            ));
        }
        let root_dir = bundle.root_dir.as_path();
        let sidecar_path = root_dir.join("resource.toml.sig.json");
        let sig = AsiReleaseSignature::load_json(&sidecar_path)
            .map_err(|e| fail(format!("failed to load resource.toml.sig.json: {e}")))?;
        let mut entries = BTreeMap::new();
        collect_bundle_tree_hashes(root_dir, root_dir, &mut entries).map_err(|e| {
            fail(format!(
                "failed to compute resource bundle tree digest: {e}"
            ))
        })?;
        let tree_bytes = encode_bundle_tree_entries(&entries).map_err(|e| {
            fail(format!(
                "failed to compute resource bundle tree digest: {e}"
            ))
        })?;
        let mut last_err = String::new();
        let mut verified = false;
        for pk in &self.trusted_signing_pubkeys {
            match verify_asi_bytes(&tree_bytes, "resource.toml", None, &sig, pk) {
                Ok(()) => {
                    verified = true;
                    break;
                }
                Err(e) => last_err = e.to_string(),
            }
        }
        if !verified {
            return Err(fail(format!(
                "failed Ed25519 bundle tree .sig.json verification: {last_err}"
            )));
        }
        // Audit sig-02: the manifest that gets registered and the files that get executed must be
        // the ones just verified, not the copy parsed at refresh time.
        let manifest_bytes = std::fs::read(root_dir.join("resource.toml"))
            .map_err(|e| fail(format!("failed to read resource.toml: {e}")))?;
        let manifest_in_tree =
            entries.get("resource.toml") == Some(blake3::hash(&manifest_bytes).as_bytes());
        let signed_manifest = std::str::from_utf8(&manifest_bytes)
            .ok()
            .and_then(|text| parse_resource_toml(text).ok());
        if !manifest_in_tree || signed_manifest.as_ref() != Some(&bundle.manifest) {
            return Err(fail(
                "resource.toml changed after it was loaded and no longer matches the signed bundle; run refresh and start it again"
                    .to_owned(),
            ));
        }
        for (rel, file) in &bundle.files {
            let signed_hex = entries
                .get(rel)
                .map(|digest| blake3::Hash::from(*digest).to_hex());
            if signed_hex.as_ref().map(|h| h.as_str()) != Some(file.blake3_hex.as_str()) {
                return Err(fail(format!(
                    "'{rel}' changed after it was indexed and no longer matches the signed bundle; run refresh and start it again"
                )));
            }
        }
        Ok(())
    }

    /// Refuses `name` when another installed resource maps to the same `res_<clean>__` DB
    /// namespace (audit db-01). Every discovered resource counts, running or not, so a
    /// colliding resource cannot claim the namespace while its owner is stopped.
    fn check_db_namespace_unique(&self, name: &str) -> Result<(), ScriptError> {
        let prefix = resource_db_table_prefix(name);
        if let Some(other) = self
            .catalog
            .discovered()
            .keys()
            .find(|k| k.as_str() != name && resource_db_table_prefix(k) == prefix)
        {
            return Err(ScriptError::PermissionDenied(format!(
                "resource '{name}' shares DB table namespace '{prefix}' with installed resource '{other}'; rename or remove one of them"
            )));
        }
        Ok(())
    }

    /// Loads and persists the per-resource signed-version floor in `path` (one `name version`
    /// line per resource) so a rollback to an older signed bundle is refused across restarts.
    /// `path` must be outside `resources_dir`.
    pub fn set_signed_version_floor_file(&mut self, path: PathBuf) {
        if let Ok(text) = std::fs::read_to_string(&path) {
            for line in text.lines() {
                if let Some((res, ver)) = line.trim().split_once(' ')
                    && let Ok(v) = Semver::parse(ver.trim())
                {
                    self.signed_version_floor.insert(res.to_owned(), v);
                }
            }
        }
        self.signed_version_floor_path = Some(path);
    }

    /// Refuses a signed bundle older than the highest version already started under signing,
    /// then raises the floor (audit sig-03).
    fn check_and_raise_version_floor(
        &mut self,
        name: &str,
        version: &str,
    ) -> Result<(), ScriptError> {
        if !self.require_signed_resources {
            return Ok(());
        }
        let Ok(v) = Semver::parse(version) else {
            return Ok(());
        };
        if let Some(floor) = self.signed_version_floor.get(name)
            && v < *floor
        {
            return Err(ScriptError::Runtime {
                resource: name.to_owned(),
                message: format!(
                    "signed bundle version {version} is older than the last started version {floor}; rollback refused"
                ),
            });
        }
        if self.signed_version_floor.get(name) != Some(&v) {
            self.signed_version_floor.insert(name.to_owned(), v);
            if let Some(path) = &self.signed_version_floor_path {
                let text: String = self
                    .signed_version_floor
                    .iter()
                    .map(|(res, ver)| format!("{res} {ver}\n"))
                    .collect();
                let _ = std::fs::write(path, text);
            }
        }
        Ok(())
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

    /// Attaches (or clears) a persistent per-resource [`americasm_scripting::KvpBridge`] (SQLite WAL).
    pub fn set_kvp_bridge(&self, bridge: Option<Arc<dyn americasm_scripting::KvpBridge>>) {
        self.host.set_kvp_bridge(bridge.clone());
        self.runtime.set_kvp_bridge(bridge);
    }

    /// Seeds or updates a ConVar in the shared host [`americasm_scripting::ConVarStore`].
    pub fn set_convar(&self, name: &str, value: &str, replicated: bool) -> Result<(), ScriptError> {
        self.host.set_convar("server", name, value, replicated)
    }

    /// Seeds or updates a ConVar with an explicit [`americasm_scripting::ConVarScope`].
    pub fn set_convar_scoped(
        &self,
        name: &str,
        value: &str,
        scope: americasm_scripting::ConVarScope,
    ) -> Result<(), ScriptError> {
        self.host.set_convar_scoped("server", name, value, scope)
    }

    /// Reads a ConVar string value from the shared host [`americasm_scripting::ConVarStore`].
    pub fn get_convar(&self, name: &str) -> Option<String> {
        self.host.get_convar(name)
    }

    /// Returns a snapshot of all `(key, value, replicated)` ConVars.
    pub fn convars_snapshot(&self) -> Vec<(String, String, bool)> {
        self.host.convars_snapshot()
    }

    /// Returns a snapshot of all `(key, value, scope)` ConVars.
    pub fn convars_scoped_snapshot(
        &self,
    ) -> Vec<(String, String, americasm_scripting::ConVarScope)> {
        self.host.convars_scoped_snapshot()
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

    /// Dispatches the server-originated `playerJoining(src, name)` event to all running server
    /// VMs once a player has fully joined. Like `playerDropped` it uses `source: None`, so clients
    /// cannot spoof it; the Lua host still sets the `source` global to the player for FiveM-style
    /// handlers.
    pub fn dispatch_player_joining(&mut self, player_id: PlayerId, name: &str) {
        if self.catalog.running().is_empty() {
            return;
        }
        let _ = self.dispatch_event_all(&ScriptEvent {
            name: "playerJoining".to_owned(),
            source: None,
            args: vec![
                ScriptValue::Int(i64::from(player_id.raw())),
                ScriptValue::Str(name.to_owned()),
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
            if let Err(err) = self.check_db_namespace_unique(&rname) {
                self.catalog.stop(&rname);
                return Err(err);
            }
            if let Err(err) = self.verify_bundle_signature(&bundle, &rname) {
                self.catalog.stop(&rname);
                return Err(err);
            }
            if let Err(err) =
                self.check_and_raise_version_floor(&rname, &bundle.manifest.resource.version)
            {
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
        if let Err(err) = self.check_db_namespace_unique(name) {
            self.catalog.stop(name);
            return Err(err);
        }
        // Same gate as `start()`: a hot-reload must not load tampered or never-signed code.
        if let Err(err) = self.verify_bundle_signature(&bundle, name) {
            self.catalog.stop(name);
            return Err(err);
        }
        if let Err(err) =
            self.check_and_raise_version_floor(name, &bundle.manifest.resource.version)
        {
            self.catalog.stop(name);
            return Err(err);
        }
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

    /// Synchronizes each connected player's server-authoritative health for `GetPlayerHealth(id)`.
    pub fn sync_player_healths(&self, healths: HashMap<PlayerId, f32>) {
        self.runtime.sync_player_healths(healths);
    }

    /// Synchronizes entity owners (net ID -> player) for script `NetworkGetEntityOwner`.
    pub fn sync_entity_owners(&self, owners: HashMap<u32, PlayerId>) {
        self.runtime.sync_entity_owners(owners);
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
    /// `OnWeaponDamage`, or `playerConnecting`) to running Lua and JS resources and returns `true`
    /// if any Lua handler called `CancelEvent()`. Fast-paths cleanly with zero allocations if no
    /// resources are running.
    pub fn dispatch_server_hook(
        &mut self,
        name: &str,
        source: Option<PlayerId>,
        args: Vec<ScriptValue>,
    ) -> Result<bool, ScriptError> {
        if self.catalog.running().is_empty() {
            return Ok(false);
        }
        let ev = ScriptEvent {
            name: name.to_owned(),
            source,
            args,
        };
        let cancelled = self.runtime.dispatch_event_cancellable(&ev, &self.host)?;
        if self
            .resource_runtimes
            .values()
            .any(|&k| k == ResourceRuntimeKind::Js)
        {
            let _ = self.js_runtime.dispatch_event(&ev, &self.host);
        }
        Ok(cancelled)
    }

    /// Returns `true` if any running Lua or JS resource handles the server hook `name`, so hot
    /// paths can skip building and dispatching hooks nobody listens to.
    pub fn has_server_hook_handler(&self, name: &str) -> bool {
        if self.catalog.running().is_empty() {
            return false;
        }
        self.runtime.has_event_handler(name)
            || (self
                .resource_runtimes
                .values()
                .any(|&k| k == ResourceRuntimeKind::Js)
                && self.js_runtime.has_event_handler(name))
    }

    /// Returns all `ServerInfo` (`sets` / `SetConvarServerInfo` / `SetGameType` / `SetMapName`)
    /// ConVars sorted by key.
    pub fn server_info_convars(&self) -> Vec<(String, String)> {
        self.host
            .convars_scoped_snapshot()
            .into_iter()
            .filter_map(|(k, v, scope)| {
                (scope == americasm_scripting::ConVarScope::ServerInfo).then_some((k, v))
            })
            .collect()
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
            ResourceRuntimeKind::Lua => {
                self.runtime.call_export(resource, export, args, &self.host)
            }
            ResourceRuntimeKind::Js => {
                let lua_rt = &mut self.runtime;
                let wasm_rt = &mut self.wasm_runtime;
                let host = &self.host;
                let runtimes = &self.resource_runtimes;
                let mut bridge = |caller: &str,
                                  target_res: &str,
                                  export_name: &str,
                                  cb_args: Vec<ScriptValue>| {
                    match runtimes
                        .get(target_res)
                        .copied()
                        .unwrap_or(ResourceRuntimeKind::Lua)
                    {
                        ResourceRuntimeKind::Lua => lua_rt.call_export_from(
                            Some(bridge_invoker(caller, "@js")),
                            target_res,
                            export_name,
                            cb_args,
                            host,
                        ),
                        ResourceRuntimeKind::Wasm => {
                            wasm_rt.call_export(target_res, export_name, cb_args, host)
                        }
                        ResourceRuntimeKind::Js => Err(ScriptError::ExportNotFound {
                            resource: target_res.to_owned(),
                            export: export_name.to_owned(),
                        }),
                    }
                };
                self.js_runtime.call_export_with_bridge(
                    resource,
                    export,
                    args,
                    host,
                    Some(&mut bridge),
                )
            }
            ResourceRuntimeKind::Wasm => {
                let lua_rt = &mut self.runtime;
                let js_rt = &mut self.js_runtime;
                let host = &self.host;
                let runtimes = &self.resource_runtimes;
                let mut bridge = |caller: &str,
                                  target_res: &str,
                                  export_name: &str,
                                  cb_args: Vec<ScriptValue>| {
                    match runtimes
                        .get(target_res)
                        .copied()
                        .unwrap_or(ResourceRuntimeKind::Lua)
                    {
                        ResourceRuntimeKind::Lua => lua_rt.call_export_from(
                            Some(bridge_invoker(caller, "@wasm")),
                            target_res,
                            export_name,
                            cb_args,
                            host,
                        ),
                        ResourceRuntimeKind::Js => {
                            js_rt.call_export(target_res, export_name, cb_args, host)
                        }
                        ResourceRuntimeKind::Wasm => Err(ScriptError::ExportNotFound {
                            resource: target_res.to_owned(),
                            export: export_name.to_owned(),
                        }),
                    }
                };
                self.wasm_runtime.call_export_with_bridge(
                    resource,
                    export,
                    args,
                    host,
                    Some(&mut bridge),
                )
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

#[cfg(test)]
mod tests {
    use super::*;
    use americasm_proto::{encode_ed25519_pubkey_hex, sign_asi_file};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_bundle_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "americasm_res_sig_{tag}_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let res = dir.join("signed_demo");
        std::fs::create_dir_all(res.join("server")).unwrap();
        std::fs::write(
            res.join("resource.toml"),
            "[resource]\nname = \"signed_demo\"\nversion = \"1.0.0\"\n[scripts]\nserver = [\"server/main.lua\"]\n",
        )
        .unwrap();
        std::fs::write(res.join("server/main.lua"), "print('legit')\n").unwrap();
        dir
    }

    #[test]
    fn signed_resource_verification_rejects_script_tampering_and_manifest_only_sigs() {
        let root = make_temp_bundle_root("tamper");
        let res_dir = root.join("signed_demo");
        let signer = PlayerIdentity::generate().unwrap();
        let pubkey_hex = encode_ed25519_pubkey_hex(&signer.verifying_key_bytes());

        // 1. Valid full-tree bundle signature loads cleanly.
        sign_resource_bundle(&res_dir, "1.0.0", &signer).unwrap();
        let mut mgr = ResourceManager::new(&root, LuaSandboxConfig::default());
        mgr.set_signed_resource_policy(true, std::slice::from_ref(&pubkey_hex));
        let _ = mgr.refresh();
        let started = mgr
            .start("signed_demo")
            .expect("valid signed bundle must start");
        assert_eq!(started, vec!["signed_demo".to_owned()]);

        // 2. Tamper with server/main.lua while keeping resource.toml + resource.toml.sig.json intact -> REJECTED!
        std::fs::write(res_dir.join("server/main.lua"), "print('pwned')\n").unwrap();
        let mut mgr2 = ResourceManager::new(&root, LuaSandboxConfig::default());
        mgr2.set_signed_resource_policy(true, std::slice::from_ref(&pubkey_hex));
        let _ = mgr2.refresh();
        let err2 = mgr2
            .start("signed_demo")
            .expect_err("tampered script must be rejected");
        assert!(
            err2.to_string().contains(".sig.json") || err2.to_string().contains("verification"),
            "expected signature verification error, got {err2}"
        );

        // 3. Old bypass: signing only resource.toml directly (not the bundle tree) -> REJECTED!
        let manifest_only =
            sign_asi_file(&res_dir.join("resource.toml"), "1.0.0", &signer).unwrap();
        manifest_only
            .save_json(&res_dir.join("resource.toml.sig.json"))
            .unwrap();
        let mut mgr3 = ResourceManager::new(&root, LuaSandboxConfig::default());
        mgr3.set_signed_resource_policy(true, std::slice::from_ref(&pubkey_hex));
        let _ = mgr3.refresh();
        let err3 = mgr3
            .start("signed_demo")
            .expect_err("manifest-only signature must not bypass tree digest");
        assert!(
            err3.to_string().contains(".sig.json") || err3.to_string().contains("verification"),
            "expected signature verification error, got {err3}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn restart_enforces_bundle_signature_like_start() {
        let root = make_temp_bundle_root("restart");
        let res_dir = root.join("signed_demo");
        let signer = PlayerIdentity::generate().unwrap();
        let pubkey_hex = encode_ed25519_pubkey_hex(&signer.verifying_key_bytes());
        sign_resource_bundle(&res_dir, "1.0.0", &signer).unwrap();
        let mut mgr = ResourceManager::new(&root, LuaSandboxConfig::default());
        mgr.set_signed_resource_policy(true, std::slice::from_ref(&pubkey_hex));
        let _ = mgr.refresh();
        mgr.start("signed_demo")
            .expect("valid signed bundle must start");
        mgr.restart("signed_demo")
            .expect("untouched signed bundle must restart");

        // Tampered script + restart (audit sig-01) must be refused and leave it stopped.
        std::fs::write(res_dir.join("server/main.lua"), "print('pwned')\n").unwrap();
        let err = mgr
            .restart("signed_demo")
            .expect_err("tampered bundle must not hot-reload");
        assert!(err.to_string().contains("verification"), "got {err}");
        assert!(!mgr.catalog().is_running("signed_demo"));

        // A never-started unsigned resource must not load through restart either.
        let evil = root.join("evil");
        std::fs::create_dir_all(evil.join("server")).unwrap();
        std::fs::write(
            evil.join("resource.toml"),
            "[resource]\nname = \"evil\"\nversion = \"1.0.0\"\n[scripts]\nserver = [\"server/main.lua\"]\n",
        )
        .unwrap();
        std::fs::write(evil.join("server/main.lua"), "print('evil')\n").unwrap();
        assert!(mgr.restart("evil").is_err());
        assert!(!mgr.catalog().is_running("evil"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn signed_start_refuses_manifest_or_script_swapped_after_refresh() {
        let root = make_temp_bundle_root("toctou");
        let res_dir = root.join("signed_demo");
        let signer = PlayerIdentity::generate().unwrap();
        let pubkey_hex = encode_ed25519_pubkey_hex(&signer.verifying_key_bytes());
        sign_resource_bundle(&res_dir, "1.0.0", &signer).unwrap();
        let signed_manifest = std::fs::read(res_dir.join("resource.toml")).unwrap();

        // 1. A different manifest is on disk at refresh time; the signed one is restored before
        //    start. The refresh-time manifest must not be registered.
        std::fs::write(
            res_dir.join("resource.toml"),
            "[resource]\nname = \"signed_demo\"\nversion = \"1.0.1\"\n[scripts]\nserver = [\"server/main.lua\"]\n",
        )
        .unwrap();
        let mut mgr = ResourceManager::new(&root, LuaSandboxConfig::default());
        mgr.set_signed_resource_policy(true, std::slice::from_ref(&pubkey_hex));
        let _ = mgr.refresh();
        std::fs::write(res_dir.join("resource.toml"), &signed_manifest).unwrap();
        let err = mgr
            .start("signed_demo")
            .expect_err("manifest parsed before verification must not be registered");
        assert!(err.to_string().contains("signed"), "got {err}");
        assert!(!mgr.catalog().is_running("signed_demo"));

        // 2. Script bytes that differ from the indexed digest are never executed.
        let mut mgr2 = ResourceManager::new(&root, LuaSandboxConfig::default());
        let _ = mgr2.refresh();
        std::fs::write(res_dir.join("server/main.lua"), "print('swapped')\n").unwrap();
        assert!(mgr2.start("signed_demo").is_err());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn signed_bundle_rollback_to_older_version_is_refused() {
        let root = make_temp_bundle_root("rollback");
        let res_dir = root.join("signed_demo");
        let signer = PlayerIdentity::generate().unwrap();
        let pubkey_hex = encode_ed25519_pubkey_hex(&signer.verifying_key_bytes());
        // Keep a signed copy of 1.0.0 to roll back to later.
        sign_resource_bundle(&res_dir, "1.0.0", &signer).unwrap();
        let v1_manifest = std::fs::read(res_dir.join("resource.toml")).unwrap();
        let v1_sig = std::fs::read(res_dir.join("resource.toml.sig.json")).unwrap();
        // Publish 1.1.0.
        std::fs::write(
            res_dir.join("resource.toml"),
            "[resource]\nname = \"signed_demo\"\nversion = \"1.1.0\"\n[scripts]\nserver = [\"server/main.lua\"]\n",
        )
        .unwrap();
        sign_resource_bundle(&res_dir, "1.1.0", &signer).unwrap();

        let floor_file = root.join("signed_floor.txt");
        let mut mgr = ResourceManager::new(&root, LuaSandboxConfig::default());
        mgr.set_signed_resource_policy(true, std::slice::from_ref(&pubkey_hex));
        mgr.set_signed_version_floor_file(floor_file.clone());
        let _ = mgr.refresh();
        mgr.start("signed_demo").expect("signed 1.1.0 must start");
        mgr.stop("signed_demo").unwrap();

        // Roll back to the still validly signed 1.0.0 bundle.
        std::fs::write(res_dir.join("resource.toml"), &v1_manifest).unwrap();
        std::fs::write(res_dir.join("resource.toml.sig.json"), &v1_sig).unwrap();
        let err = mgr
            .restart("signed_demo")
            .expect_err("older signed bundle must be refused");
        assert!(err.to_string().contains("rollback"), "got {err}");

        // The floor survives a server restart.
        let mut mgr2 = ResourceManager::new(&root, LuaSandboxConfig::default());
        mgr2.set_signed_resource_policy(true, std::slice::from_ref(&pubkey_hex));
        mgr2.set_signed_version_floor_file(floor_file);
        let _ = mgr2.refresh();
        assert!(mgr2.start("signed_demo").is_err());

        let _ = std::fs::remove_dir_all(&root);
    }
}
