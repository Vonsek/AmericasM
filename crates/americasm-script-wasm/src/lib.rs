//! Fuel-metered, sandboxed **WebAssembly 1.0** [`ScriptRuntime`] for AmericasM (`runtime = "wasm"`).
//!
//! Security & performance guarantees:
//! - `#![forbid(unsafe_code)]`, zero heavy JIT/LLVM/Cranelift dependencies.
//! - Strict `\0asm` v1 binary header & section ordering validation.
//! - Hard linear-memory page ceiling (`16 pages = 1 MiB` default).
//! - Deterministic fuel metering (`ScriptError::WatchdogTimeout` trap on infinite loops!).
//! - Rejects unknown host imports (`ScriptError::SandboxViolation`); exposes ONLY canonical
//!   AmericasM host imports:
//!   - `env.am_log(ptr, len)`
//!   - `env.am_emit_event(name_ptr, name_len, payload_ptr, payload_len)`
//!   - `env.am_call_export(res_ptr, res_len, fn_ptr, fn_len, arg_i64) -> i64`
//!   - `env.am_set_return(ptr, len)`
//! - Invokes exported lifecycle hooks (`on_resource_start`, `on_resource_stop`, `on_event`,
//!   `on_export`) as well as direct exported functions by name!

#![forbid(unsafe_code)]

pub mod builder;
pub mod decoder;
pub mod vm;

use std::collections::BTreeMap;
use std::fs;
use std::time::Instant;

use americasm_resources::{ResourceBundle, resolve_confined_path};
use americasm_scripting::{
    ResourceMetrics, ScriptError, ScriptEvent, ScriptHostApi, ScriptRuntime, ScriptSide,
    ScriptValue,
};

pub use decoder::{
    DEFAULT_MAX_MEMORY_PAGES, ValType, WASM_MAGIC, WASM_PAGE_BYTES, WASM_VERSION, WasmModule,
};
pub use vm::{WasmExportBridge, WasmInstance, WasmSandboxConfig, WasmVal};

/// Maximum accepted `.wasm` binary size (`4 MiB`).
const MAX_WASM_BINARY_BYTES: usize = 4 * 1024 * 1024;

/// Fixed scratch offset inside page 0 for passing event/export strings into WASM modules.
const SCRATCH_OFFSET: usize = 48 * 1024;

/// Fuel-metered WebAssembly 1.0 [`ScriptRuntime`] managing isolated per-resource instances.
pub struct WasmScriptRuntime {
    side: ScriptSide,
    config: WasmSandboxConfig,
    instances: BTreeMap<String, WasmInstance>,
    metrics: BTreeMap<String, ResourceMetrics>,
}

impl WasmScriptRuntime {
    pub fn new(side: ScriptSide, config: WasmSandboxConfig) -> Self {
        Self {
            side,
            config,
            instances: BTreeMap::new(),
            metrics: BTreeMap::new(),
        }
    }

    pub fn has_resource(&self, name: &str) -> bool {
        self.instances.contains_key(name)
    }

    /// Loads and validates a `.wasm` resource bundle with an optional cross-runtime export bridge.
    pub fn load_resource_with_bridge(
        &mut self,
        res: &ResourceBundle,
        _host: &dyn ScriptHostApi,
        _bridge: Option<&mut dyn WasmExportBridge>,
    ) -> Result<(), ScriptError> {
        let name = res.name().to_owned();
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

        let wasm_rel = scripts
            .iter()
            .copied()
            .find(|s| s.to_ascii_lowercase().ends_with(".wasm"))
            .or_else(|| scripts.first().copied())
            .ok_or_else(|| ScriptError::Runtime {
                resource: name.clone(),
                message: "WASM resource declares no .wasm script entry".to_owned(),
            })?;

        let start = Instant::now();
        let (_, abs) = resolve_confined_path(&res.root_dir, wasm_rel)?;
        let bytes = fs::read(&abs).map_err(|e| ScriptError::Runtime {
            resource: name.clone(),
            message: format!("failed to read wasm module '{wasm_rel}': {e}"),
        })?;
        if bytes.len() > MAX_WASM_BINARY_BYTES {
            return Err(ScriptError::SandboxViolation(format!(
                "WASM module '{name}' exceeds max binary size ({MAX_WASM_BINARY_BYTES} bytes)"
            )));
        }

        let module = WasmModule::decode_and_validate(&bytes, self.config.max_memory_pages, &name)?;
        let instance = WasmInstance::instantiate(name.clone(), module, self.config.clone())?;
        let mem = instance.memory_bytes();
        let elapsed_us = start.elapsed().as_micros() as u64;

        self.instances.insert(name.clone(), instance);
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

    /// Dispatches lifecycle & custom events into loaded WASM instances.
    pub fn dispatch_event_with_bridge(
        &mut self,
        ev: &ScriptEvent,
        host: &dyn ScriptHostApi,
        mut bridge: Option<&mut dyn WasmExportBridge>,
    ) -> Result<(), ScriptError> {
        let names: Vec<String> = self.instances.keys().cloned().collect();
        for rname in names {
            let Some(inst) = self.instances.get_mut(&rname) else {
                continue;
            };
            let start = Instant::now();

            if ev.name == "onResourceStart"
                && ev.args.first() == Some(&ScriptValue::Str(rname.clone()))
                && inst.has_export("on_resource_start")
            {
                let _ = inst.call_exported("on_resource_start", &[], host, &mut bridge)?;
            } else if ev.name == "onResourceStop"
                && ev.args.first() == Some(&ScriptValue::Str(rname.clone()))
                && inst.has_export("on_resource_stop")
            {
                let _ = inst.call_exported("on_resource_stop", &[], host, &mut bridge)?;
            } else if inst.has_export("on_event") {
                let name_bytes = ev.name.as_bytes();
                let arg_str = match ev.args.first() {
                    Some(ScriptValue::Str(s)) => s.clone(),
                    Some(ScriptValue::Int(n)) => n.to_string(),
                    Some(ScriptValue::Bool(b)) => b.to_string(),
                    _ => String::new(),
                };
                let arg_bytes = arg_str.as_bytes();
                if inst.memory_bytes() >= SCRATCH_OFFSET + name_bytes.len() + arg_bytes.len() + 16 {
                    let (nptr, nlen) = inst.write_scratch_bytes(SCRATCH_OFFSET, name_bytes)?;
                    let (aptr, alen) =
                        inst.write_scratch_bytes(SCRATCH_OFFSET + name_bytes.len() + 1, arg_bytes)?;
                    let _ = inst.call_exported(
                        "on_event",
                        &[
                            WasmVal::I32(nptr),
                            WasmVal::I32(nlen),
                            WasmVal::I32(aptr),
                            WasmVal::I32(alen),
                        ],
                        host,
                        &mut bridge,
                    )?;
                }
            }

            let elapsed_us = start.elapsed().as_micros() as u64;
            if let Some(m) = self.metrics.get_mut(&rname) {
                m.last_tick_us = elapsed_us;
                m.memory_bytes = inst.memory_bytes();
            }
        }
        Ok(())
    }

    /// Calls a directly exported WASM function by name (or falls back to `on_export`).
    pub fn call_export_with_bridge(
        &mut self,
        resource: &str,
        export: &str,
        args: Vec<ScriptValue>,
        host: &dyn ScriptHostApi,
        mut bridge: Option<&mut dyn WasmExportBridge>,
    ) -> Result<ScriptValue, ScriptError> {
        let inst = self
            .instances
            .get_mut(resource)
            .ok_or_else(|| ScriptError::ResourceNotLoaded(resource.to_owned()))?;

        let result_val = if inst.has_export(export) {
            let param_types = inst.export_param_types(export).unwrap_or_default();
            let mut wasm_args = Vec::with_capacity(param_types.len());
            for (i, pt) in param_types.iter().enumerate() {
                let sv = args.get(i);
                let wv = match (pt, sv) {
                    (ValType::I32, Some(ScriptValue::Int(n))) => WasmVal::I32(*n as i32),
                    (ValType::I32, Some(ScriptValue::Bool(b))) => WasmVal::I32(i32::from(*b)),
                    (ValType::I64, Some(ScriptValue::Int(n))) => WasmVal::I64(*n),
                    (ValType::I64, Some(ScriptValue::Bool(b))) => WasmVal::I64(i64::from(*b)),
                    (ValType::F32, Some(ScriptValue::Float(f))) => WasmVal::F32(*f as f32),
                    (ValType::F64, Some(ScriptValue::Float(f))) => WasmVal::F64(*f),
                    (ValType::I32, _) => WasmVal::I32(0),
                    (ValType::I64, _) => WasmVal::I64(0),
                    (ValType::F32, _) => WasmVal::F32(0.0),
                    (ValType::F64, _) => WasmVal::F64(0.0),
                };
                wasm_args.push(wv);
            }
            inst.call_exported(export, &wasm_args, host, &mut bridge)?
        } else if inst.has_export("on_export") {
            let (nptr, nlen) = inst.write_scratch_bytes(SCRATCH_OFFSET, export.as_bytes())?;
            let a0 = match args.first() {
                Some(ScriptValue::Int(n)) => *n,
                _ => 0,
            };
            let a1 = match args.get(1) {
                Some(ScriptValue::Int(n)) => *n,
                _ => 0,
            };
            inst.call_exported(
                "on_export",
                &[
                    WasmVal::I32(nptr),
                    WasmVal::I32(nlen),
                    WasmVal::I64(a0),
                    WasmVal::I64(a1),
                ],
                host,
                &mut bridge,
            )?
        } else {
            return Err(ScriptError::ExportNotFound {
                resource: resource.to_owned(),
                export: export.to_owned(),
            });
        };

        if let Some(ret_str) = inst.take_return_string() {
            return Ok(ScriptValue::Str(ret_str));
        }

        Ok(match result_val {
            Some(WasmVal::I32(n)) => ScriptValue::Int(i64::from(n)),
            Some(WasmVal::I64(n)) => ScriptValue::Int(n),
            Some(WasmVal::F32(f)) => ScriptValue::Float(f64::from(f)),
            Some(WasmVal::F64(f)) => ScriptValue::Float(f),
            None => ScriptValue::Null,
        })
    }
}

impl ScriptRuntime for WasmScriptRuntime {
    fn language(&self) -> &'static str {
        "wasm"
    }

    fn load_resource(
        &mut self,
        res: &ResourceBundle,
        host: &dyn ScriptHostApi,
    ) -> Result<(), ScriptError> {
        self.load_resource_with_bridge(res, host, None)
    }

    fn unload_resource(&mut self, name: &str) -> Result<(), ScriptError> {
        self.instances.remove(name);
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
    use crate::builder::{WasmModuleBuilder, push_i32_leb, push_u32_leb};
    use americasm_resources::ResourceCatalog;
    use americasm_scripting::{InMemoryHostApi, OutboundEvent};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_wasm_resource(name: &str, wasm_bytes: &[u8]) -> (std::path::PathBuf, ResourceBundle) {
        let root = std::env::temp_dir().join(format!(
            "americasm_wasm_test_{name}_{}_{}",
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
                "[resource]\nname = \"{name}\"\nversion = \"1.0.0\"\nruntime = \"wasm\"\n[scripts]\nserver = [\"mod.wasm\"]\n"
            ),
        )
        .unwrap();
        fs::write(res_dir.join("mod.wasm"), wasm_bytes).unwrap();
        let mut catalog = ResourceCatalog::new(&root);
        let (count, errs) = catalog.refresh();
        assert_eq!(count, 1, "errors: {errs:?}");
        let bundle = catalog.start_with_deps(name).unwrap().pop().unwrap();
        (root, bundle)
    }

    #[test]
    fn wasm_validates_header_memory_cap_and_rejects_unknown_imports() {
        // Bad magic
        assert!(WasmModule::decode_and_validate(b"not_wasm_bytes", 16, "bad").is_err());

        // Excessive memory pages (> 16)
        let mut b = WasmModuleBuilder::new();
        b.set_memory(32, Some(64));
        let bytes = b.finish();
        assert!(matches!(
            WasmModule::decode_and_validate(&bytes, 16, "bigmem"),
            Err(ScriptError::SandboxViolation(_))
        ));

        // Unknown host import
        let mut b2 = WasmModuleBuilder::new();
        let t0 = b2.add_type(&[], &[]);
        b2.add_import_func("wasi_snapshot_preview1", "fd_write", t0);
        let bytes2 = b2.finish();
        assert!(matches!(
            WasmModule::decode_and_validate(&bytes2, 16, "badimp"),
            Err(ScriptError::SandboxViolation(_))
        ));
    }

    #[test]
    fn wasm_runs_exports_host_imports_and_traps_infinite_loop() {
        // Build a module with:
        // - env.am_log(i32, i32)
        // - env.am_emit_event(i32, i32, i32, i32)
        // - exported on_resource_start() -> logs "wasm_boot" and emits "wasm:ready"
        // - exported add(i64, i64) -> i64
        // - exported spin() -> infinite loop!
        let mut b = WasmModuleBuilder::new();
        b.set_memory(1, Some(4));
        let t_log = b.add_type(&[0x7F, 0x7F], &[]);
        let t_emit = b.add_type(&[0x7F, 0x7F, 0x7F, 0x7F], &[]);
        let t_void = b.add_type(&[], &[]);
        let t_add = b.add_type(&[0x7E, 0x7E], &[0x7E]);

        let fn_log = b.add_import_func("env", "am_log", t_log);
        let fn_emit = b.add_import_func("env", "am_emit_event", t_emit);

        b.add_data(0, b"wasm_boot");
        b.add_data(32, b"wasm:ready");
        b.add_data(64, b"ok");

        // on_resource_start: am_log(0, 9); am_emit_event(32, 10, 64, 2)
        let mut start_body = Vec::new();
        start_body.push(0x41);
        push_i32_leb(&mut start_body, 0);
        start_body.push(0x41);
        push_i32_leb(&mut start_body, 9);
        start_body.push(0x10);
        push_u32_leb(&mut start_body, fn_log);

        start_body.push(0x41);
        push_i32_leb(&mut start_body, 32);
        start_body.push(0x41);
        push_i32_leb(&mut start_body, 10);
        start_body.push(0x41);
        push_i32_leb(&mut start_body, 64);
        start_body.push(0x41);
        push_i32_leb(&mut start_body, 2);
        start_body.push(0x10);
        push_u32_leb(&mut start_body, fn_emit);
        let f_start = b.add_func(t_void, start_body);
        b.export_func("on_resource_start", f_start);

        // add(a, b) = a + b
        let f_add = b.add_func(t_add, vec![0x20, 0x00, 0x20, 0x01, 0x7C]);
        b.export_func("add", f_add);

        // spin() = loop { br 0 }
        let f_spin = b.add_func(t_void, vec![0x03, 0x40, 0x0C, 0x00, 0x0B]);
        b.export_func("spin", f_spin);

        let wasm_bytes = b.finish();
        let (root, bundle) = make_temp_wasm_resource("wasm_math", &wasm_bytes);
        let host = InMemoryHostApi::new();
        let mut rt = WasmScriptRuntime::new(
            ScriptSide::Server,
            WasmSandboxConfig {
                fuel_budget: 2_000,
                hard_budget_us: 1_000,
                max_memory_pages: 16,
            },
        );
        rt.load_resource(&bundle, &host).unwrap();

        rt.dispatch_event(
            &ScriptEvent {
                name: "onResourceStart".to_owned(),
                source: None,
                args: vec![ScriptValue::Str("wasm_math".to_owned())],
            },
            &host,
        )
        .unwrap();

        let logs = host.drain_logs();
        assert!(logs.iter().any(|(r, m)| r == "wasm_math" && m == "wasm_boot"));
        let evs = host.drain_outbound_events();
        assert!(evs.iter().any(|e| matches!(
            e,
            OutboundEvent::Local { name, .. } if name == "wasm:ready"
        )));

        let sum = rt
            .call_export(
                "wasm_math",
                "add",
                vec![ScriptValue::Int(19), ScriptValue::Int(23)],
                &host,
            )
            .unwrap();
        assert_eq!(sum, ScriptValue::Int(42));

        let err = rt.call_export("wasm_math", "spin", vec![], &host).unwrap_err();
        assert!(
            matches!(err, ScriptError::WatchdogTimeout { .. }),
            "expected WatchdogTimeout on infinite loop, got {err:?}"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn wasm_rejects_huge_param_count_oom_payload() {
        // 16-byte crafted WASM: magic + v1 + Type section(1) with count=1, tag=0x60, p_cnt=0xFFFF_FFFF
        let payload: [u8; 17] = [
            0x00, 0x61, 0x73, 0x6D, // \0asm
            0x01, 0x00, 0x00, 0x00, // version 1
            0x01, // Type section
            0x07, // section len = 7
            0x01, // 1 type
            0x60, // functype tag
            0xFF, 0xFF, 0xFF, 0xFF, 0x0F, // p_cnt = 0xFFFF_FFFF (LEB128)
        ];
        let err = WasmModule::decode_and_validate(&payload, 16, "oom_bomb").unwrap_err();
        assert!(
            matches!(err, ScriptError::SandboxViolation(_)),
            "expected SandboxViolation on huge p_cnt, got {err:?}"
        );
    }

    #[test]
    fn wasm_rejects_out_of_bounds_call_target() {
        let mut b = WasmModuleBuilder::new();
        let t_void = b.add_type(&[], &[]);
        let mut body = Vec::new();
        body.push(0x10); // call
        push_u32_leb(&mut body, 99_999);
        let f_bad = b.add_func(t_void, body);
        b.export_func("boom", f_bad);
        let bytes = b.finish();

        let err = WasmModule::decode_and_validate(&bytes, 16, "bad_call").unwrap_err();
        assert!(
            matches!(err, ScriptError::SandboxViolation(_)),
            "expected SandboxViolation on call 99999, got {err:?}"
        );
    }

    #[test]
    fn wasm_rejects_mutating_immutable_global() {
        // Build raw WASM module with 1 immutable i32 global (init 7) and a func doing:
        // i32.const 42; global.set 0; end
        let mut wasm = Vec::new();
        wasm.extend_from_slice(&[0x00, 0x61, 0x73, 0x6D, 0x01, 0x00, 0x00, 0x00]);
        // Type section (1): 1 type () -> ()
        wasm.extend_from_slice(&[0x01, 0x04, 0x01, 0x60, 0x00, 0x00]);
        // Function section (3): 1 func of type 0
        wasm.extend_from_slice(&[0x03, 0x02, 0x01, 0x00]);
        // Global section (6): 1 global, i32 (0x7F), mutable=0, i32.const 7 (0x41 0x07), end (0x0B)
        wasm.extend_from_slice(&[0x06, 0x06, 0x01, 0x7F, 0x00, 0x41, 0x07, 0x0B]);
        // Export section (7): export "mutate" -> func 0
        wasm.extend_from_slice(&[
            0x07, 0x0A, 0x01, 0x06, b'm', b'u', b't', b'a', b't', b'e', 0x00, 0x00,
        ]);
        // Code section (10): 1 body, len=6: 0 locals, i32.const 42, global.set 0, end
        wasm.extend_from_slice(&[0x0A, 0x08, 0x01, 0x06, 0x00, 0x41, 0x2A, 0x24, 0x00, 0x0B]);

        let (root, bundle) = make_temp_wasm_resource("wasm_immut_global", &wasm);
        let host = InMemoryHostApi::new();
        let mut rt = WasmScriptRuntime::new(ScriptSide::Server, WasmSandboxConfig::default());
        rt.load_resource(&bundle, &host).unwrap();
        let err = rt
            .call_export("wasm_immut_global", "mutate", vec![], &host)
            .unwrap_err();
        assert!(
            matches!(err, ScriptError::SandboxViolation(_)),
            "expected SandboxViolation when mutating immutable global, got {err:?}"
        );
        let _ = fs::remove_dir_all(&root);
    }
}
