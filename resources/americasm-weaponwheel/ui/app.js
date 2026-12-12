"use strict";

// Weapon wheel NUI: a ring of slices with an icon each, like the game's own wheel. Hold Tab,
// point (the slice toward the pointer lights up), let go to draw it; or tap Tab and click. The
// centre shows the pointed item large and puts the hands away. No inline scripts, no eval, no
// innerHTML: icons are built as SVG elements from the path data below. Messages only from the
// host shell.
(function () {
  const ORIGIN = "https://americasm-nui.local";
  const SVG_NS = "http://www.w3.org/2000/svg";
  const MAX_SLOTS = 12;
  // The ring always shows at least this many slices so a short list still reads as a wheel.
  const MIN_SLICES = 8;
  const SIZE = 520;
  const C = SIZE / 2;
  const R_OUT = 250;
  const R_IN = 96;
  // Inside the hub the pick is "hands away".
  const HUB_RADIUS = R_IN;
  // A Tab release this soon after opening is a tap: the wheel stays open for a click.
  const TAP_MS = 250;
  // Pointer movement this close to the centre keeps the current pick.
  const DEAD_ZONE = 24;

  // Icon path data (512 x 512, game-icons.net, CC BY 3.0) from icons.js.
  const ICONS = window.WW_ICONS || {};

  let nextReqId = 1;
  let open = false;
  let openedAt = 0;
  let slices = []; // { g, entry, angle, index }
  let active = null; // a slice, "hub", or null
  let emptyHands = true;

  function byId(id) {
    return document.getElementById(id);
  }

  function svg(tag, attrs) {
    const el = document.createElementNS(SVG_NS, tag);
    Object.keys(attrs || {}).forEach(function (k) {
      el.setAttribute(k, String(attrs[k]));
    });
    return el;
  }

  function iconKey(entry) {
    if (!entry) {
      return "hands";
    }
    if (typeof entry.icon === "string" && ICONS[entry.icon]) {
      return entry.icon;
    }
    return "hands";
  }

  // An icon centred on (x, y), `w` across (the source box is square).
  function makeIcon(key, x, y, w) {
    const scale = w / 512;
    const g = svg("g", {
      class: "icon",
      transform: "translate(" + (x - w / 2).toFixed(1) + " " + (y - w / 2).toFixed(1) + ") scale(" + scale.toFixed(4) + ")",
    });
    (ICONS[key] || ICONS.hands || []).forEach(function (d) {
      g.appendChild(svg("path", { d: d }));
    });
    return g;
  }

  function postNui(callbackName, payload) {
    const envelope = { callback: callbackName, reqId: nextReqId++, payload: payload || {} };
    if (window.parent && window.parent !== window) {
      window.parent.postMessage(envelope, ORIGIN);
    } else if (window.chrome && window.chrome.webview && typeof window.chrome.webview.postMessage === "function") {
      window.chrome.webview.postMessage(JSON.stringify(envelope));
    }
  }

  function polar(r, a) {
    return [C + Math.cos(a) * r, C + Math.sin(a) * r];
  }

  // Ring slice from angle a0 to a1 (radians, clockwise from the right).
  function slicePath(a0, a1) {
    const gap = 0.012;
    const s = a0 + gap;
    const e = a1 - gap;
    const rIn = R_IN + 6;
    const p1 = polar(R_OUT, s);
    const p2 = polar(R_OUT, e);
    const p3 = polar(rIn, e);
    const p4 = polar(rIn, s);
    const large = e - s > Math.PI ? 1 : 0;
    return [
      "M", p1[0].toFixed(1), p1[1].toFixed(1),
      "A", R_OUT, R_OUT, 0, large, 1, p2[0].toFixed(1), p2[1].toFixed(1),
      "L", p3[0].toFixed(1), p3[1].toFixed(1),
      "A", rIn, rIn, 0, large, 0, p4[0].toFixed(1), p4[1].toFixed(1),
      "Z",
    ].join(" ");
  }

  function setCentre(entry, hint) {
    const hub = byId("ww-hub-icon");
    while (hub.firstChild) {
      hub.removeChild(hub.firstChild);
    }
    hub.appendChild(makeIcon(iconKey(entry), C, C - 22, 76));
    byId("ww-hub-label").textContent = entry ? String(entry.label || "") : "Hands";
    byId("ww-hub-hint").textContent = hint;
  }

  function setActive(next) {
    if (active === next) {
      return;
    }
    if (active && active !== "hub") {
      active.g.classList.remove("active");
    }
    byId("ww-hub").classList.toggle("active", next === "hub");
    active = next;
    if (!next) {
      setCentre(null, emptyHands ? "empty" : "put away");
    } else if (next === "hub") {
      setCentre(null, "put away");
    } else {
      next.g.classList.add("active");
      setCentre(next.entry, next.entry.held ? "in hand" : String(next.entry.group || ""));
    }
  }

  function pick(target) {
    if (!target) {
      return false;
    }
    postNui("pick", { id: target === "hub" ? "holster" : target.entry.id });
    // The game's own Tab release may arrive too: one pick per opening.
    open = false;
    return true;
  }

  function buildSlices(entries) {
    const layer = byId("ww-slices");
    while (layer.firstChild) {
      layer.removeChild(layer.firstChild);
    }
    slices = [];
    const list = Array.isArray(entries) ? entries.slice(0, MAX_SLOTS) : [];
    const n = Math.max(list.length, MIN_SLICES);
    const step = (Math.PI * 2) / n;
    for (let i = 0; i < n; i++) {
      // First slice centred at the top, then clockwise.
      const mid = -Math.PI / 2 + i * step;
      const entry = list[i] && typeof list[i].id === "string" ? list[i] : null;
      const g = svg("g", { class: "slice" + (entry ? "" : " empty") + (entry && entry.held ? " held" : "") });
      g.appendChild(svg("path", { class: "slice-bg", d: slicePath(mid - step / 2, mid + step / 2) }));
      if (entry) {
        const at = polar((R_OUT + R_IN) / 2 + 6, mid);
        g.appendChild(makeIcon(iconKey(entry), at[0], at[1] - 14, 54));
        const name = svg("text", { class: "slice-name", x: at[0].toFixed(1), y: (at[1] + 34).toFixed(1) });
        name.textContent = String(entry.label || "");
        g.appendChild(name);
        if (i < 9) {
          const num = polar(R_OUT - 14, mid);
          const t = svg("text", { class: "slice-index", x: num[0].toFixed(1), y: (num[1] + 4).toFixed(1) });
          t.textContent = String(i + 1);
          g.appendChild(t);
        }
        const slice = { g: g, entry: entry, angle: mid, index: i };
        g.addEventListener("click", function (ev) {
          ev.stopPropagation();
          pick(slice);
        });
        slices.push(slice);
      }
      layer.appendChild(g);
    }
  }

  // The slice whose direction from the centre is nearest the pointer's.
  function sliceToward(x, y) {
    const rect = byId("ww-svg").getBoundingClientRect();
    const k = SIZE / (rect.width || SIZE);
    const dx = (x - rect.left) * k - C;
    const dy = (y - rect.top) * k - C;
    const dist = Math.hypot(dx, dy);
    if (dist < DEAD_ZONE) {
      return active;
    }
    if (dist < HUB_RADIUS) {
      return "hub";
    }
    const a = Math.atan2(dy, dx);
    let best = null;
    let bestDiff = Infinity;
    slices.forEach(function (s) {
      let d = Math.abs(a - s.angle) % (Math.PI * 2);
      d = Math.min(d, Math.PI * 2 - d);
      if (d < bestDiff) {
        bestDiff = d;
        best = s;
      }
    });
    // Pointing at an empty slice lights nothing.
    const n = Math.max(slices.length, MIN_SLICES);
    return bestDiff <= Math.PI / n + 0.01 ? best : null;
  }

  function show(msg) {
    open = true;
    openedAt = Date.now();
    emptyHands = msg.emptyHands === true;
    const back = byId("ww-backdrop");
    back.classList.remove("hidden");
    back.classList.remove("shown");
    // Restart the open animation.
    void back.offsetWidth;
    back.classList.add("shown");
    byId("ww-hub").classList.toggle("held", emptyHands);
    buildSlices(msg.entries);
    active = null;
    byId("ww-hub").classList.remove("active");
    setCentre(null, emptyHands ? "empty" : "put away");
    byId("ww-empty").classList.toggle("hidden", slices.length > 0);
  }

  function hide() {
    open = false;
    setActive(null);
    const back = byId("ww-backdrop");
    back.classList.remove("shown");
    back.classList.add("hidden");
  }

  // Tab let go: draw what the pointer points at; a quick tap keeps the wheel open for a click.
  function released() {
    if (!open) {
      return;
    }
    if (active) {
      pick(active);
    } else if (Date.now() - openedAt > TAP_MS) {
      open = false;
      postNui("close", {});
    }
  }

  function cycle(dir) {
    if (!slices.length) {
      return;
    }
    const i = active && active !== "hub" ? slices.indexOf(active) : -1;
    const next = i < 0 ? (dir > 0 ? 0 : slices.length - 1) : (i + dir + slices.length) % slices.length;
    setActive(slices[next]);
  }

  function handleMessage(msg) {
    if (!msg || typeof msg !== "object") {
      return;
    }
    if (msg.action === "open") {
      show(msg);
    } else if (msg.action === "close") {
      hide();
    } else if (msg.action === "release") {
      released();
    }
  }

  function wire() {
    byId("ww-hub").addEventListener("click", function (ev) {
      ev.stopPropagation();
      pick("hub");
    });
    byId("ww-backdrop").addEventListener("mousemove", function (ev) {
      if (open) {
        setActive(sliceToward(ev.clientX, ev.clientY));
      }
    });
    byId("ww-backdrop").addEventListener("wheel", function (ev) {
      if (open) {
        ev.preventDefault();
        cycle(ev.deltaY > 0 ? 1 : -1);
      }
    }, { passive: false });
    byId("ww-backdrop").addEventListener("click", function () {
      if (!open) {
        return;
      }
      if (!pick(active)) {
        postNui("close", {});
      }
    });
    document.addEventListener("keydown", function (ev) {
      if (!open) {
        return;
      }
      if (ev.key === "Tab") {
        ev.preventDefault();
        // Holding Tab repeats keydown; a fresh press on an open wheel closes it.
        if (!ev.repeat && Date.now() - openedAt > TAP_MS) {
          postNui("close", {});
        }
        return;
      }
      if (ev.key === "Escape" || ev.key === "Backspace") {
        ev.preventDefault();
        postNui("close", {});
        return;
      }
      if (ev.key === "Enter") {
        ev.preventDefault();
        pick(active);
        return;
      }
      if (ev.key === "ArrowRight" || ev.key === "ArrowDown") {
        cycle(1);
        return;
      }
      if (ev.key === "ArrowLeft" || ev.key === "ArrowUp") {
        cycle(-1);
        return;
      }
      // Number keys 1-9 pick a slice.
      const num = Number(ev.key);
      if (Number.isInteger(num) && num >= 1 && num <= 9) {
        pick(slices.find(function (s) { return s.index === num - 1; }) || null);
      }
    });
    document.addEventListener("keyup", function (ev) {
      if (ev.key === "Tab") {
        ev.preventDefault();
        released();
      }
    });
  }

  window.addEventListener("message", function (event) {
    if (event.origin !== window.location.origin && event.origin !== ORIGIN) {
      return;
    }
    if (event.source !== window.parent) {
      return;
    }
    handleMessage(event.data);
  });
  if (window.chrome && window.chrome.webview) {
    window.chrome.webview.addEventListener("message", function (event) {
      handleMessage(event.data);
    });
  }

  document.addEventListener("DOMContentLoaded", wire);
})();
