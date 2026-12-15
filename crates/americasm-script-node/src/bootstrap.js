// AmericasM Node.js resource host. Runs with `node -e` in the resource's folder; talks to the
// server over stdin/stdout, one JSON message per line. See src/lib.rs. Everything is inside one
// function so its names stay out of the global scope the resource's scripts share.
(function () {
'use strict';
const fs = require('fs');
const path = require('path');
const util = require('util');
const vm = require('vm');
const { createRequire } = require('module');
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
  for (const k of keys) o[k] = dec(v[k]);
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

function readOne() {
  const seen = Atomics.load(sig, 0);
  const r = receiveMessageOnPort(inbox);
  if (r) return r.message;
  Atomics.wait(sig, 0, seen, 1000);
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
  const got = stash.has(id) ? stash.get(id) : waitFor((m) => m.t === 'res' && m.id === id);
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
g.exports = new Proxy((name, fn) => invoke('exports', [name, fn]), {
  get: (target, resource) => (typeof resource === 'string' ? resourceExports(resource) : target[resource]),
});

// ---- boot ----
const boot = waitFor((m) => m.t === 'boot');
defineApi(boot.api || []);
g.require = createRequire(path.join(boot.root, 'package.json'));
g.GetResourcePath = g.GetResourcePath || (() => boot.root);

(async () => {
  try {
    for (const file of boot.scripts) {
      if (/\.mjs$/i.test(file)) {
        await import(pathToFileURL(file).href);
      } else if (/\.cjs$/i.test(file)) {
        g.require(file);
      } else {
        const code = fs.readFileSync(file, 'utf8').replace(/^﻿/, '').replace(/^#!.*/, '');
        vm.runInThisContext(code, { filename: file, importModuleDynamically: vm.constants.USE_MAIN_CONTEXT_DEFAULT_LOADER });
      }
    }
    send({ t: 'ready' });
  } catch (e) {
    send({ t: 'fail', e: (e && e.stack) || String(e) });
  }
})();
})();
