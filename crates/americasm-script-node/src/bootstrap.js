// AmericasM Node.js resource host. Runs with `node -e` in the resource's folder; talks to the
// server over stdin/stdout, one JSON message per line. See src/lib.rs. Everything is inside one
// function so its names stay out of the global scope the resource's scripts share.
(function () {
'use strict';
const fs = require('fs');
const path = require('path');
const util = require('util');
const vm = require('vm');
const { createRequire, stripTypeScriptTypes } = require('module');
const { pathToFileURL } = require('url');
const { Worker, MessageChannel, receiveMessageOnPort } = require('worker_threads');

// stdout carries the bridge: everything else that would write there goes to stderr.
Object.defineProperty(process, 'stdout', { configurable: true, get: () => process.stderr });

const OUT = 1;
function send(msg) {
  const buf = Buffer.from(JSON.stringify(msg) + '\n', 'utf8');
  let off = 0;
  while (off < buf.length) {
    try {
      off += fs.writeSync(OUT, buf, off, buf.length - off);
    } catch (e) {
      if (e.code !== 'EAGAIN') throw e;
      Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 1);
    }
  }
}

// A worker reads stdin with blocking reads, so the main thread can wait for an answer in the
// middle of a call (Atomics.wait + receiveMessageOnPort) and still get messages while idle.
const READER = `
const { workerData } = require('worker_threads');
const fs = require('fs');
const { StringDecoder } = require('string_decoder');
const { sig, port } = workerData;
const dec = new StringDecoder('utf8');
const buf = Buffer.alloc(1 << 16);
let pending = '';
const post = (m) => { port.postMessage(m); Atomics.add(sig, 0, 1); Atomics.notify(sig, 0); };
for (;;) {
  let n;
  try { n = fs.readSync(0, buf, 0, buf.length, null); }
  catch (e) {
    if (e.code === 'EAGAIN') { Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 2); continue; }
    n = 0;
  }
  if (n === 0) { post('{"t":"eof"}'); break; }
  pending += dec.write(buf.subarray(0, n));
  let i;
  while ((i = pending.indexOf('\\n')) >= 0) {
    const line = pending.slice(0, i);
    pending = pending.slice(i + 1);
    if (line) post(line);
  }
}
`;
const sig = new Int32Array(new SharedArrayBuffer(4));
const channel = new MessageChannel();
const inbox = channel.port1;
const reader = new Worker(READER, {
  eval: true,
  workerData: { sig, port: channel.port2 },
  transferList: [channel.port2],
});
reader.unref();

// ---- values ----
const fns = new Map();
const fnIds = new WeakMap();
let nextFn = 1;
let nextCall = 1;

function enc(v, depth = 0) {
  if (depth > 32) throw new Error('value nested too deeply');
  if (v === undefined || v === null) return null;
  if (typeof v === 'function') {
    if (v.__luaRef !== undefined) return { __luafn: v.__luaRef };
    let id = fnIds.get(v);
    if (id === undefined) {
      id = nextFn++;
      fnIds.set(v, id);
      fns.set(id, v);
    }
    return { __fn: id };
  }
  if (typeof v === 'bigint') return Number(v);
  if (typeof v === 'number') return Number.isFinite(v) ? v : null;
  if (typeof v !== 'object') return v;
  if (Array.isArray(v)) return v.map((x) => enc(x, depth + 1));
  if (ArrayBuffer.isView(v)) return Array.from(v);
  if (v instanceof Map) {
    const o = {};
    for (const [k, x] of v) o[String(k)] = enc(x, depth + 1);
    return o;
  }
  if (typeof v.toJSON === 'function') return enc(v.toJSON(), depth + 1);
  const o = {};
  for (const k of Object.keys(v)) o[k] = enc(v[k], depth + 1);
  return o;
}

function dec(v) {
  if (v === null || typeof v !== 'object') return v;
  if (Array.isArray(v)) return v.map(dec);
  const keys = Object.keys(v);
  if (keys.length === 1) {
    if (keys[0] === '__luafn') return luaFunction(v.__luafn);
    if (keys[0] === '__vec') return v.__vec;
  }
  const o = {};
  for (const k of keys) {
    if (k === '__proto__') {
      Object.defineProperty(o, k, { value: dec(v[k]), enumerable: true, writable: true, configurable: true });
    } else {
      o[k] = dec(v[k]);
    }
  }
  return o;
}

function luaFunction(ref) {
  const f = (...args) => first(request({ t: 'ref', ref, args: enc(args) }));
  f.__luaRef = ref;
  return f;
}

// Lua returns any number of values: none is undefined, one is itself, more are an array.
function first(results) {
  if (!Array.isArray(results) || results.length === 0) return undefined;
  return results.length === 1 ? results[0] : results;
}

// ---- the bridge ----
const stash = new Map();
// Holds the name of a function registered as an export: the caller gets what its promise settles to.
const EXPORT_NAME = Symbol('export name');
// The server's simulation thread stands still while an export's promise is awaited, and nothing
// that needs a later server tick can settle it. So the wait is this short, then the caller gets nil.
const PROMISE_WAIT_MS = 5;
// Exports whose promise the server waits for: call id -> { due, name, stuck }. One that was
// called while this process was itself blocked on the server is `stuck`: nothing in it can run
// until that wait ends.
const unsettled = new Map();
// How many calls into the server are blocking this process right now.
let blocked = 0;
const slowExports = new Set();

function errorText(e) {
  return (e && e.stack) || String(e);
}

function answer(id, value) {
  try {
    return { t: 'ret', id, ok: true, v: value() };
  } catch (e) {
    return { t: 'ret', id, ok: false, e: errorText(e) };
  }
}

function asExport(name, fn) {
  if (typeof fn !== 'function') return fn;
  const wrapped = function (...args) { return fn.apply(this, args); };
  wrapped[EXPORT_NAME] = String(name);
  return wrapped;
}

// Answers the export call `id` once its promise settles, or with nil when the wait runs out.
function answerWhenSettled(id, name, promise) {
  unsettled.set(id, { due: performance.now() + PROMISE_WAIT_MS, name, stuck: blocked > 0 });
  const settle = (reply) => {
    if (unsettled.delete(id)) send(reply());
  };
  promise.then(
    (v) => settle(() => answer(id, () => enc(v))),
    (e) => {
      if (unsettled.has(id)) settle(() => ({ t: 'ret', id, ok: false, e: errorText(e) }));
      else console.error(errorText(e));
    },
  );
  // Checked on each turn of the event loop: a 5 ms timer takes about 15 ms on Windows.
  const check = () => {
    if (!unsettled.has(id)) return;
    giveUpWaiting(false);
    setImmediate(check);
  };
  setImmediate(check);
}

function giveUpWaiting(stuckOnly) {
  const now = performance.now();
  for (const [id, { due, name, stuck }] of unsettled) {
    if (now < due || (stuckOnly && !stuck)) continue;
    unsettled.delete(id);
    send({ t: 'ret', id, ok: true, v: null });
    if (slowExports.has(name)) continue;
    slowExports.add(name);
    console.warn(`export '${name}' returned a Promise that did not settle within ${PROMISE_WAIT_MS} ms, so its caller got nil. The export keeps running; send a late result with an event. (shown once)`);
  }
}

// How long a blocked read may sleep: no longer than a stuck export may take.
function sleepLimit() {
  let limit = 1000;
  for (const { due, stuck } of unsettled.values()) {
    if (stuck) limit = Math.min(limit, due - performance.now());
  }
  return Math.max(limit, 0);
}

function readOne() {
  const seen = Atomics.load(sig, 0);
  const r = receiveMessageOnPort(inbox);
  if (r) return r.message;
  Atomics.wait(sig, 0, seen, sleepLimit());
  // Timers stand still while this blocks, so the limit is kept here for stuck exports.
  if (unsettled.size > 0) giveUpWaiting(true);
  return undefined;
}

// Waits for a message `match` accepts, running the server's calls into JavaScript meanwhile.
function waitFor(match) {
  for (;;) {
    const line = readOne();
    if (line === undefined) continue;
    const msg = JSON.parse(line);
    if (msg.t === 'call') { runCall(msg); continue; }
    if (msg.t === 'eof') process.exit(0);
    if (match(msg)) return msg;
    if (msg.t === 'res') stash.set(msg.id, msg);
  }
}

function request(msg) {
  const id = nextCall++;
  msg.id = id;
  send(msg);
  blocked++;
  let got;
  try {
    got = stash.has(id) ? stash.get(id) : waitFor((m) => m.t === 'res' && m.id === id);
  } finally {
    blocked--;
  }
  stash.delete(id);
  if (!got.ok) throw new Error(got.e);
  return dec(got.v);
}

function invoke(name, args) {
  return first(request({ t: 'inv', name, args: enc(args) }));
}

// A call whose answer nobody waits for (logging).
function post(name, args) {
  send({ t: 'inv', id: 0, name, args: enc(args) });
}

function runCall(msg) {
  const f = fns.get(msg.fn);
  const before = globalThis.source;
  globalThis.source = msg.source;
  let reply;
  try {
    if (!f) throw new Error('that JavaScript function is gone');
    let r = f(...dec(msg.args || []));
    if (r && typeof r.then === 'function') {
      if (f[EXPORT_NAME] !== undefined) {
        answerWhenSettled(msg.id, f[EXPORT_NAME], r);
        return;
      }
      r.catch((e) => console.error(e));
      r = undefined;
    }
    reply = { t: 'ret', id: msg.id, ok: true, v: enc(r) };
  } catch (e) {
    reply = { t: 'ret', id: msg.id, ok: false, e: (e && e.stack) || String(e) };
  } finally {
    globalThis.source = before;
  }
  send(reply);
}

inbox.on('message', (line) => {
  const msg = JSON.parse(line);
  if (msg.t === 'call') runCall(msg);
  else if (msg.t === 'eof') process.exit(0);
  else if (msg.t === 'res') stash.set(msg.id, msg);
});

// ---- the script API (FiveM-style server JavaScript) ----
const g = globalThis;
const print = (...a) => post('print', [util.format(...a)]);
for (const k of ['log', 'info', 'debug', 'trace']) console[k] = print;
console.warn = (...a) => print('[warn]', ...a);
console.error = (...a) => print('[error]', ...a);
process.on('uncaughtException', (e) => console.error((e && e.stack) || e));
process.on('unhandledRejection', (e) => console.error((e && e.stack) || e));
// `process.exit()` does not finish while the stdin reader is blocked in a read, so a script that
// exits would leave the server waiting on it. Saying so first lets the server close stdin (which
// ends the read, and the process) and stop waiting at once.
process.on('exit', (code) => {
  try { send({ t: 'exit', code }); } catch (_) { /* the server has gone */ }
});

function defineApi(names) {
  for (const name of names) {
    if (!(name in g)) g[name] = (...args) => invoke(name, args);
  }
}

g.source = null;
g.on = g.AddEventHandler = (name, fn) => invoke('AddEventHandler', [name, fn]);
g.onNet = (name, fn) => {
  invoke('RegisterNetEvent', [name]);
  return invoke('AddEventHandler', [name, fn]);
};
g.RegisterNetEvent = (name, fn) => (fn ? g.onNet(name, fn) : invoke('RegisterNetEvent', [name]));
g.emit = g.TriggerEvent = (name, ...args) => invoke('TriggerEvent', [name, ...args]);
g.emitNet = g.TriggerClientEvent = (name, target, ...args) =>
  invoke('TriggerClientEvent', [name, target, ...args]);

const ticks = new Map();
let nextTick = 1;
g.setTick = (fn) => {
  const id = nextTick++;
  let busy = false;
  ticks.set(id, setInterval(async () => {
    if (busy) return;
    busy = true;
    try { await fn(); } catch (e) { console.error((e && e.stack) || e); } finally { busy = false; }
  }, 16));
  return id;
};
g.clearTick = (id) => {
  clearInterval(ticks.get(id));
  ticks.delete(id);
};
g.Wait = g.Delay = (ms) => new Promise((r) => setTimeout(r, ms || 0));
g.Citizen = {
  trace: (s) => print(String(s).replace(/\n$/, '')),
  wait: g.Wait,
  setTick: g.setTick,
  clearTick: g.clearTick,
};

function resourceExports(resource) {
  return new Proxy({}, {
    get: (_, name) => (typeof name === 'string'
      ? (...args) => invoke(`exports\0${resource}\0${name}`, args)
      : undefined),
  });
}
g.exports = new Proxy((name, fn) => invoke('exports', [name, asExport(name, fn)]), {
  get: (target, resource) => (typeof resource === 'string' ? resourceExports(resource) : target[resource]),
});

function needTypeStripping(file) {
  if (!process.features.typescript) {
    throw new Error(`${file}: .mts and .cts files and .ts files with import or export need Node.js with built-in TypeScript (22.18 or newer; this is ${process.version})`);
  }
}

// Strips a listed `.ts` file's types. Node reports a syntax error with the line but not the
// file (":2"), so the file goes in front. Types become blanks, so lines and columns in later
// errors still point into the `.ts` file and no source map is needed.
function stripTypes(file, code) {
  if (typeof stripTypeScriptTypes !== 'function') {
    throw new Error(`${file}: TypeScript needs Node.js 22.13 or newer (this is ${process.version})`);
  }
  try {
    return stripTypeScriptTypes(code);
  } catch (e) {
    if (e && typeof e.stack === 'string') {
      e.stack = e.stack.startsWith(':') ? file + e.stack : `${file}\n${e.stack}`;
    }
    throw e;
  }
}

// Whether compiling a script failed because the file is an ES module.
function isModuleSyntax(e) {
  return e instanceof SyntaxError
    && /import statement outside a module|Unexpected token 'export'|'import\.meta' outside a module|await is only valid in async functions and the top level bodies of modules/.test(e.message);
}

// TypeScript imports name the file without its extension (`./util`) or with the `.js` it
// compiles to (`./util.js`). Node's resolver wants the real file, so a relative import from a
// TypeScript file that Node cannot find is tried again as `.ts` (`.mts` / `.cts` for `.mjs` /
// `.cjs`), then `.mts`, `.cts` and `/index.ts`. Needs `module.registerHooks` (Node 22.15+).
function resolveTypeScriptImports() {
  const { registerHooks } = require('module');
  if (typeof registerHooks !== 'function' || !process.features.typescript) return;
  registerHooks({
    resolve(specifier, context, next) {
      try {
        return next(specifier, context);
      } catch (e) {
        if (!['ERR_MODULE_NOT_FOUND', 'MODULE_NOT_FOUND', 'ERR_UNSUPPORTED_DIR_IMPORT'].includes(e.code)
          || !/^\.\.?\//.test(specifier) || !context.parentURL
          || !/\.[cm]?ts$/i.test(new URL(context.parentURL).pathname)) throw e;
        const js = /\.([cm]?)js$/i.exec(specifier);
        const tries = js
          ? [`${specifier.slice(0, -js[0].length)}.${js[1]}ts`]
          : ['.ts', '.mts', '.cts', '/index.ts'].map((x) => specifier + x);
        for (const t of tries) {
          try { return next(t, context); } catch (_) { /* try the next one */ }
        }
        throw e;
      }
    },
  });
}

// ---- boot ----
const boot = waitFor((m) => m.t === 'boot');
defineApi(boot.api || []);
g.require = createRequire(path.join(boot.root, 'package.json'));
g.GetResourcePath = g.GetResourcePath || (() => boot.root);
resolveTypeScriptImports();

(async () => {
  try {
    for (const file of boot.scripts) {
      // TypeScript has its types stripped by Node itself: only erasable syntax (no enum,
      // namespace or constructor parameter properties). `.mts` / `.cts` (and `.ts` files a
      // script requires) need Node's built-in type stripping; a listed `.ts` file only needs
      // `module.stripTypeScriptTypes` (Node 22.13+). A `.ts` file with `import` / `export`
      // loads as a module and needs Node's built-in type stripping too.
      if (/\.m[jt]s$/i.test(file)) {
        if (/\.mts$/i.test(file)) needTypeStripping(file);
        await import(pathToFileURL(file).href);
      } else if (/\.c[jt]s$/i.test(file)) {
        if (/\.cts$/i.test(file)) needTypeStripping(file);
        g.require(file);
      } else {
        let code = fs.readFileSync(file, 'utf8').replace(/^﻿/, '').replace(/^#!.*/, '');
        const ts = /\.ts$/i.test(file);
        if (ts) code = stripTypes(file, code);
        let script;
        try {
          script = new vm.Script(code, { filename: file, importModuleDynamically: vm.constants.USE_MAIN_CONTEXT_DEFAULT_LOADER });
        } catch (e) {
          // A `.ts` file written as a module (`import` / `export`) loads as one, so files can
          // import each other the way TypeScript is usually written.
          if (!ts || !isModuleSyntax(e)) throw e;
          needTypeStripping(file);
          await import(pathToFileURL(file).href);
          continue;
        }
        script.runInThisContext();
      }
    }
    send({ t: 'ready' });
  } catch (e) {
    send({ t: 'fail', e: (e && e.stack) || String(e) });
  }
})();
})();
