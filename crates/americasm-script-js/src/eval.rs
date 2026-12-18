//! Sandboxed, step-metered, memory-bounded evaluator for the AmericasM JS-subset runtime.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Instant;

use americasm_proto::{EventTarget, NetEntityId, PlayerId};
use americasm_resources::{EventDirection, TypedEventsManifest};
use americasm_scripting::{
    CONVAR_GAMETYPE, CONVAR_MAPNAME, ConVarScope, DeferralAction, DeferralKind, EntityOrphanMode,
    KvpValue, RESERVED_SYSTEM_EVENT_PREFIX, ScriptError, ScriptHostApi, ScriptSide, ScriptValue,
    current_utc_ms, encode_typed_event_envelope, parse_schedule_job_request,
    validate_typed_event_args,
};

use crate::parser::{AssignOp, BinaryOp, Expr, Stmt, UnaryOp};

/// Maximum nested JS function call depth.
pub const MAX_JS_CALL_DEPTH: usize = 32;

/// Maximum nested statement + expression evaluation depth across all active calls, so the
/// recursive evaluator cannot overflow the native stack (call depth x AST depth). About
/// 1.5 KiB of stack per level in release builds (much more in unoptimized builds).
const MAX_EVAL_DEPTH: usize = 256;

/// Maximum event handlers registered per JS resource VM.
pub const MAX_JS_EVENT_HANDLERS: usize = 128;

/// Maximum exports registered per JS resource VM.
pub const MAX_JS_EXPORTS: usize = 64;

/// Maximum JSON / value nesting depth.
const MAX_JSON_DEPTH: usize = 16;

/// Maximum nesting depth of a stored array/object value, so recursive walks and drops stay shallow.
const MAX_VALUE_DEPTH: usize = 64;

/// Bytes copied or scanned per extra interpreter step, so a step costs bounded CPU.
const BYTES_PER_STEP: usize = 1024;

/// Value nodes walked per extra interpreter step.
const NODES_PER_STEP: usize = 32;

/// Sandbox configuration for a JS resource VM.
#[derive(Clone, Debug)]
pub struct JsSandboxConfig {
    /// Maximum interpreter steps allowed per single turn (load/event/export/tick).
    pub step_budget: u64,
    /// Soft time budget in microseconds reported in watchdog errors.
    pub hard_budget_us: u64,
    /// Hard memory ceiling per VM in bytes (default `256 MiB`).
    pub max_memory_bytes: usize,
}

impl Default for JsSandboxConfig {
    fn default() -> Self {
        Self {
            step_budget: 20_000_000,
            hard_budget_us: 5_000_000,
            max_memory_bytes: 256 * 1024 * 1024,
        }
    }
}

/// Trait used to resolve `exports.call(resource, name, ...args)` across runtimes.
///
/// `caller` is the JS resource whose code made the call, so the target runtime can report it
/// as the invoking resource.
pub trait ExportBridge {
    fn call_cross_runtime_export(
        &mut self,
        caller: &str,
        resource: &str,
        export: &str,
        args: Vec<ScriptValue>,
    ) -> Result<ScriptValue, ScriptError>;
}

impl<F> ExportBridge for F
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

#[derive(Clone, Copy)]
enum TimerKind {
    Timeout,
    Interval,
    Immediate,
}

impl TimerKind {
    fn name(self) -> &'static str {
        match self {
            Self::Timeout => "setTimeout",
            Self::Interval => "setInterval",
            Self::Immediate => "setImmediate",
        }
    }
}

#[derive(Clone, Debug)]
pub struct JsFunc {
    pub params: Arc<[String]>,
    pub body: Arc<[Stmt]>,
}

/// Strings, arrays and objects share their heap data, so copying a value is O(1); arrays and
/// Host-provided callback handle callable from sandboxed JS (e.g. `playerConnecting` deferrals).
#[derive(Clone, Debug, PartialEq)]
pub enum JsHostFunc {
    DeferralKick(u64),
    DeferralDefer(u64),
    DeferralUpdate(u64),
    DeferralDone(u64),
    /// A function of another resource (a FiveM function reference), called through the
    /// export bridge.
    FuncRef(Arc<JsFuncRef>),
}

/// Map key of a function reference, as FiveM's JavaScript runtime names it.
pub const FUNC_REF_KEY: &str = "__cfx_functionReference";

/// Export name the bridge receives for a call of a function reference: the bridge's resource
/// argument is then the reference (`"<resource>:<id>"`), not a resource name.
pub const FUNC_REF_EXPORT: &str = "\0funcref";

/// Something that keeps a function reference callable while a JS value holds it.
pub type FuncRefKeep = Arc<dyn std::any::Any + Send + Sync>;

/// Takes a hold on a function reference received from another runtime (`None`: unknown there).
pub type FuncRefClaimer = Arc<dyn Fn(&str) -> Option<FuncRefKeep> + Send + Sync>;

/// A function reference held by JS. While any copy is alive, the owner keeps the function.
pub struct JsFuncRef {
    pub reference: Arc<str>,
    _keep: Option<FuncRefKeep>,
}

impl std::fmt::Debug for JsFuncRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "JsFuncRef({})", self.reference)
    }
}

impl PartialEq for JsFuncRef {
    fn eq(&self, other: &Self) -> bool {
        self.reference == other.reference
    }
}

thread_local! {
    static CLAIMER: std::cell::RefCell<Option<FuncRefClaimer>> = const { std::cell::RefCell::new(None) };
}

/// Sets the claimer [`script_to_js_value`] uses on this thread until the guard drops.
pub(crate) struct ClaimerGuard(Option<FuncRefClaimer>);

impl ClaimerGuard {
    pub(crate) fn enter(claimer: Option<&FuncRefClaimer>) -> Self {
        Self(CLAIMER.with(|c| c.replace(claimer.cloned())))
    }
}

impl Drop for ClaimerGuard {
    fn drop(&mut self) {
        let prev = self.0.take();
        CLAIMER.with(|c| *c.borrow_mut() = prev);
    }
}

/// The JS value of function reference `reference` (claimed, when a claimer is set).
fn func_ref_value(reference: &str) -> JsValue {
    let keep = CLAIMER.with(|c| c.borrow().as_ref().and_then(|claim| claim(reference)));
    JsValue::HostFunc(JsHostFunc::FuncRef(Arc::new(JsFuncRef {
        reference: Arc::from(reference),
        _keep: keep,
    })))
}

/// objects are copied on write (`Arc::make_mut`) only while another value still shares them.
#[derive(Clone, Debug)]
pub enum JsValue {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(Arc<str>),
    Array(Arc<Vec<JsValue>>),
    Object(Arc<BTreeMap<String, JsValue>>),
    Func(JsFunc),
    HostFunc(JsHostFunc),
}

impl JsValue {
    pub fn is_truthy(&self) -> bool {
        match self {
            JsValue::Null => false,
            JsValue::Bool(b) => *b,
            JsValue::Int(n) => *n != 0,
            JsValue::Float(f) => *f != 0.0 && !f.is_nan(),
            JsValue::Str(s) => !s.is_empty(),
            JsValue::Array(_)
            | JsValue::Object(_)
            | JsValue::Func(_)
            | JsValue::HostFunc(_) => true,
        }
    }

    pub fn type_name(&self) -> &'static str {
        match self {
            JsValue::Null => "object",
            JsValue::Bool(_) => "boolean",
            JsValue::Int(_) | JsValue::Float(_) => "number",
            JsValue::Str(_) => "string",
            JsValue::Array(_) | JsValue::Object(_) => "object",
            JsValue::Func(_) | JsValue::HostFunc(_) => "function",
        }
    }

    pub fn to_display_string(&self) -> String {
        match self {
            JsValue::Null => "null".to_owned(),
            JsValue::Bool(b) => b.to_string(),
            JsValue::Int(n) => n.to_string(),
            JsValue::Float(f) => f.to_string(),
            JsValue::Str(s) => s.to_string(),
            JsValue::Array(_) | JsValue::Object(_) => json_stringify(self, 0).unwrap_or_else(|_| "[object]".to_owned()),
            JsValue::Func(_) | JsValue::HostFunc(_) => "[Function]".to_owned(),
        }
    }

    pub fn approx_bytes(&self) -> usize {
        self.approx_size(&mut 0, 0).0
    }

    /// Returns `(approx_bytes, nesting depth)` and adds the number of nodes walked to `nodes`.
    fn approx_size(&self, nodes: &mut usize, depth: usize) -> (usize, usize) {
        *nodes += 1;
        match self {
            JsValue::Null | JsValue::Bool(_) | JsValue::Int(_) | JsValue::Float(_) => (16, depth),
            JsValue::Str(s) => (24 + s.len(), depth),
            JsValue::Array(items) => items.iter().fold((24, depth), |(b, d), v| {
                let (vb, vd) = v.approx_size(nodes, depth + 1);
                (b.saturating_add(vb), d.max(vd))
            }),
            JsValue::Object(map) => map.iter().fold((32, depth), |(b, d), (k, v)| {
                let (vb, vd) = v.approx_size(nodes, depth + 1);
                (b.saturating_add(k.len()).saturating_add(vb), d.max(vd))
            }),
            JsValue::Func(_) | JsValue::HostFunc(_) => (64, depth),
        }
    }

    fn as_f64(&self) -> Option<f64> {
        match self {
            JsValue::Int(n) => Some(*n as f64),
            JsValue::Float(f) => Some(*f),
            JsValue::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
            _ => None,
        }
    }
}

pub fn js_to_script_value(val: &JsValue) -> Result<ScriptValue, ScriptError> {
    match val {
        JsValue::HostFunc(JsHostFunc::FuncRef(r)) => {
            let mut m = BTreeMap::new();
            m.insert(
                FUNC_REF_KEY.to_owned(),
                ScriptValue::Str(r.reference.to_string()),
            );
            Ok(ScriptValue::Map(m))
        }
        JsValue::Null | JsValue::Func(_) | JsValue::HostFunc(_) => Ok(ScriptValue::Null),
        JsValue::Bool(b) => Ok(ScriptValue::Bool(*b)),
        JsValue::Int(n) => Ok(ScriptValue::Int(*n)),
        JsValue::Float(f) => Ok(ScriptValue::Float(*f)),
        JsValue::Str(s) => Ok(ScriptValue::Str(s.to_string())),
        JsValue::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items.iter() {
                out.push(js_to_script_value(item)?);
            }
            Ok(ScriptValue::Array(out))
        }
        JsValue::Object(map) => {
            let mut out = BTreeMap::new();
            for (k, v) in map.iter() {
                out.insert(k.clone(), js_to_script_value(v)?);
            }
            Ok(ScriptValue::Map(out))
        }
    }
}

pub fn script_to_js_value(val: &ScriptValue) -> JsValue {
    match val {
        ScriptValue::Null => JsValue::Null,
        ScriptValue::Bool(b) => JsValue::Bool(*b),
        ScriptValue::Int(n) => JsValue::Int(*n),
        ScriptValue::Float(f) => JsValue::Float(*f),
        ScriptValue::Str(s) => JsValue::Str(s.as_str().into()),
        ScriptValue::Bytes(b) => JsValue::Str(String::from_utf8_lossy(b).into()),
        ScriptValue::Array(items) => {
            JsValue::Array(Arc::new(items.iter().map(script_to_js_value).collect()))
        }
        ScriptValue::Map(map) if map.len() == 1 => match map.get(FUNC_REF_KEY) {
            Some(ScriptValue::Str(r)) => func_ref_value(r),
            _ => JsValue::Object(Arc::new(
                map.iter()
                    .map(|(k, v)| (k.clone(), script_to_js_value(v)))
                    .collect(),
            )),
        },
        ScriptValue::Map(map) => JsValue::Object(Arc::new(
            map.iter()
                .map(|(k, v)| (k.clone(), script_to_js_value(v)))
                .collect(),
        )),
    }
}

#[derive(Clone, Debug)]
struct VarBinding {
    value: JsValue,
    is_const: bool,
    /// Cached `value.approx_bytes()`, so live-memory accounting never rewalks values.
    bytes: usize,
}

enum Flow {
    None,
    Return(JsValue),
    Break,
    Continue,
}

/// Isolated per-resource sandboxed JS VM.
pub struct JsResourceVm {
    pub resource: String,
    pub side: ScriptSide,
    pub config: JsSandboxConfig,
    scopes: Vec<BTreeMap<String, VarBinding>>,
    pub net_events: BTreeMap<String, Vec<JsFunc>>,
    pub typed_net_events: BTreeMap<String, Vec<JsFunc>>,
    pub local_events: BTreeMap<String, Vec<JsFunc>>,
    /// Set by `CancelEvent()`; the runtime clears it before each event and reads it after.
    pub event_canceled: bool,
    pub exports: BTreeMap<String, JsFunc>,
    pub typed_events: TypedEventsManifest,
    steps_used: u64,
    turn_start: Instant,
    call_depth: usize,
    eval_depth: usize,
    estimated_memory: usize,
    /// Pending `setTimeout` / `setInterval` / `setImmediate` callbacks.
    timers: Vec<JsTimer>,
    next_timer_id: i64,
    /// Milliseconds of runtime ticks seen by this VM, the clock timers run on.
    clock_ms: u64,
}

/// Most timers one resource may have pending at once.
pub const MAX_JS_TIMERS: usize = 1024;
/// Shortest repeat of a `setInterval`, so one timer cannot run on every tick forever.
pub const MIN_JS_INTERVAL_MS: u64 = 10;

#[derive(Clone, Debug)]
struct JsTimer {
    id: i64,
    due_ms: u64,
    /// `Some(ms)` for `setInterval`.
    every_ms: Option<u64>,
    func: JsFunc,
    args: Vec<JsValue>,
}

impl JsResourceVm {
    pub fn new(resource: String, config: JsSandboxConfig) -> Self {
        Self::new_for_side(resource, ScriptSide::Server, config)
    }

    pub fn new_for_side(resource: String, side: ScriptSide, config: JsSandboxConfig) -> Self {
        Self {
            resource,
            side,
            config,
            scopes: vec![BTreeMap::new()],
            net_events: BTreeMap::new(),
            typed_net_events: BTreeMap::new(),
            local_events: BTreeMap::new(),
            event_canceled: false,
            exports: BTreeMap::new(),
            typed_events: TypedEventsManifest::default(),
            steps_used: 0,
            turn_start: Instant::now(),
            call_depth: 0,
            eval_depth: 0,
            estimated_memory: 0,
            timers: Vec::new(),
            next_timer_id: 1,
            clock_ms: 0,
        }
    }

    /// Number of timers waiting to run.
    pub fn pending_timers(&self) -> usize {
        self.timers.len()
    }

    /// Advances this VM's clock by `dt_ms` and runs every timer now due, oldest first. A timer
    /// set while this runs waits for a later tick. Returns the first error; the other due timers
    /// still run.
    pub fn run_timers(
        &mut self,
        dt_ms: u32,
        host: &dyn ScriptHostApi,
        bridge: &mut Option<&mut dyn ExportBridge>,
    ) -> Result<(), ScriptError> {
        self.clock_ms = self.clock_ms.saturating_add(u64::from(dt_ms));
        if self.timers.is_empty() {
            return Ok(());
        }
        let now = self.clock_ms;
        let mut due: Vec<i64> = self
            .timers
            .iter()
            .filter(|t| t.due_ms <= now)
            .map(|t| t.id)
            .collect();
        due.sort_by_key(|id| {
            self.timers
                .iter()
                .find(|t| t.id == *id)
                .map_or((u64::MAX, *id), |t| (t.due_ms, *id))
        });
        let mut first_err = None;
        for id in due {
            // A callback that ran earlier this tick may have cleared this one.
            let Some(pos) = self.timers.iter().position(|t| t.id == id) else {
                continue;
            };
            let timer = if let Some(every) = self.timers[pos].every_ms {
                let t = &mut self.timers[pos];
                t.due_ms = now.saturating_add(every);
                t.clone()
            } else {
                self.timers.remove(pos)
            };
            if let Err(e) = self.call_func(&timer.func, timer.args, host, bridge) {
                // A failing interval stops, like an uncaught throw in its callback would
                // otherwise repeat the error every few milliseconds.
                self.timers.retain(|t| t.id != id);
                first_err.get_or_insert(e);
            }
        }
        first_err.map_or(Ok(()), Err)
    }

    fn builtin_set_timer(
        &mut self,
        args: Vec<JsValue>,
        kind: TimerKind,
    ) -> Result<JsValue, ScriptError> {
        let mut it = args.into_iter();
        let Some(JsValue::Func(func)) = it.next() else {
            return Err(ScriptError::Runtime {
                resource: self.resource.clone(),
                message: format!("{}: the first argument must be a function", kind.name()),
            });
        };
        let delay = match kind {
            TimerKind::Immediate => 0,
            _ => match it.next() {
                Some(JsValue::Int(ms)) => u64::try_from(ms).unwrap_or(0),
                Some(JsValue::Float(ms)) if ms.is_finite() && ms > 0.0 => ms.min(u64::MAX as f64) as u64,
                _ => 0,
            },
        };
        let rest: Vec<JsValue> = it.collect();
        if self.timers.len() >= MAX_JS_TIMERS {
            return Err(ScriptError::Runtime {
                resource: self.resource.clone(),
                message: format!("{}: more than {MAX_JS_TIMERS} timers pending", kind.name()),
            });
        }
        let every_ms = matches!(kind, TimerKind::Interval).then(|| delay.max(MIN_JS_INTERVAL_MS));
        let id = self.next_timer_id;
        self.next_timer_id = self.next_timer_id.wrapping_add(1).max(1);
        self.timers.push(JsTimer {
            id,
            due_ms: self.clock_ms.saturating_add(every_ms.unwrap_or(delay)),
            every_ms,
            func,
            args: rest,
        });
        Ok(JsValue::Int(id))
    }

    fn builtin_clear_timer(&mut self, args: &[JsValue]) -> JsValue {
        let id = match args.first() {
            Some(JsValue::Int(id)) => Some(*id),
            Some(JsValue::Float(f)) if f.is_finite() => Some(*f as i64),
            _ => None,
        };
        if let Some(id) = id {
            self.timers.retain(|t| t.id != id);
        }
        JsValue::Null
    }

    pub fn estimated_memory_bytes(&self) -> usize {
        self.estimated_memory
    }

    fn reset_turn(&mut self) {
        self.steps_used = 0;
        self.turn_start = Instant::now();
        self.call_depth = 0;
        self.eval_depth = 0;
        self.recompute_live_memory();
    }

    fn recompute_live_memory(&mut self) {
        let mut live: usize = 0;
        for scope in &self.scopes {
            for (k, binding) in scope {
                live = live.saturating_add(k.len()).saturating_add(binding.bytes);
            }
        }
        self.estimated_memory = live;
    }

    fn pop_scope(&mut self) {
        self.scopes.pop();
        self.recompute_live_memory();
    }

    fn tick_step(&mut self) -> Result<(), ScriptError> {
        self.charge_steps(1)
    }

    /// Charges `n` interpreter steps (work proportional to data size costs proportional steps).
    fn charge_steps(&mut self, n: usize) -> Result<(), ScriptError> {
        self.steps_used = self.steps_used.saturating_add(n as u64);
        if self.steps_used > self.config.step_budget {
            let elapsed_us = self.turn_start.elapsed().as_micros() as u64;
            return Err(ScriptError::WatchdogTimeout {
                resource: self.resource.clone(),
                elapsed_us: elapsed_us.max(self.config.hard_budget_us),
                budget_us: self.config.hard_budget_us,
            });
        }
        Ok(())
    }

    /// Returns `value.approx_bytes()`, charging steps for the nodes walked and rejecting values
    /// nested deeper than [`MAX_VALUE_DEPTH`].
    fn measure(&mut self, value: &JsValue) -> Result<usize, ScriptError> {
        let mut nodes = 0;
        let (bytes, depth) = value.approx_size(&mut nodes, 0);
        self.charge_steps(nodes / NODES_PER_STEP)?;
        if depth > MAX_VALUE_DEPTH {
            return Err(ScriptError::SandboxViolation(format!(
                "JS VM '{}' exceeded max value nesting depth ({MAX_VALUE_DEPTH})",
                self.resource
            )));
        }
        Ok(bytes)
    }

    /// Charges steps for copying `value` out to the host.
    fn charge_copy(&mut self, value: &JsValue) -> Result<(), ScriptError> {
        let bytes = self.measure(value)?;
        self.charge_steps(bytes / BYTES_PER_STEP)
    }

    /// Charges memory and steps for a freshly allocated `bytes`-sized string.
    fn charge_alloc(&mut self, bytes: usize) -> Result<(), ScriptError> {
        self.charge_steps(bytes / BYTES_PER_STEP)?;
        self.charge_memory(bytes)
    }

    fn charge_memory(&mut self, bytes: usize) -> Result<(), ScriptError> {
        self.estimated_memory = self.estimated_memory.saturating_add(bytes);
        if self.estimated_memory > self.config.max_memory_bytes {
            return Err(ScriptError::SandboxViolation(format!(
                "JS VM '{}' exceeded memory cap ({} > {} bytes)",
                self.resource, self.estimated_memory, self.config.max_memory_bytes
            )));
        }
        Ok(())
    }

    fn check_safe_prop(&self, prop: &str) -> Result<(), ScriptError> {
        if matches!(prop, "__proto__" | "prototype" | "constructor") {
            return Err(ScriptError::SandboxViolation(format!(
                "access to forbidden property '{prop}' blocked in sandbox"
            )));
        }
        Ok(())
    }

    pub fn exec_program(
        &mut self,
        stmts: &[Stmt],
        host: &dyn ScriptHostApi,
        bridge: &mut Option<&mut dyn ExportBridge>,
    ) -> Result<(), ScriptError> {
        self.reset_turn();
        let res = self.exec_block_inner(stmts, host, bridge);
        self.recompute_live_memory();
        let _ = res?;
        Ok(())
    }

    pub fn call_func(
        &mut self,
        func: &JsFunc,
        args: Vec<JsValue>,
        host: &dyn ScriptHostApi,
        bridge: &mut Option<&mut dyn ExportBridge>,
    ) -> Result<JsValue, ScriptError> {
        self.reset_turn();
        let res = self.invoke_func(func, args, host, bridge);
        self.recompute_live_memory();
        res
    }

    fn invoke_func(
        &mut self,
        func: &JsFunc,
        args: Vec<JsValue>,
        host: &dyn ScriptHostApi,
        bridge: &mut Option<&mut dyn ExportBridge>,
    ) -> Result<JsValue, ScriptError> {
        self.call_depth += 1;
        if self.call_depth > MAX_JS_CALL_DEPTH {
            self.call_depth -= 1;
            return Err(ScriptError::Runtime {
                resource: self.resource.clone(),
                message: format!("maximum call stack depth ({MAX_JS_CALL_DEPTH}) exceeded"),
            });
        }

        let mut frame = BTreeMap::new();
        for (idx, param) in func.params.iter().enumerate() {
            let val = args.get(idx).cloned().unwrap_or(JsValue::Null);
            let bytes = match self.measure(&val) {
                Ok(b) => b,
                Err(e) => {
                    self.call_depth -= 1;
                    return Err(e);
                }
            };
            frame.insert(
                param.clone(),
                VarBinding {
                    value: val,
                    is_const: false,
                    bytes,
                },
            );
        }
        self.scopes.push(frame);
        let res = self.exec_block_inner(&func.body, host, bridge);
        self.pop_scope();
        self.call_depth -= 1;

        match res? {
            Flow::Return(v) => Ok(v),
            _ => Ok(JsValue::Null),
        }
    }

    fn exec_block_inner(
        &mut self,
        stmts: &[Stmt],
        host: &dyn ScriptHostApi,
        bridge: &mut Option<&mut dyn ExportBridge>,
    ) -> Result<Flow, ScriptError> {
        for stmt in stmts {
            self.tick_step()?;
            let flow = self.exec_stmt(stmt, host, bridge)?;
            if !matches!(flow, Flow::None) {
                return Ok(flow);
            }
        }
        Ok(Flow::None)
    }

    fn enter_eval(&mut self) -> Result<(), ScriptError> {
        self.eval_depth += 1;
        if self.eval_depth > MAX_EVAL_DEPTH {
            self.eval_depth -= 1;
            return Err(ScriptError::Runtime {
                resource: self.resource.clone(),
                message: format!("maximum evaluation depth ({MAX_EVAL_DEPTH}) exceeded"),
            });
        }
        Ok(())
    }

    fn exec_stmt(
        &mut self,
        stmt: &Stmt,
        host: &dyn ScriptHostApi,
        bridge: &mut Option<&mut dyn ExportBridge>,
    ) -> Result<Flow, ScriptError> {
        self.enter_eval()?;
        let res = self.exec_stmt_inner(stmt, host, bridge);
        self.eval_depth -= 1;
        res
    }

    fn exec_stmt_inner(
        &mut self,
        stmt: &Stmt,
        host: &dyn ScriptHostApi,
        bridge: &mut Option<&mut dyn ExportBridge>,
    ) -> Result<Flow, ScriptError> {
        match stmt {
            Stmt::VarDecl {
                name,
                init,
                is_const,
            } => {
                let val = match init {
                    Some(e) => self.eval_expr(e, host, bridge)?,
                    None => JsValue::Null,
                };
                let bytes = self.measure(&val)?;
                self.charge_memory(bytes)?;
                if let Some(scope) = self.scopes.last_mut() {
                    scope.insert(
                        name.clone(),
                        VarBinding {
                            value: val,
                            is_const: *is_const,
                            bytes,
                        },
                    );
                }
                Ok(Flow::None)
            }
            Stmt::FuncDecl { name, params, body } => {
                let func = JsValue::Func(JsFunc {
                    params: params.clone(),
                    body: body.clone(),
                });
                let bytes = func.approx_bytes();
                if let Some(scope) = self.scopes.last_mut() {
                    scope.insert(
                        name.clone(),
                        VarBinding {
                            value: func,
                            is_const: false,
                            bytes,
                        },
                    );
                }
                Ok(Flow::None)
            }
            Stmt::Return(expr) => {
                let v = match expr {
                    Some(e) => self.eval_expr(e, host, bridge)?,
                    None => JsValue::Null,
                };
                Ok(Flow::Return(v))
            }
            Stmt::If {
                cond,
                then_branch,
                else_branch,
            } => {
                let c = self.eval_expr(cond, host, bridge)?;
                if c.is_truthy() {
                    self.scopes.push(BTreeMap::new());
                    let flow = self.exec_block_inner(then_branch, host, bridge);
                    self.pop_scope();
                    flow
                } else if let Some(eb) = else_branch {
                    self.scopes.push(BTreeMap::new());
                    let flow = self.exec_block_inner(eb, host, bridge);
                    self.pop_scope();
                    flow
                } else {
                    Ok(Flow::None)
                }
            }
            Stmt::While { cond, body } => {
                loop {
                    self.tick_step()?;
                    if !self.eval_expr(cond, host, bridge)?.is_truthy() {
                        break;
                    }
                    self.scopes.push(BTreeMap::new());
                    let flow = self.exec_block_inner(body, host, bridge);
                    self.pop_scope();
                    match flow? {
                        Flow::None | Flow::Continue => {}
                        Flow::Break => break,
                        Flow::Return(v) => return Ok(Flow::Return(v)),
                    }
                }
                Ok(Flow::None)
            }
            Stmt::For {
                init,
                cond,
                step,
                body,
            } => {
                self.scopes.push(BTreeMap::new());
                let res = (|| -> Result<Flow, ScriptError> {
                    if let Some(init_stmt) = init {
                        self.exec_stmt(init_stmt, host, bridge)?;
                    }
                    loop {
                        self.tick_step()?;
                        if let Some(c) = cond
                            && !self.eval_expr(c, host, bridge)?.is_truthy()
                        {
                            break;
                        }
                        self.scopes.push(BTreeMap::new());
                        let flow = self.exec_block_inner(body, host, bridge);
                        self.pop_scope();
                        match flow? {
                            Flow::None | Flow::Continue => {}
                            Flow::Break => break,
                            Flow::Return(v) => return Ok(Flow::Return(v)),
                        }
                        if let Some(s) = step {
                            let _ = self.eval_expr(s, host, bridge)?;
                        }
                    }
                    Ok(Flow::None)
                })();
                self.pop_scope();
                res
            }
            Stmt::ForOf {
                var_name,
                iterable,
                body,
            } => {
                let iter_val = self.eval_expr(iterable, host, bridge)?;
                // Walk the shared value one item per step instead of copying it up front.
                let mut pos = 0usize;
                loop {
                    let item = match &iter_val {
                        JsValue::Array(arr) => arr.get(pos).cloned(),
                        JsValue::Str(s) => s[pos..].chars().next().map(|c| {
                            pos += c.len_utf8() - 1;
                            JsValue::Str(c.to_string().into())
                        }),
                        _ => None,
                    };
                    let Some(item) = item else {
                        break;
                    };
                    pos += 1;
                    self.tick_step()?;
                    let bytes = self.measure(&item)?;
                    let mut frame = BTreeMap::new();
                    frame.insert(
                        var_name.clone(),
                        VarBinding {
                            value: item,
                            is_const: false,
                            bytes,
                        },
                    );
                    self.scopes.push(frame);
                    let flow = self.exec_block_inner(body, host, bridge);
                    self.pop_scope();
                    match flow? {
                        Flow::None | Flow::Continue => {}
                        Flow::Break => break,
                        Flow::Return(v) => return Ok(Flow::Return(v)),
                    }
                }
                Ok(Flow::None)
            }
            Stmt::Break => Ok(Flow::Break),
            Stmt::Continue => Ok(Flow::Continue),
            Stmt::Block(stmts) => {
                self.scopes.push(BTreeMap::new());
                let flow = self.exec_block_inner(stmts, host, bridge);
                self.pop_scope();
                flow
            }
            Stmt::Expr(e) => {
                let _ = self.eval_expr(e, host, bridge)?;
                Ok(Flow::None)
            }
        }
    }

    fn get_var(&self, name: &str) -> Option<JsValue> {
        for scope in self.scopes.iter().rev() {
            if let Some(b) = scope.get(name) {
                return Some(b.value.clone());
            }
        }
        None
    }

    fn set_var(&mut self, name: &str, value: JsValue) -> Result<(), ScriptError> {
        let new_bytes = self.measure(&value)?;
        let old_bytes = self
            .scopes
            .iter()
            .rev()
            .find_map(|s| s.get(name).map(|b| b.bytes))
            .unwrap_or(0);
        if new_bytes > old_bytes {
            self.charge_memory(new_bytes - old_bytes)?;
        } else {
            self.estimated_memory = self.estimated_memory.saturating_sub(old_bytes - new_bytes);
        }
        for scope in self.scopes.iter_mut().rev() {
            if let Some(b) = scope.get_mut(name) {
                if b.is_const {
                    return Err(ScriptError::Runtime {
                        resource: self.resource.clone(),
                        message: format!("cannot reassign const variable '{name}'"),
                    });
                }
                b.value = value;
                b.bytes = new_bytes;
                return Ok(());
            }
        }
        if let Some(global) = self.scopes.first_mut() {
            global.insert(
                name.to_owned(),
                VarBinding {
                    value,
                    is_const: false,
                    bytes: new_bytes,
                },
            );
        }
        Ok(())
    }

    /// Stores `val` at `key` (array index or object key) of the array/object held by variable
    /// `name`, mutating it in place so a uniquely held value is never copied. Returns `Ok(false)`
    /// if no such variable exists. `not_container` is the error message for other targets.
    fn set_in_var(
        &mut self,
        name: &str,
        key: JsValue,
        val: JsValue,
        not_container: &str,
    ) -> Result<bool, ScriptError> {
        if let JsValue::Str(k) = &key {
            self.check_safe_prop(k)?;
        }
        let val_bytes = self.measure(&val)?;
        let mut nodes = 0;
        let Some(b) = self.scopes.iter_mut().rev().find_map(|s| s.get_mut(name)) else {
            return Ok(false);
        };
        if b.is_const {
            return Err(ScriptError::Runtime {
                resource: self.resource.clone(),
                message: format!("cannot reassign const variable '{name}'"),
            });
        }
        let old_bytes = b.bytes;
        // (bytes added besides `val`, bytes of the replaced element)
        let (added, removed) = match (&mut b.value, key) {
            (JsValue::Array(arr), JsValue::Int(i)) if i >= 0 => {
                let u = i as usize;
                if u < arr.len() {
                    let old = std::mem::replace(&mut Arc::make_mut(arr)[u], val);
                    (0, old.approx_size(&mut nodes, 0).0)
                } else if u == arr.len() {
                    Arc::make_mut(arr).push(val);
                    (0, 0)
                } else {
                    return Ok(true);
                }
            }
            (JsValue::Object(map), JsValue::Str(k)) => {
                match Arc::make_mut(map).insert(k.to_string(), val) {
                    Some(old) => (0, old.approx_size(&mut nodes, 0).0),
                    None => (k.len(), 0),
                }
            }
            _ => {
                return Err(ScriptError::Runtime {
                    resource: self.resource.clone(),
                    message: not_container.to_owned(),
                });
            }
        };
        let new_bytes = old_bytes
            .saturating_add(val_bytes)
            .saturating_add(added)
            .saturating_sub(removed);
        b.bytes = new_bytes;
        self.charge_steps(nodes / NODES_PER_STEP)?;
        if new_bytes > old_bytes {
            self.charge_memory(new_bytes - old_bytes)?;
        } else {
            self.estimated_memory = self.estimated_memory.saturating_sub(old_bytes - new_bytes);
        }
        Ok(true)
    }

    fn eval_expr(
        &mut self,
        expr: &Expr,
        host: &dyn ScriptHostApi,
        bridge: &mut Option<&mut dyn ExportBridge>,
    ) -> Result<JsValue, ScriptError> {
        self.enter_eval()?;
        let res = self.eval_expr_inner(expr, host, bridge);
        self.eval_depth -= 1;
        res
    }

    fn eval_expr_inner(
        &mut self,
        expr: &Expr,
        host: &dyn ScriptHostApi,
        bridge: &mut Option<&mut dyn ExportBridge>,
    ) -> Result<JsValue, ScriptError> {
        self.tick_step()?;
        match expr {
            Expr::Null => Ok(JsValue::Null),
            Expr::Bool(b) => Ok(JsValue::Bool(*b)),
            Expr::Int(n) => Ok(JsValue::Int(*n)),
            Expr::Float(f) => Ok(JsValue::Float(*f)),
            Expr::Str(s) => Ok(JsValue::Str(s.clone())),
            Expr::Ident(name) => {
                if matches!(name.as_str(), "eval" | "Function" | "require" | "process" | "globalThis") {
                    return Err(ScriptError::SandboxViolation(format!(
                        "forbidden global '{name}' is disabled in sandbox"
                    )));
                }
                Ok(self.get_var(name).unwrap_or(JsValue::Null))
            }
            Expr::Array(elems) => {
                let mut out = Vec::with_capacity(elems.len());
                for e in elems {
                    out.push(self.eval_expr(e, host, bridge)?);
                }
                let val = JsValue::Array(Arc::new(out));
                let bytes = self.measure(&val)?;
                self.charge_memory(bytes)?;
                Ok(val)
            }
            Expr::Object(props) => {
                let mut map = BTreeMap::new();
                for (k, v) in props {
                    self.check_safe_prop(k)?;
                    let val = self.eval_expr(v, host, bridge)?;
                    map.insert(k.clone(), val);
                }
                let val = JsValue::Object(Arc::new(map));
                let bytes = self.measure(&val)?;
                self.charge_memory(bytes)?;
                Ok(val)
            }
            Expr::Function { params, body } => Ok(JsValue::Func(JsFunc {
                params: params.clone(),
                body: body.clone(),
            })),
            Expr::Unary { op, expr } => {
                let v = self.eval_expr(expr, host, bridge)?;
                match op {
                    UnaryOp::Not => Ok(JsValue::Bool(!v.is_truthy())),
                    UnaryOp::Typeof => Ok(JsValue::Str(v.type_name().into())),
                    UnaryOp::Neg => match v {
                        JsValue::Int(n) => Ok(JsValue::Int(n.wrapping_neg())),
                        JsValue::Float(f) => Ok(JsValue::Float(-f)),
                        _ => Ok(JsValue::Float(f64::NAN)),
                    },
                }
            }
            Expr::Binary { op, left, right } => self.eval_binary(*op, left, right, host, bridge),
            Expr::Ternary {
                cond,
                then_expr,
                else_expr,
            } => {
                if self.eval_expr(cond, host, bridge)?.is_truthy() {
                    self.eval_expr(then_expr, host, bridge)
                } else {
                    self.eval_expr(else_expr, host, bridge)
                }
            }
            Expr::Assign { op, target, value } => {
                let rhs = self.eval_expr(value, host, bridge)?;
                let new_val = if *op == AssignOp::Assign {
                    rhs
                } else {
                    let cur = self.eval_expr(target, host, bridge)?;
                    let bin = match op {
                        AssignOp::AddAssign => BinaryOp::Add,
                        AssignOp::SubAssign => BinaryOp::Sub,
                        AssignOp::MulAssign => BinaryOp::Mul,
                        AssignOp::DivAssign => BinaryOp::Div,
                        AssignOp::Assign => unreachable!(),
                    };
                    self.apply_binary_values(bin, cur, rhs)?
                };
                self.assign_target(target, new_val.clone(), host, bridge)?;
                Ok(new_val)
            }
            Expr::Update {
                target,
                inc,
                prefix,
            } => {
                let cur = self.eval_expr(target, host, bridge)?;
                let delta = if *inc { 1 } else { -1 };
                let updated = match &cur {
                    JsValue::Int(n) => JsValue::Int(n.saturating_add(delta)),
                    JsValue::Float(f) => JsValue::Float(f + delta as f64),
                    _ => JsValue::Int(delta),
                };
                self.assign_target(target, updated.clone(), host, bridge)?;
                Ok(if *prefix { updated } else { cur })
            }
            Expr::Member { object, property } => {
                self.check_safe_prop(property)?;
                let obj = self.eval_expr(object, host, bridge)?;
                match obj {
                    JsValue::Object(map) => Ok(map.get(property).cloned().unwrap_or(JsValue::Null)),
                    JsValue::Array(arr) if property == "length" => {
                        Ok(JsValue::Int(arr.len() as i64))
                    }
                    JsValue::Str(s) if property == "length" => {
                        self.charge_steps(s.len() / BYTES_PER_STEP)?;
                        Ok(JsValue::Int(s.chars().count() as i64))
                    }
                    _ => Ok(JsValue::Null),
                }
            }
            Expr::Index { object, index } => {
                let obj = self.eval_expr(object, host, bridge)?;
                let idx = self.eval_expr(index, host, bridge)?;
                match (obj, idx) {
                    (JsValue::Array(arr), JsValue::Int(i)) if i >= 0 => {
                        Ok(arr.get(i as usize).cloned().unwrap_or(JsValue::Null))
                    }
                    (JsValue::Object(map), JsValue::Str(k)) => {
                        self.check_safe_prop(&k)?;
                        Ok(map.get(&*k).cloned().unwrap_or(JsValue::Null))
                    }
                    (JsValue::Str(s), JsValue::Int(i)) if i >= 0 => {
                        self.charge_steps(s.len() / BYTES_PER_STEP)?;
                        Ok(s.chars()
                            .nth(i as usize)
                            .map(|c| JsValue::Str(c.to_string().into()))
                            .unwrap_or(JsValue::Null))
                    }
                    _ => Ok(JsValue::Null),
                }
            }
            Expr::Call { callee, args } => self.eval_call(callee, args, host, bridge),
        }
    }

    fn assign_target(
        &mut self,
        target: &Expr,
        val: JsValue,
        host: &dyn ScriptHostApi,
        bridge: &mut Option<&mut dyn ExportBridge>,
    ) -> Result<(), ScriptError> {
        match target {
            Expr::Ident(name) => self.set_var(name, val),
            Expr::Member { object, property } => {
                self.check_safe_prop(property)?;
                let Expr::Ident(obj_name) = object.as_ref() else {
                    return Err(ScriptError::Runtime {
                        resource: self.resource.clone(),
                        message: format!("cannot assign property '{property}' on non-object"),
                    });
                };
                let key = JsValue::Str(property.as_str().into());
                let msg = format!("cannot assign property '{property}' on non-object");
                if self.set_in_var(obj_name, key, val.clone(), &msg)? {
                    return Ok(());
                }
                let obj = BTreeMap::from([(property.clone(), val)]);
                self.set_var(obj_name, JsValue::Object(Arc::new(obj)))
            }
            Expr::Index { object, index } => {
                let idx = self.eval_expr(index, host, bridge)?;
                if let Expr::Ident(obj_name) = object.as_ref()
                    && self.set_in_var(obj_name, idx, val, "invalid index assignment target")?
                {
                    return Ok(());
                }
                Err(ScriptError::Runtime {
                    resource: self.resource.clone(),
                    message: "invalid index assignment target".to_owned(),
                })
            }
            _ => Err(ScriptError::Runtime {
                resource: self.resource.clone(),
                message: "invalid assignment target".to_owned(),
            }),
        }
    }

    fn eval_binary(
        &mut self,
        op: BinaryOp,
        left: &Expr,
        right: &Expr,
        host: &dyn ScriptHostApi,
        bridge: &mut Option<&mut dyn ExportBridge>,
    ) -> Result<JsValue, ScriptError> {
        // Short-circuit logical ops
        if op == BinaryOp::And {
            let l = self.eval_expr(left, host, bridge)?;
            return if !l.is_truthy() {
                Ok(l)
            } else {
                self.eval_expr(right, host, bridge)
            };
        }
        if op == BinaryOp::Or {
            let l = self.eval_expr(left, host, bridge)?;
            return if l.is_truthy() {
                Ok(l)
            } else {
                self.eval_expr(right, host, bridge)
            };
        }

        let l = self.eval_expr(left, host, bridge)?;
        let r = self.eval_expr(right, host, bridge)?;
        self.apply_binary_values(op, l, r)
    }

    fn apply_binary_values(
        &mut self,
        op: BinaryOp,
        l: JsValue,
        r: JsValue,
    ) -> Result<JsValue, ScriptError> {
        if let (JsValue::Str(a), JsValue::Str(b)) = (&l, &r) {
            // Comparing strings scans them.
            self.charge_steps(a.len().min(b.len()) / BYTES_PER_STEP)?;
        }
        match op {
            BinaryOp::Add => match (l, r) {
                (JsValue::Int(a), JsValue::Int(b)) => Ok(JsValue::Int(a.saturating_add(b))),
                (JsValue::Str(a), JsValue::Str(b)) => {
                    let total = a.len().saturating_add(b.len());
                    self.charge_alloc(total)?;
                    let mut s = String::with_capacity(total);
                    s.push_str(&a);
                    s.push_str(&b);
                    Ok(JsValue::Str(s.into()))
                }
                (JsValue::Str(a), b) => {
                    let b_str = b.to_display_string();
                    let total = a.len().saturating_add(b_str.len());
                    self.charge_alloc(total)?;
                    let mut s = String::with_capacity(total);
                    s.push_str(&a);
                    s.push_str(&b_str);
                    Ok(JsValue::Str(s.into()))
                }
                (a, JsValue::Str(b)) => {
                    let a_str = a.to_display_string();
                    let total = a_str.len().saturating_add(b.len());
                    self.charge_alloc(total)?;
                    let mut s = String::with_capacity(total);
                    s.push_str(&a_str);
                    s.push_str(&b);
                    Ok(JsValue::Str(s.into()))
                }
                (a, b) => Ok(JsValue::Float(
                    a.as_f64().unwrap_or(f64::NAN) + b.as_f64().unwrap_or(f64::NAN),
                )),
            },
            BinaryOp::Sub => match (l, r) {
                (JsValue::Int(a), JsValue::Int(b)) => Ok(JsValue::Int(a.saturating_sub(b))),
                (a, b) => Ok(JsValue::Float(
                    a.as_f64().unwrap_or(f64::NAN) - b.as_f64().unwrap_or(f64::NAN),
                )),
            },
            BinaryOp::Mul => match (l, r) {
                (JsValue::Int(a), JsValue::Int(b)) => Ok(JsValue::Int(a.saturating_mul(b))),
                (a, b) => Ok(JsValue::Float(
                    a.as_f64().unwrap_or(f64::NAN) * b.as_f64().unwrap_or(f64::NAN),
                )),
            },
            BinaryOp::Div => {
                let a = l.as_f64().unwrap_or(f64::NAN);
                let b = r.as_f64().unwrap_or(f64::NAN);
                Ok(JsValue::Float(a / b))
            }
            BinaryOp::Mod => match (l, r) {
                (JsValue::Int(a), JsValue::Int(b)) if b != 0 => Ok(JsValue::Int(a.wrapping_rem(b))),
                (a, b) => Ok(JsValue::Float(
                    a.as_f64().unwrap_or(f64::NAN) % b.as_f64().unwrap_or(f64::NAN),
                )),
            },
            BinaryOp::StrictEq | BinaryOp::Eq => Ok(JsValue::Bool(js_equal(&l, &r))),
            BinaryOp::StrictNe | BinaryOp::Ne => Ok(JsValue::Bool(!js_equal(&l, &r))),
            BinaryOp::Lt => Ok(JsValue::Bool(js_cmp(&l, &r).is_some_and(|c| c < 0))),
            BinaryOp::Le => Ok(JsValue::Bool(js_cmp(&l, &r).is_some_and(|c| c <= 0))),
            BinaryOp::Gt => Ok(JsValue::Bool(js_cmp(&l, &r).is_some_and(|c| c > 0))),
            BinaryOp::Ge => Ok(JsValue::Bool(js_cmp(&l, &r).is_some_and(|c| c >= 0))),
            BinaryOp::And | BinaryOp::Or => unreachable!(),
        }
    }

    fn eval_call(
        &mut self,
        callee: &Expr,
        arg_exprs: &[Expr],
        host: &dyn ScriptHostApi,
        bridge: &mut Option<&mut dyn ExportBridge>,
    ) -> Result<JsValue, ScriptError> {
        // 1. Builtin namespaces: `exports.register`, `exports.call`, `console.log`, `JSON.stringify`, `JSON.parse`, `Math.*`
        if let Expr::Member { object, property } = callee {
            self.check_safe_prop(property)?;
            if let Expr::Ident(ns) = object.as_ref() {
                let mut args = Vec::with_capacity(arg_exprs.len());
                for a in arg_exprs {
                    args.push(self.eval_expr(a, host, bridge)?);
                }
                match (ns.as_str(), property.as_str()) {
                    ("exports", "register") => {
                        return self.builtin_register_export(args);
                    }
                    ("exports", "call") => {
                        return self.builtin_call_export(args, host, bridge);
                    }
                    ("console", "log" | "info" | "warn" | "error") => {
                        return self.builtin_print(args, host);
                    }
                    ("JSON", "stringify") => {
                        let v = args.first().unwrap_or(&JsValue::Null);
                        let remaining = self
                            .config
                            .max_memory_bytes
                            .saturating_sub(self.estimated_memory);
                        let mut out = String::new();
                        json_stringify_bounded(v, 0, &mut out, remaining).map_err(|m| {
                            if m.contains("memory cap") {
                                ScriptError::SandboxViolation(format!(
                                    "JS VM '{}' exceeded memory cap during JSON.stringify",
                                    self.resource
                                ))
                            } else {
                                ScriptError::Runtime {
                                    resource: self.resource.clone(),
                                    message: m,
                                }
                            }
                        })?;
                        self.charge_alloc(out.len())?;
                        return Ok(JsValue::Str(out.into()));
                    }
                    ("JSON", "parse") => {
                        let s = args
                            .first()
                            .map(JsValue::to_display_string)
                            .unwrap_or_default();
                        self.charge_steps(s.len() / BYTES_PER_STEP)?;
                        let parsed = json_parse(&s).map_err(|m| ScriptError::Runtime {
                            resource: self.resource.clone(),
                            message: m,
                        })?;
                        let bytes = self.measure(&parsed)?;
                        self.charge_memory(bytes)?;
                        return Ok(parsed);
                    }
                    ("Math", "floor") => {
                        let n = args.first().and_then(JsValue::as_f64).unwrap_or(0.0);
                        return Ok(JsValue::Int(n.floor() as i64));
                    }
                    ("Math", "abs") => {
                        return match args.first() {
                            Some(JsValue::Int(n)) => Ok(JsValue::Int(n.saturating_abs())),
                            Some(JsValue::Float(f)) => Ok(JsValue::Float(f.abs())),
                            _ => Ok(JsValue::Int(0)),
                        };
                    }
                    _ => {}
                }

                // Array/String methods on an identifier variable (e.g. `arr.push(x)`, `s.toUpperCase()`)
                if let Some(target_val) = self.get_var(ns) {
                    match (target_val, property.as_str()) {
                        (JsValue::Array(arr), "push") => {
                            let mut len = arr.len();
                            // Release this copy so the variable's array is appended in place.
                            drop(arr);
                            for item in args {
                                self.set_in_var(ns, JsValue::Int(len as i64), item, "push on non-array")?;
                                len += 1;
                            }
                            return Ok(JsValue::Int(len as i64));
                        }
                        (JsValue::Array(arr), "join") => {
                            let sep = args
                                .first()
                                .map(JsValue::to_display_string)
                                .unwrap_or_else(|| ",".to_owned());
                            self.charge_steps(arr.len() / NODES_PER_STEP)?;
                            let remaining = self
                                .config
                                .max_memory_bytes
                                .saturating_sub(self.estimated_memory);
                            let mut total_len: usize = 0;
                            let mut parts: Vec<String> = Vec::with_capacity(arr.len().min(1024));
                            for (i, item) in arr.iter().enumerate() {
                                if i > 0 {
                                    total_len = total_len.saturating_add(sep.len());
                                }
                                let piece = item.to_display_string();
                                total_len = total_len.saturating_add(piece.len());
                                if total_len > remaining {
                                    return Err(ScriptError::SandboxViolation(format!(
                                        "JS VM '{}' exceeded memory cap during Array.join ({total_len} > {remaining} bytes remaining)",
                                        self.resource
                                    )));
                                }
                                parts.push(piece);
                            }
                            self.charge_alloc(total_len)?;
                            let mut joined = String::with_capacity(total_len);
                            for (i, piece) in parts.iter().enumerate() {
                                if i > 0 {
                                    joined.push_str(&sep);
                                }
                                joined.push_str(piece);
                            }
                            return Ok(JsValue::Str(joined.into()));
                        }
                        (JsValue::Str(s), "toUpperCase") => {
                            self.charge_steps(s.len() / BYTES_PER_STEP)?;
                            return Ok(JsValue::Str(s.to_uppercase().into()));
                        }
                        (JsValue::Str(s), "toLowerCase") => {
                            self.charge_steps(s.len() / BYTES_PER_STEP)?;
                            return Ok(JsValue::Str(s.to_lowercase().into()));
                        }
                        (JsValue::Str(s), "trim") => {
                            self.charge_steps(s.len() / BYTES_PER_STEP)?;
                            return Ok(JsValue::Str(s.trim().into()));
                        }
                        (JsValue::Str(s), "includes") => {
                            let needle = args
                                .first()
                                .map(JsValue::to_display_string)
                                .unwrap_or_default();
                            self.charge_steps((s.len() + needle.len()) / BYTES_PER_STEP)?;
                            return Ok(JsValue::Bool(s.contains(&needle)));
                        }
                        _ => {}
                    }
                }
            }
        }

        // 2. Global host functions & user functions
        if let Expr::Ident(name) = callee {
            if matches!(name.as_str(), "eval" | "Function" | "require") {
                return Err(ScriptError::SandboxViolation(format!(
                    "calling '{name}' is forbidden in sandbox"
                )));
            }
            let mut args = Vec::with_capacity(arg_exprs.len());
            for a in arg_exprs {
                args.push(self.eval_expr(a, host, bridge)?);
            }
            match name.as_str() {
                "print" => return self.builtin_print(args, host),
                "setTimeout" => return self.builtin_set_timer(args, TimerKind::Timeout),
                "setInterval" => return self.builtin_set_timer(args, TimerKind::Interval),
                "setImmediate" => return self.builtin_set_timer(args, TimerKind::Immediate),
                "clearTimeout" | "clearInterval" | "clearImmediate" => {
                    return Ok(self.builtin_clear_timer(&args));
                }
                "GetCurrentResourceName" => return Ok(JsValue::Str(self.resource.as_str().into())),
                "CancelEvent" => {
                    self.event_canceled = true;
                    return Ok(JsValue::Null);
                }
                "WasEventCanceled" => return Ok(JsValue::Bool(self.event_canceled)),
                "RegisterNetEvent" => return self.builtin_register_event(args, true),
                "SetNetEventRateLimit" => {
                    return self.builtin_set_net_event_rate_limit(args, host);
                }
                "RegisterTypedNetEvent" => return self.builtin_register_typed_event(args),
                "AddEventHandler" => return self.builtin_register_event(args, false),
                "onResourceStart" => return self.builtin_lifecycle_hook("onResourceStart", args),
                "onResourceStop" => return self.builtin_lifecycle_hook("onResourceStop", args),
                "TriggerEvent" => return self.builtin_trigger_local_event(args, host),
                "TriggerClientEvent" => return self.builtin_trigger_client_event(args, host),
                "TriggerServerEvent" => return self.builtin_trigger_server_event(args, host),
                "TriggerTypedClientEvent" => {
                    return self.builtin_trigger_typed_client_event(args, host);
                }
                "TriggerTypedServerEvent" => {
                    return self.builtin_trigger_typed_server_event(args, host);
                }
                "exports" => return self.builtin_register_export(args),
                "GetPlayerIdentifiers"
                | "GetNumPlayerIdentifiers"
                | "GetPlayerIdentifier"
                | "GetPlayerIdentifierByType" => {
                    return self.builtin_player_identifiers(name, &args, host);
                }
                // ConVars API
                "GetConvar" => return self.builtin_get_convar(args, host),
                "GetConvarInt" => return self.builtin_get_convar_int(args, host),
                "SetConvar" => {
                    return self.builtin_set_convar(args, host, ConVarScope::ServerOnly);
                }
                "SetConvarReplicated" => {
                    return self.builtin_set_convar(args, host, ConVarScope::Replicated);
                }
                "SetConvarServerInfo" => {
                    return self.builtin_set_convar(args, host, ConVarScope::ServerInfo);
                }
                "SetGameType" => {
                    return self.builtin_set_server_info_alias(CONVAR_GAMETYPE, "SetGameType", args, host);
                }
                "SetMapName" => {
                    return self.builtin_set_server_info_alias(CONVAR_MAPNAME, "SetMapName", args, host);
                }
                "SetEntityOrphanMode" => {
                    return self.builtin_set_entity_orphan_mode(args, host);
                }
                // Per-Resource Persistent KVP API
                "GetResourceKvpString" => return self.builtin_get_kvp_string(args, host),
                "GetResourceKvpInt" => return self.builtin_get_kvp_int(args, host),
                "GetResourceKvpFloat" => return self.builtin_get_kvp_float(args, host),
                "SetResourceKvp" => return self.builtin_set_kvp_string(args, host),
                "SetResourceKvpInt" => return self.builtin_set_kvp_int(args, host),
                "SetResourceKvpFloat" => return self.builtin_set_kvp_float(args, host),
                "DeleteResourceKvp" => return self.builtin_delete_kvp(args, host),
                "StartFindKvp" => return self.builtin_start_find_kvp(args, host),
                "FindKvp" => return self.builtin_find_kvp(args, host),
                "EndFindKvp" => return self.builtin_end_find_kvp(args, host),
                // Restart-Safe Persistent Scheduled Tasks API (F13, server-only)
                "SchedulePersistentTask" => {
                    return self.builtin_schedule_persistent_task(args, host);
                }
                "AckPersistentTask" => return self.builtin_ack_persistent_task(args, host),
                "CancelPersistentTask" => return self.builtin_cancel_persistent_task(args, host),
                "GetPersistentTask" => return self.builtin_get_persistent_task(args, host),
                "ListPersistentTasks" => return self.builtin_list_persistent_tasks(host),
                _ => {
                    match self.get_var(name) {
                        Some(JsValue::Func(func)) => {
                            return self.invoke_func(&func, args, host, bridge);
                        }
                        Some(JsValue::HostFunc(hf)) => {
                            return self.invoke_host_func(hf, args, host, bridge);
                        }
                        _ => {}
                    }
                    return Err(ScriptError::Runtime {
                        resource: self.resource.clone(),
                        message: format!("unknown function '{name}'"),
                    });
                }
            }
        }

        // 3. Expression callee (e.g. `obj.fn(...)` or IIFE)
        let func_val = self.eval_expr(callee, host, bridge)?;
        let mut args = Vec::with_capacity(arg_exprs.len());
        for a in arg_exprs {
            args.push(self.eval_expr(a, host, bridge)?);
        }
        match func_val {
            JsValue::Func(func) => self.invoke_func(&func, args, host, bridge),
            JsValue::HostFunc(hf) => self.invoke_host_func(hf, args, host, bridge),
            _ => Err(ScriptError::Runtime {
                resource: self.resource.clone(),
                message: "attempted to call a non-function value".to_owned(),
            }),
        }
    }

    fn builtin_print(
        &mut self,
        args: Vec<JsValue>,
        host: &dyn ScriptHostApi,
    ) -> Result<JsValue, ScriptError> {
        let msg = args
            .iter()
            .map(JsValue::to_display_string)
            .collect::<Vec<_>>()
            .join(" ");
        self.charge_steps(msg.len() / BYTES_PER_STEP)?;
        host.log(&self.resource, &msg);
        Ok(JsValue::Null)
    }

    fn builtin_register_event(
        &mut self,
        args: Vec<JsValue>,
        is_net: bool,
    ) -> Result<JsValue, ScriptError> {
        let Some(JsValue::Str(event_name)) = args.first() else {
            return Err(ScriptError::Runtime {
                resource: self.resource.clone(),
                message: "RegisterNetEvent/AddEventHandler requires event name string".to_owned(),
            });
        };
        if is_reserved_system_event(event_name) {
            return Err(ScriptError::SandboxViolation(format!(
                "cannot register reserved system event '{event_name}'"
            )));
        }
        let total: usize = self.net_events.values().map(Vec::len).sum::<usize>()
            + self.typed_net_events.values().map(Vec::len).sum::<usize>()
            + self.local_events.values().map(Vec::len).sum::<usize>();
        if total >= MAX_JS_EVENT_HANDLERS {
            return Err(ScriptError::SandboxViolation(format!(
                "exceeded max event handlers ({MAX_JS_EVENT_HANDLERS})"
            )));
        }
        if let Some(JsValue::Func(func)) = args.get(1) {
            let map = if is_net {
                &mut self.net_events
            } else {
                &mut self.local_events
            };
            map.entry(event_name.to_string()).or_default().push(func.clone());
        } else if is_net {
            self.net_events.entry(event_name.to_string()).or_default();
        }
        Ok(JsValue::Null)
    }

    fn builtin_set_net_event_rate_limit(
        &mut self,
        args: Vec<JsValue>,
        host: &dyn ScriptHostApi,
    ) -> Result<JsValue, ScriptError> {
        if self.side != ScriptSide::Server {
            return Err(ScriptError::PermissionDenied(
                "SetNetEventRateLimit is restricted to server-side scripts".to_owned(),
            ));
        }
        let refuse = |message: String| ScriptError::Runtime {
            resource: self.resource.clone(),
            message,
        };
        let integer = |what: &str, v: Option<&JsValue>| match v {
            Some(JsValue::Int(n)) => Ok(*n),
            Some(JsValue::Float(f)) if f.is_finite() && f.fract() == 0.0 => Ok(*f as i64),
            _ => Err(refuse(format!(
                "SetNetEventRateLimit: {what} must be a whole number"
            ))),
        };
        let Some(JsValue::Str(name)) = args.first() else {
            return Err(refuse(
                "SetNetEventRateLimit: the event name must be a string".to_owned(),
            ));
        };
        let count = integer("count", args.get(1))?;
        let window = integer("windowMs", args.get(2))?;
        if let Some(limiter) = host.net_event_limiter() {
            limiter
                .set(&self.resource, name, count, window)
                .map_err(refuse)?;
        }
        Ok(JsValue::Null)
    }

    fn builtin_register_typed_event(&mut self, args: Vec<JsValue>) -> Result<JsValue, ScriptError> {
        let Some(JsValue::Str(event_name)) = args.first() else {
            return Err(ScriptError::Runtime {
                resource: self.resource.clone(),
                message: "RegisterTypedNetEvent requires event name string".to_owned(),
            });
        };
        if is_reserved_system_event(event_name) {
            return Err(ScriptError::SandboxViolation(format!(
                "cannot register reserved system event '{event_name}'"
            )));
        }
        let Some(JsValue::Func(func)) = args.get(1) else {
            return Err(ScriptError::Runtime {
                resource: self.resource.clone(),
                message: "RegisterTypedNetEvent requires a handler function".to_owned(),
            });
        };
        let total: usize = self.net_events.values().map(Vec::len).sum::<usize>()
            + self.typed_net_events.values().map(Vec::len).sum::<usize>()
            + self.local_events.values().map(Vec::len).sum::<usize>();
        if total >= MAX_JS_EVENT_HANDLERS {
            return Err(ScriptError::SandboxViolation(format!(
                "exceeded max event handlers ({MAX_JS_EVENT_HANDLERS})"
            )));
        }
        self.typed_net_events
            .entry(event_name.to_string())
            .or_default()
            .push(func.clone());
        Ok(JsValue::Null)
    }

    fn builtin_lifecycle_hook(
        &mut self,
        event_name: &str,
        args: Vec<JsValue>,
    ) -> Result<JsValue, ScriptError> {
        let Some(JsValue::Func(func)) = args.first() else {
            return Err(ScriptError::Runtime {
                resource: self.resource.clone(),
                message: format!("{event_name} requires a callback function"),
            });
        };
        self.local_events
            .entry(event_name.to_owned())
            .or_default()
            .push(func.clone());
        Ok(JsValue::Null)
    }

    fn builtin_trigger_local_event(
        &mut self,
        args: Vec<JsValue>,
        host: &dyn ScriptHostApi,
    ) -> Result<JsValue, ScriptError> {
        let Some(JsValue::Str(name)) = args.first() else {
            return Err(ScriptError::Runtime {
                resource: self.resource.clone(),
                message: "TriggerEvent requires event name string".to_owned(),
            });
        };
        let mut sv_args = Vec::with_capacity(args.len().saturating_sub(1));
        for a in args.iter().skip(1) {
            self.charge_copy(a)?;
            sv_args.push(js_to_script_value(a)?);
        }
        host.trigger_local_event(&self.resource, name, sv_args)?;
        Ok(JsValue::Null)
    }

    fn builtin_trigger_client_event(
        &mut self,
        args: Vec<JsValue>,
        host: &dyn ScriptHostApi,
    ) -> Result<JsValue, ScriptError> {
        let Some(JsValue::Str(name)) = args.first() else {
            return Err(ScriptError::Runtime {
                resource: self.resource.clone(),
                message: "TriggerClientEvent requires event name string".to_owned(),
            });
        };
        if is_reserved_system_event(name) {
            return Err(ScriptError::SandboxViolation(format!(
                "cannot TriggerClientEvent on reserved system prefix '{name}'"
            )));
        }
        let target = match args.get(1) {
            Some(JsValue::Int(n)) if *n < 0 => EventTarget::Broadcast,
            Some(JsValue::Int(n)) if *n > 0 && *n <= u16::MAX as i64 => {
                EventTarget::Player(PlayerId(*n as u16))
            }
            _ => {
                return Err(ScriptError::Runtime {
                    resource: self.resource.clone(),
                    message: "TriggerClientEvent target must be -1 (broadcast) or player id > 0"
                        .to_owned(),
                });
            }
        };
        let mut sv_args = Vec::with_capacity(args.len().saturating_sub(2));
        for a in args.iter().skip(2) {
            self.charge_copy(a)?;
            sv_args.push(js_to_script_value(a)?);
        }
        host.trigger_client_event(&self.resource, name, target, sv_args)?;
        Ok(JsValue::Null)
    }

    fn builtin_trigger_server_event(
        &mut self,
        args: Vec<JsValue>,
        host: &dyn ScriptHostApi,
    ) -> Result<JsValue, ScriptError> {
        let Some(JsValue::Str(name)) = args.first() else {
            return Err(ScriptError::Runtime {
                resource: self.resource.clone(),
                message: "TriggerServerEvent requires event name string".to_owned(),
            });
        };
        if is_reserved_system_event(name) {
            return Err(ScriptError::SandboxViolation(format!(
                "cannot TriggerServerEvent on reserved system prefix '{name}'"
            )));
        }
        let mut sv_args = Vec::with_capacity(args.len().saturating_sub(1));
        for a in args.iter().skip(1) {
            self.charge_copy(a)?;
            sv_args.push(js_to_script_value(a)?);
        }
        host.trigger_server_event(&self.resource, name, sv_args)?;
        Ok(JsValue::Null)
    }

    fn builtin_trigger_typed_client_event(
        &mut self,
        args: Vec<JsValue>,
        host: &dyn ScriptHostApi,
    ) -> Result<JsValue, ScriptError> {
        let Some(JsValue::Str(name)) = args.first() else {
            return Err(ScriptError::Runtime {
                resource: self.resource.clone(),
                message: "TriggerTypedClientEvent requires event name string".to_owned(),
            });
        };
        if is_reserved_system_event(name) {
            return Err(ScriptError::SandboxViolation(format!(
                "cannot TriggerTypedClientEvent on reserved system prefix '{name}'"
            )));
        }
        let target = match args.get(1) {
            Some(JsValue::Int(n)) if *n < 0 => EventTarget::Broadcast,
            Some(JsValue::Int(n)) if *n > 0 && *n <= u16::MAX as i64 => {
                EventTarget::Player(PlayerId(*n as u16))
            }
            _ => {
                return Err(ScriptError::Runtime {
                    resource: self.resource.clone(),
                    message:
                        "TriggerTypedClientEvent target must be -1 (broadcast) or player id > 0"
                            .to_owned(),
                });
            }
        };
        let payload_fields = match args.get(2) {
            None | Some(JsValue::Null) => BTreeMap::new(),
            Some(val) => {
                self.charge_copy(val)?;
                match js_to_script_value(val)? {
                    ScriptValue::Map(map) => map,
                    _ => {
                        return Err(ScriptError::InvalidPayload(format!(
                            "TriggerTypedClientEvent('{name}') payload must be an object"
                        )));
                    }
                }
            }
        };
        let envelope = if let Some(spec) = self.typed_events.get(name) {
            let candidate = encode_typed_event_envelope(spec.version, payload_fields);
            let validated =
                validate_typed_event_args(&self.resource, spec, EventDirection::S2C, &[candidate])
                    .map_err(|e| e.to_script_error())?;
            validated.to_wire_envelope()
        } else if self.typed_events.strict {
            return Err(ScriptError::InvalidPayload(format!(
                "strict typed-events resource '{}' cannot emit undeclared s2c event '{name}'",
                self.resource
            )));
        } else {
            encode_typed_event_envelope(1, payload_fields)
        };
        host.trigger_client_event(&self.resource, name, target, vec![envelope])?;
        Ok(JsValue::Null)
    }

    fn builtin_trigger_typed_server_event(
        &mut self,
        args: Vec<JsValue>,
        host: &dyn ScriptHostApi,
    ) -> Result<JsValue, ScriptError> {
        let Some(JsValue::Str(name)) = args.first() else {
            return Err(ScriptError::Runtime {
                resource: self.resource.clone(),
                message: "TriggerTypedServerEvent requires event name string".to_owned(),
            });
        };
        if is_reserved_system_event(name) {
            return Err(ScriptError::SandboxViolation(format!(
                "cannot TriggerTypedServerEvent on reserved system prefix '{name}'"
            )));
        }
        let payload_fields = match args.get(1) {
            None | Some(JsValue::Null) => BTreeMap::new(),
            Some(val) => {
                self.charge_copy(val)?;
                match js_to_script_value(val)? {
                    ScriptValue::Map(map) => map,
                    _ => {
                        return Err(ScriptError::InvalidPayload(format!(
                            "TriggerTypedServerEvent('{name}') payload must be an object"
                        )));
                    }
                }
            }
        };
        let envelope = if let Some(spec) = self.typed_events.get(name) {
            let candidate = encode_typed_event_envelope(spec.version, payload_fields);
            let validated =
                validate_typed_event_args(&self.resource, spec, EventDirection::C2S, &[candidate])
                    .map_err(|e| e.to_script_error())?;
            validated.to_wire_envelope()
        } else if self.typed_events.strict {
            return Err(ScriptError::InvalidPayload(format!(
                "strict typed-events resource '{}' cannot emit undeclared c2s event '{name}'",
                self.resource
            )));
        } else {
            encode_typed_event_envelope(1, payload_fields)
        };
        host.trigger_server_event(&self.resource, name, vec![envelope])?;
        Ok(JsValue::Null)
    }

    fn require_server_side_task_api(&self, fn_name: &str) -> Result<(), ScriptError> {
        if self.side != ScriptSide::Server {
            return Err(ScriptError::PermissionDenied(format!(
                "{fn_name} is only available in server-side scripts"
            )));
        }
        Ok(())
    }

    fn builtin_schedule_persistent_task(
        &mut self,
        args: Vec<JsValue>,
        host: &dyn ScriptHostApi,
    ) -> Result<JsValue, ScriptError> {
        self.require_server_side_task_api("SchedulePersistentTask")?;
        let Some(JsValue::Str(job_name)) = args.first() else {
            return Err(ScriptError::InvalidPayload(
                "SchedulePersistentTask(jobName, scheduleSpec, handlerExport, payload?, options?) requires string jobName".to_owned(),
            ));
        };
        let Some(schedule_val) = args.get(1) else {
            return Err(ScriptError::InvalidPayload(
                "SchedulePersistentTask requires scheduleSpec object".to_owned(),
            ));
        };
        self.charge_copy(schedule_val)?;
        let schedule_sv = js_to_script_value(schedule_val)?;

        let Some(JsValue::Str(handler_export)) = args.get(2) else {
            return Err(ScriptError::InvalidPayload(
                "SchedulePersistentTask requires string handlerExport".to_owned(),
            ));
        };
        let payload_sv = match args.get(3) {
            None | Some(JsValue::Null) => ScriptValue::Null,
            Some(v) => {
                self.charge_copy(v)?;
                js_to_script_value(v)?
            }
        };
        let options_sv = match args.get(4) {
            None | Some(JsValue::Null) => None,
            Some(v) => {
                self.charge_copy(v)?;
                Some(js_to_script_value(v)?)
            }
        };
        let now_utc_ms = host
            .persistent_task_bridge()
            .map_or_else(current_utc_ms, |b| b.now_utc_ms());
        let req = parse_schedule_job_request(
            &self.resource,
            job_name,
            &schedule_sv,
            handler_export,
            payload_sv,
            options_sv.as_ref(),
            now_utc_ms,
        )?;
        let job = host.schedule_persistent_task(&self.resource, req)?;
        Ok(script_to_js_value(&job.inspection_view().to_script_value()))
    }

    fn builtin_ack_persistent_task(
        &mut self,
        args: Vec<JsValue>,
        host: &dyn ScriptHostApi,
    ) -> Result<JsValue, ScriptError> {
        self.require_server_side_task_api("AckPersistentTask")?;
        let dispatch_id = match args.first() {
            Some(JsValue::Int(n)) if *n > 0 => *n as u64,
            Some(JsValue::Float(f)) if f.is_finite() && *f >= 1.0 && f.fract() == 0.0 => {
                *f as u64
            }
            Some(JsValue::Str(job_name)) => {
                match host.get_persistent_task(&self.resource, job_name)? {
                    Some(view) => match view.active_dispatch_id {
                        Some(did) => did,
                        None => return Ok(JsValue::Bool(false)),
                    },
                    None => return Ok(JsValue::Bool(false)),
                }
            }
            _ => {
                return Err(ScriptError::InvalidPayload(
                    "AckPersistentTask(dispatchIdOrJobName, ok?, errorMsg?) requires positive dispatch_id or job_name".to_owned(),
                ));
            }
        };
        let ok = match args.get(1) {
            None | Some(JsValue::Null) => true,
            Some(JsValue::Bool(b)) => *b,
            _ => {
                return Err(ScriptError::InvalidPayload(
                    "AckPersistentTask second argument 'ok' must be boolean".to_owned(),
                ));
            }
        };
        let error_msg = match args.get(2) {
            None | Some(JsValue::Null) => None,
            Some(JsValue::Str(s)) => Some(s.as_ref()),
            _ => {
                return Err(ScriptError::InvalidPayload(
                    "AckPersistentTask third argument 'errorMsg' must be string".to_owned(),
                ));
            }
        };
        let acked = host.ack_persistent_task(&self.resource, dispatch_id, ok, error_msg)?;
        Ok(JsValue::Bool(acked))
    }

    fn builtin_cancel_persistent_task(
        &mut self,
        args: Vec<JsValue>,
        host: &dyn ScriptHostApi,
    ) -> Result<JsValue, ScriptError> {
        self.require_server_side_task_api("CancelPersistentTask")?;
        let Some(JsValue::Str(job_name)) = args.first() else {
            return Err(ScriptError::InvalidPayload(
                "CancelPersistentTask(jobName, reason?) requires string jobName".to_owned(),
            ));
        };
        let reason = match args.get(1) {
            None | Some(JsValue::Null) => "cancelled by script",
            Some(JsValue::Str(s)) => s.as_ref(),
            _ => {
                return Err(ScriptError::InvalidPayload(
                    "CancelPersistentTask second argument 'reason' must be string".to_owned(),
                ));
            }
        };
        let cancelled = host.cancel_persistent_task(&self.resource, job_name, reason)?;
        Ok(JsValue::Bool(cancelled))
    }

    fn builtin_get_persistent_task(
        &mut self,
        args: Vec<JsValue>,
        host: &dyn ScriptHostApi,
    ) -> Result<JsValue, ScriptError> {
        self.require_server_side_task_api("GetPersistentTask")?;
        let Some(JsValue::Str(job_name)) = args.first() else {
            return Err(ScriptError::InvalidPayload(
                "GetPersistentTask(jobName) requires string jobName".to_owned(),
            ));
        };
        let view = host.get_persistent_task(&self.resource, job_name)?;
        Ok(match view {
            Some(v) => script_to_js_value(&v.to_script_value()),
            None => JsValue::Null,
        })
    }

    fn builtin_list_persistent_tasks(
        &mut self,
        host: &dyn ScriptHostApi,
    ) -> Result<JsValue, ScriptError> {
        self.require_server_side_task_api("ListPersistentTasks")?;
        let views = host.list_persistent_tasks(&self.resource)?;
        let arr: Vec<ScriptValue> = views.iter().map(americasm_scripting::JobInspectionView::to_script_value).collect();
        Ok(script_to_js_value(&ScriptValue::Array(arr)))
    }

    fn builtin_register_export(&mut self, args: Vec<JsValue>) -> Result<JsValue, ScriptError> {
        let (Some(JsValue::Str(name)), Some(JsValue::Func(func))) = (args.first(), args.get(1))
        else {
            return Err(ScriptError::Runtime {
                resource: self.resource.clone(),
                message: "exports.register(name, fn) requires a string name and function"
                    .to_owned(),
            });
        };
        if self.exports.len() >= MAX_JS_EXPORTS && !self.exports.contains_key(&**name) {
            return Err(ScriptError::SandboxViolation(format!(
                "exceeded max exports ({MAX_JS_EXPORTS})"
            )));
        }
        self.exports.insert(name.to_string(), func.clone());
        Ok(JsValue::Null)
    }

    /// `GetPlayerIdentifiers(src)`, `GetNumPlayerIdentifiers(src)`, `GetPlayerIdentifier(src, i)`
    /// (from 0) and `GetPlayerIdentifierByType(src, type)`, all from the one list the Lua
    /// runtime uses too. `src` may be a number or a string of one.
    fn builtin_player_identifiers(
        &mut self,
        name: &str,
        args: &[JsValue],
        host: &dyn ScriptHostApi,
    ) -> Result<JsValue, ScriptError> {
        let whole = |v: Option<&JsValue>| -> Option<i64> {
            match v? {
                JsValue::Int(n) => Some(*n),
                JsValue::Float(f) if f.is_finite() && f.fract() == 0.0 && f.abs() < 9.0e15 => {
                    Some(*f as i64)
                }
                JsValue::Str(s) => s.trim().parse().ok(),
                _ => None,
            }
        };
        let player = whole(args.first())
            .and_then(|n| u16::try_from(n).ok())
            .map(PlayerId);
        let ids = player.map_or_else(Vec::new, |p| host.player_identifier_list(p));
        let out = match name {
            "GetNumPlayerIdentifiers" => JsValue::Int(ids.len() as i64),
            "GetPlayerIdentifier" => {
                let index = match args.get(1) {
                    None | Some(JsValue::Null) => Some(0),
                    v => whole(v),
                };
                index
                    .and_then(|i| usize::try_from(i).ok())
                    .and_then(|i| ids.get(i))
                    .map_or(JsValue::Null, |id| JsValue::Str(id.as_str().into()))
            }
            "GetPlayerIdentifierByType" => match args.get(1) {
                Some(JsValue::Str(kind)) => {
                    americasm_scripting::identifiers::identifier_by_type(&ids, kind)
                        .map_or(JsValue::Null, |id| JsValue::Str(id.into()))
                }
                _ => JsValue::Null,
            },
            _ => {
                self.charge_alloc(ids.iter().map(String::len).sum())?;
                JsValue::Array(Arc::new(
                    ids.into_iter().map(|id| JsValue::Str(id.into())).collect(),
                ))
            }
        };
        Ok(out)
    }

    fn builtin_get_convar(
        &mut self,
        args: Vec<JsValue>,
        host: &dyn ScriptHostApi,
    ) -> Result<JsValue, ScriptError> {
        let Some(JsValue::Str(key)) = args.first() else {
            return Err(ScriptError::Runtime {
                resource: self.resource.clone(),
                message: "GetConvar(key, default) requires a string key".to_owned(),
            });
        };
        let default = match args.get(1) {
            Some(JsValue::Null) | None => String::new(),
            Some(v) => v.to_display_string(),
        };
        let out = host.get_convar(key).unwrap_or(default);
        self.charge_alloc(out.len())?;
        Ok(JsValue::Str(out.into()))
    }

    fn builtin_get_convar_int(
        &mut self,
        args: Vec<JsValue>,
        host: &dyn ScriptHostApi,
    ) -> Result<JsValue, ScriptError> {
        let Some(JsValue::Str(key)) = args.first() else {
            return Err(ScriptError::Runtime {
                resource: self.resource.clone(),
                message: "GetConvarInt(key, default) requires a string key".to_owned(),
            });
        };
        let default = match args.get(1) {
            Some(JsValue::Int(i)) => *i,
            Some(JsValue::Float(f)) if f.is_finite() => f.trunc() as i64,
            Some(JsValue::Str(s)) => s.trim().parse::<i64>().unwrap_or(0),
            _ => 0,
        };
        let val = host
            .get_convar(key)
            .and_then(|raw| {
                let t = raw.trim();
                if let Ok(i) = t.parse::<i64>() {
                    Some(i)
                } else if let Ok(f) = t.parse::<f64>()
                    && f.is_finite()
                    && f >= (i64::MIN as f64)
                    && f <= (i64::MAX as f64)
                {
                    Some(f.trunc() as i64)
                } else {
                    None
                }
            })
            .unwrap_or(default);
        Ok(JsValue::Int(val))
    }

    fn builtin_set_convar(
        &mut self,
        args: Vec<JsValue>,
        host: &dyn ScriptHostApi,
        scope: ConVarScope,
    ) -> Result<JsValue, ScriptError> {
        if self.side != ScriptSide::Server {
            return Err(ScriptError::PermissionDenied(
                "SetConvar* is restricted to server-side scripts".to_owned(),
            ));
        }
        let Some(JsValue::Str(key)) = args.first() else {
            return Err(ScriptError::Runtime {
                resource: self.resource.clone(),
                message: "SetConvar*(key, value) requires a string key".to_owned(),
            });
        };
        let val = match args.get(1) {
            Some(JsValue::Str(s)) => s.to_string(),
            Some(JsValue::Int(i)) => i.to_string(),
            Some(JsValue::Float(f)) if f.is_finite() => f.to_string(),
            Some(JsValue::Bool(b)) => b.to_string(),
            _ => {
                return Err(ScriptError::Runtime {
                    resource: self.resource.clone(),
                    message: "SetConvar*(key, value) requires a string, number, or boolean value"
                        .to_owned(),
                });
            }
        };
        host.set_convar_scoped(&self.resource, key, &val, scope)?;
        Ok(JsValue::Null)
    }

    fn builtin_set_server_info_alias(
        &mut self,
        convar_key: &str,
        fn_name: &str,
        args: Vec<JsValue>,
        host: &dyn ScriptHostApi,
    ) -> Result<JsValue, ScriptError> {
        if self.side != ScriptSide::Server {
            return Err(ScriptError::PermissionDenied(format!(
                "{fn_name} is restricted to server-side scripts"
            )));
        }
        let Some(JsValue::Str(val)) = args.first() else {
            return Err(ScriptError::Runtime {
                resource: self.resource.clone(),
                message: format!("{fn_name}(name) requires a string argument"),
            });
        };
        host.set_convar_scoped(&self.resource, convar_key, val, ConVarScope::ServerInfo)?;
        Ok(JsValue::Null)
    }

    fn builtin_set_entity_orphan_mode(
        &mut self,
        args: Vec<JsValue>,
        host: &dyn ScriptHostApi,
    ) -> Result<JsValue, ScriptError> {
        if self.side != ScriptSide::Server {
            return Err(ScriptError::PermissionDenied(
                "SetEntityOrphanMode is restricted to server-side scripts".to_owned(),
            ));
        }
        let raw_nid = match args.first() {
            Some(JsValue::Int(n)) => *n,
            Some(JsValue::Float(f)) if f.is_finite() => *f as i64,
            _ => return Ok(JsValue::Null),
        };
        let raw_mode = match args.get(1) {
            Some(JsValue::Int(m)) => *m,
            Some(JsValue::Float(f)) if f.is_finite() => *f as i64,
            _ => {
                return Err(ScriptError::Runtime {
                    resource: self.resource.clone(),
                    message: "SetEntityOrphanMode(netId, mode) requires an integer mode (0, 1, or 2)"
                        .to_owned(),
                });
            }
        };
        let Some(mode) = EntityOrphanMode::from_i64(raw_mode) else {
            return Err(ScriptError::Runtime {
                resource: self.resource.clone(),
                message: format!(
                    "SetEntityOrphanMode: invalid orphan mode {raw_mode} (expected 0, 1, or 2)"
                ),
            });
        };
        if let Ok(nid) = u32::try_from(raw_nid) {
            let net_id = NetEntityId(nid);
            if net_id.is_valid() {
                host.set_entity_orphan_mode(&self.resource, net_id, mode)?;
            }
        }
        Ok(JsValue::Null)
    }

    fn invoke_host_func(
        &mut self,
        hf: JsHostFunc,
        args: Vec<JsValue>,
        host: &dyn ScriptHostApi,
        bridge: &mut Option<&mut dyn ExportBridge>,
    ) -> Result<JsValue, ScriptError> {
        fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
            if s.len() <= max_bytes {
                return s;
            }
            let mut end = max_bytes;
            while end > 0 && !s.is_char_boundary(end) {
                end -= 1;
            }
            &s[..end]
        }

        match hf {
            JsHostFunc::FuncRef(r) => {
                let mut sv_args = Vec::with_capacity(args.len());
                for a in &args {
                    self.charge_copy(a)?;
                    sv_args.push(js_to_script_value(a)?);
                }
                let Some(cb) = bridge.as_deref_mut() else {
                    return Err(ScriptError::Runtime {
                        resource: self.resource.clone(),
                        message: format!(
                            "function reference '{}' can't be called here",
                            r.reference
                        ),
                    });
                };
                let out = cb.call_cross_runtime_export(
                    &self.resource,
                    &r.reference,
                    FUNC_REF_EXPORT,
                    sv_args,
                )?;
                Ok(script_to_js_value(&out))
            }
            JsHostFunc::DeferralKick(token) => {
                let raw = args
                    .first()
                    .map(JsValue::to_display_string)
                    .unwrap_or_default();
                let trimmed = truncate_utf8_bytes(&raw, 512).to_owned();
                host.push_deferral_action(DeferralAction {
                    token,
                    kind: DeferralKind::Done(Some(trimmed)),
                });
                Ok(JsValue::Null)
            }
            JsHostFunc::DeferralDefer(token) => {
                host.push_deferral_action(DeferralAction {
                    token,
                    kind: DeferralKind::Defer,
                });
                Ok(JsValue::Null)
            }
            JsHostFunc::DeferralUpdate(token) => {
                let raw = args
                    .first()
                    .map(JsValue::to_display_string)
                    .unwrap_or_default();
                let trimmed = truncate_utf8_bytes(&raw, 512).to_owned();
                host.push_deferral_action(DeferralAction {
                    token,
                    kind: DeferralKind::Update(trimmed),
                });
                Ok(JsValue::Null)
            }
            JsHostFunc::DeferralDone(token) => {
                let reason = match args.first() {
                    None | Some(JsValue::Null) => None,
                    Some(val) => {
                        let s = val.to_display_string();
                        let clean = truncate_utf8_bytes(s.trim(), 512).to_owned();
                        if clean.is_empty() {
                            None
                        } else {
                            Some(clean)
                        }
                    }
                };
                host.push_deferral_action(DeferralAction {
                    token,
                    kind: DeferralKind::Done(reason),
                });
                Ok(JsValue::Null)
            }
        }
    }

    fn builtin_get_kvp_string(
        &mut self,
        args: Vec<JsValue>,
        host: &dyn ScriptHostApi,
    ) -> Result<JsValue, ScriptError> {
        let Some(JsValue::Str(key)) = args.first() else {
            return Err(ScriptError::Runtime {
                resource: self.resource.clone(),
                message: "GetResourceKvpString(key) requires a string key".to_owned(),
            });
        };
        match host.get_resource_kvp(&self.resource, key)? {
            Some(v) => {
                let s = v.as_string();
                self.charge_alloc(s.len())?;
                Ok(JsValue::Str(s.into()))
            }
            None => Ok(JsValue::Null),
        }
    }

    fn builtin_get_kvp_int(
        &mut self,
        args: Vec<JsValue>,
        host: &dyn ScriptHostApi,
    ) -> Result<JsValue, ScriptError> {
        let Some(JsValue::Str(key)) = args.first() else {
            return Err(ScriptError::Runtime {
                resource: self.resource.clone(),
                message: "GetResourceKvpInt(key) requires a string key".to_owned(),
            });
        };
        let val = host
            .get_resource_kvp(&self.resource, key)?
            .map_or(0_i64, |v| v.as_int());
        Ok(JsValue::Int(val))
    }

    fn builtin_get_kvp_float(
        &mut self,
        args: Vec<JsValue>,
        host: &dyn ScriptHostApi,
    ) -> Result<JsValue, ScriptError> {
        let Some(JsValue::Str(key)) = args.first() else {
            return Err(ScriptError::Runtime {
                resource: self.resource.clone(),
                message: "GetResourceKvpFloat(key) requires a string key".to_owned(),
            });
        };
        let val = host
            .get_resource_kvp(&self.resource, key)?
            .map_or(0.0_f64, |v| v.as_float());
        Ok(JsValue::Float(val))
    }

    fn builtin_set_kvp_string(
        &mut self,
        args: Vec<JsValue>,
        host: &dyn ScriptHostApi,
    ) -> Result<JsValue, ScriptError> {
        let Some(JsValue::Str(key)) = args.first() else {
            return Err(ScriptError::Runtime {
                resource: self.resource.clone(),
                message: "SetResourceKvp(key, value) requires a string key".to_owned(),
            });
        };
        let val = match args.get(1) {
            Some(JsValue::Str(s)) => s.to_string(),
            Some(JsValue::Int(i)) => i.to_string(),
            Some(JsValue::Float(f)) if f.is_finite() => f.to_string(),
            Some(JsValue::Bool(b)) => b.to_string(),
            _ => {
                return Err(ScriptError::Runtime {
                    resource: self.resource.clone(),
                    message: "SetResourceKvp(key, value) requires a string, number, or boolean value"
                        .to_owned(),
                });
            }
        };
        host.set_resource_kvp(&self.resource, key, KvpValue::String(val))?;
        Ok(JsValue::Null)
    }

    fn builtin_set_kvp_int(
        &mut self,
        args: Vec<JsValue>,
        host: &dyn ScriptHostApi,
    ) -> Result<JsValue, ScriptError> {
        let Some(JsValue::Str(key)) = args.first() else {
            return Err(ScriptError::Runtime {
                resource: self.resource.clone(),
                message: "SetResourceKvpInt(key, value) requires a string key".to_owned(),
            });
        };
        let val = match args.get(1) {
            Some(JsValue::Int(i)) => *i,
            Some(JsValue::Float(f)) if f.is_finite() => f.trunc() as i64,
            _ => {
                return Err(ScriptError::Runtime {
                    resource: self.resource.clone(),
                    message: "SetResourceKvpInt(key, value) requires an integer value".to_owned(),
                });
            }
        };
        host.set_resource_kvp(&self.resource, key, KvpValue::Int(val))?;
        Ok(JsValue::Null)
    }

    fn builtin_set_kvp_float(
        &mut self,
        args: Vec<JsValue>,
        host: &dyn ScriptHostApi,
    ) -> Result<JsValue, ScriptError> {
        let Some(JsValue::Str(key)) = args.first() else {
            return Err(ScriptError::Runtime {
                resource: self.resource.clone(),
                message: "SetResourceKvpFloat(key, value) requires a string key".to_owned(),
            });
        };
        let val = match args.get(1) {
            Some(JsValue::Float(f)) => *f,
            Some(JsValue::Int(i)) => *i as f64,
            _ => {
                return Err(ScriptError::Runtime {
                    resource: self.resource.clone(),
                    message: "SetResourceKvpFloat(key, value) requires a numeric value".to_owned(),
                });
            }
        };
        host.set_resource_kvp(&self.resource, key, KvpValue::Float(val))?;
        Ok(JsValue::Null)
    }

    fn builtin_delete_kvp(
        &mut self,
        args: Vec<JsValue>,
        host: &dyn ScriptHostApi,
    ) -> Result<JsValue, ScriptError> {
        let Some(JsValue::Str(key)) = args.first() else {
            return Err(ScriptError::Runtime {
                resource: self.resource.clone(),
                message: "DeleteResourceKvp(key) requires a string key".to_owned(),
            });
        };
        let deleted = host.delete_resource_kvp(&self.resource, key)?;
        Ok(JsValue::Bool(deleted))
    }

    fn builtin_start_find_kvp(
        &mut self,
        args: Vec<JsValue>,
        host: &dyn ScriptHostApi,
    ) -> Result<JsValue, ScriptError> {
        let prefix = match args.first() {
            Some(JsValue::Str(s)) => s.as_ref(),
            Some(JsValue::Null) | None => "",
            _ => {
                return Err(ScriptError::Runtime {
                    resource: self.resource.clone(),
                    message: "StartFindKvp(prefix) requires a string prefix".to_owned(),
                });
            }
        };
        let handle = host.start_find_kvp(&self.resource, prefix)?;
        Ok(JsValue::Int(handle))
    }

    fn builtin_find_kvp(
        &mut self,
        args: Vec<JsValue>,
        host: &dyn ScriptHostApi,
    ) -> Result<JsValue, ScriptError> {
        let handle = match args.first() {
            Some(JsValue::Int(h)) => *h,
            Some(JsValue::Float(f)) if f.is_finite() => f.trunc() as i64,
            _ => {
                return Err(ScriptError::Runtime {
                    resource: self.resource.clone(),
                    message: "FindKvp(handle) requires an integer handle".to_owned(),
                });
            }
        };
        match host.find_kvp(&self.resource, handle)? {
            Some(k) => {
                self.charge_alloc(k.len())?;
                Ok(JsValue::Str(k.into()))
            }
            None => Ok(JsValue::Null),
        }
    }

    fn builtin_end_find_kvp(
        &mut self,
        args: Vec<JsValue>,
        host: &dyn ScriptHostApi,
    ) -> Result<JsValue, ScriptError> {
        let handle = match args.first() {
            Some(JsValue::Int(h)) => *h,
            Some(JsValue::Float(f)) if f.is_finite() => f.trunc() as i64,
            _ => {
                return Err(ScriptError::Runtime {
                    resource: self.resource.clone(),
                    message: "EndFindKvp(handle) requires an integer handle".to_owned(),
                });
            }
        };
        let closed = host.end_find_kvp(&self.resource, handle)?;
        Ok(JsValue::Bool(closed))
    }

    fn builtin_call_export(
        &mut self,
        args: Vec<JsValue>,
        host: &dyn ScriptHostApi,
        bridge: &mut Option<&mut dyn ExportBridge>,
    ) -> Result<JsValue, ScriptError> {
        let (target_res, export_name) = match (args.first(), args.get(1)) {
            (Some(JsValue::Str(r)), Some(JsValue::Str(e))) => (r.to_string(), e.to_string()),
            _ => {
                return Err(ScriptError::Runtime {
                    resource: self.resource.clone(),
                    message: "exports.call(resource, name, ...args) requires resource & export name"
                        .to_owned(),
                });
            }
        };
        let call_args: Vec<JsValue> = args.into_iter().skip(2).collect();

        if target_res == self.resource {
            let func = self
                .exports
                .get(&export_name)
                .cloned()
                .ok_or_else(|| ScriptError::ExportNotFound {
                    resource: target_res.clone(),
                    export: export_name.clone(),
                })?;
            return self.invoke_func(&func, call_args, host, bridge);
        }

        let mut sv_args = Vec::with_capacity(call_args.len());
        for a in &call_args {
            self.charge_copy(a)?;
            sv_args.push(js_to_script_value(a)?);
        }

        if let Some(cb) = bridge.as_deref_mut() {
            let out =
                cb.call_cross_runtime_export(&self.resource, &target_res, &export_name, sv_args)?;
            Ok(script_to_js_value(&out))
        } else {
            Err(ScriptError::ExportNotFound {
                resource: target_res,
                export: export_name,
            })
        }
    }
}

fn js_equal(a: &JsValue, b: &JsValue) -> bool {
    match (a, b) {
        (JsValue::Null, JsValue::Null) => true,
        (JsValue::Bool(x), JsValue::Bool(y)) => x == y,
        (JsValue::Int(x), JsValue::Int(y)) => x == y,
        (JsValue::Float(x), JsValue::Float(y)) => x == y,
        (JsValue::Int(x), JsValue::Float(y)) => (*x as f64) == *y,
        (JsValue::Float(x), JsValue::Int(y)) => *x == (*y as f64),
        (JsValue::Str(x), JsValue::Str(y)) => x == y,
        _ => false,
    }
}

fn js_cmp(a: &JsValue, b: &JsValue) -> Option<i8> {
    match (a, b) {
        (JsValue::Int(x), JsValue::Int(y)) => Some(x.cmp(y) as i8),
        (JsValue::Str(x), JsValue::Str(y)) => Some(x.cmp(y) as i8),
        _ => {
            let x = a.as_f64()?;
            let y = b.as_f64()?;
            x.partial_cmp(&y).map(|o| o as i8)
        }
    }
}

pub fn json_stringify(val: &JsValue, depth: usize) -> Result<String, String> {
    let mut out = String::new();
    json_stringify_bounded(val, depth, &mut out, usize::MAX)?;
    Ok(out)
}

fn push_json_bounded(out: &mut String, s: &str, max_bytes: usize) -> Result<(), String> {
    if out.len().saturating_add(s.len()) > max_bytes {
        return Err("JSON.stringify exceeded memory cap".to_owned());
    }
    out.push_str(s);
    Ok(())
}

fn json_stringify_bounded(
    val: &JsValue,
    depth: usize,
    out: &mut String,
    max_bytes: usize,
) -> Result<(), String> {
    if depth > MAX_JSON_DEPTH {
        return Err("JSON nesting depth exceeded".to_owned());
    }
    match val {
        JsValue::Null | JsValue::Func(_) | JsValue::HostFunc(_) => {
            push_json_bounded(out, "null", max_bytes)
        }
        JsValue::Bool(b) => push_json_bounded(out, if *b { "true" } else { "false" }, max_bytes),
        JsValue::Int(n) => push_json_bounded(out, &n.to_string(), max_bytes),
        JsValue::Float(f) => {
            if f.is_finite() {
                push_json_bounded(out, &f.to_string(), max_bytes)
            } else {
                push_json_bounded(out, "null", max_bytes)
            }
        }
        JsValue::Str(s) => {
            if out.len().saturating_add(s.len()).saturating_add(2) > max_bytes {
                return Err("JSON.stringify exceeded memory cap".to_owned());
            }
            let escaped = escape_json_str(s);
            push_json_bounded(out, &escaped, max_bytes)
        }
        JsValue::Array(items) => {
            push_json_bounded(out, "[", max_bytes)?;
            for (i, it) in items.iter().enumerate() {
                if i > 0 {
                    push_json_bounded(out, ",", max_bytes)?;
                }
                json_stringify_bounded(it, depth + 1, out, max_bytes)?;
            }
            push_json_bounded(out, "]", max_bytes)
        }
        JsValue::Object(map) => {
            push_json_bounded(out, "{", max_bytes)?;
            for (i, (k, v)) in map.iter().enumerate() {
                if i > 0 {
                    push_json_bounded(out, ",", max_bytes)?;
                }
                if out.len().saturating_add(k.len()).saturating_add(3) > max_bytes {
                    return Err("JSON.stringify exceeded memory cap".to_owned());
                }
                let escaped_k = escape_json_str(k);
                push_json_bounded(out, &escaped_k, max_bytes)?;
                push_json_bounded(out, ":", max_bytes)?;
                json_stringify_bounded(v, depth + 1, out, max_bytes)?;
            }
            push_json_bounded(out, "}", max_bytes)
        }
    }
}

fn escape_json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

pub fn json_parse(src: &str) -> Result<JsValue, String> {
    let mut p = JsonParser {
        bytes: src.as_bytes(),
        src,
        pos: 0,
        depth: 0,
    };
    p.skip_ws();
    let v = p.parse_value()?;
    p.skip_ws();
    if p.pos != p.bytes.len() {
        return Err("trailing characters in JSON".to_owned());
    }
    Ok(v)
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    src: &'a str,
    pos: usize,
    depth: usize,
}

impl<'a> JsonParser<'a> {
    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
    }

    fn parse_value(&mut self) -> Result<JsValue, String> {
        self.depth += 1;
        if self.depth > MAX_JSON_DEPTH {
            return Err("JSON nesting depth exceeded".to_owned());
        }
        self.skip_ws();
        let res = match self.bytes.get(self.pos).copied() {
            Some(b'n') if self.src[self.pos..].starts_with("null") => {
                self.pos += 4;
                Ok(JsValue::Null)
            }
            Some(b't') if self.src[self.pos..].starts_with("true") => {
                self.pos += 4;
                Ok(JsValue::Bool(true))
            }
            Some(b'f') if self.src[self.pos..].starts_with("false") => {
                self.pos += 5;
                Ok(JsValue::Bool(false))
            }
            Some(b'"') => self.parse_string().map(|s| JsValue::Str(s.into())),
            Some(b'[') => self.parse_array(),
            Some(b'{') => self.parse_object(),
            Some(b'-' | b'0'..=b'9') => self.parse_number(),
            _ => Err("invalid JSON value".to_owned()),
        };
        self.depth -= 1;
        res
    }

    fn parse_string(&mut self) -> Result<String, String> {
        self.pos += 1; // skip '"'
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let c = self.src[self.pos..].chars().next().unwrap();
            self.pos += c.len_utf8();
            if c == '"' {
                return Ok(out);
            }
            if c == '\\' {
                let esc = self.src[self.pos..]
                    .chars()
                    .next()
                    .ok_or_else(|| "unterminated JSON escape".to_owned())?;
                self.pos += esc.len_utf8();
                match esc {
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    '/' => out.push('/'),
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    other => out.push(other),
                }
            } else {
                out.push(c);
            }
        }
        Err("unterminated JSON string".to_owned())
    }

    fn parse_number(&mut self) -> Result<JsValue, String> {
        let start = self.pos;
        if self.bytes.get(self.pos) == Some(&b'-') {
            self.pos += 1;
        }
        while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_digit() {
            self.pos += 1;
        }
        let mut is_float = false;
        if self.bytes.get(self.pos) == Some(&b'.') {
            is_float = true;
            self.pos += 1;
            while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_digit() {
                self.pos += 1;
            }
        }
        let lex = &self.src[start..self.pos];
        if is_float {
            lex.parse::<f64>()
                .map(JsValue::Float)
                .map_err(|_| format!("invalid JSON float '{lex}'"))
        } else {
            lex.parse::<i64>()
                .map(JsValue::Int)
                .map_err(|_| format!("invalid JSON int '{lex}'"))
        }
    }

    fn parse_array(&mut self) -> Result<JsValue, String> {
        self.pos += 1; // '['
        let mut items = Vec::new();
        loop {
            self.skip_ws();
            if self.bytes.get(self.pos) == Some(&b']') {
                self.pos += 1;
                return Ok(JsValue::Array(Arc::new(items)));
            }
            items.push(self.parse_value()?);
            self.skip_ws();
            match self.bytes.get(self.pos) {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(JsValue::Array(Arc::new(items)));
                }
                _ => return Err("expected ',' or ']' in JSON array".to_owned()),
            }
        }
    }

    fn parse_object(&mut self) -> Result<JsValue, String> {
        self.pos += 1; // '{'
        let mut map = BTreeMap::new();
        loop {
            self.skip_ws();
            if self.bytes.get(self.pos) == Some(&b'}') {
                self.pos += 1;
                return Ok(JsValue::Object(Arc::new(map)));
            }
            if self.bytes.get(self.pos) != Some(&b'"') {
                return Err("expected string key in JSON object".to_owned());
            }
            let key = self.parse_string()?;
            if matches!(key.as_str(), "__proto__" | "prototype" | "constructor") {
                return Err(format!("forbidden JSON key '{key}' blocked in sandbox"));
            }
            self.skip_ws();
            if self.bytes.get(self.pos) != Some(&b':') {
                return Err("expected ':' in JSON object".to_owned());
            }
            self.pos += 1;
            let val = self.parse_value()?;
            map.insert(key, val);
            self.skip_ws();
            match self.bytes.get(self.pos) {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(JsValue::Object(Arc::new(map)));
                }
                _ => return Err("expected ',' or '}' in JSON object".to_owned()),
            }
        }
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
