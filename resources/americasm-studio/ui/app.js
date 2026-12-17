"use strict";

// Studio panel. No inline scripts, no eval, no innerHTML; messages only from the host shell.
(function () {
  const ORIGIN = "https://americasm-nui.local";
  let nextReqId = 1;
  let catalogue = { props: [], vehicles: [] };
  let state = null; // the open scene, or null on the start page
  let focused = false;
  let tab = "add";
  let armed = null; // { kind, model, label } placed with the next click in the world
  let flying = false; // the free camera is on
  let panelOpen = false;

  function byId(id) {
    return document.getElementById(id);
  }

  function el(tag, cls, text) {
    const node = document.createElement(tag);
    if (cls) node.className = cls;
    if (text !== undefined && text !== null) node.textContent = String(text);
    return node;
  }

  function clear(node) {
    while (node.firstChild) node.removeChild(node.firstChild);
  }

  function post(callbackName, payload) {
    const envelope = { callback: callbackName, reqId: nextReqId++, payload: payload || {} };
    if (window.parent && window.parent !== window) {
      window.parent.postMessage(envelope, ORIGIN);
    } else if (window.chrome && window.chrome.webview && typeof window.chrome.webview.postMessage === "function") {
      window.chrome.webview.postMessage(JSON.stringify(envelope));
    }
  }

  function act(action) {
    post("act", { action: action, args: Array.prototype.slice.call(arguments, 1) });
  }

  // A button that needs a second click within 3 s (deleting is final).
  function confirmClick(btn, label, fn) {
    btn.addEventListener("click", function (ev) {
      ev.stopPropagation();
      if (btn.dataset.armed === "1") {
        btn.dataset.armed = "";
        btn.classList.remove("armed");
        btn.textContent = label;
        fn();
        return;
      }
      btn.dataset.armed = "1";
      btn.classList.add("armed");
      btn.textContent = "Click again";
      setTimeout(function () {
        btn.dataset.armed = "";
        btn.classList.remove("armed");
        btn.textContent = label;
      }, 3000);
    });
  }

  // ---- Start page -------------------------------------------------------------------------

  function renderHome(data) {
    state = null;
    if (data && data.catalogue) catalogue = data.catalogue;
    byId("home").classList.remove("hidden");
    byId("editor").classList.add("hidden");
    byId("title").textContent = "";
    armed = null;
    updateViewport();
    const list = byId("scene-list");
    clear(list);
    const scenes = (data && Array.isArray(data.scenes)) ? data.scenes : [];
    if (scenes.length === 0) {
      list.appendChild(el("p", "muted small", "Nothing yet. Give it a name and press New scene."));
    }
    scenes.forEach(function (s) {
      const row = el("div", "item");
      row.appendChild(el("span", "badge", s.kind === "race" ? "Race" : "Scene"));
      row.appendChild(el("span", "name", s.name));
      if (s.published) row.appendChild(el("span", "badge live", "Live"));
      row.appendChild(el("span", "meta", s.kind === "race" ? s.checkpoints + " cp" : s.objects + " obj"));
      const edit = el("button", "btn small", "Edit");
      edit.type = "button";
      edit.addEventListener("click", function (ev) {
        ev.stopPropagation();
        act("edit", s.id);
      });
      row.appendChild(edit);
      const pub = el("button", "btn small", s.published ? "Take down" : "Publish");
      pub.type = "button";
      pub.addEventListener("click", function (ev) {
        ev.stopPropagation();
        act(s.published ? "unpublish" : "publish", s.id);
      });
      row.appendChild(pub);
      const del = el("button", "btn small danger", "Delete");
      del.type = "button";
      confirmClick(del, "Delete", function () {
        act("delete", s.id);
      });
      row.appendChild(del);
      list.appendChild(row);
    });
    if (data && typeof data.live === "number") {
      byId("live-count").textContent = data.live + " of " + data.liveLimit + " published objects in use.";
    }
  }

  // ---- Editor ----------------------------------------------------------------------------

  function setTab(name) {
    tab = name;
    document.querySelectorAll(".tab").forEach(function (t) {
      t.classList.toggle("active", t.dataset.tab === name);
    });
    document.querySelectorAll(".tab-body").forEach(function (b) {
      b.classList.toggle("hidden", b.dataset.body !== name);
    });
  }

  function renderCatalogue() {
    const box = byId("catalogue");
    clear(box);
    const q = byId("search").value.trim().toLowerCase();
    function section(title, items, kind) {
      const hits = items.filter(function (it) {
        return !q || it.label.toLowerCase().indexOf(q) >= 0 || it.model.toLowerCase().indexOf(q) >= 0;
      });
      if (hits.length === 0) return;
      box.appendChild(el("div", "group", title));
      hits.forEach(function (it) {
        const b = el("button", "item");
        b.type = "button";
        b.appendChild(el("span", "name", it.label));
        b.appendChild(el("span", "meta", it.group || ""));
        b.addEventListener("click", function () {
          arm(kind, it.model, it.label);
        });
        box.appendChild(b);
      });
    }
    section("Props", catalogue.props || [], "prop");
    section("Cars", catalogue.vehicles || [], "vehicle");
  }

  function selectedObject() {
    if (!state || !state.selected) return null;
    return state.objects[state.selected - 1] || null;
  }

  function renderObjects() {
    const list = byId("object-list");
    clear(list);
    state.objects.forEach(function (o, i) {
      const row = el("button", "item" + (state.selected === i + 1 ? " active" : ""));
      row.type = "button";
      row.appendChild(el("span", "meta", i + 1));
      row.appendChild(el("span", "name", o.label));
      if (!o.ok) row.appendChild(el("span", "badge warn", "Not shown"));
      row.addEventListener("click", function () {
        act("select", i + 1);
      });
      list.appendChild(row);
    });
    if (state.objects.length === 0) {
      list.appendChild(el("p", "muted small", "Nothing placed yet. Pick something under Add."));
    }
    const o = selectedObject();
    byId("selected").classList.toggle("hidden", !o);
    if (o) {
      byId("sel-name").textContent = state.selected + ". " + o.label;
      const set = function (id, v) {
        const input = byId(id);
        if (document.activeElement !== input) input.value = Number(v).toFixed(id === "ch" ? 0 : 2);
      };
      set("cx", o.x);
      set("cy", o.y);
      set("cz", o.z);
      set("ch", o.h);
    }
    byId("obj-count").textContent = state.objects.length + "/" + state.limit;
  }

  function renderPoints(boxId, points, list, label) {
    const box = byId(boxId);
    clear(box);
    (points || []).forEach(function (p, i) {
      const row = el("div", "item");
      const last = list === "cp" && i === points.length - 1;
      row.appendChild(el("span", "name", last ? "Finish" : label + " " + (i + 1)));
      row.appendChild(el("span", "meta", Math.round(p.x) + ", " + Math.round(p.y)));
      const del = el("button", "btn small danger", "Remove");
      del.type = "button";
      del.addEventListener("click", function () {
        act("removePoint", list === "cp" ? "checkpoints" : "grid", i + 1);
      });
      row.appendChild(del);
      box.appendChild(row);
    });
    if (!points || points.length === 0) box.appendChild(el("p", "muted small", "None yet."));
  }

  function renderState(s) {
    // An empty Lua list can arrive as {} instead of [].
    ["objects", "grid", "checkpoints"].forEach(function (k) {
      if (!Array.isArray(s[k])) s[k] = [];
    });
    state = s;
    byId("home").classList.add("hidden");
    byId("editor").classList.remove("hidden");
    byId("title").textContent = s.scene.name;
    const isRace = s.scene.kind === "race";
    byId("race-tab").classList.toggle("hidden", !isRace);
    if (!isRace && tab === "race") setTab("add");
    renderCatalogue();
    renderObjects();
    renderPoints("grid-list", s.grid, "grid", "Start");
    renderPoints("cp-list", s.checkpoints, "cp", "Checkpoint");
    byId("dirty").textContent = s.dirty ? "Not saved" : s.scene.published ? "Live for everyone" : "Saved";
    byId("publish").textContent = s.scene.published ? "Take down" : "Publish";
    updateViewport();
  }

  function nudge(right, forward, up, turn) {
    const o = selectedObject();
    if (!o) return;
    const step = Number(byId("step").value) || 0.25;
    const turnStep = Number(byId("turn-step").value) || 15;
    act("nudge", state.selected, right * step, forward * step, up * step, turn * turnStep);
  }

  // ---- Focus and messages ----------------------------------------------------------------

  // ---- The world behind the panel ---------------------------------------------------------

  function updateViewport() {
    const on = panelOpen && focused && state !== null;
    byId("viewport").classList.toggle("hidden", !on);
    byId("viewport").classList.toggle("armed", !!armed);
    byId("freecam").classList.toggle("hidden", state === null);
    byId("freecam").classList.toggle("on", flying);
    byId("cam-hint").classList.toggle("hidden", !(flying && on));
    byId("place-hint").classList.toggle("hidden", !(armed && on));
  }

  function arm(kind, model, label) {
    armed = { kind: kind, model: model, label: label };
    byId("place-text").textContent = "Click where the " + label + " goes. Shift-click places more.";
    post("arm", { kind: kind, model: model });
    updateViewport();
  }

  function disarm() {
    if (!armed) return;
    armed = null;
    post("arm", {});
    updateViewport();
  }

  let noticeTimer = null;
  function notice(text) {
    const n = byId("notice");
    n.textContent = text;
    n.classList.remove("hidden");
    clearTimeout(noticeTimer);
    noticeTimer = setTimeout(function () {
      n.classList.add("hidden");
    }, 4000);
  }

  // Keys that fly the free camera. The page has the keyboard while it has focus, so it sends
  // what is held whenever that changes.
  const held = {};
  let lastKeys = "";
  function sendCamKeys() {
    const v = {
      forward: (held.w ? 1 : 0) - (held.s ? 1 : 0),
      right: (held.d ? 1 : 0) - (held.a ? 1 : 0),
      up: (held[" "] ? 1 : 0) - (held.c ? 1 : 0),
      fast: !!held.shift,
    };
    const key = JSON.stringify(v);
    if (key === lastKeys) return;
    lastKeys = key;
    post("camKeys", v);
  }

  function setFlying(on) {
    flying = on;
    if (!on) {
      Object.keys(held).forEach(function (k) {
        held[k] = false;
      });
      lastKeys = "";
    }
    updateViewport();
  }

  function wireViewport() {
    const vp = byId("viewport");
    let leftDown = false;
    let rightDown = false;
    let lastMove = 0;
    let lookX = 0;
    let lookY = 0;
    let lookTimer = null;
    function mouse(phase, ev) {
      post("mouse", { phase: phase, x: ev.clientX, y: ev.clientY, w: window.innerWidth, h: window.innerHeight, shift: ev.shiftKey });
    }
    function flushLook() {
      lookTimer = null;
      if (lookX === 0 && lookY === 0) return;
      post("camLook", { dx: lookX, dy: lookY });
      lookX = 0;
      lookY = 0;
    }
    vp.addEventListener("contextmenu", function (ev) {
      ev.preventDefault();
    });
    vp.addEventListener("mousedown", function (ev) {
      ev.preventDefault();
      if (document.activeElement && document.activeElement.blur) document.activeElement.blur();
      if (ev.button === 0) {
        leftDown = true;
        mouse("down", ev);
      } else if (ev.button === 2 && flying) {
        rightDown = true;
        vp.classList.add("looking");
      }
    });
    vp.addEventListener("mousemove", function (ev) {
      if (rightDown) {
        lookX += ev.movementX || 0;
        lookY += ev.movementY || 0;
        if (!lookTimer) lookTimer = setTimeout(flushLook, 40);
        return;
      }
      if (!leftDown && !armed) return;
      const now = Date.now();
      if (now - lastMove < 60) return;
      lastMove = now;
      mouse("move", ev);
    });
    window.addEventListener("mouseup", function (ev) {
      if (ev.button === 0 && leftDown) {
        leftDown = false;
        mouse("up", ev);
        if (armed && !ev.shiftKey) {
          armed = null;
          updateViewport();
        }
      } else if (ev.button === 2 && rightDown) {
        rightDown = false;
        vp.classList.remove("looking");
        flushLook();
      }
    });
    byId("place-front").addEventListener("click", function () {
      if (!armed) return;
      act("place", armed.kind, armed.model);
      disarm();
    });
    byId("place-cancel").addEventListener("click", disarm);
    byId("freecam").addEventListener("click", function () {
      post("freecam", { on: !flying });
    });
  }

  function setFocus(on) {
    focused = on;
    byId("panel").classList.toggle("walking", !on);
    byId("walk-hint").classList.toggle("hidden", on || byId("panel").classList.contains("hidden"));
    if (!on) {
      armed = null;
      setFlying(false);
    }
    updateViewport();
  }

  function handleMessage(msg) {
    if (!msg || typeof msg !== "object") return;
    if (msg.action === "open") {
      panelOpen = true;
      byId("panel").classList.remove("hidden");
      updateViewport();
    } else if (msg.action === "close") {
      panelOpen = false;
      byId("panel").classList.add("hidden");
      byId("walk-hint").classList.add("hidden");
      state = null;
      armed = null;
      setFlying(false);
    } else if (msg.action === "freecam") {
      setFlying(msg.on === true);
    } else if (msg.action === "armed") {
      if (!msg.model) {
        armed = null;
        updateViewport();
      }
    } else if (msg.action === "notice" && typeof msg.text === "string") {
      notice(msg.text);
    } else if (msg.action === "focus") {
      setFocus(msg.focus === true);
    } else if (msg.action === "home") {
      renderHome(msg.data);
    } else if (msg.action === "state" && msg.state && msg.state.scene) {
      renderState(msg.state);
    }
  }

  function wire() {
    wireViewport();
    byId("walk").addEventListener("click", function () {
      post("walk", {});
    });
    byId("new-scene").addEventListener("click", function () {
      act("create", byId("new-name").value, "scene");
    });
    byId("new-race").addEventListener("click", function () {
      act("create", byId("new-name").value, "race");
      setTab("race");
    });
    document.querySelectorAll(".tab").forEach(function (t) {
      t.addEventListener("click", function () {
        setTab(t.dataset.tab);
      });
    });
    byId("search").addEventListener("input", renderCatalogue);
    byId("add-model").addEventListener("click", function () {
      const m = byId("model").value.trim();
      if (/^[A-Za-z0-9_.\-]{2,64}$/.test(m)) arm("prop", m, m);
    });
    document.querySelectorAll("[data-nudge]").forEach(function (b) {
      b.addEventListener("click", function () {
        const v = b.dataset.nudge.split(",").map(Number);
        nudge(v[0], v[1], v[2], v[3]);
      });
    });
    document.querySelectorAll("[data-turn]").forEach(function (b) {
      b.addEventListener("click", function () {
        nudge(0, 0, 0, Number(b.dataset.turn));
      });
    });
    ["cx", "cy", "cz", "ch"].forEach(function (id) {
      byId(id).addEventListener("change", function () {
        const o = selectedObject();
        if (!o) return;
        act("set", state.selected, Number(byId("cx").value), Number(byId("cy").value), Number(byId("cz").value), Number(byId("ch").value));
      });
    });
    byId("bring").addEventListener("click", function () {
      if (state && state.selected) act("bring", state.selected);
    });
    byId("visit").addEventListener("click", function () {
      if (state && state.selected) act("visit", state.selected);
    });
    byId("duplicate").addEventListener("click", function () {
      if (state && state.selected) act("duplicate", state.selected);
    });
    confirmClick(byId("remove"), "Delete", function () {
      if (state && state.selected) act("remove", state.selected);
    });
    byId("add-grid").addEventListener("click", function () {
      act("addGrid");
    });
    byId("add-cp").addEventListener("click", function () {
      act("addCheckpoint");
    });
    byId("save").addEventListener("click", function () {
      act("save");
    });
    byId("publish").addEventListener("click", function () {
      if (!state) return;
      act(state.scene.published ? "unpublish" : "publish", state.scene.id);
    });
    byId("close-scene").addEventListener("click", function () {
      act("close");
    });

    document.addEventListener("keydown", function (ev) {
      if (!focused) return;
      const typing = document.activeElement && (document.activeElement.tagName === "INPUT" || document.activeElement.tagName === "SELECT");
      if (ev.key === "Escape") {
        ev.preventDefault();
        if (typing) {
          document.activeElement.blur();
          return;
        }
        if (armed) {
          disarm();
          return;
        }
        if (flying) {
          post("freecam", { on: false });
          return;
        }
        post("hide", {});
        return;
      }
      if (!typing && state && !ev.ctrlKey && !ev.metaKey && !ev.altKey) {
        const k = ev.key.toLowerCase();
        if (k === "f" && !ev.repeat) {
          ev.preventDefault();
          post("freecam", { on: !flying });
          return;
        }
        if (flying && (k === "w" || k === "a" || k === "s" || k === "d" || k === "c" || k === " " || k === "shift")) {
          ev.preventDefault();
          held[k] = true;
          sendCamKeys();
          return;
        }
      }
      if (ev.key === "Insert") {
        ev.preventDefault();
        post("walk", {});
        return;
      }
      if (typing || !state) return;
      const keys = {
        ArrowUp: [0, 1, 0, 0],
        ArrowDown: [0, -1, 0, 0],
        ArrowLeft: [-1, 0, 0, 0],
        ArrowRight: [1, 0, 0, 0],
        PageUp: [0, 0, 1, 0],
        PageDown: [0, 0, -1, 0],
        q: [0, 0, 0, -1],
        e: [0, 0, 0, 1],
      };
      const k = keys[ev.key] || keys[ev.key.toLowerCase()];
      if (k) {
        ev.preventDefault();
        nudge(k[0], k[1], k[2], k[3]);
      } else if (ev.key === "Delete" && state.selected) {
        ev.preventDefault();
        act("remove", state.selected);
      } else if ((ev.ctrlKey || ev.metaKey) && ev.key.toLowerCase() === "d" && state.selected) {
        ev.preventDefault();
        act("duplicate", state.selected);
      } else if ((ev.ctrlKey || ev.metaKey) && ev.key.toLowerCase() === "s") {
        ev.preventDefault();
        act("save");
      }
    });
  }

  document.addEventListener("keyup", function (ev) {
    const k = ev.key.toLowerCase();
    if (held[k]) {
      held[k] = false;
      sendCamKeys();
    }
  });
  window.addEventListener("blur", function () {
    Object.keys(held).forEach(function (k) {
      held[k] = false;
    });
    sendCamKeys();
  });

  window.addEventListener("message", function (event) {
    if (event.origin !== window.location.origin && event.origin !== ORIGIN) return;
    if (event.source !== window.parent) return;
    handleMessage(event.data);
  });
  if (window.chrome && window.chrome.webview) {
    window.chrome.webview.addEventListener("message", function (event) {
      handleMessage(event.data);
    });
  }

  document.addEventListener("DOMContentLoaded", wire);
})();
