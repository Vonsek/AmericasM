"use strict";

// Weapon wheel NUI. Hold Tab, point (the slot nearest the pointer's direction lights up), let go to
// draw it; or tap Tab and click. No inline scripts, no eval, no innerHTML; messages only from the
// host shell.
(function () {
  const ORIGIN = "https://americasm-nui.local";
  const MAX_SLOTS = 12;
  // Inside this distance from the centre the hub (hands away) is the pick.
  const HUB_RADIUS = 62;
  // A Tab release this soon after opening is a tap: the wheel stays open for a click.
  const TAP_MS = 250;
  let nextReqId = 1;
  let open = false;
  let openedAt = 0;
  let active = null; // a slot button, the hub, or null
  let emptyHands = true;

  function byId(id) {
    return document.getElementById(id);
  }

  function postNui(callbackName, payload) {
    const envelope = { callback: callbackName, reqId: nextReqId++, payload: payload || {} };
    if (window.parent && window.parent !== window) {
      window.parent.postMessage(envelope, ORIGIN);
    } else if (window.chrome && window.chrome.webview && typeof window.chrome.webview.postMessage === "function") {
      window.chrome.webview.postMessage(JSON.stringify(envelope));
    }
  }

  function setHub(label, hint) {
    byId("ww-hub-label").textContent = label;
    byId("ww-hub-hint").textContent = hint;
  }

  function setActive(el) {
    if (active === el) {
      return;
    }
    if (active) {
      active.classList.remove("active");
    }
    active = el;
    if (!el) {
      setHub("Hands", emptyHands ? "empty" : "put away");
      return;
    }
    el.classList.add("active");
    if (el.id === "ww-hub") {
      setHub("Hands", "put away");
    } else {
      setHub(el.dataset.label || "", el.dataset.group || "");
    }
  }

  function pick(el) {
    if (!el) {
      return false;
    }
    postNui("pick", { id: el.id === "ww-hub" ? "holster" : el.dataset.entryId });
    // The game's own Tab release may arrive too: one pick per opening.
    open = false;
    return true;
  }

  function buildSlots(entries) {
    const wheel = byId("ww-wheel");
    const old = wheel.querySelectorAll(".slot");
    for (let i = 0; i < old.length; i++) {
      wheel.removeChild(old[i]);
    }
    const list = Array.isArray(entries) ? entries.slice(0, MAX_SLOTS) : [];
    const size = wheel.clientWidth || 460;
    const centre = size / 2;
    const radius = size / 2 - 60;
    list.forEach(function (entry, i) {
      if (!entry || typeof entry.id !== "string") {
        return;
      }
      // First slot at the top, then clockwise.
      const angle = (i / Math.max(list.length, 1)) * Math.PI * 2 - Math.PI / 2;
      const btn = document.createElement("button");
      btn.type = "button";
      btn.className = "slot" + (entry.held ? " held" : "");
      btn.setAttribute("role", "menuitem");
      btn.style.left = (centre + Math.cos(angle) * radius).toFixed(1) + "px";
      btn.style.top = (centre + Math.sin(angle) * radius).toFixed(1) + "px";
      btn.dataset.entryId = entry.id;
      btn.dataset.angle = String(angle);
      btn.dataset.label = String(entry.label || "");
      btn.dataset.group = entry.held ? "in hand" : String(entry.group || "");
      const index = document.createElement("span");
      index.className = "slot-index";
      index.textContent = i < 9 ? String(i + 1) : "";
      btn.appendChild(index);
      const label = document.createElement("span");
      label.textContent = String(entry.label || "");
      btn.appendChild(label);
      const group = document.createElement("span");
      group.className = "slot-group";
      group.textContent = entry.held ? "in hand" : String(entry.group || "");
      btn.appendChild(group);
      btn.addEventListener("click", function (ev) {
        ev.stopPropagation();
        pick(btn);
      });
      wheel.appendChild(btn);
    });
  }

  // The slot whose direction from the wheel's centre is nearest the pointer's.
  function slotToward(x, y) {
    const wheel = byId("ww-wheel");
    const rect = wheel.getBoundingClientRect();
    const dx = x - (rect.left + rect.width / 2);
    const dy = y - (rect.top + rect.height / 2);
    if (Math.hypot(dx, dy) < HUB_RADIUS) {
      return byId("ww-hub");
    }
    const a = Math.atan2(dy, dx);
    let best = null;
    let bestDiff = Infinity;
    const slots = wheel.querySelectorAll(".slot");
    for (let i = 0; i < slots.length; i++) {
      let d = Math.abs(a - Number(slots[i].dataset.angle));
      d = Math.min(d, Math.PI * 2 - d);
      if (d < bestDiff) {
        bestDiff = d;
        best = slots[i];
      }
    }
    return best;
  }

  function show(msg) {
    open = true;
    openedAt = Date.now();
    emptyHands = msg.emptyHands === true;
    byId("ww-backdrop").classList.remove("hidden");
    byId("ww-hub").classList.toggle("held", emptyHands);
    buildSlots(msg.entries);
    active = null;
    setActive(null);
  }

  function hide() {
    open = false;
    setActive(null);
    byId("ww-backdrop").classList.add("hidden");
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
      pick(byId("ww-hub"));
    });
    byId("ww-backdrop").addEventListener("mousemove", function (ev) {
      if (open) {
        setActive(slotToward(ev.clientX, ev.clientY));
      }
    });
    byId("ww-backdrop").addEventListener("click", function (ev) {
      if (ev.target !== byId("ww-backdrop")) {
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
      // Number keys 1-9 pick a slot.
      const n = Number(ev.key);
      if (Number.isInteger(n) && n >= 1 && n <= 9) {
        pick(document.querySelectorAll(".slot")[n - 1] || null);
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
