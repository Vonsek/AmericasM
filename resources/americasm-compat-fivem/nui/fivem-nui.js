"use strict";

// FiveM-style NUI bridge for AmericasM resource frames.
//
// Include it as the FIRST script of a NUI page:
//   <script src="https://americasm-nui.local/americasm-compat-fivem/nui/fivem-nui.js"></script>
//
// It provides:
//   - GetParentResourceName()                     -> the resource that owns this page
//   - fetch() POSTs whose URL host is the resource name and whose path is a callback name
//     (the usual FiveM page pattern) -> RegisterNUICallback("<callback>", fn) in that resource;
//     the promise resolves to a Response-like object whose json() / text() return cb's reply.
//   - XMLHttpRequest POSTs to the same URLs (jQuery $.post) work the same way.
//   - window "message" events keep carrying SendNUIMessage payloads unchanged; the host's
//     internal reply envelopes are hidden from page listeners.
(function () {
  if (window.__americasmFivemNui) {
    return;
  }
  window.__americasmFivemNui = true;

  const HOST_ORIGIN = "https://americasm-nui.local";
  const REPLY_TIMEOUT_MS = 10000;
  const pending = new Map();
  let nextReqId = 1;

  function resourceName() {
    const parts = String(window.location.pathname || "").split("/").filter(Boolean);
    return parts.length > 0 ? decodeURIComponent(parts[0]) : "";
  }

  window.GetParentResourceName = resourceName;

  // Callback URLs: scheme https, http or nui; host = this resource (or "cfx-nui-" + resource);
  // path = the callback name.
  function callbackFromUrl(rawUrl) {
    let url;
    try {
      url = new URL(String(rawUrl), window.location.href);
    } catch (_err) {
      return null;
    }
    if (url.protocol !== "https:" && url.protocol !== "http:" && url.protocol !== "nui:") {
      return null;
    }
    const host = url.hostname.toLowerCase();
    const own = resourceName().toLowerCase();
    if (host !== own && host !== "cfx-nui-" + own) {
      return null;
    }
    const name = decodeURIComponent(url.pathname.replace(/^\/+/, ""));
    return name.length > 0 ? name : null;
  }

  function parseBody(body) {
    if (body === undefined || body === null || body === "") {
      return {};
    }
    if (typeof body === "string") {
      try {
        return JSON.parse(body);
      } catch (_err) {
        return body;
      }
    }
    return body;
  }

  function postCallback(callback, payload) {
    const reqId = nextReqId++;
    const envelope = { callback: callback, reqId: reqId, payload: payload };
    return new Promise(function (resolve, reject) {
      const timer = window.setTimeout(function () {
        pending.delete(reqId);
        reject(new Error("NUI callback '" + callback + "' timed out"));
      }, REPLY_TIMEOUT_MS);
      pending.set(reqId, { resolve: resolve, timer: timer });
      if (window.parent && window.parent !== window) {
        window.parent.postMessage(envelope, HOST_ORIGIN);
      } else if (window.chrome && window.chrome.webview) {
        window.chrome.webview.postMessage(JSON.stringify(envelope));
      } else {
        window.clearTimeout(timer);
        pending.delete(reqId);
        reject(new Error("no NUI host"));
      }
    });
  }

  function makeResponse(ok, data) {
    const text = data === undefined || data === null ? "{}" : JSON.stringify(data);
    return {
      ok: ok,
      status: ok ? 200 : 500,
      statusText: ok ? "OK" : "Callback Error",
      headers: { get: function () { return "application/json"; } },
      json: function () { return Promise.resolve(data === undefined || data === null ? {} : data); },
      text: function () { return Promise.resolve(text); },
      clone: function () { return makeResponse(ok, data); },
    };
  }

  // Replies from the host arrive as `{ __nuiReply: true, reqId, ok, data }`; consume them before
  // any page listener so FiveM-style message handlers only ever see SendNUIMessage payloads.
  window.addEventListener(
    "message",
    function (event) {
      if (event.source !== window.parent && event.source !== null) {
        return;
      }
      const msg = event.data;
      if (msg && typeof msg === "object" && msg.__nuiReply === true) {
        event.stopImmediatePropagation();
        const entry = pending.get(Number(msg.reqId));
        if (entry) {
          pending.delete(Number(msg.reqId));
          window.clearTimeout(entry.timer);
          entry.resolve(makeResponse(Boolean(msg.ok), msg.data));
        }
      }
    },
    true
  );

  const nativeFetch = window.fetch ? window.fetch.bind(window) : null;
  window.fetch = function (input, init) {
    const url = typeof input === "string" ? input : input && input.url;
    const callback = callbackFromUrl(url);
    if (callback === null) {
      if (nativeFetch) {
        return nativeFetch(input, init);
      }
      return Promise.reject(new Error("fetch unavailable"));
    }
    return postCallback(callback, parseBody(init && init.body));
  };

  const NativeXhr = window.XMLHttpRequest;
  function BridgedXhr() {
    this._native = null;
    this._callback = null;
    this.readyState = 0;
    this.status = 0;
    this.responseText = "";
    this.response = "";
    this.onreadystatechange = null;
    this.onload = null;
    this.onerror = null;
    this._listeners = {};
  }
  BridgedXhr.prototype.open = function (method, url) {
    this._callback = callbackFromUrl(url);
    if (this._callback === null && NativeXhr) {
      this._native = new NativeXhr();
      const self = this;
      ["onreadystatechange", "onload", "onerror"].forEach(function (key) {
        self._native[key] = function (ev) {
          self.readyState = self._native.readyState;
          self.status = self._native.status;
          self.responseText = self._native.responseText;
          self.response = self._native.response;
          if (typeof self[key] === "function") {
            self[key](ev);
          }
        };
      });
      return this._native.open.apply(this._native, arguments);
    }
    this.readyState = 1;
    return undefined;
  };
  BridgedXhr.prototype.setRequestHeader = function () {
    if (this._native) {
      return this._native.setRequestHeader.apply(this._native, arguments);
    }
    return undefined;
  };
  BridgedXhr.prototype.getResponseHeader = function (name) {
    if (this._native) {
      return this._native.getResponseHeader(name);
    }
    return String(name).toLowerCase() === "content-type" ? "application/json" : null;
  };
  BridgedXhr.prototype.getAllResponseHeaders = function () {
    if (this._native) {
      return this._native.getAllResponseHeaders();
    }
    return "content-type: application/json\r\n";
  };
  BridgedXhr.prototype.addEventListener = function (type, fn) {
    if (this._native) {
      return this._native.addEventListener(type, fn);
    }
    (this._listeners[type] = this._listeners[type] || []).push(fn);
    return undefined;
  };
  BridgedXhr.prototype.abort = function () {
    if (this._native) {
      this._native.abort();
    }
  };
  BridgedXhr.prototype._emit = function (type) {
    const handler = this["on" + type];
    if (typeof handler === "function") {
      handler.call(this, { type: type, target: this });
    }
    (this._listeners[type] || []).forEach(function (fn) {
      fn.call(this, { type: type, target: this });
    }, this);
  };
  BridgedXhr.prototype.send = function (body) {
    if (this._native) {
      return this._native.send(body);
    }
    const self = this;
    postCallback(this._callback, parseBody(body)).then(
      function (resp) {
        return resp.text().then(function (text) {
          self.readyState = 4;
          self.status = resp.status;
          self.responseText = text;
          self.response = text;
          self._emit("readystatechange");
          self._emit("load");
          self._emit("loadend");
        });
      },
      function () {
        self.readyState = 4;
        self.status = 0;
        self._emit("readystatechange");
        self._emit("error");
        self._emit("loadend");
      }
    );
    return undefined;
  };
  window.XMLHttpRequest = BridgedXhr;
})();
