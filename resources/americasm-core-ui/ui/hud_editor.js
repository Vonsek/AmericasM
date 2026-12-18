"use strict";

// Strict CSP-compliant AmericasM F04 HUD Layout Editor controller.
// Zero inline scripts/styles, zero eval, safe textContent and DOM APIs only.
(function () {
  const ORIGIN = "https://americasm-nui.local";
  const SNAP_THRESHOLD = 6;
  const HANDLES = ["nw", "n", "ne", "e", "se", "s", "sw", "w"];

  let nextReqId = 1;
  const state = {
    open: false,
    revision: 0,
    activeProfile: "Default",
    effectiveProfile: "Default",
    activeServer: "",
    serverBound: false,
    profiles: ["Default", "Compact"],
    viewport: { width: 1920, height: 1080, physWidth: 1920, physHeight: 1080, dpiScale: 1.0 },
    safeArea: { x: 20, y: 20, w: 1880, h: 1040, overscanPct: 0, ultrawideCenterBand: false },
    grid: { size: 8, snapToGrid: true, snapToGuides: true },
    livePreview: true,
    widgets: [],
    selectedId: null,
    drag: null,
    guides: [],
  };

  function byId(id) {
    return document.getElementById(id);
  }

  function postNui(callbackName, payload) {
    const envelope = {
      callback: callbackName,
      reqId: nextReqId++,
      payload: payload || {},
    };
    if (window.parent && window.parent !== window) {
      window.parent.postMessage(envelope, ORIGIN);
    } else if (
      window.chrome &&
      window.chrome.webview &&
      typeof window.chrome.webview.postMessage === "function"
    ) {
      window.chrome.webview.postMessage(JSON.stringify(envelope));
    }
  }

  function scaleToLogical(clientX, clientY) {
    const vw = window.innerWidth || 1;
    const vh = window.innerHeight || 1;
    return {
      x: Math.round((clientX / vw) * state.viewport.width),
      y: Math.round((clientY / vh) * state.viewport.height),
    };
  }

  function toCssPctX(logicalX) {
    return (logicalX / Math.max(1, state.viewport.width)) * 100;
  }

  function toCssPctY(logicalY) {
    return (logicalY / Math.max(1, state.viewport.height)) * 100;
  }

  function clampRectToSafe(rect) {
    const safe = state.safeArea;
    const w = Math.max(48, Math.min(rect.w, safe.w));
    const h = Math.max(20, Math.min(rect.h, safe.h));
    const x = Math.max(safe.x, Math.min(rect.x, safe.x + safe.w - w));
    const y = Math.max(safe.y, Math.min(rect.y, safe.y + safe.h - h));
    return { x: Math.round(x), y: Math.round(y), w: Math.round(w), h: Math.round(h) };
  }

  function snapRect(widgetId, proposed, bypassSnap) {
    state.guides = [];
    let rect = clampRectToSafe(proposed);
    if (bypassSnap) {
      return rect;
    }

    let snappedX = false;
    let snappedY = false;
    const safe = state.safeArea;

    if (state.grid.snapToGuides) {
      const vpCx = Math.round(state.viewport.width / 2);
      const vpCy = Math.round(state.viewport.height / 2);
      if (Math.abs(rect.x + Math.round(rect.w / 2) - vpCx) <= SNAP_THRESHOLD) {
        rect.x = vpCx - Math.round(rect.w / 2);
        snappedX = true;
        state.guides.push({ axis: "v", pos: vpCx, start: safe.y, end: safe.y + safe.h, center: true });
      }
      if (Math.abs(rect.y + Math.round(rect.h / 2) - vpCy) <= SNAP_THRESHOLD) {
        rect.y = vpCy - Math.round(rect.h / 2);
        snappedY = true;
        state.guides.push({ axis: "h", pos: vpCy, start: safe.x, end: safe.x + safe.w, center: true });
      }

      for (const other of state.widgets) {
        if (other.id === widgetId || !other.visible) {
          continue;
        }
        if (!snappedX) {
          const xPairs = [
            [other.x, other.x],
            [other.x + other.w - rect.w, other.x + other.w],
            [other.x + Math.round(other.w / 2) - Math.round(rect.w / 2), other.x + Math.round(other.w / 2)],
          ];
          for (const pair of xPairs) {
            if (Math.abs(rect.x - pair[0]) <= SNAP_THRESHOLD) {
              rect.x = pair[0];
              snappedX = true;
              state.guides.push({
                axis: "v",
                pos: pair[1],
                start: Math.min(rect.y, other.y),
                end: Math.max(rect.y + rect.h, other.y + other.h),
                center: false,
              });
              break;
            }
          }
        }
        if (!snappedY) {
          const yPairs = [
            [other.y, other.y],
            [other.y + other.h - rect.h, other.y + other.h],
            [other.y + Math.round(other.h / 2) - Math.round(rect.h / 2), other.y + Math.round(other.h / 2)],
          ];
          for (const pair of yPairs) {
            if (Math.abs(rect.y - pair[0]) <= SNAP_THRESHOLD) {
              rect.y = pair[0];
              snappedY = true;
              state.guides.push({
                axis: "h",
                pos: pair[1],
                start: Math.min(rect.x, other.x),
                end: Math.max(rect.x + rect.w, other.x + other.w),
                center: false,
              });
              break;
            }
          }
        }
      }
    }

    if (state.grid.snapToGrid && state.grid.size > 1) {
      const step = state.grid.size;
      if (!snappedX) {
        rect.x = Math.round(rect.x / step) * step;
      }
      if (!snappedY) {
        rect.y = Math.round(rect.y / step) * step;
      }
    }

    return clampRectToSafe(rect);
  }

  function findWidget(id) {
    return state.widgets.find(function (w) {
      return w.id === id;
    }) || null;
  }

  function renderToolbar() {
    const profileSel = byId("hud-profile-select");
    profileSel.replaceChildren();
    for (const name of state.profiles) {
      const opt = document.createElement("option");
      opt.value = name;
      opt.textContent = name;
      if (name === state.effectiveProfile) {
        opt.selected = true;
      }
      profileSel.appendChild(opt);
    }

    byId("hud-server-bind").checked = Boolean(state.serverBound);
    byId("hud-snap-grid").checked = Boolean(state.grid.snapToGrid);
    byId("hud-snap-guides").checked = Boolean(state.grid.snapToGuides);
    byId("hud-grid-size").value = String(state.grid.size || 8);
    byId("hud-ultrawide-band").checked = Boolean(state.safeArea.ultrawideCenterBand);
    byId("hud-live-preview").checked = Boolean(state.livePreview);
    byId("hud-overscan").value = String(state.safeArea.overscanPct || 0);
    byId("hud-overscan-val").textContent = String(state.safeArea.overscanPct || 0) + "%";
    byId("hud-viewport-badge").textContent =
      state.viewport.physWidth +
      "x" +
      state.viewport.physHeight +
      " · " +
      Number(state.viewport.dpiScale || 1).toFixed(2) +
      "x";

    const sel = state.selectedId ? findWidget(state.selectedId) : null;
    if (!sel) {
      byId("hud-inspector-empty").classList.remove("hidden");
      byId("hud-inspector-active").classList.add("hidden");
    } else {
      byId("hud-inspector-empty").classList.add("hidden");
      byId("hud-inspector-active").classList.remove("hidden");
      byId("hud-sel-name").textContent = sel.label + " (" + sel.id + ")";
      byId("hud-sel-coords").textContent =
        sel.x + ", " + sel.y + " · " + sel.w + "x" + sel.h;
      byId("hud-sel-visible").checked = Boolean(sel.visible);
      const pct = Math.round((sel.opacity || 1) * 100);
      byId("hud-sel-opacity").value = String(pct);
      byId("hud-sel-opacity-val").textContent = pct + "%";
      byId("hud-sel-locked").checked = Boolean(sel.locked);
    }
  }

  function renderSafeFrame() {
    const frame = byId("hud-safe-frame");
    const safe = state.safeArea;
    frame.style.left = toCssPctX(safe.x) + "%";
    frame.style.top = toCssPctY(safe.y) + "%";
    frame.style.width = toCssPctX(safe.w) + "%";
    frame.style.height = toCssPctY(safe.h) + "%";
    byId("hud-safe-label").textContent = safe.ultrawideCenterBand
      ? "SAFE AREA (16:9 CENTER BAND)"
      : "SAFE AREA";
  }

  function renderGuides() {
    const layer = byId("hud-guides-layer");
    layer.replaceChildren();
    for (const g of state.guides) {
      const el = document.createElement("div");
      el.className = "guide-line" + (g.center ? " guide-line-center" : "");
      if (g.axis === "v") {
        el.style.left = toCssPctX(g.pos) + "%";
        el.style.top = toCssPctY(g.start) + "%";
        el.style.width = "1px";
        el.style.height = toCssPctY(Math.max(1, g.end - g.start)) + "%";
      } else {
        el.style.left = toCssPctX(g.start) + "%";
        el.style.top = toCssPctY(g.pos) + "%";
        el.style.width = toCssPctX(Math.max(1, g.end - g.start)) + "%";
        el.style.height = "1px";
      }
      layer.appendChild(el);
    }
  }

  function previewSubtitleFor(widget) {
    if (!state.livePreview) {
      return widget.w + "x" + widget.h + " · " + widget.collapsePolicy;
    }
    if (widget.id === "core:voice") {
      return "Voice [N]: Normal";
    }
    if (widget.id === "core:health_armor") {
      return "HP 100 · ARMOR 50";
    }
    if (widget.id === "core:chat") {
      return "[System] Live chat preview";
    }
    return widget.resource + " · " + Math.round((widget.opacity || 1) * 100) + "%";
  }

  function renderWidgets() {
    const layer = byId("hud-widgets-layer");
    layer.replaceChildren();
    for (const w of state.widgets) {
      const box = document.createElement("div");
      box.className = "hud-widget";
      if (w.id === state.selectedId) {
        box.classList.add("selected");
      }
      if (!w.visible) {
        box.classList.add("hidden-widget");
      }
      if (w.collided) {
        box.classList.add("collided-widget");
      }
      if (w.locked) {
        box.classList.add("locked-widget");
      }
      box.dataset.widgetId = w.id;
      box.style.left = toCssPctX(w.x) + "%";
      box.style.top = toCssPctY(w.y) + "%";
      box.style.width = toCssPctX(w.w) + "%";
      box.style.height = toCssPctY(w.h) + "%";
      box.style.opacity = String(w.visible ? Math.max(0.15, Math.min(1, w.opacity || 1)) : 0.45);

      const tag = document.createElement("div");
      tag.className = "widget-tag";
      let tagText = w.label + " (" + Math.round((w.opacity || 1) * 100) + "%)";
      if (!w.visible) {
        tagText += " [HIDDEN]";
      }
      if (w.locked) {
        tagText += " [LOCK]";
      }
      tag.textContent = tagText;
      box.appendChild(tag);

      const body = document.createElement("div");
      body.className = "widget-body";
      const primary = document.createElement("div");
      primary.className = "widget-preview-primary";
      primary.textContent = w.label;
      const meta = document.createElement("div");
      meta.className = "widget-preview-meta";
      meta.textContent = previewSubtitleFor(w);
      body.appendChild(primary);
      body.appendChild(meta);
      box.appendChild(body);

      if (w.id === state.selectedId && w.resizable && !w.locked) {
        for (const dir of HANDLES) {
          const handle = document.createElement("div");
          handle.className = "resize-handle handle-" + dir;
          handle.dataset.widgetId = w.id;
          handle.dataset.handle = dir;
          box.appendChild(handle);
        }
      }

      layer.appendChild(box);
    }
  }

  function renderAll() {
    const root = byId("hud-editor-root");
    if (!state.open) {
      root.classList.add("hidden");
      return;
    }
    root.classList.remove("hidden");
    renderToolbar();
    renderSafeFrame();
    renderGuides();
    renderWidgets();
  }

  function emitWidgetUpdate(widget, bypassSnap) {
    postNui("hud:updateWidget", {
      id: widget.id,
      x: widget.x,
      y: widget.y,
      w: widget.w,
      h: widget.h,
      visible: widget.visible,
      opacity: widget.opacity,
      locked: widget.locked,
      bypassSnap: Boolean(bypassSnap),
    });
  }

  function handlePointerDown(ev) {
    if (!state.open) {
      return;
    }
    const target = ev.target;
    if (!(target instanceof HTMLElement)) {
      return;
    }
    const handleDir = target.dataset.handle || null;
    const widgetEl = target.closest(".hud-widget");
    if (!widgetEl) {
      if (target.id === "hud-stage" || target.id === "hud-widgets-layer") {
        state.selectedId = null;
        renderAll();
      }
      return;
    }
    const id = widgetEl.dataset.widgetId;
    const widget = findWidget(id);
    if (!widget) {
      return;
    }
    state.selectedId = id;
    if (!widget.locked) {
      const pt = scaleToLogical(ev.clientX, ev.clientY);
      state.drag = {
        id: id,
        mode: handleDir ? "resize" : "move",
        handle: handleDir,
        startX: pt.x,
        startY: pt.y,
        origin: { x: widget.x, y: widget.y, w: widget.w, h: widget.h },
      };
    }
    renderAll();
  }

  function handlePointerMove(ev) {
    if (!state.open || !state.drag) {
      return;
    }
    const widget = findWidget(state.drag.id);
    if (!widget) {
      return;
    }
    const pt = scaleToLogical(ev.clientX, ev.clientY);
    const dx = pt.x - state.drag.startX;
    const dy = pt.y - state.drag.startY;
    const orig = state.drag.origin;
    let next;

    if (state.drag.mode === "move") {
      next = snapRect(
        widget.id,
        { x: orig.x + dx, y: orig.y + dy, w: orig.w, h: orig.h },
        ev.altKey
      );
    } else {
      let x0 = orig.x;
      let y0 = orig.y;
      let x1 = orig.x + orig.w;
      let y1 = orig.y + orig.h;
      const h = state.drag.handle;
      if (h.includes("w")) {
        x0 = orig.x + dx;
        const w = Math.max(widget.minW, Math.min(widget.maxW, x1 - x0));
        x0 = x1 - w;
      }
      if (h.includes("e")) {
        x1 = orig.x + orig.w + dx;
        const w = Math.max(widget.minW, Math.min(widget.maxW, x1 - x0));
        x1 = x0 + w;
      }
      if (h.includes("n")) {
        y0 = orig.y + dy;
        const hh = Math.max(widget.minH, Math.min(widget.maxH, y1 - y0));
        y0 = y1 - hh;
      }
      if (h.includes("s")) {
        y1 = orig.y + orig.h + dy;
        const hh = Math.max(widget.minH, Math.min(widget.maxH, y1 - y0));
        y1 = y0 + hh;
      }
      next = clampRectToSafe({ x: x0, y: y0, w: x1 - x0, h: y1 - y0 });
      state.guides = [];
    }

    widget.x = next.x;
    widget.y = next.y;
    widget.w = next.w;
    widget.h = next.h;
    renderAll();
    emitWidgetUpdate(widget, ev.altKey);
  }

  function handlePointerUp(ev) {
    if (!state.drag) {
      return;
    }
    const widget = findWidget(state.drag.id);
    state.drag = null;
    state.guides = [];
    if (widget) {
      emitWidgetUpdate(widget, ev.altKey);
    }
    renderAll();
  }

  function handleKeyDown(ev) {
    if (!state.open) {
      return;
    }
    if (ev.key === "Escape") {
      if (state.drag) {
        const w = findWidget(state.drag.id);
        if (w) {
          w.x = state.drag.origin.x;
          w.y = state.drag.origin.y;
          w.w = state.drag.origin.w;
          w.h = state.drag.origin.h;
          emitWidgetUpdate(w, true);
        }
        state.drag = null;
        state.guides = [];
        renderAll();
        return;
      }
      state.open = false;
      renderAll();
      postNui("hud:close", {});
      return;
    }

    const sel = state.selectedId ? findWidget(state.selectedId) : null;
    if (!sel || sel.locked) {
      return;
    }
    const step = ev.shiftKey ? 1 : Math.max(4, state.grid.size || 8);
    let dx = 0;
    let dy = 0;
    if (ev.key === "ArrowLeft") dx = -step;
    else if (ev.key === "ArrowRight") dx = step;
    else if (ev.key === "ArrowUp") dy = -step;
    else if (ev.key === "ArrowDown") dy = step;
    else return;

    ev.preventDefault();
    const clamped = clampRectToSafe({ x: sel.x + dx, y: sel.y + dy, w: sel.w, h: sel.h });
    sel.x = clamped.x;
    sel.y = clamped.y;
    renderAll();
    emitWidgetUpdate(sel, true);
  }

  function bindControls() {
    byId("hud-stage").addEventListener("pointerdown", handlePointerDown);
    window.addEventListener("pointermove", handlePointerMove);
    window.addEventListener("pointerup", handlePointerUp);
    window.addEventListener("keydown", handleKeyDown);

    byId("hud-profile-select").addEventListener("change", function (ev) {
      postNui("hud:selectProfile", { name: ev.target.value });
    });

    byId("hud-create-profile-btn").addEventListener("click", function () {
      const input = byId("hud-new-profile-name");
      const name = (input.value || "").trim();
      if (!name) {
        return;
      }
      postNui("hud:createProfile", { name: name, cloneFrom: state.effectiveProfile });
      input.value = "";
    });

    byId("hud-delete-profile-btn").addEventListener("click", function () {
      if (state.effectiveProfile === "Default") {
        return;
      }
      postNui("hud:deleteProfile", { name: state.effectiveProfile });
    });

    byId("hud-server-bind").addEventListener("change", function (ev) {
      postNui("hud:bindServer", {
        enabled: ev.target.checked,
        server: state.activeServer,
        profile: state.effectiveProfile,
      });
    });

    byId("hud-snap-grid").addEventListener("change", function (ev) {
      state.grid.snapToGrid = ev.target.checked;
      postNui("hud:setGrid", state.grid);
    });

    byId("hud-snap-guides").addEventListener("change", function (ev) {
      state.grid.snapToGuides = ev.target.checked;
      postNui("hud:setGrid", state.grid);
    });

    byId("hud-grid-size").addEventListener("change", function (ev) {
      state.grid.size = Number(ev.target.value) || 8;
      postNui("hud:setGrid", state.grid);
    });

    byId("hud-ultrawide-band").addEventListener("change", function (ev) {
      state.safeArea.ultrawideCenterBand = ev.target.checked;
      postNui("hud:setSafeArea", {
        overscanPct: state.safeArea.overscanPct,
        ultrawideCenterBand: state.safeArea.ultrawideCenterBand,
      });
    });

    byId("hud-overscan").addEventListener("input", function (ev) {
      state.safeArea.overscanPct = Number(ev.target.value) || 0;
      byId("hud-overscan-val").textContent = state.safeArea.overscanPct + "%";
      postNui("hud:setSafeArea", {
        overscanPct: state.safeArea.overscanPct,
        ultrawideCenterBand: state.safeArea.ultrawideCenterBand,
      });
    });

    byId("hud-live-preview").addEventListener("change", function (ev) {
      state.livePreview = ev.target.checked;
      renderAll();
    });

    byId("hud-reset-all-btn").addEventListener("click", function () {
      postNui("hud:resetAll", {});
    });

    byId("hud-save-btn").addEventListener("click", function () {
      postNui("hud:save", {});
      state.open = false;
      renderAll();
      postNui("hud:close", {});
    });

    byId("hud-close-btn").addEventListener("click", function () {
      state.open = false;
      renderAll();
      postNui("hud:close", {});
    });

    byId("hud-sel-visible").addEventListener("change", function (ev) {
      const sel = findWidget(state.selectedId);
      if (!sel) return;
      sel.visible = ev.target.checked;
      renderAll();
      emitWidgetUpdate(sel, true);
    });

    byId("hud-sel-opacity").addEventListener("input", function (ev) {
      const sel = findWidget(state.selectedId);
      if (!sel) return;
      const pct = Math.max(15, Math.min(100, Number(ev.target.value) || 100));
      sel.opacity = pct / 100;
      renderAll();
      emitWidgetUpdate(sel, true);
    });

    byId("hud-sel-locked").addEventListener("change", function (ev) {
      const sel = findWidget(state.selectedId);
      if (!sel) return;
      sel.locked = ev.target.checked;
      renderAll();
      emitWidgetUpdate(sel, true);
    });

    byId("hud-sel-reset-btn").addEventListener("click", function () {
      if (!state.selectedId) return;
      postNui("hud:resetWidget", { id: state.selectedId });
    });
  }

  window.addEventListener("message", function (ev) {
    if (ev.origin && ev.origin !== ORIGIN && ev.origin !== "null") {
      return;
    }
    const msg = ev.data;
    if (!msg || typeof msg !== "object") {
      return;
    }
    if (msg.type === "hud:open") {
      state.open = true;
      renderAll();
    } else if (msg.type === "hud:close") {
      state.open = false;
      state.drag = null;
      state.guides = [];
      renderAll();
    } else if (msg.type === "hud:state") {
      state.revision = Number(msg.revision || 0);
      state.activeProfile = String(msg.activeProfile || "Default");
      state.effectiveProfile = String(msg.effectiveProfile || state.activeProfile);
      state.activeServer = String(msg.activeServer || "");
      state.serverBound = Boolean(msg.serverBound);
      if (Array.isArray(msg.profiles)) {
        state.profiles = msg.profiles.map(String);
      }
      if (msg.viewport) {
        state.viewport = msg.viewport;
      }
      if (msg.safeArea) {
        state.safeArea = msg.safeArea;
      }
      if (msg.grid) {
        state.grid = msg.grid;
      }
      if (Array.isArray(msg.widgets)) {
        state.widgets = msg.widgets;
      }
      if (typeof msg.open === "boolean") {
        state.open = msg.open;
      }
      renderAll();
    }
  });

  bindControls();
})();
