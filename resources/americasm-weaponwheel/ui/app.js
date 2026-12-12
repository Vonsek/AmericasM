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

  // Icon silhouettes on a 64 x 40 box (filled, the game's flat white style).
  const ICONS = {
    pistol: ["M8 9h40l3 3v6H31l-2 3h-5l-4 14h-9l4-14H8z", "M24 21h6l-1 5h-5z"],
    revolver: ["M6 11h30v5H6z", "M34 8h12l3 4v6h-4l-3 3h-6l-4 14h-9l5-17h6z"],
    smg: ["M4 10h46l4 3v5H40v14h-6V18h-6l-3 10h-7l3-10H16l-4 6H4z", "M50 14h10v3H50z"],
    rifle: ["M2 13h10l3-3h34l2 3h11v4H50v3H38v12h-5V20h-6l-3 7h-6l3-7H14l-6 7H2z"],
    shotgun: ["M2 14h12l4-3h44v5H40v3H22l-6 8H6l4-8H2z", "M30 19h12v4H30z"],
    sniper: ["M2 15h10l3-3h31l2 3h14v3H48v3H36v10h-5V21h-7l-3 6h-6l3-6H14l-6 6H2z", "M22 5h18v5H22z"],
    launcher: ["M4 12h48l6 2v8l-6 2H4z", "M20 24h6l-2 10h-6z", "M34 24h5v6h-5z"],
    heavy: ["M2 12h44l4 3h12v8H50l-4 3H30v8h-8v-8H8l-6 6z", "M26 6h12v6H26z"],
    thrown: ["M32 6h6v5h-6z", "M24 11h18a3 3 0 0 1 3 3v2a13 13 0 1 1-24 0v-2a3 3 0 0 1 3-3z"],
    melee: ["M6 22l36-13 14 1-12 8-34 9z", "M42 9l4 13-5 2-4-13z"],
    stungun: ["M8 9h40l3 3v6H31l-2 3h-5l-4 14h-9l4-14H8z", "M52 6l-6 9h5l-5 9 11-11h-5l4-7z"],
    binoculars: ["M12 10h12v6h-2v4h-8v-4h-2z", "M40 10h12v6h-2v4h-8v-4h-2z", "M24 12h16v4H24z", "M8 20h20v14H8z", "M36 20h20v14H36z"],
    rod: ["M6 34l50-28 2 3-50 28z", "M56 7l1 22h-2l-1-21z", "M52 29a3 3 0 1 0 6 0 3 3 0 1 0-6 0z"],
    flashlight: ["M6 15h30v10H6z", "M36 12l12-4v24l-12-4z", "M50 10h4v20h-4z"],
    hands: ["M22 18h22v12a8 8 0 0 1-8 8h-6a8 8 0 0 1-8-8z", "M22 6h4v13h-4z", "M28 3h4v16h-4z", "M34 4h4v15h-4z", "M40 7h4v12h-4z", "M14 18l4-3 6 8-3 3z"],
    unknown: ["M8 14h48v12H8z"],
  };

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
    return "unknown";
  }

  // An icon centred on (x, y), `w` wide.
  function makeIcon(key, x, y, w) {
    const scale = w / 64;
    const g = svg("g", {
      class: "icon",
      transform: "translate(" + (x - 32 * scale).toFixed(1) + " " + (y - 20 * scale).toFixed(1) + ") scale(" + scale.toFixed(3) + ")",
    });
    (ICONS[key] || ICONS.unknown).forEach(function (d) {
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
    hub.appendChild(makeIcon(iconKey(entry), C, C - 18, 84));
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
        g.appendChild(makeIcon(iconKey(entry), at[0], at[1] - 8, 72));
        const name = svg("text", { class: "slice-name", x: at[0].toFixed(1), y: (at[1] + 30).toFixed(1) });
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
