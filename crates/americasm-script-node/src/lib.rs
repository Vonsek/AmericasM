//! Node.js resources on the server: one `node` process per resource, running the resource's
//! JavaScript server scripts over its Lua script API.
//!
//! A resource lists `.js` / `.mjs` / `.cjs` files (or TypeScript: `.ts` / `.mts` / `.cts`, whose
//! types Node strips as it loads them) among its server (or shared) scripts. The
//! server starts `node` with the bootstrap in `bootstrap.js` in the resource's folder, so
//! `require` finds the resource's own `node_modules`. What the scripts call (`emitNet`,
//! `exports.bank.pay`, `GetPlayerName`, ...) is the resource's Lua API, reached through one
//! bridge: Node sees the same natives, events and exports as Lua and C#.
//!
//! The bridge is newline-separated JSON on the process's stdin and stdout (the bootstrap moves
//! `console` and `process.stdout` to the server log so nothing else is written there). Values
//! cross as in the C# bridge: `{"__fn": id}` is a JavaScript function (made into a Lua function
//! that calls it), `{"__luafn": ref}` a Lua function handed to JavaScript, `{"__vec": [..]}` a
//! vector.
//!
//! Every call into Lua happens on the server's simulation thread. Calls Node makes while the
//! server is waiting on it (an event handler, an export) are answered at once; calls it makes on
//! its own (a timer, an HTTP reply, a database promise) are answered on the resource's next tick,
//! back to back while they keep coming.
//!
//! Node has no sandbox: a Node resource can do whatever the server's user account can (files,
//! network, other programs), and the Lua watchdog cannot stop it. The server runs them only when
//! its owner names them in `allow_node_resources`.

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use americasm_script_cs::json::J;
use americasm_script_lua::AssemblyLoader;
use americasm_script_lua::sandbox::credit_trusted_native;
use mlua::{Lua, MultiValue, Value};

/// The JavaScript side of the bridge, run with `node -e`.
pub const BOOTSTRAP: &str = include_str!("bootstrap.js");

/// Oldest Node.js major version the bridge runs on.
pub const MIN_NODE_MAJOR: u32 = 22;

/// Deepest nesting copied between the languages.
const MAX_DEPTH: usize = 32;
/// How long the server waits for one call into JavaScript before giving up on it.
const CALL_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a resource's scripts may take to load (including their top-level `await`s).
const LOAD_TIMEOUT: Duration = Duration::from_secs(60);
/// Longest a resource's tick spends answering calls Node made on its own.
const PUMP_BUDGET: Duration = Duration::from_millis(8);
/// How long a tick keeps listening for the next call of a burst.
const PUMP_LINGER: Duration = Duration::from_micros(1500);
/// Most lines of Node's own error output kept between ticks.
const MAX_STDERR_LINES: usize = 512;
/// Hard byte cap on a single bridge stdout line (16 MiB) so a misbehaving child cannot OOM the host.
const MAX_STDOUT_LINE_BYTES: usize = 16 * 1024 * 1024;
/// Hard byte cap on a single stderr line (16 KiB).
const MAX_STDERR_LINE_BYTES: usize = 16 * 1024;

/// Reads one newline-terminated line, keeping at most `max_bytes` (the remainder of an
/// oversized line is discarded up to `\n`). A single trailing `\r` before `\n` is stripped
/// without counting against `max_bytes`. Returns `Ok(None)` at EOF.
fn read_line_bounded(
    reader: &mut impl BufRead,
    max_bytes: usize,
) -> std::io::Result<Option<(String, bool)>> {
    let mut buf = Vec::new();
    let mut truncated = false;
    let mut pending_cr = false;
    loop {
        let avail = match reader.fill_buf() {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if avail.is_empty() {
            if pending_cr && !truncated {
                if buf.len() < max_bytes {
                    buf.push(b'\r');
                } else {
                    truncated = true;
                }
            }
            if buf.is_empty() && !truncated {
                return Ok(None);
            }
            break;
        }
        let nl = avail.iter().position(|&b| b == b'\n');
        let take = nl.map_or(avail.len(), |i| i + 1);
        let mut chunk = nl.map_or(avail, |i| &avail[..i]);
        if !truncated {
            if nl.is_some() && chunk.is_empty() && pending_cr {
                pending_cr = false;
            } else {
                if pending_cr {
                    pending_cr = false;
                    if buf.len() < max_bytes {
                        buf.push(b'\r');
                    } else {
                        truncated = true;
                    }
                }
                if nl.is_some() && chunk.last() == Some(&b'\r') {
                    chunk = &chunk[..chunk.len() - 1];
                } else if nl.is_none() && chunk.last() == Some(&b'\r') {
                    chunk = &chunk[..chunk.len() - 1];
                    pending_cr = true;
                }
                if !truncated {
                    let room = max_bytes.saturating_sub(buf.len());
                    if chunk.len() <= room {
                        buf.extend_from_slice(chunk);
                    } else {
                        buf.extend_from_slice(&chunk[..room]);
                        truncated = true;
                    }
                }
            }
        }
        reader.consume(take);
        if nl.is_some() {
            break;
        }
    }
    Ok(Some((String::from_utf8_lossy(&buf).into_owned(), truncated)))
}

fn locked<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

thread_local! {
    /// When the server started waiting on Node (or last came back from Lua); `None` in Lua.
    static IN_NODE: std::cell::Cell<Option<Instant>> = const { std::cell::Cell::new(None) };
}

/// Runs a wait on Node. Its time, up to each call back into Lua, is credited to the Lua watchdog
/// (which cannot stop Node) so that only Lua's own time counts against the resource.
fn in_node<R>(f: impl FnOnce() -> R) -> R {
    let outer = IN_NODE.replace(Some(Instant::now()));
    let r = f();
    if let Some(since) = IN_NODE.get() {
        credit_trusted_native(since);
    }
    IN_NODE.set(outer);
    r
}

/// Runs a call from Node into Lua (see [`in_node`]).
fn from_node<R>(f: impl FnOnce() -> R) -> R {
    if let Some(since) = IN_NODE.take() {
        credit_trusted_native(since);
    }
    let r = f();
    if IN_NODE.get().is_none() {
        IN_NODE.set(Some(Instant::now()));
    }
    r
}

/// The Node.js binary to run: `configured` if set, else `node` on the PATH.
pub fn node_command(configured: &str) -> PathBuf {
    if configured.trim().is_empty() {
        PathBuf::from(if cfg!(windows) { "node.exe" } else { "node" })
    } else {
        PathBuf::from(configured.trim())
    }
}

/// Checks that `node` runs and is new enough; its version text. Checked once per binary.
pub fn check_node(node: &Path) -> Result<String, String> {
    static SEEN: OnceLock<Mutex<HashMap<PathBuf, Result<String, String>>>> = OnceLock::new();
    let mut seen = locked(SEEN.get_or_init(|| Mutex::new(HashMap::new())));
    seen.entry(node.to_path_buf())
        .or_insert_with(|| {
            let out = Command::new(node)
                .arg("--version")
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output()
                .map_err(|e| {
                    format!(
                        "Node.js was not found ({}: {e}); install Node.js {MIN_NODE_MAJOR} or newer, or set node_path",
                        node.display()
                    )
                })?;
            let version = String::from_utf8_lossy(&out.stdout).trim().to_owned();
            let major = version
                .trim_start_matches('v')
                .split('.')
                .next()
                .and_then(|m| m.parse::<u32>().ok())
                .unwrap_or(0);
            if major < MIN_NODE_MAJOR {
                return Err(format!(
                    "Node.js {version} is too old; Node resources need {MIN_NODE_MAJOR} or newer"
                ));
            }
            Ok(version)
        })
        .clone()
}

/// Installs a resource's npm packages when it has a `package.json` and no `node_modules` yet.
fn npm_install(node: &Path, root: &Path) -> Result<(), String> {
    if !root.join("package.json").is_file() || root.join("node_modules").exists() {
        return Ok(());
    }
    let npm_name = if cfg!(windows) { "npm.cmd" } else { "npm" };
    // npm beside the configured node first (an installed Node.js keeps them together).
    let npm = node
        .parent()
        .map(|d| d.join(npm_name))
        .filter(|p| p.is_file())
        .unwrap_or_else(|| PathBuf::from(npm_name));
    let verb = if root.join("package-lock.json").is_file() {
        "ci"
    } else {
        "install"
    };
    let out = Command::new(&npm)
        .args([verb, "--omit=dev", "--no-audit", "--no-fund"])
        .current_dir(root)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("npm could not run ({}: {e})", npm.display()))?;
    if out.status.success() {
        return Ok(());
    }
    let err = String::from_utf8_lossy(&out.stderr);
    let tail: Vec<&str> = err.lines().rev().take(6).collect();
    Err(format!(
        "npm {verb} failed: {}",
        tail.into_iter().rev().collect::<Vec<_>>().join(" | ")
    ))
}

/// Messages from Node, and what its process is doing.
struct Io {
    stdin: Option<ChildStdin>,
    lines: Receiver<String>,
    /// Answers that came while the server waited for another one, by id.
    stash: HashMap<i64, J>,
}

/// One resource's Node process and the bridge's state.
struct Shared {
    resource: String,
    io: Mutex<Io>,
    /// Lua functions handed to JavaScript.
    refs: Mutex<HashMap<i64, mlua::Function>>,
    next_id: AtomicI64,
    /// Node's own error output, written to the log on the next tick.
    stderr: Arc<Mutex<VecDeque<String>>>,
    dead: AtomicBool,
}

enum Got {
    Line(String),
    Timeout,
    Gone,
}

impl Shared {
    fn send(&self, msg: &J) -> Result<(), String> {
        let mut io = locked(&self.io);
        let stdin = io.stdin.as_mut().ok_or("the Node process has stopped")?;
        let mut line = msg.write();
        line.push('\n');
        stdin
            .write_all(line.as_bytes())
            .and_then(|_| stdin.flush())
            .map_err(|_| {
                self.dead.store(true, Ordering::Relaxed);
                "the Node process has stopped".to_owned()
            })
    }

    fn recv(&self, timeout: Duration) -> Got {
        let io = locked(&self.io);
        match io.lines.recv_timeout(timeout) {
            Ok(l) => Got::Line(l),
            Err(RecvTimeoutError::Timeout) => Got::Timeout,
            Err(RecvTimeoutError::Disconnected) => {
                self.dead.store(true, Ordering::Relaxed);
                Got::Gone
            }
        }
    }

    fn take_stashed(&self, id: i64) -> Option<J> {
        locked(&self.io).stash.remove(&id)
    }

    fn stash(&self, id: i64, msg: J) {
        let mut io = locked(&self.io);
        // Answers nobody waits for any more (timed out) do not pile up.
        if io.stash.len() > 4096 {
            io.stash.clear();
        }
        io.stash.insert(id, msg);
    }

    fn id(&self) -> i64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Handles one message from Node; an answer (`res`/`ret`) or a boot result is returned.
    fn handle(self: &Arc<Self>, lua: &Lua, line: &str) -> Option<J> {
        let msg = match J::parse(line) {
            Ok(m) => m,
            Err(_) => {
                // Something other than the bridge wrote to stdout.
                self.push_stderr(line.to_owned());
                return None;
            }
        };
        let kind = match msg.get("t") {
            Some(J::Str(t)) => t.clone(),
            _ => return None,
        };
        match kind.as_str() {
            "exit" => {
                // The script ended its process. Closing stdin lets the exit finish (see the
                // bootstrap) and nobody waits on the process any more.
                self.dead.store(true, Ordering::Relaxed);
                locked(&self.io).stdin.take();
                let code = msg.get("code").and_then(J::as_i64).unwrap_or(0);
                self.push_stderr(format!(
                    "the Node process exited (code {code}); restart the resource to run it again"
                ));
                None
            }
            "inv" | "ref" => {
                let id = msg.get("id").and_then(J::as_i64).unwrap_or(0);
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    from_node(|| self.serve(lua, &kind, &msg))
                }))
                .unwrap_or_else(|_| Err("the server failed in this call".into()));
                if id != 0 {
                    let reply = match r {
                        Ok(v) => J::Obj(vec![
                            ("t".into(), J::Str("res".into())),
                            ("id".into(), J::Int(id)),
                            ("ok".into(), J::Bool(true)),
                            ("v".into(), v),
                        ]),
                        Err(e) => J::Obj(vec![
                            ("t".into(), J::Str("res".into())),
                            ("id".into(), J::Int(id)),
                            ("ok".into(), J::Bool(false)),
                            ("e".into(), J::Str(e)),
                        ]),
                    };
                    let _ = self.send(&reply);
                } else if let Err(e) = r {
                    self.push_stderr(e);
                }
                None
            }
            _ => Some(msg),
        }
    }

    /// Runs a call from JavaScript: a Lua global (or `exports\0res\0name` path), or a Lua function
    /// it was handed.
    fn serve(self: &Arc<Self>, lua: &Lua, kind: &str, msg: &J) -> Result<J, String> {
        let args = match msg.get("args") {
            Some(J::Arr(a)) => a.as_slice(),
            _ => &[],
        };
        let (f, this) = if kind == "ref" {
            let r = msg.get("ref").and_then(J::as_i64).unwrap_or(0);
            let f = locked(&self.refs)
                .get(&r)
                .cloned()
                .ok_or("that Lua function is gone")?;
            (f, None)
        } else {
            let name = match msg.get("name") {
                Some(J::Str(n)) => n.as_str(),
                _ => return Err("no name".into()),
            };
            callable(lua, name)
                .ok_or_else(|| format!("{} is not a function here", name.replace('\0', ".")))?
        };
        let args = this
            .into_iter()
            .map(Ok)
            .chain(args.iter().map(|a| self.to_lua(lua, a, 0)))
            .collect::<mlua::Result<Vec<_>>>()
            .map_err(|e| e.to_string())?;
        let results = f
            .call::<MultiValue>(MultiValue::from_vec(args))
            .map_err(|e| lua_message(&e))?;
        let out = results
            .iter()
            .map(|v| self.to_json(v, 0))
            .collect::<mlua::Result<Vec<_>>>()
            .map_err(|e| e.to_string())?;
        Ok(J::Arr(out))
    }

    /// Waits for the answer `want` (or, with `want` 0, a boot result), serving Node's calls
    /// meanwhile.
    fn wait(self: &Arc<Self>, lua: &Lua, want: i64, timeout: Duration) -> Result<J, String> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(m) = self.take_stashed(want) {
                return Ok(m);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(format!(
                    "{} took longer than {} s to answer",
                    self.resource,
                    timeout.as_secs()
                ));
            }
            match self.recv(left) {
                Got::Line(l) => {
                    if let Some(m) = self.handle(lua, &l) {
                        let id = if matches!(m.get("t"), Some(J::Str(t)) if t == "ready" || t == "fail")
                        {
                            0
                        } else {
                            m.get("id").and_then(J::as_i64).unwrap_or(-1)
                        };
                        if id == want {
                            return Ok(m);
                        }
                        self.stash(id, m);
                    }
                    if self.dead.load(Ordering::Relaxed) {
                        return Err(self.stopped());
                    }
                }
                Got::Timeout => {}
                Got::Gone => return Err(self.stopped()),
            }
        }
    }

    /// Why a wait ended with the process gone, from the end of its error output.
    fn stopped(&self) -> String {
        let mut why = self.drain_stderr();
        why.retain(|l| !l.trim().is_empty());
        let tail = why.len().saturating_sub(8);
        if why.is_empty() {
            "the Node process stopped".into()
        } else {
            format!("the Node process stopped: {}", why[tail..].join(" | "))
        }
    }

    /// Serves the calls Node made on its own since the last tick.
    fn pump(self: &Arc<Self>, lua: &Lua) {
        let started = Instant::now();
        let mut wait = Duration::ZERO;
        while started.elapsed() < PUMP_BUDGET {
            match self.recv(wait) {
                Got::Line(l) => {
                    // A late answer (its wait timed out) is dropped.
                    let _ = self.handle(lua, &l);
                    wait = PUMP_LINGER;
                }
                Got::Timeout | Got::Gone => break,
            }
        }
    }

    fn push_stderr(&self, line: String) {
        let mut q = locked(&self.stderr);
        if q.len() >= MAX_STDERR_LINES {
            q.pop_front();
        }
        q.push_back(line);
    }

    fn drain_stderr(&self) -> Vec<String> {
        locked(&self.stderr).drain(..).collect()
    }

    /// Calls JavaScript function `id` with Lua arguments.
    fn call_js(self: &Arc<Self>, lua: &Lua, id: i64, args: MultiValue) -> mlua::Result<Value> {
        if self.dead.load(Ordering::Relaxed) {
            return Err(runtime_error(&format!(
                "{}: the Node process has stopped",
                self.resource
            )));
        }
        let source = lua.globals().get::<Value>("source").unwrap_or(Value::Nil);
        let call_id = self.id();
        let msg = J::Obj(vec![
            ("t".into(), J::Str("call".into())),
            ("id".into(), J::Int(call_id)),
            ("fn".into(), J::Int(id)),
            (
                "args".into(),
                J::Arr(
                    args.iter()
                        .map(|a| self.to_json(a, 0))
                        .collect::<mlua::Result<Vec<_>>>()?,
                ),
            ),
            ("source".into(), self.to_json(&source, 0).unwrap_or(J::Null)),
        ]);
        let reply = in_node(|| {
            self.send(&msg)?;
            self.wait(lua, call_id, CALL_TIMEOUT)
        })
        .map_err(|e| runtime_error(&e))?;
        if !matches!(reply.get("ok"), Some(J::Bool(true))) {
            let e = match reply.get("e") {
                Some(J::Str(e)) => e.clone(),
                _ => "the JavaScript function failed".into(),
            };
            return Err(runtime_error(&e));
        }
        self.to_lua(lua, reply.get("v").unwrap_or(&J::Null), 0)
    }

    /// A JSON value from JavaScript as a Lua value.
    fn to_lua(self: &Arc<Self>, lua: &Lua, v: &J, depth: usize) -> mlua::Result<Value> {
        if depth > MAX_DEPTH {
            return Err(runtime_error("value nested too deeply"));
        }
        Ok(match v {
            J::Null => Value::Nil,
            J::Bool(b) => Value::Boolean(*b),
            J::Int(i) => Value::Integer(*i),
            J::Float(f) => Value::Number(*f),
            J::Str(s) => Value::String(lua.create_string(s)?),
            J::Arr(a) => {
                let t = lua.create_table_with_capacity(a.len(), 0)?;
                for (i, x) in a.iter().enumerate() {
                    t.raw_set(i + 1, self.to_lua(lua, x, depth + 1)?)?;
                }
                Value::Table(t)
            }
            J::Obj(o) => {
                if o.len() == 1 {
                    if let Some(id) = v.get("__fn").and_then(J::as_i64) {
                        let weak: Weak<Shared> = Arc::downgrade(self);
                        let f = lua.create_function(move |lua, args: MultiValue| {
                            let shared = weak.upgrade().ok_or_else(|| {
                                runtime_error("that JavaScript function's resource has stopped")
                            })?;
                            shared.call_js(lua, id, args)
                        })?;
                        return Ok(Value::Function(f));
                    }
                    if let Some(r) = v.get("__luafn").and_then(J::as_i64) {
                        let f = locked(&self.refs).get(&r).cloned();
                        return Ok(f.map_or(Value::Nil, Value::Function));
                    }
                }
                let t = lua.create_table()?;
                for (k, x) in o {
                    t.raw_set(k.as_str(), self.to_lua(lua, x, depth + 1)?)?;
                }
                Value::Table(t)
            }
        })
    }

    /// A Lua value as JSON for JavaScript.
    fn to_json(&self, v: &Value, depth: usize) -> mlua::Result<J> {
        if depth > MAX_DEPTH {
            return Err(runtime_error("value nested too deeply"));
        }
        Ok(match v {
            Value::Nil => J::Null,
            Value::Boolean(b) => J::Bool(*b),
            Value::Integer(i) => J::Int(*i),
            Value::Number(n) if n.is_finite() => J::Float(*n),
            Value::Number(_) => J::Null,
            Value::String(s) => J::Str(s.to_string_lossy().to_string()),
            Value::Function(f) => {
                let r = self.id();
                locked(&self.refs).insert(r, f.clone());
                J::Obj(vec![("__luafn".into(), J::Int(r))])
            }
            Value::Table(t) => {
                let name: Option<String> = t
                    .metatable()
                    .and_then(|m| m.raw_get::<Option<String>>("__name").ok().flatten());
                if let Some(n @ ("vector2" | "vector3" | "vector4")) = name.as_deref() {
                    let count = n[6..].parse::<usize>().unwrap_or(3);
                    let xs = ["x", "y", "z", "w"][..count]
                        .iter()
                        .map(|k| t.raw_get::<f64>(*k).map(J::Float))
                        .collect::<mlua::Result<Vec<_>>>()?;
                    return Ok(J::Obj(vec![("__vec".into(), J::Arr(xs))]));
                }
                let len = t.raw_len();
                let pairs: Vec<(Value, Value)> = t.clone().pairs().collect::<mlua::Result<_>>()?;
                if pairs.len() == len {
                    let mut a = Vec::with_capacity(len);
                    for i in 1..=len {
                        a.push(self.to_json(&t.raw_get::<Value>(i)?, depth + 1)?);
                    }
                    J::Arr(a)
                } else {
                    let mut o = Vec::with_capacity(pairs.len());
                    for (k, x) in pairs {
                        let key = match k {
                            Value::String(s) => s.to_string_lossy().to_string(),
                            Value::Integer(i) => i.to_string(),
                            Value::Number(n) => n.to_string(),
                            _ => continue,
                        };
                        o.push((key, self.to_json(&x, depth + 1)?));
                    }
                    J::Obj(o)
                }
            }
            other => {
                return Err(runtime_error(&format!(
                    "a {} cannot be passed to JavaScript",
                    other.type_name()
                )));
            }
        })
    }
}

/// The function a name from JavaScript stands for: a global, or a path into tables with its
/// parts split by `\0` (`exports\0bank\0pay`). A table with `__call` (as `exports`) is called
/// with itself first.
fn callable(lua: &Lua, name: &str) -> Option<(mlua::Function, Option<Value>)> {
    let mut parts = name.split('\0');
    let mut v: Value = lua.globals().get(parts.next()?).ok()?;
    for part in parts {
        let Value::Table(t) = v else { return None };
        v = t.get(part).ok()?;
    }
    match v {
        Value::Function(f) => Some((f, None)),
        Value::Table(t) => {
            let call = t.metatable()?.raw_get::<mlua::Function>("__call").ok()?;
            Some((call, Some(Value::Table(t))))
        }
        _ => None,
    }
}

fn lua_message(e: &mlua::Error) -> String {
    match e {
        mlua::Error::CallbackError { cause, .. } => lua_message(cause),
        mlua::Error::RuntimeError(m) => m.clone(),
        other => other.to_string(),
    }
}

fn runtime_error(text: &str) -> mlua::Error {
    mlua::Error::RuntimeError(text.to_owned())
}

/// The capitalised Lua globals that are functions (the script API), for JavaScript to call by
/// name; `exports` and the coroutine helpers are JavaScript's own.
fn api_names(lua: &Lua) -> Vec<J> {
    const OWN: &[&str] = &["CreateThread", "Wait", "SetTimeout", "Citizen"];
    let mut names = Vec::new();
    for (k, v) in lua.globals().pairs::<Value, Value>().flatten() {
        let (Value::String(k), Value::Function(_)) = (k, v) else {
            continue;
        };
        let Ok(k) = k.to_str().map(|s| s.to_string()) else {
            continue;
        };
        if k.starts_with(|c: char| c.is_ascii_uppercase()) && !OWN.contains(&k.as_str()) {
            names.push(k);
        }
    }
    names.sort();
    names.into_iter().map(J::Str).collect()
}

/// A resource's running Node process; dropping it stops the process.
pub struct NodeResource {
    shared: Arc<Shared>,
    child: Child,
}

impl NodeResource {
    /// Starts `node` for a resource and runs `scripts` (in order) over `lua`, the resource's
    /// Lua state. `root` is the resource's folder.
    pub fn start(
        node: &Path,
        resource: &str,
        root: &Path,
        lua: &Lua,
        scripts: &[PathBuf],
    ) -> Result<Self, String> {
        // Node runs in the resource's folder and resolves `require` from an absolute path, so a
        // relative `resources_dir` (the usual `"resources"`) must not reach it as given.
        let root = &std::path::absolute(root).map_err(|e| format!("resource folder: {e}"))?;
        let scripts = &scripts
            .iter()
            .map(|p| std::path::absolute(p).unwrap_or_else(|_| p.clone()))
            .collect::<Vec<_>>();
        let setup = Instant::now();
        let prepared = check_node(node).and_then(|_| npm_install(node, root));
        credit_trusted_native(setup);
        prepared?;
        let mut child = Command::new(node)
            .args(["--no-deprecation", "-e", BOOTSTRAP])
            .current_dir(root)
            .env("AMERICASM_RESOURCE", resource)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("Node.js could not start: {e}"))?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().ok_or("no stdout")?;
        let stderr_pipe = child.stderr.take().ok_or("no stderr")?;
        let stderr = Arc::new(Mutex::new(VecDeque::new()));
        let out_err_sink = stderr.clone();
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name(format!("node-out-{resource}"))
            .spawn(move || {
                let mut reader = BufReader::new(stdout);
                while let Ok(Some((line, truncated))) =
                    read_line_bounded(&mut reader, MAX_STDOUT_LINE_BYTES)
                {
                    if truncated {
                        let mut q = locked(&out_err_sink);
                        if q.len() >= MAX_STDERR_LINES {
                            q.pop_front();
                        }
                        q.push_back(format!(
                            "bridge stdout frame exceeded {MAX_STDOUT_LINE_BYTES} bytes; closing bridge"
                        ));
                        break;
                    }
                    if tx.send(line).is_err() {
                        break;
                    }
                }
            })
            .map_err(|e| e.to_string())?;
        let sink = stderr.clone();
        std::thread::Builder::new()
            .name(format!("node-err-{resource}"))
            .spawn(move || {
                let mut reader = BufReader::new(stderr_pipe);
                while let Ok(Some((line, _))) =
                    read_line_bounded(&mut reader, MAX_STDERR_LINE_BYTES)
                {
                    let mut q = locked(&sink);
                    if q.len() >= MAX_STDERR_LINES {
                        q.pop_front();
                    }
                    q.push_back(line);
                }
            })
            .map_err(|e| e.to_string())?;
        let shared = Arc::new(Shared {
            resource: resource.to_owned(),
            io: Mutex::new(Io {
                stdin,
                lines: rx,
                stash: HashMap::new(),
            }),
            refs: Mutex::new(HashMap::new()),
            next_id: AtomicI64::new(1),
            stderr,
            dead: AtomicBool::new(false),
        });
        let mut me = Self { shared, child };
        let path_text = |p: &Path| {
            let s = p.to_string_lossy();
            J::Str(s.strip_prefix(r"\\?\").unwrap_or(&s).to_owned())
        };
        let boot = J::Obj(vec![
            ("t".into(), J::Str("boot".into())),
            ("resource".into(), J::Str(resource.to_owned())),
            ("root".into(), path_text(root)),
            (
                "scripts".into(),
                J::Arr(scripts.iter().map(|p| path_text(p)).collect()),
            ),
            ("api".into(), J::Arr(api_names(lua))),
        ]);
        let shared = me.shared.clone();
        let booted = in_node(|| {
            shared.send(&boot)?;
            shared.wait(lua, 0, LOAD_TIMEOUT)
        });
        let result = match booted {
            Ok(m) if matches!(m.get("t"), Some(J::Str(t)) if t == "ready") => Ok(()),
            Ok(m) => Err(match m.get("e") {
                Some(J::Str(e)) => e.clone(),
                _ => "the scripts failed to load".into(),
            }),
            Err(e) => Err(e),
        };
        me.flush_stderr(lua);
        result?;
        me.install_pump(lua).map_err(|e| e.to_string())?;
        Ok(me)
    }

    /// A Lua thread that serves Node's own calls each tick and writes its error output to the
    /// log.
    fn install_pump(&mut self, lua: &Lua) -> mlua::Result<()> {
        let weak = Arc::downgrade(&self.shared);
        let pump = lua.create_function(move |lua, ()| {
            if let Some(shared) = weak.upgrade() {
                in_node(|| shared.pump(lua));
                print_lines(lua, &shared.resource, shared.drain_stderr());
            }
            Ok(())
        })?;
        let start: mlua::Function = lua
            .load(
                "local pump = ...\n\
                 CreateThread(function() while true do pump() Wait(0) end end)",
            )
            .set_name("=node-bridge")
            .into_function()?;
        start.call::<()>(pump)
    }

    fn flush_stderr(&self, lua: &Lua) {
        print_lines(lua, &self.shared.resource, self.shared.drain_stderr());
    }
}

fn print_lines(lua: &Lua, resource: &str, lines: Vec<String>) {
    if lines.is_empty() {
        return;
    }
    if let Ok(print) = lua.globals().get::<mlua::Function>("print") {
        for l in lines {
            let _ = print.call::<()>(format!("[node:{resource}] {l}"));
        }
    }
}

impl Drop for NodeResource {
    fn drop(&mut self) {
        // Closing stdin ends the bootstrap; a process that does not stop is killed.
        locked(&self.shared.io).stdin.take();
        self.shared.dead.store(true, Ordering::Relaxed);
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = self.child.try_wait() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Runs server resources' JavaScript with the Node.js binary `node`.
pub struct NodeLoader {
    pub node: PathBuf,
}

impl AssemblyLoader for NodeLoader {
    fn load(
        &self,
        resource: &str,
        root_dir: &Path,
        lua: &Lua,
        scripts: &[PathBuf],
    ) -> Result<Box<dyn std::any::Any + Send>, String> {
        Ok(Box::new(NodeResource::start(
            &self.node, resource, root_dir, lua, scripts,
        )?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn read_line_bounded_caps_oversized_lines_and_keeps_following_lines() {
        let data = b"hello\r\n0123456789ABCDEF\nworld\n";
        let mut reader = Cursor::new(&data[..]);
        assert_eq!(
            read_line_bounded(&mut reader, 8).unwrap(),
            Some(("hello".to_owned(), false))
        );
        assert_eq!(
            read_line_bounded(&mut reader, 8).unwrap(),
            Some(("01234567".to_owned(), true))
        );
        assert_eq!(
            read_line_bounded(&mut reader, 8).unwrap(),
            Some(("world".to_owned(), false))
        );
        assert_eq!(read_line_bounded(&mut reader, 8).unwrap(), None);
    }

    #[test]
    fn read_line_bounded_allows_exact_cap_crlf_line_even_when_split() {
        let data = b"01234567\r\n";
        let mut reader = Cursor::new(&data[..]);
        assert_eq!(
            read_line_bounded(&mut reader, 8).unwrap(),
            Some(("01234567".to_owned(), false))
        );
        assert_eq!(read_line_bounded(&mut reader, 8).unwrap(), None);

        // Force `\r` and `\n` into separate `fill_buf()` slices.
        struct ByteByByte<'a>(&'a [u8]);
        impl std::io::Read for ByteByByte<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if self.0.is_empty() {
                    return Ok(0);
                }
                buf[0] = self.0[0];
                self.0 = &self.0[1..];
                Ok(1)
            }
        }
        let mut slow = BufReader::with_capacity(1, ByteByByte(data));
        assert_eq!(
            read_line_bounded(&mut slow, 8).unwrap(),
            Some(("01234567".to_owned(), false))
        );
        assert_eq!(read_line_bounded(&mut slow, 8).unwrap(), None);
    }

    #[test]
    fn bootstrap_dec_keeps_proto_as_own_enumerable_data_property() {
        let start = BOOTSTRAP.find("function dec(v) {").expect("dec exists");
        let rest = &BOOTSTRAP[start..];
        let end = rest.find("\n}").expect("end of dec") + 2;
        let dec_src = &rest[..end];
        let script = format!(
            "{dec_src}\n\
             const o = dec(JSON.parse('{{\"__proto__\":{{\"polluted\":1}},\"ok\":2}}'));\n\
             if (Object.getPrototypeOf(o) !== Object.prototype) process.exit(2);\n\
             if (!Object.prototype.hasOwnProperty.call(o, '__proto__')) process.exit(3);\n\
             const d = Object.getOwnPropertyDescriptor(o, '__proto__');\n\
             if (!d || !d.enumerable || !d.writable || !d.configurable) process.exit(4);\n\
             if (o.polluted !== undefined || o.ok !== 2) process.exit(5);\n\
             if ({{}}.polluted !== undefined) process.exit(6);"
        );
        let status = match Command::new("node").args(["-e", &script]).status() {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(e) => panic!("failed to run node: {e}"),
        };
        assert!(status.success(), "node __proto__ check exited with {status}");
    }
}
