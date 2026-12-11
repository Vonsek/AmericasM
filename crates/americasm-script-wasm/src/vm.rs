//! Fuel-metered, memory-capped WebAssembly 1.0 interpreter VM.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Instant;

use americasm_scripting::{RESERVED_SYSTEM_EVENT_PREFIX, ScriptError, ScriptHostApi, ScriptValue};

use crate::decoder::{
    DEFAULT_MAX_MEMORY_PAGES, HostImportKind, Instr, ValType, WASM_PAGE_BYTES, WasmInitVal,
    WasmModule,
};

/// Maximum nested WASM call stack depth.
pub const MAX_WASM_CALL_DEPTH: usize = 64;

/// Maximum client NetEvent names a WASM instance may register.
pub const MAX_WASM_NET_EVENTS: usize = 128;

/// Locals initialised per extra unit of fuel on function entry.
const LOCALS_PER_FUEL: usize = 16;

/// Bytes copied out of linear memory per extra unit of fuel in host imports.
const BYTES_PER_FUEL: usize = 1024;

/// Maximum operand stack entries.
const MAX_VALUE_STACK: usize = 4096;

/// Sandbox configuration for WASM resource VMs.
#[derive(Clone, Debug)]
pub struct WasmSandboxConfig {
    /// Maximum instruction fuel per single turn (load/event/export).
    pub fuel_budget: u64,
    /// Soft time budget in microseconds reported in watchdog errors.
    pub hard_budget_us: u64,
    /// Maximum linear memory pages (`64 KiB` each; default `16` = `1 MiB`).
    pub max_memory_pages: u32,
}

impl Default for WasmSandboxConfig {
    fn default() -> Self {
        Self {
            fuel_budget: 100_000,
            hard_budget_us: 2_000,
            max_memory_pages: DEFAULT_MAX_MEMORY_PAGES,
        }
    }
}

/// Trait used to resolve `env.am_call_export` across runtimes.
///
/// `caller` is the WASM resource whose module made the call, so the target runtime can report
/// it as the invoking resource.
pub trait WasmExportBridge {
    fn call_cross_runtime_export(
        &mut self,
        caller: &str,
        resource: &str,
        export: &str,
        args: Vec<ScriptValue>,
    ) -> Result<ScriptValue, ScriptError>;
}

impl<F> WasmExportBridge for F
where
    F: FnMut(&str, &str, &str, Vec<ScriptValue>) -> Result<ScriptValue, ScriptError>,
{
    fn call_cross_runtime_export(
        &mut self,
        caller: &str,
        resource: &str,
        export: &str,
        args: Vec<ScriptValue>,
    ) -> Result<ScriptValue, ScriptError> {
        self(caller, resource, export, args)
    }
}

#[derive(Copy, Clone, Debug, PartialEq)]
pub enum WasmVal {
    I32(i32),
    I64(i64),
    F32(f32),
    F64(f64),
}

impl WasmVal {
    fn default_for(vt: ValType) -> Self {
        match vt {
            ValType::I32 => Self::I32(0),
            ValType::I64 => Self::I64(0),
            ValType::F32 => Self::F32(0.0),
            ValType::F64 => Self::F64(0.0),
        }
    }

    fn from_init(v: WasmInitVal) -> Self {
        match v {
            WasmInitVal::I32(n) => Self::I32(n),
            WasmInitVal::I64(n) => Self::I64(n),
            WasmInitVal::F32(f) => Self::F32(f),
            WasmInitVal::F64(f) => Self::F64(f),
        }
    }

    pub fn as_i32(self, resource: &str) -> Result<i32, ScriptError> {
        match self {
            Self::I32(n) => Ok(n),
            _ => Err(ScriptError::Runtime {
                resource: resource.to_owned(),
                message: "type mismatch: expected i32".to_owned(),
            }),
        }
    }

    pub fn as_i64(self, resource: &str) -> Result<i64, ScriptError> {
        match self {
            Self::I64(n) => Ok(n),
            _ => Err(ScriptError::Runtime {
                resource: resource.to_owned(),
                message: "type mismatch: expected i64".to_owned(),
            }),
        }
    }
}

#[derive(Copy, Clone, Debug)]
struct Label {
    is_loop: bool,
    start_pc: usize,
    end_pc: usize,
    stack_height: usize,
}

/// Instantiated, isolated per-resource WebAssembly 1.0 VM.
pub struct WasmInstance {
    pub resource: String,
    pub module: WasmModule,
    pub config: WasmSandboxConfig,
    pub memory: Vec<u8>,
    pub globals: Vec<WasmVal>,
    pub exported_funcs: BTreeMap<String, u32>,
    /// Event names registered via `env.am_register_net_event`; the only client NetEvents delivered.
    net_events: BTreeSet<String>,
    fuel_remaining: u64,
    turn_start: Instant,
    call_depth: usize,
    pending_return_str: Option<String>,
}

impl WasmInstance {
    pub fn instantiate(
        resource: String,
        module: WasmModule,
        config: WasmSandboxConfig,
    ) -> Result<Self, ScriptError> {
        let mem_bytes = (module.initial_memory_pages as usize)
            .checked_mul(WASM_PAGE_BYTES)
            .ok_or_else(|| ScriptError::SandboxViolation("WASM memory size overflow".to_owned()))?;
        let mut memory = vec![0u8; mem_bytes];

        for seg in &module.data_segments {
            let start = seg.offset as usize;
            let end = start.checked_add(seg.bytes.len()).ok_or_else(|| {
                ScriptError::SandboxViolation(format!(
                    "WASM module '{resource}': data segment offset overflow"
                ))
            })?;
            if end > memory.len() {
                return Err(ScriptError::SandboxViolation(format!(
                    "WASM module '{resource}': data segment out of linear memory bounds"
                )));
            }
            memory[start..end].copy_from_slice(&seg.bytes);
        }

        let globals = module
            .globals
            .iter()
            .map(|g| WasmVal::from_init(g.init))
            .collect();

        let mut exported_funcs = BTreeMap::new();
        for exp in &module.exports {
            if exp.kind == 0x00 {
                exported_funcs.insert(exp.name.clone(), exp.index);
            }
        }

        Ok(Self {
            resource,
            module,
            config,
            memory,
            globals,
            exported_funcs,
            net_events: BTreeSet::new(),
            fuel_remaining: 0,
            turn_start: Instant::now(),
            call_depth: 0,
            pending_return_str: None,
        })
    }

    pub fn memory_bytes(&self) -> usize {
        self.memory.len()
    }

    /// Whether the module registered `name` as a client NetEvent (like Lua/JS `RegisterNetEvent`).
    pub fn is_net_event(&self, name: &str) -> bool {
        self.net_events.contains(name)
    }

    pub fn has_export(&self, name: &str) -> bool {
        self.exported_funcs.contains_key(name)
    }

    pub fn export_param_types(&self, name: &str) -> Option<Vec<ValType>> {
        let &func_idx = self.exported_funcs.get(name)?;
        let import_cnt = self.module.imports.len() as u32;
        let type_idx = if func_idx < import_cnt {
            self.module.imports[func_idx as usize].type_idx
        } else {
            *self
                .module
                .func_type_indices
                .get((func_idx - import_cnt) as usize)?
        };
        self.module
            .types
            .get(type_idx as usize)
            .map(|t| t.params.clone())
    }

    /// Writes a byte slice into the top scratch area of linear memory (starting at `offset`) and
    /// returns `(ptr, len)` for passing strings into `on_event` / `on_export`.
    pub fn write_scratch_bytes(&mut self, offset: usize, data: &[u8]) -> Result<(i32, i32), ScriptError> {
        let end = offset.checked_add(data.len()).ok_or_else(|| {
            ScriptError::Runtime {
                resource: self.resource.clone(),
                message: "WASM scratch write overflow".to_owned(),
            }
        })?;
        if end > self.memory.len() {
            return Err(ScriptError::Runtime {
                resource: self.resource.clone(),
                message: "WASM scratch buffer exceeds linear memory".to_owned(),
            });
        }
        self.memory[offset..end].copy_from_slice(data);
        Ok((offset as i32, data.len() as i32))
    }

    pub fn take_return_string(&mut self) -> Option<String> {
        self.pending_return_str.take()
    }

    pub fn call_exported(
        &mut self,
        name: &str,
        args: &[WasmVal],
        host: &dyn ScriptHostApi,
        bridge: &mut Option<&mut dyn WasmExportBridge>,
    ) -> Result<Option<WasmVal>, ScriptError> {
        let &func_idx = self
            .exported_funcs
            .get(name)
            .ok_or_else(|| ScriptError::ExportNotFound {
                resource: self.resource.clone(),
                export: name.to_owned(),
            })?;
        self.fuel_remaining = self.config.fuel_budget;
        self.turn_start = Instant::now();
        self.call_depth = 0;
        self.pending_return_str = None;
        self.invoke_func_idx(func_idx, args, host, bridge)
    }

    fn consume_fuel(&mut self) -> Result<(), ScriptError> {
        self.consume_fuel_n(1)
    }

    /// Consumes `n` fuel (work proportional to data size costs proportional fuel).
    fn consume_fuel_n(&mut self, n: usize) -> Result<(), ScriptError> {
        let n = n as u64;
        if self.fuel_remaining < n {
            self.fuel_remaining = 0;
            let elapsed_us = self.turn_start.elapsed().as_micros() as u64;
            return Err(ScriptError::WatchdogTimeout {
                resource: self.resource.clone(),
                elapsed_us: elapsed_us.max(self.config.hard_budget_us),
                budget_us: self.config.hard_budget_us,
            });
        }
        self.fuel_remaining -= n;
        Ok(())
    }

    fn read_mem_str(&mut self, ptr: i32, len: i32) -> Result<String, ScriptError> {
        if ptr < 0 || len < 0 {
            return Err(ScriptError::SandboxViolation(format!(
                "WASM '{}': negative memory pointer/length",
                self.resource
            )));
        }
        let start = ptr as usize;
        let end = start.checked_add(len as usize).ok_or_else(|| {
            ScriptError::SandboxViolation(format!(
                "WASM '{}': memory slice overflow",
                self.resource
            ))
        })?;
        if end > self.memory.len() {
            return Err(ScriptError::SandboxViolation(format!(
                "WASM '{}': out-of-bounds memory read ({start}..{end} > {})",
                self.resource,
                self.memory.len()
            )));
        }
        self.consume_fuel_n((end - start) / BYTES_PER_FUEL)?;
        Ok(String::from_utf8_lossy(&self.memory[start..end]).into_owned())
    }

    fn invoke_func_idx(
        &mut self,
        func_idx: u32,
        args: &[WasmVal],
        host: &dyn ScriptHostApi,
        bridge: &mut Option<&mut dyn WasmExportBridge>,
    ) -> Result<Option<WasmVal>, ScriptError> {
        self.call_depth += 1;
        if self.call_depth > MAX_WASM_CALL_DEPTH {
            self.call_depth -= 1;
            return Err(ScriptError::Runtime {
                resource: self.resource.clone(),
                message: format!("WASM call stack depth ({MAX_WASM_CALL_DEPTH}) exceeded"),
            });
        }

        let import_cnt = self.module.imports.len() as u32;
        let res = if func_idx < import_cnt {
            self.invoke_host_import(func_idx as usize, args, host, bridge)
        } else {
            self.invoke_defined_func((func_idx - import_cnt) as usize, args, host, bridge)
        };
        self.call_depth -= 1;
        res
    }

    fn invoke_host_import(
        &mut self,
        import_idx: usize,
        args: &[WasmVal],
        host: &dyn ScriptHostApi,
        bridge: &mut Option<&mut dyn WasmExportBridge>,
    ) -> Result<Option<WasmVal>, ScriptError> {
        let kind = self.module.imports[import_idx].kind;
        match kind {
            HostImportKind::AmLog => {
                let ptr = args.first().copied().unwrap_or(WasmVal::I32(0)).as_i32(&self.resource)?;
                let len = args.get(1).copied().unwrap_or(WasmVal::I32(0)).as_i32(&self.resource)?;
                let msg = self.read_mem_str(ptr, len)?;
                host.log(&self.resource, &msg);
                Ok(None)
            }
            HostImportKind::AmEmitEvent => {
                let nptr = args.first().copied().unwrap_or(WasmVal::I32(0)).as_i32(&self.resource)?;
                let nlen = args.get(1).copied().unwrap_or(WasmVal::I32(0)).as_i32(&self.resource)?;
                let pptr = args.get(2).copied().unwrap_or(WasmVal::I32(0)).as_i32(&self.resource)?;
                let plen = args.get(3).copied().unwrap_or(WasmVal::I32(0)).as_i32(&self.resource)?;
                let name = self.read_mem_str(nptr, nlen)?;
                if is_reserved_system_event(&name) {
                    return Err(ScriptError::SandboxViolation(format!(
                        "WASM '{}': cannot emit reserved system event '{name}'",
                        self.resource
                    )));
                }
                let ev_args = if plen > 0 {
                    vec![ScriptValue::Str(self.read_mem_str(pptr, plen)?)]
                } else {
                    Vec::new()
                };
                host.trigger_local_event(&self.resource, &name, ev_args)?;
                Ok(None)
            }
            HostImportKind::AmCallExport => {
                let rptr = args.first().copied().unwrap_or(WasmVal::I32(0)).as_i32(&self.resource)?;
                let rlen = args.get(1).copied().unwrap_or(WasmVal::I32(0)).as_i32(&self.resource)?;
                let fptr = args.get(2).copied().unwrap_or(WasmVal::I32(0)).as_i32(&self.resource)?;
                let flen = args.get(3).copied().unwrap_or(WasmVal::I32(0)).as_i32(&self.resource)?;
                let arg0 = args.get(4).copied().unwrap_or(WasmVal::I64(0)).as_i64(&self.resource)?;
                let target_res = self.read_mem_str(rptr, rlen)?;
                let target_fn = self.read_mem_str(fptr, flen)?;

                let out = if let Some(cb) = bridge.as_deref_mut() {
                    cb.call_cross_runtime_export(
                        &self.resource,
                        &target_res,
                        &target_fn,
                        vec![ScriptValue::Int(arg0)],
                    )?
                } else {
                    return Err(ScriptError::ExportNotFound {
                        resource: target_res,
                        export: target_fn,
                    });
                };
                let ret_i64 = match out {
                    ScriptValue::Int(n) => n,
                    ScriptValue::Bool(b) => i64::from(b),
                    ScriptValue::Float(f) => f as i64,
                    _ => 0,
                };
                Ok(Some(WasmVal::I64(ret_i64)))
            }
            HostImportKind::AmSetReturn => {
                let ptr = args.first().copied().unwrap_or(WasmVal::I32(0)).as_i32(&self.resource)?;
                let len = args.get(1).copied().unwrap_or(WasmVal::I32(0)).as_i32(&self.resource)?;
                let s = self.read_mem_str(ptr, len)?;
                self.pending_return_str = Some(s);
                Ok(None)
            }
            HostImportKind::AmRegisterNetEvent => {
                let ptr = args.first().copied().unwrap_or(WasmVal::I32(0)).as_i32(&self.resource)?;
                let len = args.get(1).copied().unwrap_or(WasmVal::I32(0)).as_i32(&self.resource)?;
                let name = self.read_mem_str(ptr, len)?;
                if is_reserved_system_event(&name) {
                    return Err(ScriptError::SandboxViolation(format!(
                        "WASM '{}': cannot register reserved system NetEvent '{name}'",
                        self.resource
                    )));
                }
                if self.net_events.len() >= MAX_WASM_NET_EVENTS && !self.net_events.contains(&name) {
                    return Err(ScriptError::SandboxViolation(format!(
                        "WASM '{}': exceeded max NetEvent registrations ({MAX_WASM_NET_EVENTS})",
                        self.resource
                    )));
                }
                self.net_events.insert(name);
                Ok(None)
            }
        }
    }

    fn invoke_defined_func(
        &mut self,
        def_idx: usize,
        args: &[WasmVal],
        host: &dyn ScriptHostApi,
        bridge: &mut Option<&mut dyn WasmExportBridge>,
    ) -> Result<Option<WasmVal>, ScriptError> {
        let type_idx = *self
            .module
            .func_type_indices
            .get(def_idx)
            .ok_or_else(|| ScriptError::Runtime {
                resource: self.resource.clone(),
                message: format!("invalid function index {def_idx}"),
            })? as usize;
        let ftype = &self.module.types[type_idx];
        let has_result = !ftype.results.is_empty();
        let body = Arc::clone(&self.module.bodies[def_idx]);

        let mut locals = Vec::with_capacity(ftype.params.len() + body.locals.len());
        for (i, &pt) in ftype.params.iter().enumerate() {
            locals.push(args.get(i).copied().unwrap_or_else(|| WasmVal::default_for(pt)));
        }
        for &lt in &body.locals {
            locals.push(WasmVal::default_for(lt));
        }
        self.consume_fuel_n(locals.len() / LOCALS_PER_FUEL)?;

        let mut stack: Vec<WasmVal> = Vec::with_capacity(64);
        let mut labels: Vec<Label> = Vec::new();
        let mut pc = 0usize;

        while pc < body.instrs.len() {
            self.consume_fuel()?;
            if stack.len() > MAX_VALUE_STACK {
                return Err(ScriptError::SandboxViolation(format!(
                    "WASM '{}': operand stack overflow",
                    self.resource
                )));
            }

            match body.instrs[pc] {
                Instr::Unreachable => {
                    return Err(ScriptError::Runtime {
                        resource: self.resource.clone(),
                        message: "WASM trap: unreachable".to_owned(),
                    });
                }
                Instr::Nop => pc += 1,
                Instr::Block { end_pc } => {
                    labels.push(Label {
                        is_loop: false,
                        start_pc: pc + 1,
                        end_pc,
                        stack_height: stack.len(),
                    });
                    pc += 1;
                }
                Instr::Loop { end_pc } => {
                    labels.push(Label {
                        is_loop: true,
                        start_pc: pc + 1,
                        end_pc,
                        stack_height: stack.len(),
                    });
                    pc += 1;
                }
                Instr::If { else_pc, end_pc } => {
                    let cond = pop_val(&mut stack, &self.resource)?.as_i32(&self.resource)?;
                    if cond != 0 {
                        labels.push(Label {
                            is_loop: false,
                            start_pc: pc + 1,
                            end_pc,
                            stack_height: stack.len(),
                        });
                        pc += 1;
                    } else if let Some(ep) = else_pc {
                        labels.push(Label {
                            is_loop: false,
                            start_pc: ep + 1,
                            end_pc,
                            stack_height: stack.len(),
                        });
                        pc = ep + 1;
                    } else {
                        pc = end_pc + 1;
                    }
                }
                Instr::Else { end_pc } => {
                    labels.pop();
                    pc = end_pc + 1;
                }
                Instr::End => {
                    if labels.pop().is_none() {
                        break;
                    }
                    pc += 1;
                }
                Instr::Br(depth) => {
                    pc = branch_to(&mut labels, &mut stack, depth, body.instrs.len());
                }
                Instr::BrIf(depth) => {
                    let cond = pop_val(&mut stack, &self.resource)?.as_i32(&self.resource)?;
                    if cond != 0 {
                        pc = branch_to(&mut labels, &mut stack, depth, body.instrs.len());
                    } else {
                        pc += 1;
                    }
                }
                Instr::Return => break,
                Instr::Call(callee_idx) => {
                    let import_cnt = self.module.imports.len() as u32;
                    let callee_type_idx = if callee_idx < import_cnt {
                        self.module
                            .imports
                            .get(callee_idx as usize)
                            .ok_or_else(|| {
                                ScriptError::SandboxViolation(format!(
                                    "WASM module '{}': import call target {callee_idx} out of bounds",
                                    self.resource
                                ))
                            })?
                            .type_idx as usize
                    } else {
                        let local_idx = (callee_idx - import_cnt) as usize;
                        *self
                            .module
                            .func_type_indices
                            .get(local_idx)
                            .ok_or_else(|| {
                                ScriptError::SandboxViolation(format!(
                                    "WASM module '{}': call target {callee_idx} out of bounds",
                                    self.resource
                                ))
                            })? as usize
                    };
                    let func_type = self.module.types.get(callee_type_idx).ok_or_else(|| {
                        ScriptError::SandboxViolation(format!(
                            "WASM module '{}': callee type index {callee_type_idx} out of bounds",
                            self.resource
                        ))
                    })?;
                    let param_cnt = func_type.params.len();
                    let mut call_args = vec![WasmVal::I32(0); param_cnt];
                    for slot in call_args.iter_mut().rev() {
                        *slot = pop_val(&mut stack, &self.resource)?;
                    }
                    if let Some(ret) = self.invoke_func_idx(callee_idx, &call_args, host, bridge)? {
                        stack.push(ret);
                    }
                    pc += 1;
                }
                Instr::Drop => {
                    let _ = pop_val(&mut stack, &self.resource)?;
                    pc += 1;
                }
                Instr::Select => {
                    let c = pop_val(&mut stack, &self.resource)?.as_i32(&self.resource)?;
                    let v2 = pop_val(&mut stack, &self.resource)?;
                    let v1 = pop_val(&mut stack, &self.resource)?;
                    stack.push(if c != 0 { v1 } else { v2 });
                    pc += 1;
                }
                Instr::LocalGet(idx) => {
                    let v = *locals.get(idx as usize).ok_or_else(|| ScriptError::Runtime {
                        resource: self.resource.clone(),
                        message: format!("local.get {idx} out of bounds"),
                    })?;
                    stack.push(v);
                    pc += 1;
                }
                Instr::LocalSet(idx) => {
                    let v = pop_val(&mut stack, &self.resource)?;
                    let slot = locals.get_mut(idx as usize).ok_or_else(|| ScriptError::Runtime {
                        resource: self.resource.clone(),
                        message: format!("local.set {idx} out of bounds"),
                    })?;
                    *slot = v;
                    pc += 1;
                }
                Instr::LocalTee(idx) => {
                    let v = *stack.last().ok_or_else(|| ScriptError::Runtime {
                        resource: self.resource.clone(),
                        message: "stack underflow in local.tee".to_owned(),
                    })?;
                    let slot = locals.get_mut(idx as usize).ok_or_else(|| ScriptError::Runtime {
                        resource: self.resource.clone(),
                        message: format!("local.tee {idx} out of bounds"),
                    })?;
                    *slot = v;
                    pc += 1;
                }
                Instr::GlobalGet(idx) => {
                    let v = *self.globals.get(idx as usize).ok_or_else(|| ScriptError::Runtime {
                        resource: self.resource.clone(),
                        message: format!("global.get {idx} out of bounds"),
                    })?;
                    stack.push(v);
                    pc += 1;
                }
                Instr::GlobalSet(idx) => {
                    let def = self.module.globals.get(idx as usize).ok_or_else(|| {
                        ScriptError::SandboxViolation(format!(
                            "WASM module '{}': global.set {idx} out of bounds",
                            self.resource
                        ))
                    })?;
                    if !def.mutable {
                        return Err(ScriptError::SandboxViolation(format!(
                            "WASM module '{}': global.set {idx} attempted to mutate immutable global",
                            self.resource
                        )));
                    }
                    let v = pop_val(&mut stack, &self.resource)?;
                    let slot = self.globals.get_mut(idx as usize).ok_or_else(|| {
                        ScriptError::SandboxViolation(format!(
                            "WASM module '{}': global.set {idx} out of bounds",
                            self.resource
                        ))
                    })?;
                    *slot = v;
                    pc += 1;
                }
                Instr::I32Load(offset) => {
                    let base = pop_val(&mut stack, &self.resource)?.as_i32(&self.resource)? as u32;
                    let addr = self.checked_mem_addr(base, offset, 4)?;
                    let v = i32::from_le_bytes(self.memory[addr..addr + 4].try_into().unwrap());
                    stack.push(WasmVal::I32(v));
                    pc += 1;
                }
                Instr::I64Load(offset) => {
                    let base = pop_val(&mut stack, &self.resource)?.as_i32(&self.resource)? as u32;
                    let addr = self.checked_mem_addr(base, offset, 8)?;
                    let v = i64::from_le_bytes(self.memory[addr..addr + 8].try_into().unwrap());
                    stack.push(WasmVal::I64(v));
                    pc += 1;
                }
                Instr::I32Load8S(offset) => {
                    let base = pop_val(&mut stack, &self.resource)?.as_i32(&self.resource)? as u32;
                    let addr = self.checked_mem_addr(base, offset, 1)?;
                    stack.push(WasmVal::I32(self.memory[addr] as i8 as i32));
                    pc += 1;
                }
                Instr::I32Load8U(offset) => {
                    let base = pop_val(&mut stack, &self.resource)?.as_i32(&self.resource)? as u32;
                    let addr = self.checked_mem_addr(base, offset, 1)?;
                    stack.push(WasmVal::I32(self.memory[addr] as i32));
                    pc += 1;
                }
                Instr::I32Store(offset) => {
                    let val = pop_val(&mut stack, &self.resource)?.as_i32(&self.resource)?;
                    let base = pop_val(&mut stack, &self.resource)?.as_i32(&self.resource)? as u32;
                    let addr = self.checked_mem_addr(base, offset, 4)?;
                    self.memory[addr..addr + 4].copy_from_slice(&val.to_le_bytes());
                    pc += 1;
                }
                Instr::I64Store(offset) => {
                    let val = pop_val(&mut stack, &self.resource)?.as_i64(&self.resource)?;
                    let base = pop_val(&mut stack, &self.resource)?.as_i32(&self.resource)? as u32;
                    let addr = self.checked_mem_addr(base, offset, 8)?;
                    self.memory[addr..addr + 8].copy_from_slice(&val.to_le_bytes());
                    pc += 1;
                }
                Instr::I32Store8(offset) => {
                    let val = pop_val(&mut stack, &self.resource)?.as_i32(&self.resource)?;
                    let base = pop_val(&mut stack, &self.resource)?.as_i32(&self.resource)? as u32;
                    let addr = self.checked_mem_addr(base, offset, 1)?;
                    self.memory[addr] = val as u8;
                    pc += 1;
                }
                Instr::MemorySize => {
                    stack.push(WasmVal::I32((self.memory.len() / WASM_PAGE_BYTES) as i32));
                    pc += 1;
                }
                Instr::MemoryGrow => {
                    let delta = pop_val(&mut stack, &self.resource)?.as_i32(&self.resource)? as u32;
                    let cur_pages = (self.memory.len() / WASM_PAGE_BYTES) as u32;
                    let new_pages = cur_pages.saturating_add(delta);
                    if new_pages > self.module.max_memory_pages
                        || new_pages > self.config.max_memory_pages
                    {
                        stack.push(WasmVal::I32(-1));
                    } else {
                        self.memory
                            .resize((new_pages as usize) * WASM_PAGE_BYTES, 0);
                        stack.push(WasmVal::I32(cur_pages as i32));
                    }
                    pc += 1;
                }
                Instr::I32Const(n) => {
                    stack.push(WasmVal::I32(n));
                    pc += 1;
                }
                Instr::I64Const(n) => {
                    stack.push(WasmVal::I64(n));
                    pc += 1;
                }
                Instr::F32Const(f) => {
                    stack.push(WasmVal::F32(f));
                    pc += 1;
                }
                Instr::F64Const(f) => {
                    stack.push(WasmVal::F64(f));
                    pc += 1;
                }
                Instr::I32Eqz => {
                    let a = pop_val(&mut stack, &self.resource)?.as_i32(&self.resource)?;
                    stack.push(WasmVal::I32(i32::from(a == 0)));
                    pc += 1;
                }
                Instr::I32Eq => bin_i32(&mut stack, &self.resource, |a, b| i32::from(a == b), &mut pc)?,
                Instr::I32Ne => bin_i32(&mut stack, &self.resource, |a, b| i32::from(a != b), &mut pc)?,
                Instr::I32LtS => bin_i32(&mut stack, &self.resource, |a, b| i32::from(a < b), &mut pc)?,
                Instr::I32LtU => bin_i32(&mut stack, &self.resource, |a, b| i32::from((a as u32) < (b as u32)), &mut pc)?,
                Instr::I32GtS => bin_i32(&mut stack, &self.resource, |a, b| i32::from(a > b), &mut pc)?,
                Instr::I32GtU => bin_i32(&mut stack, &self.resource, |a, b| i32::from((a as u32) > (b as u32)), &mut pc)?,
                Instr::I32LeS => bin_i32(&mut stack, &self.resource, |a, b| i32::from(a <= b), &mut pc)?,
                Instr::I32LeU => bin_i32(&mut stack, &self.resource, |a, b| i32::from((a as u32) <= (b as u32)), &mut pc)?,
                Instr::I32GeS => bin_i32(&mut stack, &self.resource, |a, b| i32::from(a >= b), &mut pc)?,
                Instr::I32GeU => bin_i32(&mut stack, &self.resource, |a, b| i32::from((a as u32) >= (b as u32)), &mut pc)?,
                Instr::I64Eqz => {
                    let a = pop_val(&mut stack, &self.resource)?.as_i64(&self.resource)?;
                    stack.push(WasmVal::I32(i32::from(a == 0)));
                    pc += 1;
                }
                Instr::I64Eq => cmp_i64(&mut stack, &self.resource, |a, b| a == b, &mut pc)?,
                Instr::I64Ne => cmp_i64(&mut stack, &self.resource, |a, b| a != b, &mut pc)?,
                Instr::I64LtS => cmp_i64(&mut stack, &self.resource, |a, b| a < b, &mut pc)?,
                Instr::I64GtS => cmp_i64(&mut stack, &self.resource, |a, b| a > b, &mut pc)?,
                Instr::I64LeS => cmp_i64(&mut stack, &self.resource, |a, b| a <= b, &mut pc)?,
                Instr::I64GeS => cmp_i64(&mut stack, &self.resource, |a, b| a >= b, &mut pc)?,
                Instr::I32Add => bin_i32(&mut stack, &self.resource, i32::wrapping_add, &mut pc)?,
                Instr::I32Sub => bin_i32(&mut stack, &self.resource, i32::wrapping_sub, &mut pc)?,
                Instr::I32Mul => bin_i32(&mut stack, &self.resource, i32::wrapping_mul, &mut pc)?,
                Instr::I32DivS => {
                    let b = pop_val(&mut stack, &self.resource)?.as_i32(&self.resource)?;
                    let a = pop_val(&mut stack, &self.resource)?.as_i32(&self.resource)?;
                    if b == 0 {
                        return Err(ScriptError::Runtime {
                            resource: self.resource.clone(),
                            message: "WASM trap: integer divide by zero".to_owned(),
                        });
                    }
                    if b == -1 && a == i32::MIN {
                        return Err(ScriptError::Runtime {
                            resource: self.resource.clone(),
                            message: "WASM trap: integer overflow".to_owned(),
                        });
                    }
                    stack.push(WasmVal::I32(a.wrapping_div(b)));
                    pc += 1;
                }
                Instr::I32DivU => {
                    let b = pop_val(&mut stack, &self.resource)?.as_i32(&self.resource)? as u32;
                    let a = pop_val(&mut stack, &self.resource)?.as_i32(&self.resource)? as u32;
                    if b == 0 {
                        return Err(ScriptError::Runtime {
                            resource: self.resource.clone(),
                            message: "WASM trap: integer divide by zero".to_owned(),
                        });
                    }
                    stack.push(WasmVal::I32((a / b) as i32));
                    pc += 1;
                }
                Instr::I32RemS => {
                    let b = pop_val(&mut stack, &self.resource)?.as_i32(&self.resource)?;
                    let a = pop_val(&mut stack, &self.resource)?.as_i32(&self.resource)?;
                    if b == 0 {
                        return Err(ScriptError::Runtime {
                            resource: self.resource.clone(),
                            message: "WASM trap: integer remainder by zero".to_owned(),
                        });
                    }
                    stack.push(WasmVal::I32(a.wrapping_rem(b)));
                    pc += 1;
                }
                Instr::I32RemU => {
                    let b = pop_val(&mut stack, &self.resource)?.as_i32(&self.resource)? as u32;
                    let a = pop_val(&mut stack, &self.resource)?.as_i32(&self.resource)? as u32;
                    if b == 0 {
                        return Err(ScriptError::Runtime {
                            resource: self.resource.clone(),
                            message: "WASM trap: integer remainder by zero".to_owned(),
                        });
                    }
                    stack.push(WasmVal::I32((a % b) as i32));
                    pc += 1;
                }
                Instr::I32And => bin_i32(&mut stack, &self.resource, |a, b| a & b, &mut pc)?,
                Instr::I32Or => bin_i32(&mut stack, &self.resource, |a, b| a | b, &mut pc)?,
                Instr::I32Xor => bin_i32(&mut stack, &self.resource, |a, b| a ^ b, &mut pc)?,
                Instr::I32Shl => bin_i32(&mut stack, &self.resource, |a, b| a.wrapping_shl(b as u32), &mut pc)?,
                Instr::I32ShrS => bin_i32(&mut stack, &self.resource, |a, b| a.wrapping_shr(b as u32), &mut pc)?,
                Instr::I32ShrU => bin_i32(&mut stack, &self.resource, |a, b| ((a as u32).wrapping_shr(b as u32)) as i32, &mut pc)?,
                Instr::I64Add => bin_i64(&mut stack, &self.resource, i64::wrapping_add, &mut pc)?,
                Instr::I64Sub => bin_i64(&mut stack, &self.resource, i64::wrapping_sub, &mut pc)?,
                Instr::I64Mul => bin_i64(&mut stack, &self.resource, i64::wrapping_mul, &mut pc)?,
                Instr::I64DivS => {
                    let b = pop_val(&mut stack, &self.resource)?.as_i64(&self.resource)?;
                    let a = pop_val(&mut stack, &self.resource)?.as_i64(&self.resource)?;
                    if b == 0 {
                        return Err(ScriptError::Runtime {
                            resource: self.resource.clone(),
                            message: "WASM trap: i64 divide by zero".to_owned(),
                        });
                    }
                    if b == -1 && a == i64::MIN {
                        return Err(ScriptError::Runtime {
                            resource: self.resource.clone(),
                            message: "WASM trap: i64 integer overflow".to_owned(),
                        });
                    }
                    stack.push(WasmVal::I64(a.wrapping_div(b)));
                    pc += 1;
                }
                Instr::I64RemS => {
                    let b = pop_val(&mut stack, &self.resource)?.as_i64(&self.resource)?;
                    let a = pop_val(&mut stack, &self.resource)?.as_i64(&self.resource)?;
                    if b == 0 {
                        return Err(ScriptError::Runtime {
                            resource: self.resource.clone(),
                            message: "WASM trap: i64 remainder by zero".to_owned(),
                        });
                    }
                    stack.push(WasmVal::I64(a.wrapping_rem(b)));
                    pc += 1;
                }
                Instr::I64And => bin_i64(&mut stack, &self.resource, |a, b| a & b, &mut pc)?,
                Instr::I64Or => bin_i64(&mut stack, &self.resource, |a, b| a | b, &mut pc)?,
                Instr::I64Xor => bin_i64(&mut stack, &self.resource, |a, b| a ^ b, &mut pc)?,
                Instr::I64Shl => bin_i64(&mut stack, &self.resource, |a, b| a.wrapping_shl(b as u32), &mut pc)?,
                Instr::I64ShrS => bin_i64(&mut stack, &self.resource, |a, b| a.wrapping_shr(b as u32), &mut pc)?,
                Instr::I64ShrU => bin_i64(&mut stack, &self.resource, |a, b| ((a as u64).wrapping_shr(b as u32)) as i64, &mut pc)?,
                Instr::I32WrapI64 => {
                    let a = pop_val(&mut stack, &self.resource)?.as_i64(&self.resource)?;
                    stack.push(WasmVal::I32(a as i32));
                    pc += 1;
                }
                Instr::I64ExtendI32S => {
                    let a = pop_val(&mut stack, &self.resource)?.as_i32(&self.resource)?;
                    stack.push(WasmVal::I64(i64::from(a)));
                    pc += 1;
                }
                Instr::I64ExtendI32U => {
                    let a = pop_val(&mut stack, &self.resource)?.as_i32(&self.resource)?;
                    stack.push(WasmVal::I64(i64::from(a as u32)));
                    pc += 1;
                }
            }
        }

        if !has_result {
            Ok(None)
        } else {
            Ok(stack.pop())
        }
    }

    fn checked_mem_addr(&self, base: u32, offset: u32, width: usize) -> Result<usize, ScriptError> {
        let addr = (base as usize)
            .checked_add(offset as usize)
            .ok_or_else(|| ScriptError::SandboxViolation("WASM memory address overflow".to_owned()))?;
        let end = addr
            .checked_add(width)
            .ok_or_else(|| ScriptError::SandboxViolation("WASM memory address overflow".to_owned()))?;
        if end > self.memory.len() {
            return Err(ScriptError::SandboxViolation(format!(
                "WASM '{}': out-of-bounds memory access ({addr}..{end} > {})",
                self.resource,
                self.memory.len()
            )));
        }
        Ok(addr)
    }
}

fn pop_val(stack: &mut Vec<WasmVal>, resource: &str) -> Result<WasmVal, ScriptError> {
    stack.pop().ok_or_else(|| ScriptError::Runtime {
        resource: resource.to_owned(),
        message: "WASM operand stack underflow".to_owned(),
    })
}

fn bin_i32(
    stack: &mut Vec<WasmVal>,
    resource: &str,
    f: impl FnOnce(i32, i32) -> i32,
    pc: &mut usize,
) -> Result<(), ScriptError> {
    let b = pop_val(stack, resource)?.as_i32(resource)?;
    let a = pop_val(stack, resource)?.as_i32(resource)?;
    stack.push(WasmVal::I32(f(a, b)));
    *pc += 1;
    Ok(())
}

fn bin_i64(
    stack: &mut Vec<WasmVal>,
    resource: &str,
    f: impl FnOnce(i64, i64) -> i64,
    pc: &mut usize,
) -> Result<(), ScriptError> {
    let b = pop_val(stack, resource)?.as_i64(resource)?;
    let a = pop_val(stack, resource)?.as_i64(resource)?;
    stack.push(WasmVal::I64(f(a, b)));
    *pc += 1;
    Ok(())
}

fn cmp_i64(
    stack: &mut Vec<WasmVal>,
    resource: &str,
    f: impl FnOnce(i64, i64) -> bool,
    pc: &mut usize,
) -> Result<(), ScriptError> {
    let b = pop_val(stack, resource)?.as_i64(resource)?;
    let a = pop_val(stack, resource)?.as_i64(resource)?;
    stack.push(WasmVal::I32(i32::from(f(a, b))));
    *pc += 1;
    Ok(())
}

fn branch_to(labels: &mut Vec<Label>, stack: &mut Vec<WasmVal>, depth: u32, end_of_fn: usize) -> usize {
    let d = depth as usize;
    if d >= labels.len() {
        labels.clear();
        return end_of_fn;
    }
    let target_idx = labels.len() - 1 - d;
    let target = labels[target_idx];
    if target.is_loop {
        labels.truncate(target_idx + 1);
        stack.truncate(target.stack_height);
        target.start_pc
    } else {
        labels.truncate(target_idx);
        target.end_pc + 1
    }
}

/// Engine LMP3 negotiation events keep their historic `__americasm:` names for wire
/// compatibility but are reserved like `__am:*` (wire-07 / open note).
const RESERVED_LMP3_EVENT_PREFIX: &str = "__americasm:lmp3:";

fn is_reserved_system_event(name: &str) -> bool {
    let trimmed = name.trim();
    [RESERVED_SYSTEM_EVENT_PREFIX, RESERVED_LMP3_EVENT_PREFIX]
        .iter()
        .any(|prefix| {
            trimmed
                .get(..prefix.len())
                .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
        })
}
