const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");

const APP_JS_PATH = path.join(__dirname, "..", "web", "app.js");
const INDEX_HTML_PATH = path.join(__dirname, "..", "web", "index.html");

class MockClassList {
  constructor(initial = []) {
    this.set = new Set(initial);
  }
  add(...names) {
    for (const n of names) if (n) this.set.add(n);
  }
  remove(...names) {
    for (const n of names) this.set.delete(n);
  }
  toggle(name, force) {
    if (force === undefined) {
      if (this.set.has(name)) {
        this.set.delete(name);
        return false;
      }
      this.set.add(name);
      return true;
    }
    if (force) this.set.add(name);
    else this.set.delete(name);
    return Boolean(force);
  }
  contains(name) {
    return this.set.has(name);
  }
}

class MockElement {
  constructor(tagName = "div", id = "") {
    this.tagName = tagName.toUpperCase();
    this.id = id;
    this.dataset = {};
    this.attributes = {};
    this.style = {};
    this.classList = new MockClassList();
    this.children = [];
    this.parentNode = null;
    this.listeners = new Map();
    this.textContent = "";
    this.value = "";
    this.checked = false;
    this.disabled = false;
    this.type = "";
    this.placeholder = "";
    this.min = "";
    this.max = "";
    this.step = "";
    this.scrollTop = 0;
    this.scrollHeight = 0;
    this._className = "";
  }
  get className() {
    return this._className;
  }
  set className(v) {
    this._className = String(v || "");
    this.classList = new MockClassList(this._className.split(/\s+/).filter(Boolean));
  }
  setAttribute(k, v) {
    this.attributes[k] = String(v);
  }
  getAttribute(k) {
    return this.attributes[k] ?? null;
  }
  removeAttribute(k) {
    delete this.attributes[k];
  }
  get childNodes() {
    return this.children;
  }
  get firstChild() {
    return this.children[0] || null;
  }
  removeChild(child) {
    const idx = this.children.indexOf(child);
    if (idx >= 0) this.children.splice(idx, 1);
    return child;
  }
  appendChild(child) {
    if (!child) return child;
    child.parentNode = this;
    this.children.push(child);
    return child;
  }
  append(...nodes) {
    for (const n of nodes) this.appendChild(n);
  }
  replaceChildren(...nodes) {
    this.children = [];
    for (const n of nodes) this.appendChild(n);
  }
  addEventListener(type, fn) {
    if (!this.listeners.has(type)) this.listeners.set(type, []);
    this.listeners.get(type).push(fn);
  }
  async click() {
    for (const fn of this.listeners.get("click") || []) {
      await fn({ preventDefault() {}, target: this, currentTarget: this });
    }
  }
  focus() {}
  scrollIntoView() {}
  closest(sel) {
    if (sel === ".card") {
      if (!this._cardParent) {
        this._cardParent = new MockElement("div", this.id ? `${this.id}-card` : "");
        this._cardParent.classList.add("card");
      }
      return this._cardParent;
    }
    return this.parentNode || this;
  }
  querySelector(sel) {
    if (sel === ".nav-label") {
      if (!this._navLabel) {
        this._navLabel = new MockElement("span");
        this.appendChild(this._navLabel);
      }
      return this._navLabel;
    }
    return null;
  }
  querySelectorAll() {
    return [];
  }
  findAllByTag(tag) {
    const out = [];
    const target = tag.toUpperCase();
    const walk = (el) => {
      if (el.tagName === target) out.push(el);
      for (const c of el.children || []) walk(c);
    };
    walk(this);
    return out;
  }
}

function createPanelEnv(sessionPayload, mockApi = {}) {
  const byIdMap = new Map();
  const navViews = [
    "dashboard",
    "presets",
    "players",
    "resources",
    "resmon",
    "bans",
    "whitelist",
    "console",
    "schedule",
    "switches",
    "admins",
    "audit",
  ];
  const navButtons = navViews.map((v) => {
    const b = new MockElement("button", `nav-${v}`);
    b.className = "nav-btn";
    b.dataset.view = v;
    const lbl = new MockElement("span");
    lbl.className = "nav-label";
    lbl.textContent = v;
    b._navLabel = lbl;
    b.appendChild(lbl);
    return b;
  });

  const getOrCreate = (id) => {
    if (!byIdMap.has(id)) {
      byIdMap.set(id, new MockElement("div", id));
    }
    return byIdMap.get(id);
  };

  const fetchCalls = [];
  const fetchFn = async (url, opts) => {
    fetchCalls.push({ url, method: (opts && opts.method) || "GET", body: opts && opts.body });
    if (url === "/api/session") {
      return { status: 200, ok: true, async json() { return sessionPayload; } };
    }
    if (url === "/api/resmon") {
      return {
        status: 200,
        ok: true,
        async json() {
          return {
            tick_rate_hz: 25,
            server_tick: 100,
            tick_ema_us: 40.0,
            tick_p99_us: 80,
            resources: [
              { name: "americasm-chat", avg_us: 10, peak_us: 20, p99_us: 18, memory_kb: 32, handles: 2, status: "running" },
            ],
          };
        },
      };
    }
    if (url === "/api/players") {
      return {
        status: 200,
        ok: true,
        async json() {
          return [{ id: 7, nickname: "Alice", identity_id: "cta:1111", rtt_ms: 25 }];
        },
      };
    }
    if (url === "/api/backup" && opts && opts.method === "POST") {
      return {
        status: 200,
        ok: true,
        async json() {
          return mockApi.backup || { ok: true, path: "backups/server-2026-12-13.db" };
        },
      };
    }
    return { status: 200, ok: true, async json() { return mockApi[url] || {}; } };
  };

  const document = {
    activeElement: null,
    body: new MockElement("body"),
    getElementById: getOrCreate,
    createElement: (tag) => new MockElement(tag),
    querySelector: () => null,
    querySelectorAll: (sel) => {
      if (sel === ".nav-btn") return navButtons;
      return [];
    },
    addEventListener: () => {},
  };

  const windowObj = {
    document,
    location: { reload() {} },
    setInterval: () => 1,
    clearInterval: () => {},
    setTimeout: () => 1,
    clearTimeout: () => {},
    addEventListener: () => {},
    matchMedia: () => ({ matches: false, addEventListener() {} }),
  };

  const src = fs.readFileSync(APP_JS_PATH, "utf8");
  const context = vm.createContext({
    window: windowObj,
    document,
    fetch: fetchFn,
    console,
    Date,
    Math,
    Number,
    String,
    Boolean,
    Array,
    Object,
    JSON,
    Set,
    Map,
    Promise,
    encodeURIComponent,
    setTimeout,
    clearTimeout,
  });
  vm.runInContext(src, context, { filename: "app.js" });

  return { document, navButtons, byIdMap, fetchCalls, getOrCreate };
}

async function flushMicrotasks() {
  for (let i = 0; i < 8; i++) {
    await new Promise((r) => setImmediate(r));
  }
}

test("O07: viewer & moderator do NOT see Restart/Stop buttons in resmon, admin DOES", async () => {
  const viewerEnv = createPanelEnv({
    authenticated: true,
    username: "v1",
    role: "viewer",
    capabilities: ["status.read"],
  });
  await flushMicrotasks();
  const viewerResmonBtns = viewerEnv.getOrCreate("resmon-tbody").findAllByTag("button");
  assert.equal(viewerResmonBtns.length, 0, "viewer must not see Restart/Stop buttons in resmon");

  const modEnv = createPanelEnv({
    authenticated: true,
    username: "m1",
    role: "moderator",
    capabilities: ["status.read", "moderation.act"],
  });
  await flushMicrotasks();
  const modResmonBtns = modEnv.getOrCreate("resmon-tbody").findAllByTag("button");
  assert.equal(modResmonBtns.length, 0, "moderator must not see Restart/Stop buttons in resmon");

  const adminEnv = createPanelEnv({
    authenticated: true,
    username: "a1",
    role: "admin",
    capabilities: ["status.read", "moderation.act", "resources.manage", "backup.create", "supervision.manage"],
  });
  await flushMicrotasks();
  const adminResmonBtns = adminEnv.getOrCreate("resmon-tbody").findAllByTag("button").map((b) => b.textContent);
  assert.deepEqual(adminResmonBtns, ["Restart", "Stop"]);
});

test("O07: UI enforces server capabilities for nav, player actions, and hot backup confirmation receipt", async () => {
  const html = fs.readFileSync(INDEX_HTML_PATH, "utf8");
  assert.match(html, /id="backup-now-btn"/, "index.html must expose #backup-now-btn");
  assert.match(html, /id="backup-receipt"/, "index.html must expose #backup-receipt");

  // Admin without backup.create capability advertised -> backup card hidden!
  const restrictedAdmin = createPanelEnv({
    authenticated: true,
    username: "a_nobackup",
    role: "admin",
    capabilities: ["status.read", "resources.manage"],
  });
  await flushMicrotasks();
  assert.equal(
    restrictedAdmin.getOrCreate("backup-card").classList.contains("hidden"),
    true,
    "backup card must be hidden when backup.create capability is absent"
  );

  // Admin WITH backup.create capability -> backup card visible and clicking writes receipt!
  const fullAdmin = createPanelEnv({
    authenticated: true,
    username: "a_full",
    role: "admin",
    capabilities: [
      "status.read",
      "moderation.act",
      "resources.manage",
      "world.manage",
      "access.manage",
      "logs.read",
      "supervision.manage",
      "backup.create",
    ],
  });
  await flushMicrotasks();
  assert.equal(fullAdmin.getOrCreate("backup-card").classList.contains("hidden"), false);

  const playerBtnsAdmin = fullAdmin.getOrCreate("players-tbody").findAllByTag("button").map((b) => b.textContent);
  assert.deepEqual(
    playerBtnsAdmin,
    ["Warn", "Kick", "Ban"],
    "admin without console.execute must not see superadmin console player buttons"
  );

  await fullAdmin.getOrCreate("backup-now-btn").click();
  await flushMicrotasks();
  assert.ok(
    fullAdmin.fetchCalls.some((c) => c.url === "/api/backup" && c.method === "POST"),
    "clicking #backup-now-btn must POST /api/backup"
  );
  assert.match(
    fullAdmin.getOrCreate("backup-receipt").textContent,
    /backups\/server-2026-12-13\.db/,
    "backup receipt must display returned backup path"
  );
});

test("searching fetched logs is case insensitive and does not request or discard log pages", async () => {
  const env = createPanelEnv({ authenticated: true, username: "logs", role: "superadmin", capabilities: ["status.read", "logs.read", "console.execute"] }, {
    "/api/logs?since=0&limit=100": { entries: [
      { seq: 1, level: "WARN", target: "chat", message: "Failed to LOAD resource" },
      { seq: 2, level: "INFO", target: "inventory", message: "Ready" },
    ], latest_seq: 2, has_more: true },
  });
  await flushMicrotasks();
  await env.navButtons.find(b => b.dataset.view === "console").click();
  await flushMicrotasks();
  const search = env.getOrCreate("logs-message-search");
  const input = search.listeners.get("input");
  assert.ok(input && input.length, "message search should be wired");
  const before = env.fetchCalls.length;
  search.value = "  load RESOURCE  ";
  for (const fn of input) fn({ target: search });
  assert.deepEqual(env.getOrCreate("live-logs-output").children.map(n => n.textContent), ["[--:--:--] [WARN] [chat] Failed to LOAD resource"]);
  assert.equal(env.getOrCreate("logs-older-btn").disabled, false);
  search.value = "unmatched";
  for (const fn of input) fn({ target: search });
  assert.match(env.getOrCreate("live-logs-output").children[0].textContent, /No loaded log entries match/);
  search.value = "";
  for (const fn of input) fn({ target: search });
  assert.equal(env.getOrCreate("live-logs-output").children.length, 2);
  assert.equal(env.fetchCalls.length, before);
});
