"use strict";

// Emote wheel NUI. No inline scripts, no eval, no innerHTML; messages only from the host shell.
(function () {
  const ORIGIN = "https://americasm-nui.local";
  const MAX_SLOTS = 8;
  let nextReqId = 1;
  let open = false;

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

  function setHub(text) {
    const label = byId("emote-hub-label");
    if (label) {
      label.textContent = text;
    }
  }

  function clearSlots(wheel) {
    const old = wheel.querySelectorAll(".slot");
    for (let i = 0; i < old.length; i++) {
      wheel.removeChild(old[i]);
    }
  }

  function buildSlots(emotes) {
    const wheel = byId("emote-wheel");
    if (!wheel) {
      return;
    }
    clearSlots(wheel);
    const list = Array.isArray(emotes) ? emotes.slice(0, MAX_SLOTS) : [];
    const size = wheel.clientWidth || 420;
    const centre = size / 2;
    const radius = size / 2 - 62;
    list.forEach(function (emote, i) {
      if (!emote || typeof emote.id !== "string") {
        return;
      }
      // First slot at the top, then clockwise.
      const angle = (i / Math.max(list.length, 1)) * Math.PI * 2 - Math.PI / 2;
      const btn = document.createElement("button");
      btn.type = "button";
      btn.className = "slot";
      btn.setAttribute("role", "menuitem");
      btn.style.left = (centre + Math.cos(angle) * radius).toFixed(1) + "px";
      btn.style.top = (centre + Math.sin(angle) * radius).toFixed(1) + "px";
      const index = document.createElement("span");
      index.className = "slot-index";
      index.textContent = String(i + 1);
      btn.appendChild(index);
      btn.appendChild(document.createTextNode(String(emote.label || emote.id)));
      btn.addEventListener("mouseenter", function () {
        setHub(String(emote.label || emote.id));
      });
      btn.addEventListener("mouseleave", function () {
        setHub("Stop");
      });
      btn.addEventListener("click", function (ev) {
        ev.stopPropagation();
        postNui("emote", { id: emote.id });
      });
      btn.dataset.emoteId = emote.id;
      wheel.appendChild(btn);
    });
  }

  function show(emotes) {
    open = true;
    byId("emote-backdrop").classList.remove("hidden");
    setHub("Stop");
    buildSlots(emotes);
  }

  function hide() {
    open = false;
    byId("emote-backdrop").classList.add("hidden");
  }

  function handleMessage(msg) {
    if (!msg || typeof msg !== "object") {
      return;
    }
    if (msg.action === "open") {
      show(msg.emotes);
    } else if (msg.action === "close") {
      hide();
    }
  }

  function wire() {
    byId("emote-stop").addEventListener("click", function (ev) {
      ev.stopPropagation();
      postNui("stop", {});
    });
    byId("emote-backdrop").addEventListener("click", function (ev) {
      if (ev.target === byId("emote-backdrop")) {
        postNui("close", {});
      }
    });
    document.addEventListener("keydown", function (ev) {
      if (!open) {
        return;
      }
      if (ev.key === "Escape" || ev.key === "Backspace") {
        ev.preventDefault();
        postNui("close", {});
        return;
      }
      // Number keys 1-8 pick a slot.
      const n = Number(ev.key);
      if (Number.isInteger(n) && n >= 1 && n <= MAX_SLOTS) {
        const slot = document.querySelectorAll(".slot")[n - 1];
        if (slot && slot.dataset.emoteId) {
          postNui("emote", { id: slot.dataset.emoteId });
        }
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
