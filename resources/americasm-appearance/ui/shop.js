"use strict";

const form = document.querySelector("form");
const byId = id => document.getElementById(id);
const LABELS = {
  top: "Tops", undershirt: "Undershirts", pants: "Pants", shoes: "Shoes", hat: "Hats",
  glasses: "Glasses", accessories: "Accessories", hair: "Hair", hairColor: "Hair colour",
  beard: "Facial hair", eyebrows: "Eyebrows", body: "Body",
};
// What slot value 0 is called in each slot.
const NONE = {
  top: "Default top", undershirt: "Plain white T-shirt", pants: "Default pants", shoes: "Default shoes",
  hat: "No hat", glasses: "No glasses", accessories: "No accessory", hair: "Default hair",
  hairColor: "Default colour", beard: "Clean shaven", eyebrows: "Default eyebrows",
};
const GROUPED = new Set(["Hats & Caps", "Glasses"]);
let reqId = 0;
let state = null;
let previewTimer = null;

function post(callback, payload = {}) {
  const message = { callback, payload, reqId: ++reqId };
  if (window.parent !== window) window.parent.postMessage(message, "https://americasm-nui.local");
  else window.chrome.webview.postMessage(JSON.stringify(message));
}

const num = v => (Number.isFinite(Number(v)) ? Number(v) : 0);
const setting = (look, key) => {
  const s = look.settings || {};
  return s[key] ?? s[String(key)];
};

function changedKeys() {
  const out = [];
  for (const key of state.categories) {
    if (key === "body") {
      if (state.body.some(p => setting(state.now, p.key) !== undefined && num(setting(state.now, p.key)) !== num(setting(state.look, p.key)))) out.push("body");
    } else if (num(state.now[key]) !== num(state.look[key])) out.push(key);
  }
  return out;
}

function updateTotal() {
  const keys = changedKeys();
  const total = keys.reduce((sum, key) => sum + num(state.prices[key]), 0);
  byId("total").textContent = keys.length ? (total > 0 ? "$" + total : "Free") + " for " + keys.length + " change" + (keys.length > 1 ? "s" : "") : "No changes";
  byId("buy").disabled = !keys.length;
  byId("buy").textContent = total > 0 ? "Buy for $" + total : "Save";
}

function sendPreview(change) {
  clearTimeout(previewTimer);
  state.pending = Object.assign(state.pending || {}, change);
  previewTimer = setTimeout(() => {
    const pending = state.pending;
    state.pending = null;
    if (pending) post("preview", pending);
  }, 220);
}

function pick(key, value) {
  state.now[key] = value;
  sendPreview({ [key]: value });
  updateTotal();
}

function tabs() {
  const nav = byId("tabs");
  nav.replaceChildren();
  for (const key of state.categories) {
    const b = document.createElement("button");
    b.type = "button";
    b.textContent = LABELS[key] || key;
    b.setAttribute("aria-pressed", String(key === state.tab));
    b.onclick = () => { state.tab = key; byId("search").value = ""; tabs(); render(); };
    nav.append(b);
  }
}

function entries(key) {
  const catalog = window.AppearanceCatalog || {};
  const list = ((catalog[state.gender] || {})[key]) || [];
  const allowed = state.allowed && state.allowed[key];
  const ok = value => {
    if (!allowed) return true;
    if (allowed.min !== undefined || allowed.max !== undefined) return value >= num(allowed.min ?? -Infinity) && value <= num(allowed.max ?? Infinity);
    return Object.values(allowed).map(Number).includes(value);
  };
  const out = [];
  if (ok(0)) out.push({ value: 0, name: NONE[key] || "None", sub: "" });
  list.forEach((e, i) => {
    const value = i + 1;
    const sub = (catalog.subs || [])[e[1]] || "";
    if (e[2] && num(state.look[key]) !== value) return; // never shows on this body
    if (key === "accessories" && GROUPED.has(sub)) return; // hats and glasses have their own tabs
    if (ok(value)) out.push({ value, name: e[0], sub });
  });
  // Value 0 first, then by name (the list order is the client's, not alphabetical).
  const none = out.length && out[0].value === 0 ? out.shift() : null;
  out.sort((a, b) => a.name.localeCompare(b.name));
  if (none) out.unshift(none);
  return out;
}

function renderBody(section) {
  for (const part of state.body) {
    const wrap = document.createElement("label");
    wrap.className = "slider";
    const input = document.createElement("input");
    input.type = "range"; input.min = "-500"; input.max = "1500"; input.step = "10";
    const current = setting(state.now, part.key);
    input.value = String(current === undefined ? 0 : num(current));
    const out = document.createElement("output");
    const show = () => { out.textContent = (num(input.value) / 1000).toFixed(2); };
    show();
    input.oninput = () => {
      show();
      state.now.settings = Object.assign({}, state.now.settings, { [part.key]: num(input.value) });
      sendPreview({ settings: Object.assign({}, (state.pending || {}).settings, { [part.key]: num(input.value) }) });
      updateTotal();
    };
    wrap.append(part.label, out, input);
    section.append(wrap);
  }
}

function render() {
  const section = byId("list");
  section.replaceChildren();
  const key = state.tab;
  byId("search").hidden = key === "body";
  if (key === "body") return renderBody(section);
  const q = byId("search").value.trim().toLowerCase();
  const rows = entries(key).filter(e => !q || e.name.toLowerCase().includes(q) || e.sub.toLowerCase().includes(q));
  if (!rows.length) {
    const p = document.createElement("p");
    p.className = "empty";
    p.textContent = "Nothing matches.";
    section.append(p);
    return;
  }
  const frag = document.createDocumentFragment();
  for (const e of rows) {
    const row = document.createElement("div");
    row.className = "row";
    row.tabIndex = 0;
    row.dataset.value = e.value;
    row.setAttribute("aria-selected", String(num(state.now[key]) === e.value));
    const name = document.createElement("div");
    name.textContent = e.name;
    const sub = document.createElement("small");
    sub.textContent = e.sub;
    row.append(name, sub);
    row.onclick = () => select(row);
    frag.append(row);
  }
  section.append(frag);
  section.querySelector('[aria-selected="true"]')?.scrollIntoView({ block: "center" });
}

function select(row) {
  if (!row) return;
  byId("list").querySelectorAll('[aria-selected="true"]').forEach(r => r.setAttribute("aria-selected", "false"));
  row.setAttribute("aria-selected", "true");
  row.focus();
  pick(state.tab, num(row.dataset.value));
}

function show(data) {
  state = {
    session: data.session,
    gender: data.gender,
    categories: data.categories || [],
    prices: data.prices || {},
    allowed: data.allowed || null,
    body: data.body || [],
    look: data.look || {},
    now: JSON.parse(JSON.stringify(data.look || {})),
    tab: (data.categories || [])[0],
  };
  byId("mode").textContent = data.mode || "";
  byId("title").textContent = data.title || "Appearance";
  byId("search").value = "";
  form.hidden = false;
  tabs();
  render();
  updateTotal();
}

form.onsubmit = event => {
  event.preventDefault();
  if (!state || byId("buy").disabled) return;
  byId("buy").disabled = true;
  clearTimeout(previewTimer);
  if (state.pending) post("preview", state.pending);
  state.pending = null;
  setTimeout(() => post("finish", { save: true }), 250);
};
const cancel = () => { clearTimeout(previewTimer); if (state) state.pending = null; post("finish", { save: false }); };
byId("close").onclick = cancel;
byId("cancel").onclick = cancel;
byId("search").oninput = () => render();
window.addEventListener("keydown", event => {
  if (form.hidden || !state) return;
  if (event.key === "Escape") return cancel();
  if (event.key === "ArrowDown" || event.key === "ArrowUp") {
    const rows = [...byId("list").querySelectorAll(".row")];
    if (!rows.length) return;
    event.preventDefault();
    const at = rows.findIndex(r => r.getAttribute("aria-selected") === "true");
    const next = rows[Math.max(0, Math.min(rows.length - 1, at + (event.key === "ArrowDown" ? 1 : -1)))];
    select(next);
  }
});
function receive(message) {
  if (message?.action === "open") show(message.data);
  if (message?.action === "close") { form.hidden = true; state = null; }
}
window.addEventListener("message", event => {
  if (event.source === window.parent) receive(event.data);
});
window.chrome?.webview?.addEventListener("message", event => receive(event.data));
