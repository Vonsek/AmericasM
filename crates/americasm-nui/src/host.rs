//! Virtual host asset resolver serving `https://americasm-nui.local/__host__.html` (embedded
//! multi-frame compositor shell) and `https://americasm-nui.local/<resource>/<rel_path>` strictly
//! from verified `FileKind::NuiFile` entries in [`ResourceCatalog`] or client [`ResourceBundle`] maps.

use std::collections::BTreeMap;
use std::fs;

use americasm_resources::{FileKind, IndexedFile, ResourceBundle, ResourceCatalog};

use crate::NuiError;
use crate::security::{
    NUI_REFERRER_POLICY, NUI_X_CONTENT_TYPE_OPTIONS, STRICT_NUI_FRAME_CSP, STRICT_NUI_HOST_CSP,
    STRICT_SVG_NUI_CSP, VIRTUAL_HOST_SHELL_CSS_URL, VIRTUAL_HOST_SHELL_JS_URL,
    VIRTUAL_HOST_SHELL_URL, audit_nui_asset_csp_for, mime_type_for_path, validate_nui_url,
};

/// Hard maximum number of concurrently mounted resource NUI iframes inside `__host__.html`.
pub const MAX_ACTIVE_NUI_FRAMES: usize = 16;

/// Embedded read-only multi-frame host shell HTML (`https://americasm-nui.local/__host__.html`).
///
/// Strictly obeys [`STRICT_NUI_HOST_CSP`]: zero inline scripts, zero inline styles, zero gradients.
pub const HOST_SHELL_HTML: &str = r#"<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>AmericasM NUI Host</title>
  <link rel="stylesheet" href="https://americasm-nui.local/__host__.css">
</head>
<body>
  <main id="nui-root" class="nui-root" data-focused="false" data-cursor="false"></main>
  <script src="https://americasm-nui.local/__host__.js"></script>
</body>
</html>
"#;

/// Embedded read-only multi-frame host shell CSS (`https://americasm-nui.local/__host__.css`).
pub const HOST_SHELL_CSS: &str = r#"/* AmericasM Multi-Frame NUI Compositor Host Shell (Flat Industrial, Zero Gradients) */
html,
body,
.nui-root {
  margin: 0;
  padding: 0;
  width: 100vw;
  height: 100vh;
  overflow: hidden;
  background: transparent;
  backdrop-filter: none;
}

.nui-root {
  position: fixed;
  inset: 0;
  pointer-events: none;
}

.nui-root[data-focused="true"] {
  pointer-events: auto;
}

.nui-frame {
  position: fixed;
  inset: 0;
  width: 100vw;
  height: 100vh;
  border: 0;
  margin: 0;
  padding: 0;
  background: transparent;
  pointer-events: none;
}

.nui-root[data-focused="true"] .nui-frame[data-focus-owner="true"],
.nui-root[data-focused="true"][data-focus-owner=""] .nui-frame {
  pointer-events: auto;
}
"#;

/// Embedded read-only multi-frame host shell JS (`https://americasm-nui.local/__host__.js`).
pub const HOST_SHELL_JS: &str = r#""use strict";

(function () {
  const ORIGIN = "https://americasm-nui.local";
  const MAX_FRAMES = 16;
  const frames = new Map();
  let focusOwner = "";

  function getRoot() {
    return document.getElementById("nui-root");
  }

  function postToNative(obj) {
    if (
      window.chrome &&
      window.chrome.webview &&
      typeof window.chrome.webview.postMessage === "function"
    ) {
      window.chrome.webview.postMessage(JSON.stringify(obj));
    }
  }

  function applyFocusState(hasFocus, hasCursor, owner) {
    const root = getRoot();
    if (!root) {
      return;
    }
    focusOwner = typeof owner === "string" ? owner : "";
    root.dataset.focused = hasFocus ? "true" : "false";
    root.dataset.cursor = hasCursor ? "true" : "false";
    root.dataset.focusOwner = focusOwner;
    frames.forEach(function (entry, res) {
      entry.iframe.dataset.focusOwner = focusOwner && res === focusOwner ? "true" : "false";
    });
    // Hand keyboard focus to the owning page so its Enter/Esc handlers fire without a click.
    const owned = hasFocus && focusOwner ? frames.get(focusOwner) : null;
    if (owned && owned.iframe) {
      owned.iframe.focus();
      if (owned.iframe.contentWindow) {
        owned.iframe.contentWindow.focus();
      }
    }
  }

  function mountFrame(resource, url, layer, zIndex) {
    if (typeof resource !== "string" || !resource || typeof url !== "string") {
      return;
    }
    if (!url.startsWith(ORIGIN + "/")) {
      return;
    }
    const root = getRoot();
    if (!root) {
      return;
    }
    const existing = frames.get(resource);
    if (existing) {
      existing.layer = String(layer || "modal");
      existing.zIndex = Number(zIndex || 300);
      existing.url = url;
      existing.iframe.style.zIndex = String(existing.zIndex);
      if (existing.iframe.src !== url) {
        existing.iframe.src = url;
      }
      return;
    }
    if (frames.size >= MAX_FRAMES) {
      return;
    }
    const iframe = document.createElement("iframe");
    iframe.className = "nui-frame";
    iframe.dataset.resource = resource;
    iframe.dataset.layer = String(layer || "modal");
    iframe.dataset.focusOwner = focusOwner && resource === focusOwner ? "true" : "false";
    iframe.style.zIndex = String(Number(zIndex || 300));
    iframe.setAttribute("referrerpolicy", "no-referrer");
    iframe.setAttribute("allow", "");
    // Opaque origin per frame: no access to this shell, chrome.webview, sibling frames or storage.
    iframe.setAttribute("sandbox", "allow-scripts allow-forms");
    const entry = {
      iframe: iframe,
      url: url,
      layer: String(layer || "modal"),
      zIndex: Number(zIndex || 300),
      rev: 0,
      // Messages sent while the page is still loading (e.g. from the resource's start event)
      // would reach the blank initial document and be lost: hold them until it has loaded.
      loaded: false,
      queue: [],
    };
    iframe.addEventListener("load", function () {
      entry.loaded = true;
      const pending = entry.queue;
      entry.queue = [];
      pending.forEach(function (data) {
        deliverToFrame(entry, data);
      });
    });
    iframe.src = url;
    root.appendChild(iframe);
    frames.set(resource, entry);
  }

  function unmountFrame(resource) {
    const entry = frames.get(resource);
    if (!entry) {
      return;
    }
    if (entry.iframe && entry.iframe.parentElement) {
      entry.iframe.parentElement.removeChild(entry.iframe);
    }
    frames.delete(resource);
    if (focusOwner === resource) {
      applyFocusState(false, false, "");
    }
  }

  function reloadFrame(resource, rev) {
    const entry = frames.get(resource);
    if (!entry) {
      return;
    }
    const base = entry.url.split("?")[0];
    entry.rev = Number(rev || entry.rev + 1);
    entry.loaded = false;
    entry.iframe.src = base + "?rev=" + String(entry.rev);
  }

  // Resource frames are sandboxed (opaque origin), so "*" is the only target origin that reaches
  // them. The recipient is pinned by the mounted iframe's contentWindow, not by origin.
  function deliverToFrame(entry, data) {
    if (!entry.loaded) {
      if (entry.queue.length < 256) {
        entry.queue.push(data);
      }
      return;
    }
    if (entry.iframe && entry.iframe.contentWindow) {
      entry.iframe.contentWindow.postMessage(data, "*");
    }
  }

  function forwardToFrame(resource, data) {
    if (resource && frames.has(resource)) {
      const entry = frames.get(resource);
      if (entry) {
        deliverToFrame(entry, data);
      }
      return;
    }
    frames.forEach(function (entry) {
      if (entry) {
        deliverToFrame(entry, data);
      }
    });
  }

  // Resource payloads arrive as a JSON string so they can never alter the envelope itself.
  function parseDataJson(raw) {
    if (typeof raw !== "string") {
      return { ok: false, value: null };
    }
    try {
      return { ok: true, value: JSON.parse(raw) };
    } catch (_err) {
      return { ok: false, value: null };
    }
  }

  function handleNativeMessage(msg) {
    if (!msg || typeof msg !== "object") {
      return;
    }
    switch (msg.type) {
      case "__host:mountFrame":
        mountFrame(msg.resource, msg.url, msg.layer, msg.zIndex);
        break;
      case "__host:unmountFrame":
        unmountFrame(msg.resource);
        break;
      case "__host:reloadFrame":
        reloadFrame(msg.resource, msg.rev);
        break;
      case "__host:postMessage": {
        const parsed = parseDataJson(msg.dataJson);
        if (parsed.ok) {
          forwardToFrame(msg.resource, parsed.value);
        }
        break;
      }
      case "__host:reply": {
        const parsed = parseDataJson(msg.dataJson);
        forwardToFrame(msg.resource, {
          __nuiReply: true,
          reqId: msg.reqId,
          ok: Boolean(msg.ok) && parsed.ok,
          data: parsed.ok ? parsed.value : null,
        });
        break;
      }
      case "__host:setFocus":
        applyFocusState(Boolean(msg.hasFocus), Boolean(msg.hasCursor), msg.focusOwner || "");
        break;
      default:
        forwardToFrame(msg.resource || "", msg);
        break;
    }
  }

  if (window.chrome && window.chrome.webview) {
    window.chrome.webview.addEventListener("message", function (event) {
      let data = event.data;
      if (typeof data === "string") {
        try {
          data = JSON.parse(data);
        } catch (_err) {
          return;
        }
      }
      handleNativeMessage(data);
    });
  }

  window.addEventListener("message", function (event) {
    // Sandboxed resource frames always post from the opaque origin "null"; the sender is then
    // identified only by which mounted iframe window posted the message.
    if (event.origin !== "null") {
      return;
    }
    let senderResource = "";
    frames.forEach(function (entry, res) {
      if (entry.iframe && entry.iframe.contentWindow === event.source) {
        senderResource = res;
      }
    });
    if (!senderResource) {
      return;
    }
    let msg = event.data;
    if (typeof msg === "string") {
      try {
        msg = JSON.parse(msg);
      } catch (_err) {
        return;
      }
    }
    if (!msg || typeof msg !== "object" || typeof msg.callback !== "string") {
      return;
    }
    postToNative({
      __nuiCallback: true,
      resource: senderResource,
      callback: msg.callback,
      reqId: Number(msg.reqId || 0),
      payload: msg.payload !== undefined ? msg.payload : {},
    });
  });
})();
"#;

/// Resolved response produced by [`VirtualHostMapper::resolve`] for WebView2
/// `WebResourceRequested` interception.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VirtualAssetResponse {
    pub content_type: &'static str,
    pub csp_header: &'static str,
    pub x_content_type_options: &'static str,
    pub referrer_policy: &'static str,
    pub blake3_hex: String,
    pub body: Vec<u8>,
}

fn requires_csp_text_audit(rel_path: &str) -> bool {
    let lower = rel_path.to_ascii_lowercase();
    lower.ends_with(".html")
        || lower.ends_with(".htm")
        || lower.ends_with(".xhtml")
        || lower.ends_with(".svg")
        || lower.ends_with(".js")
        || lower.ends_with(".mjs")
        || lower.ends_with(".css")
}

fn resolve_indexed_file(
    url: &str,
    resource: &str,
    rel_path: String,
    entry: &IndexedFile,
) -> Result<VirtualAssetResponse, NuiError> {
    if entry.kind != FileKind::NuiFile {
        return Err(NuiError::AssetNotFound(url.to_owned()));
    }
    let body = fs::read(&entry.disk_path).map_err(|_| NuiError::AssetNotFound(url.to_owned()))?;
    let actual = blake3::hash(&body).to_hex().to_string();
    if actual != entry.blake3_hex {
        return Err(NuiError::IntegrityMismatch {
            path: rel_path,
            expected: entry.blake3_hex.clone(),
            actual,
        });
    }

    if requires_csp_text_audit(&rel_path) {
        let text = std::str::from_utf8(&body).map_err(|_| NuiError::CspViolation {
            file: rel_path.clone(),
            reason: "NUI markup/script/style asset must be valid UTF-8".to_owned(),
        })?;
        audit_nui_asset_csp_for(Some(resource), &rel_path, text)?;
    }

    let is_svg = rel_path.to_ascii_lowercase().ends_with(".svg");
    Ok(VirtualAssetResponse {
        content_type: mime_type_for_path(&rel_path),
        csp_header: if is_svg {
            STRICT_SVG_NUI_CSP
        } else {
            STRICT_NUI_FRAME_CSP
        },
        x_content_type_options: NUI_X_CONTENT_TYPE_OPTIONS,
        referrer_policy: NUI_REFERRER_POLICY,
        blake3_hex: actual,
        body,
    })
}

/// Maps `https://americasm-nui.local/__host__.{html,css,js}` (embedded host shell) and
/// `https://americasm-nui.local/<resource>/<path>` exclusively to declared `FileKind::NuiFile`
/// entries inside running resources (never exposes Lua server/client scripts or arbitrary disk paths).
pub struct VirtualHostMapper;

impl VirtualHostMapper {
    /// Resolves the embedded multi-frame host shell (`__host__.html`, `__host__.css`, `__host__.js`)
    /// with [`STRICT_NUI_HOST_CSP`], returning `None` if `url` is not a built-in host shell URL.
    pub fn resolve_host_shell(url: &str) -> Option<VirtualAssetResponse> {
        let clean = url.trim().split(['?', '#']).next().unwrap_or("");
        let (content_type, body_str) = if clean == VIRTUAL_HOST_SHELL_URL {
            ("text/html; charset=utf-8", HOST_SHELL_HTML)
        } else if clean == VIRTUAL_HOST_SHELL_CSS_URL {
            ("text/css; charset=utf-8", HOST_SHELL_CSS)
        } else if clean == VIRTUAL_HOST_SHELL_JS_URL {
            ("application/javascript; charset=utf-8", HOST_SHELL_JS)
        } else {
            return None;
        };
        let body = body_str.as_bytes().to_vec();
        let blake3_hex = blake3::hash(&body).to_hex().to_string();
        Some(VirtualAssetResponse {
            content_type,
            csp_header: STRICT_NUI_HOST_CSP,
            x_content_type_options: NUI_X_CONTENT_TYPE_OPTIONS,
            referrer_policy: NUI_REFERRER_POLICY,
            blake3_hex,
            body,
        })
    }

    /// Resolves `url` against `catalog`, serving `__host__.*` with [`STRICT_NUI_HOST_CSP`] and
    /// resource `FileKind::NuiFile` entries with [`STRICT_NUI_FRAME_CSP`], live BLAKE3 verification,
    /// and strict CSP/CSS auditing.
    pub fn resolve(catalog: &ResourceCatalog, url: &str) -> Result<VirtualAssetResponse, NuiError> {
        if let Some(shell) = Self::resolve_host_shell(url) {
            return Ok(shell);
        }
        let (resource, rel_path) = validate_nui_url(url)?;
        let bundle = catalog
            .running()
            .get(&resource)
            .ok_or_else(|| NuiError::AssetNotFound(url.to_owned()))?;
        let entry = bundle
            .files
            .get(&rel_path)
            .filter(|f| f.kind == FileKind::NuiFile)
            .ok_or_else(|| NuiError::AssetNotFound(url.to_owned()))?;
        resolve_indexed_file(url, &resource, rel_path, entry)
    }

    /// Resolves `url` against a client-side `BTreeMap<String, ResourceBundle>` (used by the live
    /// WebView2 STA thread in `americasm-client-asi`), enforcing identical BLAKE3 + CSP rules.
    pub fn resolve_bundle_map(
        bundles: &BTreeMap<String, ResourceBundle>,
        url: &str,
    ) -> Result<VirtualAssetResponse, NuiError> {
        if let Some(shell) = Self::resolve_host_shell(url) {
            return Ok(shell);
        }
        let (resource, rel_path) = validate_nui_url(url)?;
        let bundle = bundles
            .get(&resource)
            .ok_or_else(|| NuiError::AssetNotFound(url.to_owned()))?;
        let entry = bundle
            .files
            .get(&rel_path)
            .filter(|f| f.kind == FileKind::NuiFile)
            .ok_or_else(|| NuiError::AssetNotFound(url.to_owned()))?;
        resolve_indexed_file(url, &resource, rel_path, entry)
    }
}
