"use strict";

// Strict CSP-compliant AmericasM Framework Library NUI controller
// (zero inline scripts, zero eval, zero innerHTML, exact origin checks).
(function () {
  const ORIGIN = "https://americasm-nui.local";
  let nextReqId = 1;

  const state = {
    context: null,
    contextIndex: 0,
    progress: null,
    progressRaf: 0,
    skill: null,
    skillRaf: 0,
    dialog: null,
    target: null,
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

  // --------------------------------------------------------------------------
  // 1. Notifications (lib.notify)
  // --------------------------------------------------------------------------
  function pushNotification(data) {
    const stack = byId("lib-notify-stack");
    if (!stack) {
      return;
    }
    const item = document.createElement("div");
    const kind = String(data.type || "info").toLowerCase();
    item.className = "notify-item type-" + kind;

    if (data.title) {
      const title = document.createElement("div");
      title.className = "notify-title";
      title.textContent = String(data.title);
      item.appendChild(title);
    }
    if (data.description) {
      const desc = document.createElement("div");
      desc.className = "notify-desc";
      desc.textContent = String(data.description);
      item.appendChild(desc);
    }
    stack.appendChild(item);
    while (stack.childElementCount > 5) {
      stack.removeChild(stack.firstElementChild);
    }
    const duration = Math.max(1200, Math.min(15000, Number(data.duration || 4000)));
    window.setTimeout(function () {
      if (item.parentElement) {
        item.parentElement.removeChild(item);
      }
    }, duration);
  }

  // --------------------------------------------------------------------------
  // 2. Text UI (lib.showTextUI / lib.hideTextUI)
  // --------------------------------------------------------------------------
  function showTextUi(data) {
    const dock = byId("lib-textui");
    const keyEl = byId("lib-textui-key");
    const labelEl = byId("lib-textui-label");
    if (!dock || !keyEl || !labelEl) {
      return;
    }
    const text = String(data.text || "");
    const key = data.key ? String(data.key) : "";
    if (key) {
      keyEl.textContent = key;
      keyEl.classList.remove("hidden");
    } else {
      keyEl.classList.add("hidden");
    }
    labelEl.textContent = text;
    dock.classList.remove("hidden");
  }

  function hideTextUi() {
    const dock = byId("lib-textui");
    if (dock) {
      dock.classList.add("hidden");
    }
  }

  // --------------------------------------------------------------------------
  // 3. Context Menu (lib.registerContext / lib.showContext / lib.hideContext)
  // --------------------------------------------------------------------------
  function renderContextList() {
    const list = byId("lib-context-list");
    if (!list || !state.context) {
      return;
    }
    list.replaceChildren();
    const options = Array.isArray(state.context.options) ? state.context.options : [];
    options.forEach(function (opt, idx) {
      const btn = document.createElement("button");
      btn.type = "button";
      btn.className =
        "context-item" +
        (idx === state.contextIndex ? " active" : "") +
        (opt.disabled ? " disabled" : "");
      btn.disabled = Boolean(opt.disabled);

      const titleRow = document.createElement("div");
      titleRow.className = "context-item-title";
      const label = document.createElement("span");
      label.textContent = String(opt.title || "Option");
      titleRow.appendChild(label);
      if (opt.arrow || opt.menu) {
        const arrow = document.createElement("span");
        arrow.textContent = ">";
        titleRow.appendChild(arrow);
      }
      btn.appendChild(titleRow);

      if (opt.description) {
        const desc = document.createElement("div");
        desc.className = "context-item-desc";
        desc.textContent = String(opt.description);
        btn.appendChild(desc);
      }

      btn.addEventListener("mouseenter", function () {
        state.contextIndex = idx;
        updateContextHighlight();
      });
      btn.addEventListener("click", function () {
        if (opt.disabled) {
          return;
        }
        const ctxId = state.context ? state.context.id : "";
        const caller = state.context ? state.context.caller || "" : "";
        postNui("lib:contextSelect", {
          id: ctxId,
          caller: caller,
          index: idx + 1,
        });
        // Lua releases NUI focus on select; hide the menu too unless it opens a submenu.
        if (!opt.menu) {
          closeContext(false);
        }
      });
      list.appendChild(btn);
    });
  }

  function updateContextHighlight() {
    const items = document.querySelectorAll("#lib-context-list .context-item");
    items.forEach(function (el, idx) {
      el.classList.toggle("active", idx === state.contextIndex);
    });
  }

  function openContext(data) {
    state.context = data;
    state.contextIndex = 0;
    byId("lib-context-title").textContent = String(data.title || "Menu");
    const backBtn = byId("lib-context-back");
    if (data.menu) {
      backBtn.classList.remove("hidden");
    } else {
      backBtn.classList.add("hidden");
    }
    renderContextList();
    byId("lib-context").classList.remove("hidden");
  }

  function closeContext(notifyLua) {
    const prev = state.context;
    state.context = null;
    byId("lib-context").classList.add("hidden");
    if (notifyLua && prev) {
      postNui("lib:contextClose", {
        id: prev.id || "",
        caller: prev.caller || "",
      });
    }
  }

  // --------------------------------------------------------------------------
  // 4. Progress Bar (lib.progressBar / lib.cancelProgress)
  // --------------------------------------------------------------------------
  function stopProgress(completed, notifyLua) {
    if (state.progressRaf) {
      window.cancelAnimationFrame(state.progressRaf);
      state.progressRaf = 0;
    }
    const prev = state.progress;
    state.progress = null;
    byId("lib-progress").classList.add("hidden");
    if (notifyLua && prev) {
      postNui("lib:progressComplete", {
        id: prev.id || 0,
        caller: prev.caller || "",
        completed: Boolean(completed),
      });
    }
  }

  function startProgress(data) {
    stopProgress(false, false);
    const duration = Math.max(100, Number(data.duration || 2000));
    state.progress = {
      id: Number(data.id || 0),
      caller: String(data.caller || ""),
      duration: duration,
      canCancel: Boolean(data.canCancel),
      startedAt: window.performance.now(),
    };
    byId("lib-progress-label").textContent = String(data.label || "Working...");
    byId("lib-progress-cancel-hint").classList.toggle("hidden", !state.progress.canCancel);
    byId("lib-progress-fill").style.width = "0%";
    byId("lib-progress").classList.remove("hidden");

    function step(now) {
      if (!state.progress) {
        return;
      }
      const elapsed = now - state.progress.startedAt;
      const ratio = Math.max(0, Math.min(1, elapsed / state.progress.duration));
      const remSec = Math.max(0, (state.progress.duration - elapsed) / 1000);
      byId("lib-progress-fill").style.width = (ratio * 100).toFixed(1) + "%";
      byId("lib-progress-time").textContent = remSec.toFixed(1) + "s";
      if (ratio >= 1) {
        stopProgress(true, true);
        return;
      }
      state.progressRaf = window.requestAnimationFrame(step);
    }
    state.progressRaf = window.requestAnimationFrame(step);
  }

  // --------------------------------------------------------------------------
  // 5. Skill Check (lib.skillCheck)
  // --------------------------------------------------------------------------
  function stopSkillCheck(passed, notifyLua) {
    if (state.skillRaf) {
      window.cancelAnimationFrame(state.skillRaf);
      state.skillRaf = 0;
    }
    const prev = state.skill;
    state.skill = null;
    byId("lib-skillcheck").classList.add("hidden");
    if (notifyLua && prev) {
      postNui("lib:skillCheckResult", {
        id: prev.id || 0,
        caller: prev.caller || "",
        passed: Boolean(passed),
      });
    }
  }

  function setupSkillRound() {
    const s = state.skill;
    if (!s) {
      return;
    }
    const diff = s.rounds[s.roundIndex] || { areaSize: 20, speed: 65 };
    s.targetWidth = Math.max(8, Math.min(40, Number(diff.areaSize || 20)));
    s.targetStart = 25 + Math.floor(Math.random() * (65 - s.targetWidth));
    s.speed = Math.max(30, Math.min(180, Number(diff.speed || 65)));
    s.pos = 0;
    s.lastTs = window.performance.now();
    s.key = String((s.inputs && s.inputs[s.roundIndex % s.inputs.length]) || "E").toUpperCase();

    byId("lib-skill-key").textContent = s.key;
    byId("lib-skill-step").textContent = "Round " + (s.roundIndex + 1) + " / " + s.rounds.length;
    const targetEl = byId("lib-skill-target");
    targetEl.style.left = s.targetStart + "%";
    targetEl.style.width = s.targetWidth + "%";
    byId("lib-skill-needle").style.left = "0%";
  }

  function startSkillCheck(data) {
    stopSkillCheck(false, false);
    const rounds = Array.isArray(data.rounds) && data.rounds.length > 0
      ? data.rounds
      : [{ areaSize: 20, speed: 65 }];
    const inputs = Array.isArray(data.inputs) && data.inputs.length > 0 ? data.inputs : ["E"];
    state.skill = {
      id: Number(data.id || 0),
      caller: String(data.caller || ""),
      rounds: rounds,
      inputs: inputs,
      roundIndex: 0,
      pos: 0,
      targetStart: 40,
      targetWidth: 20,
      speed: 65,
      key: "E",
      lastTs: window.performance.now(),
    };
    setupSkillRound();
    byId("lib-skillcheck").classList.remove("hidden");

    function tick(now) {
      if (!state.skill) {
        return;
      }
      const dt = Math.max(0, (now - state.skill.lastTs) / 1000);
      state.skill.lastTs = now;
      state.skill.pos += state.skill.speed * dt;
      byId("lib-skill-needle").style.left = Math.min(100, state.skill.pos).toFixed(1) + "%";
      if (state.skill.pos >= 100) {
        stopSkillCheck(false, true);
        return;
      }
      state.skillRaf = window.requestAnimationFrame(tick);
    }
    state.skillRaf = window.requestAnimationFrame(tick);
  }

  // --------------------------------------------------------------------------
  // 6. Input Dialog (lib.inputDialog)
  // --------------------------------------------------------------------------
  function closeInputDialog(notifyLua) {
    const prev = state.dialog;
    state.dialog = null;
    byId("lib-dialog-backdrop").classList.add("hidden");
    if (notifyLua && prev) {
      postNui("lib:inputCancel", {
        id: prev.id || 0,
        caller: prev.caller || "",
      });
    }
  }

  function openInputDialog(data) {
    state.dialog = {
      id: Number(data.id || 0),
      caller: String(data.caller || ""),
      rows: Array.isArray(data.rows) ? data.rows : [],
      controls: [],
    };
    byId("lib-dialog-title").textContent = String(data.heading || "Input");
    const container = byId("lib-dialog-fields");
    container.replaceChildren();

    state.dialog.rows.forEach(function (row, idx) {
      const spec = typeof row === "string" ? { type: "input", label: row } : (row || {});
      const ftype = String(spec.type || "input").toLowerCase();
      const wrap = document.createElement("div");
      wrap.className = ftype === "checkbox" ? "dialog-field dialog-field-row" : "dialog-field";

      const id = "lib-dlg-f-" + idx;
      const label = document.createElement("label");
      label.htmlFor = id;
      label.textContent = String(spec.label || "Field " + (idx + 1));

      let ctrl;
      if (ftype === "select") {
        ctrl = document.createElement("select");
        ctrl.className = "input";
        const opts = Array.isArray(spec.options) ? spec.options : [];
        opts.forEach(function (o) {
          const optEl = document.createElement("option");
          optEl.value = String(o.value !== undefined ? o.value : o.label || "");
          optEl.textContent = String(o.label || o.value || "");
          ctrl.appendChild(optEl);
        });
        if (spec.default !== undefined) {
          ctrl.value = String(spec.default);
        }
      } else if (ftype === "textarea") {
        ctrl = document.createElement("textarea");
        ctrl.className = "input";
        ctrl.rows = Number(spec.rows || 3);
        if (spec.default !== undefined) {
          ctrl.value = String(spec.default);
        }
      } else if (ftype === "checkbox") {
        ctrl = document.createElement("input");
        ctrl.type = "checkbox";
        ctrl.checked = Boolean(spec.checked || spec.default);
      } else {
        ctrl = document.createElement("input");
        ctrl.className = "input";
        ctrl.type = ftype === "number" ? "number" : ftype === "password" ? "password" : "text";
        if (spec.placeholder) {
          ctrl.placeholder = String(spec.placeholder);
        }
        if (spec.default !== undefined) {
          ctrl.value = String(spec.default);
        }
        if (spec.min !== undefined) {
          ctrl.min = String(spec.min);
        }
        if (spec.max !== undefined) {
          ctrl.max = String(spec.max);
        }
      }
      ctrl.id = id;
      if (spec.required && ftype !== "checkbox") {
        ctrl.required = true;
      }

      if (ftype === "checkbox") {
        wrap.appendChild(ctrl);
        wrap.appendChild(label);
      } else {
        wrap.appendChild(label);
        wrap.appendChild(ctrl);
      }
      container.appendChild(wrap);
      state.dialog.controls.push({ type: ftype, el: ctrl });
    });

    byId("lib-dialog-backdrop").classList.remove("hidden");
    if (state.dialog.controls.length > 0) {
      state.dialog.controls[0].el.focus();
    }
  }

  // --------------------------------------------------------------------------
  // 7. Target Eye Reticle & Options (lib.target)
  // --------------------------------------------------------------------------
  function hideTarget(notifyLua) {
    const prev = state.target;
    state.target = null;
    const dock = byId("lib-target");
    if (dock) {
      dock.classList.add("hidden");
    }
    if (notifyLua && prev) {
      postNui("lib:targetClose", {
        caller: prev.caller || "",
        zoneId: prev.zoneId || 0,
      });
    }
  }

  function showTarget(data) {
    const dock = byId("lib-target");
    const titleEl = byId("lib-target-title");
    const listEl = byId("lib-target-list");
    if (!dock || !titleEl || !listEl) {
      return;
    }
    state.target = {
      caller: String(data.caller || ""),
      zoneId: Number(data.zoneId || 0),
    };
    titleEl.textContent = String(data.title || "Interact");
    listEl.replaceChildren();
    const options = Array.isArray(data.options) ? data.options : [];
    options.forEach(function (opt) {
      const btn = document.createElement("button");
      btn.type = "button";
      btn.className = "target-option";
      btn.textContent = String(opt.label || opt.name || "Interact");
      btn.addEventListener("click", function () {
        const cur = state.target;
        hideTarget(false);
        if (cur) {
          postNui("lib:targetSelect", {
            caller: cur.caller,
            zoneId: cur.zoneId,
            index: Number(opt.index || 1),
          });
        }
      });
      listEl.appendChild(btn);
    });
    dock.classList.remove("hidden");
  }

  function wireControls() {
    byId("lib-context-close").addEventListener("click", function () {
      closeContext(true);
    });
    byId("lib-context-back").addEventListener("click", function () {
      if (state.context && state.context.menu) {
        postNui("lib:contextBack", {
          id: state.context.id || "",
          caller: state.context.caller || "",
          menu: state.context.menu,
        });
      }
    });
    byId("lib-dialog-close").addEventListener("click", function () {
      closeInputDialog(true);
    });
    byId("lib-dialog-cancel").addEventListener("click", function () {
      closeInputDialog(true);
    });
    byId("lib-dialog-form").addEventListener("submit", function (e) {
      e.preventDefault();
      if (!state.dialog) {
        return;
      }
      const values = state.dialog.controls.map(function (c) {
        if (c.type === "checkbox") {
          return Boolean(c.el.checked);
        }
        if (c.type === "number") {
          return Number(c.el.value || 0);
        }
        return String(c.el.value || "");
      });
      const prev = state.dialog;
      closeInputDialog(false);
      postNui("lib:inputSubmit", {
        id: prev.id,
        caller: prev.caller,
        values: values,
      });
    });

    window.addEventListener("keydown", function (e) {
      if (state.skill) {
        const pressed = e.key === " " ? "SPACE" : String(e.key || "").toUpperCase();
        if (pressed === state.skill.key) {
          e.preventDefault();
          const hit =
            state.skill.pos >= state.skill.targetStart &&
            state.skill.pos <= state.skill.targetStart + state.skill.targetWidth;
          if (!hit) {
            stopSkillCheck(false, true);
            return;
          }
          state.skill.roundIndex += 1;
          if (state.skill.roundIndex >= state.skill.rounds.length) {
            stopSkillCheck(true, true);
          } else {
            setupSkillRound();
          }
          return;
        }
        if (e.key === "Escape") {
          stopSkillCheck(false, true);
          return;
        }
      }

      if (state.dialog && e.key === "Escape") {
        e.preventDefault();
        closeInputDialog(true);
        return;
      }

      if (state.progress && state.progress.canCancel && e.key === "Escape") {
        e.preventDefault();
        stopProgress(false, true);
        return;
      }

      if (state.target && e.key === "Escape") {
        e.preventDefault();
        hideTarget(true);
        return;
      }
      if (state.context) {
        const options = Array.isArray(state.context.options) ? state.context.options : [];
        if (e.key === "Escape") {
          e.preventDefault();
          closeContext(true);
        } else if (e.key === "ArrowDown" && options.length > 0) {
          e.preventDefault();
          state.contextIndex = (state.contextIndex + 1) % options.length;
          updateContextHighlight();
        } else if (e.key === "ArrowUp" && options.length > 0) {
          e.preventDefault();
          state.contextIndex = (state.contextIndex - 1 + options.length) % options.length;
          updateContextHighlight();
        } else if (e.key === "Enter" && options.length > 0) {
          e.preventDefault();
          const opt = options[state.contextIndex];
          if (opt && !opt.disabled) {
            postNui("lib:contextSelect", {
              id: state.context.id || "",
              caller: state.context.caller || "",
              index: state.contextIndex + 1,
            });
            if (!opt.menu) {
              closeContext(false);
            }
          }
        }
      }
    });
  }

  function handleMessage(msg) {
    if (!msg || typeof msg !== "object") {
      return;
    }
    switch (msg.action) {
      case "notify":
        pushNotification(msg.data || {});
        break;
      case "showTextUI":
        showTextUi(msg.data || {});
        break;
      case "hideTextUI":
        hideTextUi();
        break;
      case "showContext":
        openContext(msg.data || {});
        break;
      case "hideContext":
        closeContext(false);
        break;
      case "progressStart":
        startProgress(msg.data || {});
        break;
      case "progressCancel":
        stopProgress(false, false);
        break;
      case "skillCheckStart":
        startSkillCheck(msg.data || {});
        break;
      case "skillCheckCancel":
        stopSkillCheck(false, false);
        break;
      case "openInputDialog":
        openInputDialog(msg.data || {});
        break;
      case "closeInputDialog":
        closeInputDialog(false);
        break;
      case "targetShow":
        showTarget(msg.data || {});
        break;
      case "targetHide":
        hideTarget(false);
        break;
      default:
        break;
    }
  }

  window.addEventListener("message", function (event) {
    if (event.origin !== window.location.origin && event.origin !== ORIGIN) {
      return;
    }
    // Only the host shell (our parent) may drive this UI; sibling frames share our origin.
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

  document.addEventListener("DOMContentLoaded", wireControls);
})();
