//! Sandboxed, step-metered, memory-bounded evaluator for the AmericasM JS-subset runtime.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::time::Instant;

use americasm_proto::{EventTarget, PlayerId};
use americasm_scripting::{RESERVED_SYSTEM_EVENT_PREFIX, ScriptError, ScriptHostApi, ScriptValue};

use crate::parser::{AssignOp, BinaryOp, Expr, Stmt, UnaryOp};

/// Maximum nested JS function call depth.
pub const MAX_JS_CALL_DEPTH: usize = 32;

/// Maximum event handlers registered per JS resource VM.
pub const MAX_JS_EVENT_HANDLERS: usize = 128;

/// Maximum exports registered per JS resource VM.
pub const MAX_JS_EXPORTS: usize = 64;

/// Maximum JSON / value nesting depth.
const MAX_JSON_DEPTH: usize = 16;

/// Sandbox configuration for a JS resource VM.
#[derive(Clone, Debug)]
pub struct JsSandboxConfig {
    /// Maximum interpreter steps allowed per single turn (load/event/export/tick).
    pub step_budget: u64,
    /// Soft time budget in microseconds reported in watchdog errors.
    pub hard_budget_us: u64,
    /// Hard memory ceiling per VM in bytes (default `16 MiB`).
    pub max_memory_bytes: usize,
}

impl Default for JsSandboxConfig {
    fn default() -> Self {
        Self {
            step_budget: 100_000,
            hard_budget_us: 2_000,
            max_memory_bytes: 16 * 1024 * 1024,
        }
    }
}

/// Trait used to resolve `exports.call(resource, name, ...args)` across runtimes.
pub trait ExportBridge {
    fn call_cross_runtime_export(
        &mut self,
        resource: &str,
        export: &str,
        args: Vec<ScriptValue>,
    ) -> Result<ScriptValue, ScriptError>;
}

impl<F> ExportBridge for F
where
    F: FnMut(&str, &str, Vec<ScriptValue>) -> Result<ScriptValue, ScriptError>,
{
    fn call_cross_runtime_export(
        &mut self,
        resource: &str,
        export: &str,
        args: Vec<ScriptValue>,
    ) -> Result<ScriptValue, ScriptError> {
        self(resource, export, args)
    }
}

#[derive(Clone, Debug)]
pub struct JsFunc {
    pub params: Vec<String>,
    pub body: Vec<Stmt>,
}

#[derive(Clone, Debug)]
pub enum JsValue {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    Array(Vec<JsValue>),
    Object(BTreeMap<String, JsValue>),
    Func(JsFunc),
}

impl JsValue {
    pub fn is_truthy(&self) -> bool {
        match self {
            JsValue::Null => false,
            JsValue::Bool(b) => *b,
            JsValue::Int(n) => *n != 0,
            JsValue::Float(f) => *f != 0.0 && !f.is_nan(),
            JsValue::Str(s) => !s.is_empty(),
            JsValue::Array(_) | JsValue::Object(_) | JsValue::Func(_) => true,
        }
    }

    pub fn type_name(&self) -> &'static str {
        match self {
            JsValue::Null => "object",
            JsValue::Bool(_) => "boolean",
            JsValue::Int(_) | JsValue::Float(_) => "number",
            JsValue::Str(_) => "string",
            JsValue::Array(_) | JsValue::Object(_) => "object",
            JsValue::Func(_) => "function",
        }
    }

    pub fn to_display_string(&self) -> String {
        match self {
            JsValue::Null => "null".to_owned(),
            JsValue::Bool(b) => b.to_string(),
            JsValue::Int(n) => n.to_string(),
            JsValue::Float(f) => f.to_string(),
            JsValue::Str(s) => s.clone(),
            JsValue::Array(_) | JsValue::Object(_) => json_stringify(self, 0).unwrap_or_else(|_| "[object]".to_owned()),
            JsValue::Func(_) => "[Function]".to_owned(),
        }
    }

    pub fn approx_bytes(&self) -> usize {
        match self {
            JsValue::Null | JsValue::Bool(_) | JsValue::Int(_) | JsValue::Float(_) => 16,
            JsValue::Str(s) => 24 + s.len(),
            JsValue::Array(items) => 24 + items.iter().map(Self::approx_bytes).sum::<usize>(),
            JsValue::Object(map) => {
                32 + map
                    .iter()
                    .map(|(k, v)| k.len() + v.approx_bytes())
                    .sum::<usize>()
            }
            JsValue::Func(_) => 64,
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
        JsValue::Null | JsValue::Func(_) => Ok(ScriptValue::Null),
        JsValue::Bool(b) => Ok(ScriptValue::Bool(*b)),
        JsValue::Int(n) => Ok(ScriptValue::Int(*n)),
        JsValue::Float(f) => Ok(ScriptValue::Float(*f)),
        JsValue::Str(s) => Ok(ScriptValue::Str(s.clone())),
        JsValue::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(js_to_script_value(item)?);
            }
            Ok(ScriptValue::Array(out))
        }
        JsValue::Object(map) => {
            let mut out = BTreeMap::new();
            for (k, v) in map {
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
        ScriptValue::Str(s) => JsValue::Str(s.clone()),
        ScriptValue::Bytes(b) => JsValue::Str(String::from_utf8_lossy(b).into_owned()),
        ScriptValue::Array(items) => JsValue::Array(items.iter().map(script_to_js_value).collect()),
        ScriptValue::Map(map) => JsValue::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), script_to_js_value(v)))
                .collect(),
        ),
    }
}

#[derive(Clone, Debug)]
struct VarBinding {
    value: JsValue,
    is_const: bool,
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
    pub config: JsSandboxConfig,
    scopes: Vec<BTreeMap<String, VarBinding>>,
    pub net_events: BTreeMap<String, Vec<JsFunc>>,
    pub local_events: BTreeMap<String, Vec<JsFunc>>,
    pub exports: BTreeMap<String, JsFunc>,
    steps_used: u64,
    turn_start: Instant,
    call_depth: usize,
    estimated_memory: usize,
}

impl JsResourceVm {
    pub fn new(resource: String, config: JsSandboxConfig) -> Self {
        Self {
            resource,
            config,
            scopes: vec![BTreeMap::new()],
            net_events: BTreeMap::new(),
            local_events: BTreeMap::new(),
            exports: BTreeMap::new(),
            steps_used: 0,
            turn_start: Instant::now(),
            call_depth: 0,
            estimated_memory: 0,
        }
    }

    pub fn estimated_memory_bytes(&self) -> usize {
        self.estimated_memory
    }

    fn reset_turn(&mut self) {
        self.steps_used = 0;
        self.turn_start = Instant::now();
        self.call_depth = 0;
        self.recompute_live_memory();
    }

    fn recompute_live_memory(&mut self) {
        let mut live: usize = 0;
        for scope in &self.scopes {
            for (k, binding) in scope {
                live = live
                    .saturating_add(k.len())
                    .saturating_add(binding.value.approx_bytes());
            }
        }
        self.estimated_memory = live;
    }

    fn pop_scope(&mut self) {
        self.scopes.pop();
        self.recompute_live_memory();
    }

    fn tick_step(&mut self) -> Result<(), ScriptError> {
        self.steps_used += 1;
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
            frame.insert(
                param.clone(),
                VarBinding {
                    value: val,
                    is_const: false,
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

    fn exec_stmt(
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
                self.charge_memory(val.approx_bytes())?;
                if let Some(scope) = self.scopes.last_mut() {
                    scope.insert(
                        name.clone(),
                        VarBinding {
                            value: val,
                            is_const: *is_const,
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
                if let Some(scope) = self.scopes.last_mut() {
                    scope.insert(
                        name.clone(),
                        VarBinding {
                            value: func,
                            is_const: false,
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
                let items = match iter_val {
                    JsValue::Array(arr) => arr,
                    JsValue::Str(s) => s.chars().map(|c| JsValue::Str(c.to_string())).collect(),
                    _ => Vec::new(),
                };
                for item in items {
                    self.tick_step()?;
                    let mut frame = BTreeMap::new();
                    frame.insert(
                        var_name.clone(),
                        VarBinding {
                            value: item,
                            is_const: false,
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
        let new_bytes = value.approx_bytes();
        let old_bytes = self
            .scopes
            .iter()
            .rev()
            .find_map(|s| s.get(name).map(|b| b.value.approx_bytes()))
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
                return Ok(());
            }
        }
        if let Some(global) = self.scopes.first_mut() {
            global.insert(
                name.to_owned(),
                VarBinding {
                    value,
                    is_const: false,
                },
            );
        }
        Ok(())
    }

    fn eval_expr(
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
                let val = JsValue::Array(out);
                self.charge_memory(val.approx_bytes())?;
                Ok(val)
            }
            Expr::Object(props) => {
                let mut map = BTreeMap::new();
                for (k, v) in props {
                    self.check_safe_prop(k)?;
                    let val = self.eval_expr(v, host, bridge)?;
                    map.insert(k.clone(), val);
                }
                let val = JsValue::Object(map);
                self.charge_memory(val.approx_bytes())?;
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
                    UnaryOp::Typeof => Ok(JsValue::Str(v.type_name().to_owned())),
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
                        Ok(map.get(&k).cloned().unwrap_or(JsValue::Null))
                    }
                    (JsValue::Str(s), JsValue::Int(i)) if i >= 0 => Ok(s
                        .chars()
                        .nth(i as usize)
                        .map(|c| JsValue::Str(c.to_string()))
                        .unwrap_or(JsValue::Null)),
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
                if let Expr::Ident(obj_name) = object.as_ref() {
                    let mut current = self.get_var(obj_name).unwrap_or_else(|| JsValue::Object(BTreeMap::new()));
                    if let JsValue::Object(ref mut map) = current {
                        map.insert(property.clone(), val);
                        return self.set_var(obj_name, current);
                    }
                }
                Err(ScriptError::Runtime {
                    resource: self.resource.clone(),
                    message: format!("cannot assign property '{property}' on non-object"),
                })
            }
            Expr::Index { object, index } => {
                let idx = self.eval_expr(index, host, bridge)?;
                if let Expr::Ident(obj_name) = object.as_ref() {
                    let mut current = self.get_var(obj_name).unwrap_or(JsValue::Null);
                    match (&mut current, idx) {
                        (JsValue::Array(arr), JsValue::Int(i)) if i >= 0 => {
                            let u = i as usize;
                            if u < arr.len() {
                                arr[u] = val;
                            } else if u == arr.len() {
                                arr.push(val);
                            }
                            return self.set_var(obj_name, current);
                        }
                        (JsValue::Object(map), JsValue::Str(k)) => {
                            self.check_safe_prop(&k)?;
                            map.insert(k, val);
                            return self.set_var(obj_name, current);
                        }
                        _ => {}
                    }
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
        match op {
            BinaryOp::Add => match (l, r) {
                (JsValue::Int(a), JsValue::Int(b)) => Ok(JsValue::Int(a.saturating_add(b))),
                (JsValue::Str(a), JsValue::Str(b)) => {
                    let total = a.len().saturating_add(b.len());
                    self.charge_memory(total)?;
                    let mut s = String::with_capacity(total);
                    s.push_str(&a);
                    s.push_str(&b);
                    Ok(JsValue::Str(s))
                }
                (JsValue::Str(a), b) => {
                    let b_str = b.to_display_string();
                    let total = a.len().saturating_add(b_str.len());
                    self.charge_memory(total)?;
                    let mut s = String::with_capacity(total);
                    s.push_str(&a);
                    s.push_str(&b_str);
                    Ok(JsValue::Str(s))
                }
                (a, JsValue::Str(b)) => {
                    let a_str = a.to_display_string();
                    let total = a_str.len().saturating_add(b.len());
                    self.charge_memory(total)?;
                    let mut s = String::with_capacity(total);
                    s.push_str(&a_str);
                    s.push_str(&b);
                    Ok(JsValue::Str(s))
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
                        self.charge_memory(out.len())?;
                        return Ok(JsValue::Str(out));
                    }
                    ("JSON", "parse") => {
                        let s = args
                            .first()
                            .map(JsValue::to_display_string)
                            .unwrap_or_default();
                        let parsed = json_parse(&s).map_err(|m| ScriptError::Runtime {
                            resource: self.resource.clone(),
                            message: m,
                        })?;
                        self.charge_memory(parsed.approx_bytes())?;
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
                        (JsValue::Array(mut arr), "push") => {
                            for item in args {
                                self.charge_memory(item.approx_bytes())?;
                                arr.push(item);
                            }
                            let len = arr.len() as i64;
                            self.set_var(ns, JsValue::Array(arr))?;
                            return Ok(JsValue::Int(len));
                        }
                        (JsValue::Array(arr), "join") => {
                            let sep = args
                                .first()
                                .map(JsValue::to_display_string)
                                .unwrap_or_else(|| ",".to_owned());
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
                            self.charge_memory(total_len)?;
                            let mut joined = String::with_capacity(total_len);
                            for (i, piece) in parts.iter().enumerate() {
                                if i > 0 {
                                    joined.push_str(&sep);
                                }
                                joined.push_str(piece);
                            }
                            return Ok(JsValue::Str(joined));
                        }
                        (JsValue::Str(s), "toUpperCase") => {
                            return Ok(JsValue::Str(s.to_uppercase()));
                        }
                        (JsValue::Str(s), "toLowerCase") => {
                            return Ok(JsValue::Str(s.to_lowercase()));
                        }
                        (JsValue::Str(s), "trim") => {
                            return Ok(JsValue::Str(s.trim().to_owned()));
                        }
                        (JsValue::Str(s), "includes") => {
                            let needle = args
                                .first()
                                .map(JsValue::to_display_string)
                                .unwrap_or_default();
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
                "GetCurrentResourceName" => return Ok(JsValue::Str(self.resource.clone())),
                "RegisterNetEvent" => return self.builtin_register_event(args, true),
                "AddEventHandler" => return self.builtin_register_event(args, false),
                "onResourceStart" => return self.builtin_lifecycle_hook("onResourceStart", args),
                "onResourceStop" => return self.builtin_lifecycle_hook("onResourceStop", args),
                "TriggerEvent" => return self.builtin_trigger_local_event(args, host),
                "TriggerClientEvent" => return self.builtin_trigger_client_event(args, host),
                "TriggerServerEvent" => return self.builtin_trigger_server_event(args, host),
                "exports" => return self.builtin_register_export(args),
                _ => {
                    if let Some(JsValue::Func(func)) = self.get_var(name) {
                        return self.invoke_func(&func, args, host, bridge);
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
            _ => Err(ScriptError::Runtime {
                resource: self.resource.clone(),
                message: "attempted to call a non-function value".to_owned(),
            }),
        }
    }

    fn builtin_print(
        &self,
        args: Vec<JsValue>,
        host: &dyn ScriptHostApi,
    ) -> Result<JsValue, ScriptError> {
        let msg = args
            .iter()
            .map(JsValue::to_display_string)
            .collect::<Vec<_>>()
            .join(" ");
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
        if is_net && event_name.starts_with(RESERVED_SYSTEM_EVENT_PREFIX) {
            return Err(ScriptError::SandboxViolation(format!(
                "cannot register reserved system NetEvent '{event_name}'"
            )));
        }
        let total: usize = self.net_events.values().map(Vec::len).sum::<usize>()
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
            map.entry(event_name.clone()).or_default().push(func.clone());
        } else if is_net {
            self.net_events.entry(event_name.clone()).or_default();
        }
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
        &self,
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
            sv_args.push(js_to_script_value(a)?);
        }
        host.trigger_local_event(&self.resource, name, sv_args)?;
        Ok(JsValue::Null)
    }

    fn builtin_trigger_client_event(
        &self,
        args: Vec<JsValue>,
        host: &dyn ScriptHostApi,
    ) -> Result<JsValue, ScriptError> {
        let Some(JsValue::Str(name)) = args.first() else {
            return Err(ScriptError::Runtime {
                resource: self.resource.clone(),
                message: "TriggerClientEvent requires event name string".to_owned(),
            });
        };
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
            sv_args.push(js_to_script_value(a)?);
        }
        host.trigger_client_event(&self.resource, name, target, sv_args)?;
        Ok(JsValue::Null)
    }

    fn builtin_trigger_server_event(
        &self,
        args: Vec<JsValue>,
        host: &dyn ScriptHostApi,
    ) -> Result<JsValue, ScriptError> {
        let Some(JsValue::Str(name)) = args.first() else {
            return Err(ScriptError::Runtime {
                resource: self.resource.clone(),
                message: "TriggerServerEvent requires event name string".to_owned(),
            });
        };
        let mut sv_args = Vec::with_capacity(args.len().saturating_sub(1));
        for a in args.iter().skip(1) {
            sv_args.push(js_to_script_value(a)?);
        }
        host.trigger_server_event(&self.resource, name, sv_args)?;
        Ok(JsValue::Null)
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
        if self.exports.len() >= MAX_JS_EXPORTS && !self.exports.contains_key(name) {
            return Err(ScriptError::SandboxViolation(format!(
                "exceeded max exports ({MAX_JS_EXPORTS})"
            )));
        }
        self.exports.insert(name.clone(), func.clone());
        Ok(JsValue::Null)
    }

    fn builtin_call_export(
        &mut self,
        args: Vec<JsValue>,
        host: &dyn ScriptHostApi,
        bridge: &mut Option<&mut dyn ExportBridge>,
    ) -> Result<JsValue, ScriptError> {
        let (target_res, export_name) = match (args.first(), args.get(1)) {
            (Some(JsValue::Str(r)), Some(JsValue::Str(e))) => (r.clone(), e.clone()),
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
            sv_args.push(js_to_script_value(a)?);
        }

        if let Some(cb) = bridge.as_deref_mut() {
            let out = cb.call_cross_runtime_export(&target_res, &export_name, sv_args)?;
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
        JsValue::Null | JsValue::Func(_) => push_json_bounded(out, "null", max_bytes),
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
            Some(b'"') => self.parse_string().map(JsValue::Str),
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
                return Ok(JsValue::Array(items));
            }
            items.push(self.parse_value()?);
            self.skip_ws();
            match self.bytes.get(self.pos) {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(JsValue::Array(items));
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
                return Ok(JsValue::Object(map));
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
                    return Ok(JsValue::Object(map));
                }
                _ => return Err("expected ',' or '}' in JSON object".to_owned()),
            }
        }
    }
}
