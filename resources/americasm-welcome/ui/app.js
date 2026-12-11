"use strict";

// Welcome card NUI. No inline scripts, no eval, no innerHTML; messages only from the host shell.
(function () {
  const ORIGIN = "https://americasm-nui.local";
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

  function clear(el) {
    while (el.firstChild) {
      el.removeChild(el.firstChild);
    }
  }

  function render(content) {
    const c = content && typeof content === "object" ? content : {};
    byId("welcome-title").textContent = String(c.title || "Welcome");
    byId("welcome-message").textContent = String(c.message || "");

    const keys = byId("welcome-keys");
    clear(keys);
    (Array.isArray(c.keys) ? c.keys : []).slice(0, 10).forEach(function (k) {
      if (!k || !k.key) {
        return;
      }
      const li = document.createElement("li");
      const cap = document.createElement("span");
      cap.className = "keycap";
      cap.textContent = String(k.key);
      li.appendChild(cap);
      li.appendChild(document.createTextNode(String(k.label || "")));
      keys.appendChild(li);
    });

    const rules = byId("welcome-rules");
    clear(rules);
    const ruleList = Array.isArray(c.rules) ? c.rules.slice(0, 8) : [];
    ruleList.forEach(function (r) {
      const li = document.createElement("li");
      li.textContent = String(r);
      rules.appendChild(li);
    });
    byId("welcome-rules-col").classList.toggle("hidden", ruleList.length === 0);

    const link = byId("welcome-link");
    link.textContent = String(c.link || "");
    link.classList.toggle("hidden", !c.link);
  }

  function show(content) {
    render(content);
    open = true;
    byId("welcome-backdrop").classList.remove("hidden");
    byId("welcome-dismiss").focus();
  }

  function hide() {
    open = false;
    byId("welcome-backdrop").classList.add("hidden");
  }

  function dismiss() {
    if (open) {
      postNui("dismiss", {});
    }
  }

  function handleMessage(msg) {
    if (!msg || typeof msg !== "object") {
      return;
    }
    if (msg.action === "open") {
      show(msg.content);
    } else if (msg.action === "close") {
      hide();
    }
  }

  function wire() {
    byId("welcome-dismiss").addEventListener("click", dismiss);
    document.addEventListener("keydown", function (ev) {
      if (open && (ev.key === "Escape" || ev.key === "Enter")) {
        ev.preventDefault();
        dismiss();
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
