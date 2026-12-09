//! Sandboxed, deterministic **JavaScript-subset** [`ScriptRuntime`] for AmericasM (`runtime = "js"`).
//!
//! Security & performance guarantees:
//! - `#![forbid(unsafe_code)]`, zero heavy external engine dependencies (instant builds!).
//! - Strict step-counter CPU watchdog (`ScriptError::WatchdogTimeout` on infinite loops).
//! - Hard per-VM memory cap (`16 MiB` default) & recursion cap.
//! - Zero `eval`, zero `Function`, zero filesystem/OS/network, prototype-pollution blocked.
//! - Supports `RegisterNetEvent`, `AddEventHandler`, `TriggerEvent`, `TriggerClientEvent`,
//!   `TriggerServerEvent`, `exports.register(name, fn)`, `exports.call(res, name, ...)`,
//!   `onResourceStart`, `onResourceStop`, `print(...)`, `JSON.stringify`/`JSON.parse`,
//!   variables, functions, arrow functions, objects, arrays, conditionals, and loops.

#![forbid(unsafe_code)]

pub mod eval;
pub mod lexer;
pub mod parser;

use std::collections::BTreeMap;
use std::fs;
use std::time::Instant;

use americasm_resources::{ResourceBundle, resolve_confined_path};
use americasm_scripting::{
    ResourceMetrics, ScriptError, ScriptEvent, ScriptHostApi, ScriptRuntime, ScriptSide,
    ScriptValue,
};

pub use eval::{ExportBridge, JsSandboxConfig, JsValue, js_to_script_value, script_to_js_value};

use eval::JsResourceVm;
use parser::parse_program;

/// Sandboxed JS-subset [`ScriptRuntime`] managing isolated per-resource VMs.
pub struct JsScriptRuntime {
    side: ScriptSide,
    config: JsSandboxConfig,
    vms: BTreeMap<String, JsResourceVm>,
    metrics: BTreeMap<String, ResourceMetrics>,
}

impl JsScriptRuntime {
    pub fn new(side: ScriptSide, config: JsSandboxConfig) -> Self {
        Self {
            side,
            config,
            vms: BTreeMap::new(),
            metrics: BTreeMap::new(),
        }
    }

    pub fn has_resource(&self, name: &str) -> bool {
        self.vms.contains_key(name)
    }

    /// Loads a JS resource bundle with an optional cross-runtime export bridge.
    pub fn load_resource_with_bridge(
        &mut self,
        res: &ResourceBundle,
        host: &dyn ScriptHostApi,
        mut bridge: Option<&mut dyn ExportBridge>,
    ) -> Result<(), ScriptError> {
        let name = res.name().to_owned();
        let mut vm = JsResourceVm::new(name.clone(), self.config.clone());
        let scripts: Vec<&str> = match self.side {
            ScriptSide::Server => res
                .manifest
                .scripts
                .shared
                .iter()
                .chain(res.manifest.scripts.server.iter())
                .map(String::as_str)
                .collect(),
            ScriptSide::Client => res
                .manifest
                .scripts
                .shared
                .iter()
                .chain(res.manifest.scripts.client.iter())
                .map(String::as_str)
                .collect(),
        };

        let start = Instant::now();
        for rel in scripts {
            let (_, abs) = resolve_confined_path(&res.root_dir, rel)?;
            let src = fs::read_to_string(&abs).map_err(|e| ScriptError::Runtime {
                resource: name.clone(),
                message: format!("failed to read script '{rel}': {e}"),
            })?;
            let ast = parse_program(&src).map_err(|e| ScriptError::Runtime {
                resource: name.clone(),
                message: format!("syntax error in '{rel}': {e}"),
            })?;
            vm.exec_program(&ast, host, &mut bridge)?;
        }

        let elapsed_us = start.elapsed().as_micros() as u64;
        let mem = vm.estimated_memory_bytes();
        self.vms.insert(name.clone(), vm);
        self.metrics.insert(
            name,
            ResourceMetrics {
                last_tick_us: elapsed_us,
                tick_ema_us: elapsed_us as f64,
                tick_p99_us: elapsed_us,
                warnings: 0,
                throttled_ticks: 0,
                memory_bytes: mem,
            },
        );
        Ok(())
    }

    /// Dispatches an event to all loaded JS VMs with an optional cross-runtime export bridge.
    pub fn dispatch_event_with_bridge(
        &mut self,
        ev: &ScriptEvent,
        host: &dyn ScriptHostApi,
        mut bridge: Option<&mut dyn ExportBridge>,
    ) -> Result<(), ScriptError> {
        let js_args: Vec<JsValue> = ev.args.iter().map(script_to_js_value).collect();
        let res_names: Vec<String> = self.vms.keys().cloned().collect();

        for rname in res_names {
            let Some(vm) = self.vms.get_mut(&rname) else {
                continue;
            };
            let handlers = if ev.source.is_some() {
                vm.net_events.get(&ev.name).cloned().unwrap_or_default()
            } else {
                let mut h = vm.local_events.get(&ev.name).cloned().unwrap_or_default();
                if let Some(net_h) = vm.net_events.get(&ev.name) {
                    h.extend(net_h.iter().cloned());
                }
                h
            };

            let start = Instant::now();
            for func in handlers {
                vm.call_func(&func, js_args.clone(), host, &mut bridge)?;
            }
            let elapsed_us = start.elapsed().as_micros() as u64;
            if let Some(m) = self.metrics.get_mut(&rname) {
                m.last_tick_us = elapsed_us;
                m.memory_bytes = vm.estimated_memory_bytes();
            }
        }
        Ok(())
    }

    /// Calls an export on a loaded JS resource, allowing cross-runtime export chaining.
    pub fn call_export_with_bridge(
        &mut self,
        resource: &str,
        export: &str,
        args: Vec<ScriptValue>,
        host: &dyn ScriptHostApi,
        mut bridge: Option<&mut dyn ExportBridge>,
    ) -> Result<ScriptValue, ScriptError> {
        let vm = self
            .vms
            .get_mut(resource)
            .ok_or_else(|| ScriptError::ResourceNotLoaded(resource.to_owned()))?;
        let func = vm
            .exports
            .get(export)
            .cloned()
            .ok_or_else(|| ScriptError::ExportNotFound {
                resource: resource.to_owned(),
                export: export.to_owned(),
            })?;
        let js_args: Vec<JsValue> = args.iter().map(script_to_js_value).collect();
        let out = vm.call_func(&func, js_args, host, &mut bridge)?;
        js_to_script_value(&out)
    }
}

impl ScriptRuntime for JsScriptRuntime {
    fn language(&self) -> &'static str {
        "js"
    }

    fn load_resource(
        &mut self,
        res: &ResourceBundle,
        host: &dyn ScriptHostApi,
    ) -> Result<(), ScriptError> {
        self.load_resource_with_bridge(res, host, None)
    }

    fn unload_resource(&mut self, name: &str) -> Result<(), ScriptError> {
        self.vms.remove(name);
        self.metrics.remove(name);
        Ok(())
    }

    fn dispatch_event(
        &mut self,
        ev: &ScriptEvent,
        host: &dyn ScriptHostApi,
    ) -> Result<(), ScriptError> {
        self.dispatch_event_with_bridge(ev, host, None)
    }

    fn call_export(
        &mut self,
        resource: &str,
        export: &str,
        args: Vec<ScriptValue>,
        host: &dyn ScriptHostApi,
    ) -> Result<ScriptValue, ScriptError> {
        self.call_export_with_bridge(resource, export, args, host, None)
    }

    fn tick(&mut self, _dt_ms: u32, _host: &dyn ScriptHostApi) -> Result<(), ScriptError> {
        Ok(())
    }

    fn metrics(&self, resource: &str) -> Option<ResourceMetrics> {
        self.metrics.get(resource).cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use americasm_proto::{EventTarget, PlayerId};
    use americasm_resources::ResourceCatalog;
    use americasm_scripting::{InMemoryHostApi, OutboundEvent};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_js_resource(name: &str, script: &str) -> (std::path::PathBuf, ResourceBundle) {
        let root = std::env::temp_dir().join(format!(
            "americasm_js_test_{name}_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let res_dir = root.join(name);
        fs::create_dir_all(&res_dir).unwrap();
        fs::write(
            res_dir.join("resource.toml"),
            format!(
                "[resource]\nname = \"{name}\"\nversion = \"1.0.0\"\nruntime = \"js\"\n[scripts]\nserver = [\"main.js\"]\n"
            ),
        )
        .unwrap();
        fs::write(res_dir.join("main.js"), script).unwrap();
        let mut catalog = ResourceCatalog::new(&root);
        let (count, errs) = catalog.refresh();
        assert_eq!(count, 1, "errors: {errs:?}");
        let bundle = catalog.start_with_deps(name).unwrap().pop().unwrap();
        (root, bundle)
    }

    #[test]
    fn js_runtime_executes_events_exports_json_and_lifecycle() {
        let script = r#"
            let started = "";
            let total = 0;

            onResourceStart((res) => {
                started = res;
                print("started:" + res);
            });

            RegisterNetEvent("shop:buy", function(item, qty) {
                let payload = JSON.stringify({ item: item, qty: qty });
                let parsed = JSON.parse(payload);
                total += parsed.qty;
                TriggerClientEvent("shop:receipt", -1, parsed.item, total);
                TriggerEvent("audit:logged", parsed.item);
            });

            exports.register("sumRange", (n) => {
                let s = 0;
                for (let i = 1; i <= n; i++) {
                    s += i;
                }
                return s;
            });

            exports.register("getStarted", () => started);
        "#;
        let (root, bundle) = make_temp_js_resource("js_shop", script);
        let host = InMemoryHostApi::new();
        let mut rt = JsScriptRuntime::new(ScriptSide::Server, JsSandboxConfig::default());
        rt.load_resource(&bundle, &host).unwrap();

        rt.dispatch_event(
            &ScriptEvent {
                name: "onResourceStart".to_owned(),
                source: None,
                args: vec![ScriptValue::Str("js_shop".to_owned())],
            },
            &host,
        )
        .unwrap();

        assert_eq!(
            rt.call_export("js_shop", "getStarted", vec![], &host)
                .unwrap(),
            ScriptValue::Str("js_shop".to_owned())
        );
        assert_eq!(
            rt.call_export("js_shop", "sumRange", vec![ScriptValue::Int(10)], &host)
                .unwrap(),
            ScriptValue::Int(55)
        );

        rt.dispatch_event(
            &ScriptEvent {
                name: "shop:buy".to_owned(),
                source: Some(PlayerId(1)),
                args: vec![ScriptValue::Str("medkit".to_owned()), ScriptValue::Int(3)],
            },
            &host,
        )
        .unwrap();

        let outbound = host.drain_outbound_events();
        assert!(outbound.iter().any(|e| matches!(
            e,
            OutboundEvent::Client {
                name,
                target: EventTarget::Broadcast,
                ..
            } if name == "shop:receipt"
        )));
        assert!(outbound.iter().any(|e| matches!(
            e,
            OutboundEvent::Local { name, .. } if name == "audit:logged"
        )));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn js_sandbox_aborts_infinite_loops_and_blocks_eval_and_proto_pollution() {
        let host = InMemoryHostApi::new();
        let mut rt = JsScriptRuntime::new(
            ScriptSide::Server,
            JsSandboxConfig {
                step_budget: 2_000,
                hard_budget_us: 1_000,
                max_memory_bytes: 1024 * 1024,
            },
        );

        let (root1, bundle1) = make_temp_js_resource("js_loop", "while (true) {}");
        let err = rt.load_resource(&bundle1, &host).unwrap_err();
        assert!(
            matches!(err, ScriptError::WatchdogTimeout { .. }),
            "expected WatchdogTimeout, got {err:?}"
        );
        let _ = fs::remove_dir_all(&root1);

        let (root2, bundle2) = make_temp_js_resource("js_eval", "eval('1+1');");
        let err = rt.load_resource(&bundle2, &host).unwrap_err();
        assert!(
            matches!(err, ScriptError::SandboxViolation(_)),
            "expected SandboxViolation for eval, got {err:?}"
        );
        let _ = fs::remove_dir_all(&root2);

        let (root3, bundle3) =
            make_temp_js_resource("js_proto", "let o = {}; o.__proto__ = { admin: true };");
        let err = rt.load_resource(&bundle3, &host).unwrap_err();
        assert!(
            matches!(err, ScriptError::SandboxViolation(_)),
            "expected SandboxViolation for __proto__, got {err:?}"
        );
        let _ = fs::remove_dir_all(&root3);
    }

    #[test]
    fn js_i64_min_mod_neg_one_does_not_panic() {
        let script = r#"
            exports.register("rem", () => (-9223372036854775807 - 1) % -1);
        "#;
        let (root, bundle) = make_temp_js_resource("js_rem", script);
        let host = InMemoryHostApi::new();
        let mut rt = JsScriptRuntime::new(ScriptSide::Server, JsSandboxConfig::default());
        rt.load_resource(&bundle, &host).unwrap();
        let out = rt.call_export("js_rem", "rem", vec![], &host).unwrap();
        assert_eq!(out, ScriptValue::Int(0));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn js_deep_unary_and_assignment_chains_return_err_without_stack_overflow() {
        let bangs = format!("let x = {}1;", "!".repeat(20_000));
        assert!(
            parser::parse_program(&bangs).is_err(),
            "20,000 unary `!` must return parse Err without stack overflow"
        );
        let assigns = format!("{}1;", "a = ".repeat(500));
        assert!(
            parser::parse_program(&assigns).is_err(),
            "500 chained assignments must return parse Err"
        );
        let ternaries = format!("{}1", "a ? 1 : ".repeat(500));
        assert!(
            parser::parse_program(&ternaries).is_err(),
            "500 chained ternaries must return parse Err"
        );
    }

    #[test]
    fn js_array_join_oom_bomb_is_blocked_before_allocation() {
        let script = r#"
            let s = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
            for (let i = 0; i < 8; i++) {
                s = s + s;
            }
            let arr = [];
            for (let j = 0; j < 200; j++) {
                arr.push("x");
            }
            let boom = arr.join(s);
        "#;
        let (root, bundle) = make_temp_js_resource("js_join_bomb", script);
        let host = InMemoryHostApi::new();
        let mut rt = JsScriptRuntime::new(
            ScriptSide::Server,
            JsSandboxConfig {
                step_budget: 50_000,
                hard_budget_us: 100_000,
                max_memory_bytes: 512 * 1024,
            },
        );
        let err = rt.load_resource(&bundle, &host).unwrap_err();
        assert!(
            matches!(err, ScriptError::SandboxViolation(_)),
            "expected SandboxViolation on Array.join OOM bomb, got {err:?}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn js_long_running_vm_reclaims_memory_across_5000_event_calls() {
        let script = r#"
            let count = 0;
            AddEventHandler("tick:ping", (payload) => {
                let tmp = payload + ":" + payload + ":" + payload + ":" + payload;
                let j = JSON.stringify({ k: tmp, n: count });
                count += 1;
            });
            exports.register("getCount", () => count);
        "#;
        let (root, bundle) = make_temp_js_resource("js_reclaim", script);
        let host = InMemoryHostApi::new();
        // Tight 64 KiB cap; 5,000 calls * ~1 KiB/call = ~5 MiB cumulative if not reclaimed!
        let mut rt = JsScriptRuntime::new(
            ScriptSide::Server,
            JsSandboxConfig {
                step_budget: 50_000,
                hard_budget_us: 100_000,
                max_memory_bytes: 64 * 1024,
            },
        );
        rt.load_resource(&bundle, &host).unwrap();
        let payload = "x".repeat(256);
        for _ in 0..5_000 {
            rt.dispatch_event(
                &ScriptEvent {
                    name: "tick:ping".to_owned(),
                    source: None,
                    args: vec![ScriptValue::Str(payload.clone())],
                },
                &host,
            )
            .unwrap();
        }
        let count = rt
            .call_export("js_reclaim", "getCount", vec![], &host)
            .unwrap();
        assert_eq!(count, ScriptValue::Int(5_000));
        let _ = fs::remove_dir_all(&root);
    }
}
