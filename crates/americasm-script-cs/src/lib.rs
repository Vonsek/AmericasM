//! C# resources on the server: .NET (hosted through hostfxr) running over a resource's Lua
//! script API.
//!
//! A resource lists compiled assemblies among its server scripts
//! (`server = ["bin/MyResource.dll"]`). The managed side, `AmericasM.Runtime.dll` (built from
//! `dotnet/`), loads each into a load context of the resource's own and makes every
//! `BaseScript` in it. What the scripts call (`TriggerClientEvent`, `NotifyPlayer`, ...) is the
//! resource's Lua API, reached through one bridge: C# sees the same natives, events and exports
//! as Lua.
//!
//! Values cross as JSON. Besides plain JSON, `{"__fn": id}` is a C# delegate (made into a Lua
//! function that calls it), `{"__luafn": ref}` a Lua function handed to C#, and
//! `{"__vec": [x, y, z]}` a vector.
//!
//! .NET has no sandbox: C# resources can do whatever the server process can, and the Lua
//! watchdog cannot stop them (time spent in .NET is not billed to it). The server runs them only
//! when its owner turns them on. Every call happens on the server's simulation thread.

pub mod json;

use std::collections::HashMap;
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use americasm_script_lua::AssemblyLoader;
use americasm_script_lua::sandbox::credit_trusted_native;
use json::J;
use mlua::{Lua, MultiValue, Value};

/// Deepest nesting copied between the languages.
const MAX_DEPTH: usize = 32;

/// The managed runtime's assembly, and its runtime config beside it.
pub const RUNTIME_ASSEMBLY: &str = "AmericasM.Runtime.dll";
const RUNTIME_CONFIG: &str = "AmericasM.Runtime.runtimeconfig.json";
const HOST_TYPE: &str = "AmericasM.Host, AmericasM.Runtime";

#[cfg(windows)]
type CharT = u16;
#[cfg(not(windows))]
type CharT = u8;

/// A path or name as hostfxr takes it (NUL-terminated).
fn host_str(s: &std::ffi::OsStr) -> Vec<CharT> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        s.encode_wide().chain([0]).collect()
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::ffi::OsStrExt;
        s.as_bytes().iter().copied().chain([0]).collect()
    }
}

type InitFn = unsafe extern "C" fn(*const CharT, *const c_void, *mut *mut c_void) -> i32;
type GetDelegateFn = unsafe extern "C" fn(*mut c_void, i32, *mut *mut c_void) -> i32;
type LoadAssemblyFn = unsafe extern "C" fn(
    *const CharT,
    *const CharT,
    *const CharT,
    *const CharT,
    *mut c_void,
    *mut *mut c_void,
) -> i32;
/// `hdt_load_assembly_and_get_function_pointer`.
const LOAD_ASSEMBLY_DELEGATE: i32 = 5;

type BootFn = unsafe extern "C" fn(usize, usize, usize) -> i32;
type ManagedLoadFn = unsafe extern "C" fn(u64, *const u8, i32, *mut *mut u8, *mut i32) -> i32;
type DispatchFn = unsafe extern "C" fn(u64, i64, *const u8, i32, *mut *mut u8, *mut i32) -> i32;
type UnloadFn = unsafe extern "C" fn(u64);
type FreeFn = unsafe extern "C" fn(*mut u8);

struct Managed {
    load: ManagedLoadFn,
    dispatch: DispatchFn,
    unload: UnloadFn,
    free: FreeFn,
}

static RUNTIME: OnceLock<Result<Managed, String>> = OnceLock::new();

thread_local! {
    /// When the running .NET code was entered (or last came back from Lua); `None` in Lua.
    static IN_MANAGED: std::cell::Cell<Option<Instant>> = const { std::cell::Cell::new(None) };
}

/// Runs a call into .NET. Its time, up to each call back into Lua, is credited to the Lua
/// watchdog (which cannot stop .NET) so that only Lua's own time counts against the resource.
fn managed<R>(f: impl FnOnce() -> R) -> R {
    let outer = IN_MANAGED.replace(Some(Instant::now()));
    let r = f();
    if let Some(since) = IN_MANAGED.get() {
        credit_trusted_native(since);
    }
    IN_MANAGED.set(outer);
    r
}

/// Runs a call from .NET into Lua (see [`managed`]).
fn from_managed<R>(f: impl FnOnce() -> R) -> R {
    if let Some(since) = IN_MANAGED.take() {
        credit_trusted_native(since);
    }
    let r = f();
    IN_MANAGED.set(Some(Instant::now()));
    r
}

/// Where the server looks for the runtime by default: `dotnet/` next to its executable.
pub fn default_runtime_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(|d| d.join("dotnet")))
        .unwrap_or_else(|| PathBuf::from("dotnet"))
}

/// Starts .NET with AmericasM's runtime from `dir` (once per process; later calls give the
/// first one's result).
pub fn start(dir: &Path) -> Result<(), String> {
    match RUNTIME.get_or_init(|| boot(dir)) {
        Ok(_) => Ok(()),
        Err(e) => Err(e.clone()),
    }
}

fn runtime() -> Result<&'static Managed, String> {
    match RUNTIME.get() {
        Some(Ok(m)) => Ok(m),
        Some(Err(e)) => Err(e.clone()),
        None => Err("the C# runtime was not started".into()),
    }
}

/// Finds hostfxr: under `DOTNET_ROOT`, else where .NET installs itself.
fn find_hostfxr() -> Result<PathBuf, String> {
    let mut roots: Vec<PathBuf> = std::env::var_os("DOTNET_ROOT")
        .map(PathBuf::from)
        .into_iter()
        .collect();
    #[cfg(windows)]
    roots.extend(std::env::var_os("ProgramFiles").map(|p| PathBuf::from(p).join("dotnet")));
    #[cfg(not(windows))]
    roots.extend(
        [
            "/usr/share/dotnet",
            "/usr/lib/dotnet",
            "/usr/local/share/dotnet",
        ]
        .iter()
        .map(PathBuf::from),
    );
    let file = if cfg!(windows) {
        "hostfxr.dll"
    } else if cfg!(target_os = "macos") {
        "libhostfxr.dylib"
    } else {
        "libhostfxr.so"
    };
    for root in roots {
        let Ok(dirs) = std::fs::read_dir(root.join("host").join("fxr")) else {
            continue;
        };
        let version = |p: &Path| -> Vec<u64> {
            p.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .split(['.', '-'])
                .map(|x| x.parse().unwrap_or(0))
                .collect()
        };
        let best = dirs
            .filter_map(|d| d.ok().map(|d| d.path()))
            .filter(|d| d.join(file).is_file())
            .max_by_key(|d| version(d));
        if let Some(d) = best {
            return Ok(d.join(file));
        }
    }
    Err("the .NET 8 runtime (or newer) was not found; install it or set DOTNET_ROOT".into())
}

/// A library kept loaded for the life of the process, and its exports.
mod dl {
    use std::path::Path;

    #[cfg(windows)]
    pub fn open(path: &Path) -> Result<usize, String> {
        let wide = super::host_str(path.as_os_str());
        // SAFETY: a NUL-terminated wide path.
        let h = unsafe { windows_sys::Win32::System::LibraryLoader::LoadLibraryW(wide.as_ptr()) };
        if h.is_null() {
            return Err(format!("{}: could not be loaded", path.display()));
        }
        Ok(h as usize)
    }

    #[cfg(windows)]
    pub fn symbol(lib: usize, name: &str) -> Result<usize, String> {
        let c = std::ffi::CString::new(name).map_err(|e| e.to_string())?;
        // SAFETY: a module handle from `open` and a NUL-terminated name.
        let f = unsafe {
            windows_sys::Win32::System::LibraryLoader::GetProcAddress(lib as _, c.as_ptr().cast())
        };
        f.map(|f| f as usize).ok_or_else(|| format!("no {name}"))
    }

    #[cfg(not(windows))]
    pub fn open(path: &Path) -> Result<usize, String> {
        use std::os::unix::ffi::OsStrExt;
        let c = std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(|e| e.to_string())?;
        // SAFETY: a NUL-terminated path.
        let h = unsafe { libc::dlopen(c.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        if h.is_null() {
            return Err(format!("{}: could not be loaded", path.display()));
        }
        Ok(h as usize)
    }

    #[cfg(not(windows))]
    pub fn symbol(lib: usize, name: &str) -> Result<usize, String> {
        let c = std::ffi::CString::new(name).map_err(|e| e.to_string())?;
        // SAFETY: a handle from `open` and a NUL-terminated name.
        let f = unsafe { libc::dlsym(lib as *mut _, c.as_ptr()) };
        if f.is_null() {
            return Err(format!("no {name}"));
        }
        Ok(f as usize)
    }
}

fn boot(dir: &Path) -> Result<Managed, String> {
    let assembly = dir.join(RUNTIME_ASSEMBLY);
    let config = dir.join(RUNTIME_CONFIG);
    if !assembly.is_file() || !config.is_file() {
        return Err(format!("{} is missing", assembly.display()));
    }
    let fxr = find_hostfxr()?;
    let lib = dl::open(&fxr)?;
    // SAFETY: hostfxr's own exports, called as documented; the library stays loaded for the
    // life of the process.
    unsafe {
        let init: InitFn =
            std::mem::transmute(dl::symbol(lib, "hostfxr_initialize_for_runtime_config")?);
        let get: GetDelegateFn =
            std::mem::transmute(dl::symbol(lib, "hostfxr_get_runtime_delegate")?);
        let mut ctx = std::ptr::null_mut();
        let rc = init(
            host_str(config.as_os_str()).as_ptr(),
            std::ptr::null(),
            &mut ctx,
        );
        if !(0..=2).contains(&rc) || ctx.is_null() {
            return Err(format!("starting .NET failed ({rc:#x})"));
        }
        let mut load = std::ptr::null_mut();
        let rc = get(ctx, LOAD_ASSEMBLY_DELEGATE, &mut load);
        if rc != 0 || load.is_null() {
            return Err(format!("no .NET loader ({rc:#x})"));
        }
        let load: LoadAssemblyFn = std::mem::transmute(load);
        let asm = host_str(assembly.as_os_str());
        let ty = host_str(HOST_TYPE.as_ref());
        let get_fn = |name: &str| -> Result<usize, String> {
            let mut f = std::ptr::null_mut();
            // (const char_t*)-1: a method marked UnmanagedCallersOnly.
            let unmanaged = usize::MAX as *const CharT;
            let rc = load(
                asm.as_ptr(),
                ty.as_ptr(),
                host_str(name.as_ref()).as_ptr(),
                unmanaged,
                std::ptr::null_mut(),
                &mut f,
            );
            if rc != 0 || f.is_null() {
                return Err(format!("AmericasM.Runtime has no {name} ({rc:#x})"));
            }
            Ok(f as usize)
        };
        let boot: BootFn = std::mem::transmute(get_fn("Boot")?);
        let managed = Managed {
            load: std::mem::transmute::<usize, ManagedLoadFn>(get_fn("Load")?),
            dispatch: std::mem::transmute::<usize, DispatchFn>(get_fn("Dispatch")?),
            unload: std::mem::transmute::<usize, UnloadFn>(get_fn("Unload")?),
            free: std::mem::transmute::<usize, FreeFn>(get_fn("Free")?),
        };
        let rc = boot(
            invoke as *const () as usize,
            call_ref as *const () as usize,
            free_native as *const () as usize,
        );
        if rc != 0 {
            return Err(format!("AmericasM.Runtime did not start ({rc})"));
        }
        Ok(managed)
    }
}

/// A resource's Lua state and the Lua functions handed to its C#.
struct State {
    lua: Lua,
    refs: HashMap<i64, mlua::Function>,
    next_ref: i64,
}

static STATES: Mutex<Option<HashMap<u64, State>>> = Mutex::new(None);
static NEXT_HANDLE: AtomicU64 = AtomicU64::new(1);

fn with_states<R>(f: impl FnOnce(&mut HashMap<u64, State>) -> R) -> R {
    let mut g = STATES.lock().unwrap_or_else(|e| e.into_inner());
    f(g.get_or_insert_with(HashMap::new))
}

fn lua_of(handle: u64) -> Option<Lua> {
    with_states(|s| s.get(&handle).map(|st| st.lua.clone()))
}

/// A resource's C# side; dropping it stops its scripts and unloads its assemblies.
pub struct CsResource {
    handle: u64,
}

impl CsResource {
    /// Ties C# to a resource's Lua state. [`start`] must have succeeded.
    pub fn new(lua: &Lua) -> Result<Self, String> {
        runtime()?;
        let handle = NEXT_HANDLE.fetch_add(1, Ordering::Relaxed);
        with_states(|s| {
            s.insert(
                handle,
                State {
                    lua: lua.clone(),
                    refs: HashMap::new(),
                    next_ref: 1,
                },
            )
        });
        Ok(Self { handle })
    }

    /// Loads an assembly and starts the scripts in it, confining transitive assembly resolution to
    /// `dll`'s parent directory.
    pub fn load(&self, dll: &Path) -> Result<(), String> {
        let root = dll.parent().unwrap_or_else(|| Path::new("."));
        self.load_in_root(root, dll)
    }

    /// Loads an assembly and starts the scripts in it, confining transitive reference `.dll`
    /// resolution to the resource's canonical `root_dir` (closes PR53-03).
    pub fn load_in_root(&self, root_dir: &Path, dll: &Path) -> Result<(), String> {
        let canon_root = std::fs::canonicalize(root_dir).map_err(|e| format!("resource root: {e}"))?;
        let canon_dll = std::fs::canonicalize(dll).map_err(|e| format!("assembly path: {e}"))?;
        if !canon_dll.starts_with(&canon_root) {
            return Err(format!(
                "assembly '{}' is outside resource root '{}'",
                dll.display(),
                root_dir.display()
            ));
        }
        let m = runtime()?;
        let strip_verbatim = |p: &Path| {
            let s = p.to_string_lossy();
            s.strip_prefix(r"\\?\").unwrap_or(&s).to_owned()
        };
        let payload = format!("{}\0{}", strip_verbatim(&canon_root), strip_verbatim(&canon_dll));
        let payload_len = i32::try_from(payload.len())
            .map_err(|_| "assembly payload exceeds maximum FFI length".to_owned())?;
        let mut out = std::ptr::null_mut();
        let mut len = 0;
        // SAFETY: the managed entry point with its documented arguments.
        let rc = managed(|| unsafe {
            (m.load)(
                self.handle,
                payload.as_ptr(),
                payload_len,
                &mut out,
                &mut len,
            )
        });
        if rc == 0 {
            return Ok(());
        }
        Err(take_managed(m, out, len))
    }
}

impl Drop for CsResource {
    fn drop(&mut self) {
        if let Ok(m) = runtime() {
            // SAFETY: the managed entry point.
            managed(|| unsafe { (m.unload)(self.handle) });
        }
        with_states(|s| s.remove(&self.handle));
    }
}

/// Runs server resources' assemblies with the C# runtime in `dir`, started on the first one.
pub struct CsLoader {
    pub dir: PathBuf,
}

impl AssemblyLoader for CsLoader {
    fn load(
        &self,
        _resource: &str,
        root_dir: &Path,
        lua: &Lua,
        dlls: &[PathBuf],
    ) -> Result<Box<dyn std::any::Any + Send>, String> {
        let started = Instant::now();
        let booted = start(&self.dir);
        credit_trusted_native(started);
        booted.map_err(|e| format!("C# is not available: {e}"))?;
        let cs = CsResource::new(lua)?;
        for dll in dlls {
            let name = dll.file_name().unwrap_or_default().to_string_lossy();
            cs.load_in_root(root_dir, dll)
                .map_err(|e| format!("{name}: {e}"))?;
        }
        Ok(Box::new(cs))
    }
}

/// Text from a buffer the managed side made; given back to it.
fn take_managed(m: &Managed, p: *mut u8, len: i32) -> String {
    if p.is_null() {
        return String::new();
    }
    let text = if len > 0 {
        // SAFETY: `len` bytes the managed side allocated; freed by it after.
        unsafe {
            String::from_utf8_lossy(std::slice::from_raw_parts(p, len as usize)).into_owned()
        }
    } else {
        String::new()
    };
    // SAFETY: its own buffer, freed once.
    unsafe { (m.free)(p) };
    text
}

/// A buffer for the managed side; it gives it back with [`free_native`].
fn give(text: String, out: *mut *mut u8, out_len: *mut i32) {
    if out.is_null() || out_len.is_null() {
        return;
    }
    let Ok(len) = i32::try_from(text.len()) else {
        // SAFETY: verified non-null out pointers.
        unsafe {
            *out = std::ptr::null_mut();
            *out_len = 0;
        }
        return;
    };
    let b = text.into_bytes().into_boxed_slice();
    let p = Box::into_raw(b) as *mut u8;
    // SAFETY: the caller's verified non-null out pointers.
    unsafe {
        *out = p;
        *out_len = len;
    }
}

extern "C" fn free_native(p: *mut u8, len: i32) {
    if p.is_null() || len < 0 {
        return;
    }
    // SAFETY: a buffer `give` made, of that non-negative length.
    drop(unsafe { Box::from_raw(std::ptr::slice_from_raw_parts_mut(p, len as usize)) });
}

fn text_at(p: *const u8, len: i32) -> String {
    if p.is_null() || len <= 0 {
        return String::new();
    }
    // SAFETY: `len` bytes from the managed side, valid for this call.
    String::from_utf8_lossy(unsafe { std::slice::from_raw_parts(p, len as usize) }).into_owned()
}

/// Runs `f`, answering the managed side with its JSON or its error.
fn answer(out: *mut *mut u8, out_len: *mut i32, f: impl FnOnce() -> Result<J, String>) -> i32 {
    if out.is_null() || out_len.is_null() {
        return 1;
    }
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f))
        .unwrap_or_else(|_| Err("the server failed in this call".into()));
    match r {
        Ok(v) => {
            give(v.write(), out, out_len);
            0
        }
        Err(e) => {
            give(e, out, out_len);
            1
        }
    }
}

/// From C#: calls the resource's Lua global `name`; its results as a JSON array.
extern "C" fn invoke(
    handle: u64,
    name: *const u8,
    name_len: i32,
    json: *const u8,
    json_len: i32,
    out: *mut *mut u8,
    out_len: *mut i32,
) -> i32 {
    answer(out, out_len, || {
        let name = text_at(name, name_len);
        let json = text_at(json, json_len);
        from_managed(|| {
            let lua = lua_of(handle).ok_or("the resource is gone")?;
            let (f, this) = callable(&lua, &name)
                .ok_or_else(|| format!("{} is not a function here", name.replace('\0', ".")))?;
            call_with(&lua, handle, &f, this, &json)
        })
    })
}

/// The function a name from C# stands for: a global, or a path into tables with its parts split
/// by `\0` (`exports\0bank\0pay`). A table with `__call` (as `exports`) is called with itself
/// first.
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

/// From C#: calls a Lua function it was handed.
extern "C" fn call_ref(
    handle: u64,
    reference: i64,
    json: *const u8,
    json_len: i32,
    out: *mut *mut u8,
    out_len: *mut i32,
) -> i32 {
    answer(out, out_len, || {
        let json = text_at(json, json_len);
        from_managed(|| {
            let (lua, f) = with_states(|s| {
                let st = s.get(&handle)?;
                Some((st.lua.clone(), st.refs.get(&reference)?.clone()))
            })
            .ok_or("that Lua function is gone")?;
            call_with(&lua, handle, &f, None, &json)
        })
    })
}

fn call_with(
    lua: &Lua,
    handle: u64,
    f: &mlua::Function,
    this: Option<Value>,
    json: &str,
) -> Result<J, String> {
    let J::Arr(args) = J::parse(json)? else {
        return Err("arguments are not a list".into());
    };
    let args = this
        .into_iter()
        .map(Ok)
        .chain(args.iter().map(|a| to_lua(lua, handle, a, 0)))
        .collect::<mlua::Result<Vec<_>>>()
        .map_err(|e| e.to_string())?;
    let results = f
        .call::<MultiValue>(MultiValue::from_vec(args))
        .map_err(|e| lua_message(&e))?;
    let out = results
        .iter()
        .map(|v| to_json(handle, v, 0))
        .collect::<mlua::Result<Vec<_>>>()
        .map_err(|e| e.to_string())?;
    Ok(J::Arr(out))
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

/// A JSON value from C# as a Lua value.
fn to_lua(lua: &Lua, handle: u64, v: &J, depth: usize) -> mlua::Result<Value> {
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
                t.raw_set(i + 1, to_lua(lua, handle, x, depth + 1)?)?;
            }
            Value::Table(t)
        }
        J::Obj(o) => {
            if o.len() == 1 {
                if let Some(id) = v.get("__fn").and_then(J::as_i64) {
                    return Ok(Value::Function(csharp_function(lua, handle, id)?));
                }
                if let Some(r) = v.get("__luafn").and_then(J::as_i64) {
                    let f = with_states(|s| s.get(&handle)?.refs.get(&r).cloned());
                    return Ok(f.map_or(Value::Nil, Value::Function));
                }
                if let Some(J::Arr(n)) = v.get("__vec") {
                    let make = format!("vector{}", n.len());
                    let xs: Vec<f64> = n.iter().map(|x| x.as_f64().unwrap_or(0.0)).collect();
                    if let Ok(Value::Function(f)) = lua.globals().get::<Value>(make.as_str()) {
                        return f.call::<Value>(MultiValue::from_vec(
                            xs.into_iter().map(Value::Number).collect(),
                        ));
                    }
                    // No vector type here: a table with x, y, z (and w).
                    let t = lua.create_table()?;
                    for (k, x) in ["x", "y", "z", "w"].iter().zip(xs) {
                        t.raw_set(*k, x)?;
                    }
                    return Ok(Value::Table(t));
                }
            }
            let t = lua.create_table()?;
            for (k, x) in o {
                t.raw_set(k.as_str(), to_lua(lua, handle, x, depth + 1)?)?;
            }
            Value::Table(t)
        }
    })
}

/// A Lua function that runs C# delegate `id`.
fn csharp_function(lua: &Lua, handle: u64, id: i64) -> mlua::Result<mlua::Function> {
    lua.create_function(move |lua, args: MultiValue| {
        let m = runtime().map_err(|e| runtime_error(&e))?;
        let source = lua.globals().get::<Value>("source").unwrap_or(Value::Nil);
        let call = J::Obj(vec![
            (
                "args".into(),
                J::Arr(
                    args.iter()
                        .map(|a| to_json(handle, a, 0))
                        .collect::<mlua::Result<Vec<_>>>()?,
                ),
            ),
            (
                "source".into(),
                to_json(handle, &source, 0).unwrap_or(J::Null),
            ),
        ])
        .write();
        let call_len = i32::try_from(call.len())
            .map_err(|_| runtime_error("dispatch payload exceeds maximum FFI length"))?;
        let mut out = std::ptr::null_mut();
        let mut len = 0;
        // SAFETY: the managed entry point with its documented arguments.
        let rc = managed(|| unsafe {
            (m.dispatch)(
                handle,
                id,
                call.as_ptr(),
                call_len,
                &mut out,
                &mut len,
            )
        });
        let text = take_managed(m, out, len);
        if rc != 0 {
            return Err(runtime_error(&text));
        }
        let v = J::parse(&text).map_err(|e| runtime_error(&e))?;
        to_lua(lua, handle, &v, 0)
    })
}

/// A Lua value as JSON for C#.
fn to_json(handle: u64, v: &Value, depth: usize) -> mlua::Result<J> {
    if depth > MAX_DEPTH {
        return Err(runtime_error("value nested too deeply"));
    }
    Ok(match v {
        Value::Nil => J::Null,
        Value::Boolean(b) => J::Bool(*b),
        Value::Integer(i) => J::Int(*i),
        Value::Number(n) if n.is_finite() => J::Float(*n),
        Value::Number(_) => return Err(runtime_error("numbers must be finite")),
        Value::String(s) => J::Str(s.to_string_lossy().to_string()),
        Value::Function(f) => {
            let r = with_states(|s| {
                let st = s.get_mut(&handle)?;
                let r = st.next_ref;
                st.next_ref += 1;
                st.refs.insert(r, f.clone());
                Some(r)
            })
            .ok_or_else(|| runtime_error("the resource is gone"))?;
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
            // An empty table comes through as `[]`, like FiveM's json; C# also takes it where a
            // dictionary is wanted.
            if pairs.len() == len {
                let mut a = Vec::with_capacity(len);
                for i in 1..=len {
                    a.push(to_json(handle, &t.raw_get::<Value>(i)?, depth + 1)?);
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
                    o.push((key, to_json(handle, &x, depth + 1)?));
                }
                J::Obj(o)
            }
        }
        other => {
            return Err(runtime_error(&format!(
                "a {} cannot be passed to C#",
                other.type_name()
            )));
        }
    })
}

#[cfg(test)]
mod ffi_tests {
    use super::*;

    #[test]
    fn answer_rejects_null_out_pointers_and_catches_panics() {
        let mut out = std::ptr::null_mut();
        let mut len = 0i32;
        assert_eq!(
            answer(std::ptr::null_mut(), &mut len, || Ok(J::Null)),
            1
        );
        assert_eq!(
            answer(&mut out, std::ptr::null_mut(), || Ok(J::Null)),
            1
        );
        let rc = answer(&mut out, &mut len, || panic!("boom"));
        assert_eq!(rc, 1);
        assert!(!out.is_null() && len > 0);
        // SAFETY: `answer` populated `out`/`len` via `give`.
        let msg = text_at(out, len);
        assert!(msg.contains("failed"));
        free_native(out, len);
    }

    #[test]
    fn free_native_and_give_ignore_invalid_arguments() {
        free_native(std::ptr::null_mut(), 16);
        free_native(std::ptr::NonNull::<u8>::dangling().as_ptr(), -1);
        let mut len = 99i32;
        give("x".to_owned(), std::ptr::null_mut(), &mut len);
        assert_eq!(len, 99);
    }

    #[test]
    fn load_in_root_rejects_assembly_outside_root_dir() {
        let tmp = std::env::temp_dir().join(format!(
            "americasm_cs_root_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        let root = tmp.join("res");
        let outside = tmp.join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let dll = outside.join("evil.dll");
        std::fs::write(&dll, b"mz").unwrap();

        let cs = CsResource { handle: 0 };
        let err = cs.load_in_root(&root, &dll).unwrap_err();
        assert!(err.contains("outside resource root"), "{err}");
        // Prevent Drop from calling into an uninitialized managed runtime.
        std::mem::forget(cs);
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
