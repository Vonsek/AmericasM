"use strict";

// AmericasM Operations UI Controller: F16 Visual Resource Configuration & F19 Reliable Webhooks.
// Strict CSP (default-src 'self'): safe DOM construction via createElement, textContent, and replaceChildren only.
(function () {
  const ROLE_RANK = {
    viewer: 1,
    moderator: 2,
    admin: 3,
    superadmin: 4,
  };

  const opsState = {
    role: "viewer",
    username: "",
    activeOpsView: null,
    configResources: [],
    selectedResource: "",
    currentConfig: null,
    configHistory: [],
    draftValues: {},
    pendingResetConfirm: false,
    webhookStatusFilter: "all",
    webhookStats: null,
    webhookDeliveries: [],
    selectedDeliveryDetail: null,
  };

  function el(tag, className, text) {
    const node = document.createElement(tag);
    if (className) node.className = className;
    if (text !== undefined && text !== null) node.textContent = String(text);
    return node;
  }

  function roleAllows(required) {
    const cur = ROLE_RANK[opsState.role] || 0;
    const req = ROLE_RANK[required] || 4;
    return cur >= req;
  }

  function showOpsToast(message, isError) {
    const toast = document.getElementById("toast");
    if (!toast) return;
    toast.textContent = String(message);
    toast.className = isError ? "toast error" : "toast ok";
    window.clearTimeout(toast._opsTimer);
    toast._opsTimer = window.setTimeout(function () {
      toast.classList.add("hidden");
    }, 4500);
  }

  async function opsFetch(path, options) {
    const opts = Object.assign(
      {
        credentials: "same-origin",
        headers: {},
      },
      options || {}
    );
    if (opts.body && typeof opts.body !== "string") {
      opts.headers["Content-Type"] = "application/json";
      opts.body = JSON.stringify(opts.body);
    } else if (opts.method && opts.method !== "GET" && opts.method !== "HEAD") {
      opts.headers["Content-Type"] = "application/json";
    }
    const resp = await fetch(path, opts);
    let data = null;
    try {
      data = await resp.json();
    } catch (_e) {
      data = null;
    }
    return { ok: resp.ok, status: resp.status, data: data };
  }

  async function syncSessionRole() {
    const res = await opsFetch("/api/session");
    if (res.ok && res.data && res.data.authenticated) {
      opsState.role = String(res.data.role || "viewer").toLowerCase();
      opsState.username = String(res.data.username || "");
    }
  }

  function formatUtcTimestamp(unixSecs) {
    if (!unixSecs) return "—";
    const d = new Date(Number(unixSecs) * 1000);
    if (Number.isNaN(d.getTime())) return String(unixSecs);
    return d.toISOString().replace("T", " ").slice(0, 19) + " UTC";
  }

  function createSvgIcon(pathD) {
    const ns = "http://www.w3.org/2000/svg";
    const svg = document.createElementNS(ns, "svg");
    svg.setAttribute("viewBox", "0 0 24 24");
    svg.setAttribute("aria-hidden", "true");
    const path = document.createElementNS(ns, "path");
    path.setAttribute("d", pathD);
    svg.appendChild(path);
    return svg;
  }

  function hideAllOpsViews() {
    stopOverview();
    opsState.activeOpsView = null;
    document.querySelectorAll(".ops-view-section").forEach(function (sec) {
      sec.classList.add("hidden");
    });
    document.querySelectorAll(".ops-nav-btn").forEach(function (btn) {
      btn.classList.remove("active");
      btn.removeAttribute("aria-current");
    });
  }

  function openOpsView(viewId) {
    stopOverview();
    document.querySelectorAll("main.main > section.view").forEach(function (sec) {
      sec.classList.add("hidden");
    });
    document.querySelectorAll(".nav-btn").forEach(function (btn) {
      btn.classList.remove("active");
      btn.removeAttribute("aria-current");
    });
    const section = document.getElementById("view-ops-" + viewId);
    const navBtn = document.querySelector('.ops-nav-btn[data-ops-view="' + viewId + '"]');
    if (section) section.classList.remove("hidden");
    if (navBtn) {
      navBtn.classList.add("active");
      navBtn.setAttribute("aria-current", "page");
    }
    opsState.activeOpsView = viewId;
    if (viewId === "resource-config") {
      loadResourceConfigList();
    } else if (viewId === "webhooks") {
      loadWebhookDeliveries();
    } else if (viewId === "live-overview") {
      refreshOverview(overviewVisit);
    }
  }

  // ---- F16 Visual Resource Configuration ----

  function buildResourceConfigSection() {
    const section = el("section", "view ops-view-section hidden");
    section.id = "view-ops-resource-config";

    const headerCard = el("div", "card panel-card");
    const head = el("div", "card-head toolbar");
    const titleWrap = el("div");
    titleWrap.appendChild(el("h3", "", "Resource configuration"));
    titleWrap.appendChild(
      el(
        "p",
        "muted",
        "Edit schema-validated resource settings with live-change indicators, sensitive redaction, atomic apply, and change history."
      )
    );
    head.appendChild(titleWrap);

    const controls = el("div", "action-group");
    const select = el("select", "input");
    select.id = "ops-rc-resource-select";
    select.setAttribute("aria-label", "Select configurable resource");
    select.addEventListener("change", function () {
      opsState.selectedResource = select.value;
      opsState.pendingResetConfirm = false;
      loadSelectedResourceConfig();
    });
    controls.appendChild(select);

    const refreshBtn = el("button", "btn", "Refresh");
    refreshBtn.type = "button";
    refreshBtn.addEventListener("click", function () {
      loadResourceConfigList();
    });
    controls.appendChild(refreshBtn);
    head.appendChild(controls);
    headerCard.appendChild(head);

    const statusBar = el("div", "topbar-meta");
    statusBar.id = "ops-rc-status-bar";
    headerCard.appendChild(statusBar);
    section.appendChild(headerCard);

    // Editor form card
    const editorCard = el("div", "card panel-card");
    const form = el("form", "ls-form");
    form.id = "ops-rc-form";
    form.setAttribute("autocomplete", "off");
    form.addEventListener("submit", function (ev) {
      ev.preventDefault();
      submitResourceConfigPatch();
    });

    const fieldsHost = el("div", "");
    fieldsHost.id = "ops-rc-fields-host";
    form.appendChild(fieldsHost);

    const errBox = el("div", "error-text hidden");
    errBox.id = "ops-rc-errors";
    errBox.setAttribute("role", "alert");
    form.appendChild(errBox);

    const footerRow = el("div", "card-head toolbar");
    const reasonInput = el("input", "input");
    reasonInput.id = "ops-rc-reason";
    reasonInput.type = "text";
    reasonInput.maxLength = 256;
    reasonInput.placeholder = "Reason for configuration change (optional)";
    reasonInput.setAttribute("aria-label", "Change reason");
    footerRow.appendChild(reasonInput);

    const btnGroup = el("div", "action-group");
    const resetBtn = el("button", "btn btn-danger", "Reset to defaults");
    resetBtn.id = "ops-rc-reset-btn";
    resetBtn.type = "button";
    resetBtn.addEventListener("click", function () {
      handleResetDefaultsClick();
    });
    btnGroup.appendChild(resetBtn);

    const saveBtn = el("button", "btn btn-primary", "Apply changes");
    saveBtn.id = "ops-rc-save-btn";
    saveBtn.type = "submit";
    btnGroup.appendChild(saveBtn);
    footerRow.appendChild(btnGroup);
    form.appendChild(footerRow);

    editorCard.appendChild(form);
    section.appendChild(editorCard);

    // Change history card
    const histCard = el("div", "card");
    const histHead = el("div", "card-head toolbar");
    const histTitle = el("div");
    histTitle.appendChild(el("h3", "", "Configuration history"));
    histTitle.appendChild(
      el("p", "muted", "Audit trail of applied changes (sensitive values are always redacted).")
    );
    histHead.appendChild(histTitle);
    histCard.appendChild(histHead);

    const wrap = el("div", "table-wrap");
    const table = el("table");
    const thead = el("thead");
    const headRow = el("tr");
    ["Rev", "Time (UTC)", "Actor", "Reason", "Changes", "Actions"].forEach(function (h) {
      headRow.appendChild(el("th", "", h));
    });
    thead.appendChild(headRow);
    table.appendChild(thead);
    const tbody = el("tbody");
    tbody.id = "ops-rc-history-tbody";
    table.appendChild(tbody);
    wrap.appendChild(table);
    histCard.appendChild(wrap);
    section.appendChild(histCard);

    return section;
  }

  async function loadResourceConfigList() {
    await syncSessionRole();
    const res = await opsFetch("/api/ops/resource-config");
    const select = document.getElementById("ops-rc-resource-select");
    if (!select) return;
    if (!res.ok || !res.data || !Array.isArray(res.data.resources)) {
      select.replaceChildren(el("option", "", "No configurable resources found"));
      renderEmptyConfigState(
        (res.data && res.data.error) || "Unable to load resource schemas."
      );
      return;
    }
    opsState.configResources = res.data.resources;
    if (opsState.configResources.length === 0) {
      select.replaceChildren(el("option", "", "No schemas registered"));
      renderEmptyConfigState("No resources have registered a config_schema.toml.");
      return;
    }
    const opts = opsState.configResources.map(function (item) {
      const opt = el("option", "", item.resource + " (rev " + item.revision + ")");
      opt.value = item.resource;
      return opt;
    });
    select.replaceChildren.apply(select, opts);
    if (
      !opsState.selectedResource ||
      !opsState.configResources.some(function (r) {
        return r.resource === opsState.selectedResource;
      })
    ) {
      opsState.selectedResource = opsState.configResources[0].resource;
    }
    select.value = opsState.selectedResource;
    await loadSelectedResourceConfig();
  }

  function renderEmptyConfigState(msg) {
    const host = document.getElementById("ops-rc-fields-host");
    if (host) host.replaceChildren(el("p", "muted", msg));
    const tbody = document.getElementById("ops-rc-history-tbody");
    if (tbody) {
      const tr = el("tr");
      const td = el("td", "muted", "No history available.");
      td.colSpan = 6;
      tr.appendChild(td);
      tbody.replaceChildren(tr);
    }
  }

  async function loadSelectedResourceConfig() {
    if (!opsState.selectedResource) return;
    const encoded = encodeURIComponent(opsState.selectedResource);
    const res = await opsFetch("/api/ops/resource-config?resource=" + encoded);
    if (!res.ok || !res.data || !res.data.schema) {
      renderEmptyConfigState(
        (res.data && res.data.error) || "Failed to load resource config."
      );
      return;
    }
    opsState.currentConfig = res.data;
    opsState.draftValues = {};
    const vals = res.data.values || {};
    (res.data.schema.fields || []).forEach(function (f) {
      if (f.type === "list") {
        opsState.draftValues[f.key] = Array.isArray(vals[f.key])
          ? vals[f.key].slice()
          : [];
      } else {
        opsState.draftValues[f.key] = vals[f.key];
      }
    });
    renderResourceConfigEditor();
    if (roleAllows("admin")) {
      const histRes = await opsFetch(
        "/api/ops/resource-config/history?resource=" + encoded + "&limit=50"
      );
      opsState.configHistory =
        histRes.ok && histRes.data && Array.isArray(histRes.data.history)
          ? histRes.data.history
          : [];
    } else {
      opsState.configHistory = [];
    }
    renderResourceConfigHistory();
  }

  function renderResourceConfigEditor() {
    const cfg = opsState.currentConfig;
    const host = document.getElementById("ops-rc-fields-host");
    const statusBar = document.getElementById("ops-rc-status-bar");
    const errBox = document.getElementById("ops-rc-errors");
    if (!cfg || !host || !statusBar) return;
    if (errBox) {
      errBox.textContent = "";
      errBox.classList.add("hidden");
    }

    const badges = [
      el("span", "badge badge-muted", "Schema v" + cfg.schema.schema_version),
      el("span", "badge badge-muted", "Revision " + cfg.revision),
    ];
    if (cfg.restart_required) {
      badges.push(
        el(
          "span",
          "badge badge-warn",
          "Restart required: " + (cfg.pending_restart_keys || []).join(", ")
        )
      );
    } else {
      badges.push(el("span", "badge badge-ok", "In sync"));
    }
    statusBar.replaceChildren.apply(statusBar, badges);

    // Group fields by section
    const sections = {};
    const sectionOrder = [];
    (cfg.schema.fields || []).forEach(function (field) {
      const sec = field.section || "General";
      if (!sections[sec]) {
        sections[sec] = [];
        sectionOrder.push(sec);
      }
      sections[sec].push(field);
    });

    const frag = document.createDocumentFragment();
    sectionOrder.forEach(function (secName) {
      const group = el("div", "card panel-card");
      group.appendChild(el("h4", "", secName));
      const grid = el("div", "ls-grid");
      sections[secName].forEach(function (field) {
        grid.appendChild(renderFieldControl(field));
      });
      group.appendChild(grid);
      frag.appendChild(group);
    });
    host.replaceChildren(frag);

    const saveBtn = document.getElementById("ops-rc-save-btn");
    const resetBtn = document.getElementById("ops-rc-reset-btn");
    if (saveBtn) saveBtn.disabled = !roleAllows("moderator");
    if (resetBtn) {
      resetBtn.disabled = !roleAllows("admin");
      resetBtn.textContent = opsState.pendingResetConfirm
        ? "Confirm reset to defaults"
        : "Reset to defaults";
    }
  }

  function renderFieldControl(field) {
    const wrap = el("div", "ls-field");
    const editable = roleAllows(field.required_role || "admin");

    const labelRow = el("label", "field-label");
    labelRow.setAttribute("for", "ops-rc-field-" + field.key);
    labelRow.appendChild(el("span", "", field.label || field.key));

    const metaWrap = el("span", "action-group");
    if (field.apply_mode === "restart_required") {
      metaWrap.appendChild(el("span", "badge badge-warn", "Restart required"));
    } else {
      metaWrap.appendChild(el("span", "badge badge-ok", "Live"));
    }
    if (field.sensitive) {
      metaWrap.appendChild(el("span", "badge badge-danger", "Sensitive"));
    }
    metaWrap.appendChild(el("span", "badge badge-muted", field.required_role));
    labelRow.appendChild(metaWrap);
    wrap.appendChild(labelRow);

    const curVal = opsState.draftValues[field.key];
    const inputId = "ops-rc-field-" + field.key;

    if (field.type === "bool") {
      const checkLabel = el("label", "inline-check");
      const cb = el("input", "");
      cb.id = inputId;
      cb.type = "checkbox";
      cb.checked = Boolean(curVal);
      cb.disabled = !editable;
      cb.addEventListener("change", function () {
        opsState.draftValues[field.key] = cb.checked;
      });
      checkLabel.appendChild(cb);
      checkLabel.appendChild(el("span", "", cb.checked ? "Enabled" : "Disabled"));
      cb.addEventListener("change", function () {
        checkLabel.lastChild.textContent = cb.checked ? "Enabled" : "Disabled";
      });
      wrap.appendChild(checkLabel);
    } else if (field.type === "integer" || field.type === "float") {
      const inp = el("input", "input mono");
      inp.id = inputId;
      inp.type = "number";
      inp.value = curVal !== undefined && curVal !== null ? String(curVal) : "";
      if (field.min !== undefined) inp.min = String(field.min);
      if (field.max !== undefined) inp.max = String(field.max);
      if (field.step !== undefined) {
        inp.step = String(field.step);
      } else if (field.type === "float") {
        inp.step = "any";
      }
      inp.disabled = !editable;
      inp.addEventListener("input", function () {
        const parsed =
          field.type === "integer"
            ? Number.parseInt(inp.value, 10)
            : Number.parseFloat(inp.value);
        opsState.draftValues[field.key] = Number.isNaN(parsed) ? inp.value : parsed;
      });
      wrap.appendChild(inp);
    } else if (field.type === "dropdown") {
      const sel = el("select", "input");
      sel.id = inputId;
      sel.disabled = !editable;
      (field.options || []).forEach(function (opt) {
        const o = el("option", "", opt.label || opt.value);
        o.value = opt.value;
        sel.appendChild(o);
      });
      sel.value = String(curVal || "");
      sel.addEventListener("change", function () {
        opsState.draftValues[field.key] = sel.value;
      });
      wrap.appendChild(sel);
    } else if (field.type === "list") {
      wrap.appendChild(renderListEditor(field, editable));
    } else {
      const inp = el("input", "input");
      inp.id = inputId;
      inp.type = field.sensitive ? "password" : "text";
      inp.value = String(curVal || "");
      if (field.min_len !== undefined) inp.minLength = Number(field.min_len);
      if (field.max_len !== undefined) inp.maxLength = Number(field.max_len);
      if (field.sensitive) {
        inp.placeholder = "Leave as [REDACTED] to keep stored secret";
      }
      inp.disabled = !editable;
      inp.addEventListener("input", function () {
        opsState.draftValues[field.key] = inp.value;
      });
      wrap.appendChild(inp);
    }

    const hintParts = [];
    if (field.description) hintParts.push(field.description);
    if (field.min !== undefined || field.max !== undefined) {
      hintParts.push(
        "Range: " +
          (field.min !== undefined ? field.min : "—") +
          " to " +
          (field.max !== undefined ? field.max : "—")
      );
    }
    if (field.pattern) hintParts.push("Rule: " + field.pattern);
    if (!field.sensitive) {
      hintParts.push("Default: " + JSON.stringify(field.default));
    } else {
      hintParts.push("Secret value is write-only and redacted in logs/history.");
    }
    wrap.appendChild(el("p", "field-hint", hintParts.join(" · ")));
    return wrap;
  }

  function renderListEditor(field, editable) {
    const container = el("div", "");
    const chipsHost = el("div", "action-group");

    function redrawChips() {
      const items = Array.isArray(opsState.draftValues[field.key])
        ? opsState.draftValues[field.key]
        : [];
      const nodes = items.map(function (item, idx) {
        const badge = el("span", "badge badge-muted");
        badge.appendChild(document.createTextNode(String(item) + " "));
        if (editable) {
          const rm = el("button", "btn btn-sm", "x");
          rm.type = "button";
          rm.setAttribute("aria-label", "Remove " + item);
          rm.addEventListener("click", function () {
            items.splice(idx, 1);
            opsState.draftValues[field.key] = items.slice();
            redrawChips();
          });
          badge.appendChild(rm);
        }
        return badge;
      });
      if (nodes.length === 0) {
        nodes.push(el("span", "muted", "Empty list"));
      }
      chipsHost.replaceChildren.apply(chipsHost, nodes);
    }
    redrawChips();
    container.appendChild(chipsHost);

    if (editable) {
      const addRow = el("div", "action-group");
      let addControl;
      if (Array.isArray(field.allowed_items) && field.allowed_items.length > 0) {
        addControl = el("select", "input");
        field.allowed_items.forEach(function (item) {
          const o = el("option", "", item);
          o.value = item;
          addControl.appendChild(o);
        });
      } else {
        addControl = el("input", "input");
        addControl.type = field.item_kind === "integer" ? "number" : "text";
        addControl.placeholder = "Add list item";
      }
      const addBtn = el("button", "btn btn-sm", "Add");
      addBtn.type = "button";
      addBtn.addEventListener("click", function () {
        const val = String(addControl.value || "").trim();
        if (!val) return;
        const items = Array.isArray(opsState.draftValues[field.key])
          ? opsState.draftValues[field.key].slice()
          : [];
        if (field.unique && items.indexOf(val) !== -1) {
          showOpsToast("Duplicate list item '" + val + "' is not allowed.", true);
          return;
        }
        items.push(val);
        opsState.draftValues[field.key] = items;
        if (addControl.tagName === "INPUT") addControl.value = "";
        redrawChips();
      });
      addRow.appendChild(addControl);
      addRow.appendChild(addBtn);
      container.appendChild(addRow);
    }
    return container;
  }

  async function submitResourceConfigPatch() {
    if (!opsState.currentConfig) return;
    const errBox = document.getElementById("ops-rc-errors");
    const reasonEl = document.getElementById("ops-rc-reason");
    const reason = reasonEl ? reasonEl.value.trim() : "";

    // Only submit fields the current user is allowed to edit so lower-privileged edits succeed cleanly.
    const valuesPayload = {};
    (opsState.currentConfig.schema.fields || []).forEach(function (field) {
      if (roleAllows(field.required_role || "admin")) {
        valuesPayload[field.key] = opsState.draftValues[field.key];
      }
    });

    const res = await opsFetch("/api/ops/resource-config/apply", {
      method: "POST",
      body: {
        resource: opsState.selectedResource,
        reason: reason,
        values: valuesPayload,
      },
    });
    if (!res.ok) {
      const msg = buildErrorText(res.data, "Failed to apply resource configuration.");
      if (errBox) {
        errBox.textContent = msg;
        errBox.classList.remove("hidden");
      }
      showOpsToast(msg, true);
      return;
    }
    if (errBox) {
      errBox.textContent = "";
      errBox.classList.add("hidden");
    }
    if (reasonEl) reasonEl.value = "";
    const out = res.data || {};
    const suffix = out.restart_required
      ? " Restart required for: " + (out.restart_required_keys || []).join(", ")
      : " Applied live.";
    showOpsToast("Saved revision " + out.revision + "." + suffix, false);
    await loadSelectedResourceConfig();
  }

  async function handleResetDefaultsClick() {
    if (!opsState.selectedResource) return;
    const btn = document.getElementById("ops-rc-reset-btn");
    if (!opsState.pendingResetConfirm) {
      opsState.pendingResetConfirm = true;
      if (btn) btn.textContent = "Confirm reset to defaults";
      showOpsToast("Click 'Confirm reset to defaults' again to reset all fields.", false);
      return;
    }
    opsState.pendingResetConfirm = false;
    const reasonEl = document.getElementById("ops-rc-reason");
    const res = await opsFetch("/api/ops/resource-config/reset", {
      method: "POST",
      body: {
        resource: opsState.selectedResource,
        reason: (reasonEl && reasonEl.value.trim()) || "Reset to defaults",
      },
    });
    if (!res.ok) {
      showOpsToast(buildErrorText(res.data, "Reset failed."), true);
      renderResourceConfigEditor();
      return;
    }
    showOpsToast("Resource configuration reset to defaults.", false);
    await loadSelectedResourceConfig();
  }

  async function rollbackConfigRevision(revision) {
    const res = await opsFetch("/api/ops/resource-config/rollback", {
      method: "POST",
      body: {
        resource: opsState.selectedResource,
        revision: Number(revision),
        reason: "Rollback to revision " + revision,
      },
    });
    if (!res.ok) {
      showOpsToast(buildErrorText(res.data, "Rollback failed."), true);
      return;
    }
    showOpsToast("Rolled back to revision " + revision + ".", false);
    await loadSelectedResourceConfig();
  }

  function renderResourceConfigHistory() {
    const tbody = document.getElementById("ops-rc-history-tbody");
    if (!tbody) return;
    if (!opsState.configHistory || opsState.configHistory.length === 0) {
      const tr = el("tr");
      const td = el("td", "muted", "No configuration changes recorded yet.");
      td.colSpan = 6;
      tr.appendChild(td);
      tbody.replaceChildren(tr);
      return;
    }
    const rows = opsState.configHistory.map(function (rec) {
      const tr = el("tr");
      tr.appendChild(el("td", "mono", "r" + rec.revision));
      tr.appendChild(el("td", "mono", formatUtcTimestamp(rec.changed_at_unix)));
      tr.appendChild(el("td", "", rec.actor + " (" + rec.actor_role + ")"));
      tr.appendChild(el("td", "", rec.reason || "—"));
      const diffText = (rec.diffs || [])
        .map(function (d) {
          return d.key + ": " + d.old + " -> " + d.new;
        })
        .join("; ");
      tr.appendChild(el("td", "mono", diffText || "—"));
      const actTd = el("td");
      if (roleAllows("admin")) {
        const rbBtn = el("button", "btn btn-sm", "Restore");
        rbBtn.type = "button";
        rbBtn.addEventListener("click", function () {
          rollbackConfigRevision(rec.revision);
        });
        actTd.appendChild(rbBtn);
      } else {
        actTd.appendChild(el("span", "muted", "—"));
      }
      tr.appendChild(actTd);
      return tr;
    });
    tbody.replaceChildren.apply(tbody, rows);
  }

  function buildErrorText(data, fallback) {
    if (!data) return fallback;
    if (Array.isArray(data.errors) && data.errors.length > 0) {
      return data.errors
        .map(function (e) {
          return e.field + ": " + e.message;
        })
        .join(" | ");
    }
    if (data.error) return String(data.error);
    return fallback;
  }

  // ---- F19 Reliable Webhook Delivery UI ----

  function buildWebhooksSection() {
    const section = el("section", "view ops-view-section hidden");
    section.id = "view-ops-webhooks";

    const kpiGrid = el("div", "kpi-grid");
    kpiGrid.id = "ops-wh-kpis";
    [
      { id: "ops-wh-kpi-active", label: "Active queue", sub: "ops-wh-kpi-cap" },
      { id: "ops-wh-kpi-delivered", label: "Delivered", sub: "ops-wh-kpi-hosts" },
      { id: "ops-wh-kpi-retrying", label: "Retrying", sub: "ops-wh-kpi-backoff" },
      { id: "ops-wh-kpi-dead", label: "Dead letter / Expired", sub: "ops-wh-kpi-ttl" },
    ].forEach(function (item) {
      const card = el("div", "kpi-card");
      card.appendChild(el("div", "kpi-label", item.label));
      const val = el("div", "kpi-value mono", "—");
      val.id = item.id;
      card.appendChild(val);
      const sub = el("div", "kpi-sub", "—");
      sub.id = item.sub;
      card.appendChild(sub);
      kpiGrid.appendChild(card);
    });
    section.appendChild(kpiGrid);

    const listCard = el("div", "card");
    const head = el("div", "card-head toolbar");
    const titleWrap = el("div");
    titleWrap.appendChild(el("h3", "", "Webhook delivery queue"));
    titleWrap.appendChild(
      el(
        "p",
        "muted",
        "Persistent SSRF-guarded outbound deliveries with bounded exponential backoff, manual retry, and redacted diagnostics."
      )
    );
    head.appendChild(titleWrap);

    const actions = el("div", "action-group");
    const statusSel = el("select", "input");
    statusSel.id = "ops-wh-status-filter";
    statusSel.setAttribute("aria-label", "Filter webhook status");
    [
      ["all", "All statuses"],
      ["pending", "Pending"],
      ["retrying", "Retrying"],
      ["in_flight", "In flight"],
      ["delivered", "Delivered"],
      ["dead_letter", "Dead letter"],
      ["expired", "Expired"],
      ["cancelled", "Cancelled"],
    ].forEach(function (pair) {
      const opt = el("option", "", pair[1]);
      opt.value = pair[0];
      statusSel.appendChild(opt);
    });
    statusSel.addEventListener("change", function () {
      opsState.webhookStatusFilter = statusSel.value;
      loadWebhookDeliveries();
    });
    actions.appendChild(statusSel);

    const refreshBtn = el("button", "btn", "Refresh");
    refreshBtn.type = "button";
    refreshBtn.addEventListener("click", function () {
      loadWebhookDeliveries();
    });
    actions.appendChild(refreshBtn);
    head.appendChild(actions);
    listCard.appendChild(head);

    const wrap = el("div", "table-wrap");
    const table = el("table");
    const thead = el("thead");
    const hr = el("tr");
    [
      "Delivery ID",
      "Resource",
      "Destination (Redacted)",
      "Status",
      "Attempts",
      "HTTP / Diagnostic",
      "Actions",
    ].forEach(function (h) {
      hr.appendChild(el("th", "", h));
    });
    thead.appendChild(hr);
    table.appendChild(thead);
    const tbody = el("tbody");
    tbody.id = "ops-wh-tbody";
    table.appendChild(tbody);
    wrap.appendChild(table);
    listCard.appendChild(wrap);
    section.appendChild(listCard);

    // Attempt history & redacted diagnostics inspector card
    const detailCard = el("div", "card panel-card hidden");
    detailCard.id = "ops-wh-detail-card";
    const detailHead = el("div", "card-head toolbar");
    const detailTitle = el("div");
    const detailHeading = el("h3", "", "Delivery diagnostics");
    detailHeading.id = "ops-wh-detail-title";
    detailTitle.appendChild(detailHeading);
    const detailSub = el("p", "muted", "");
    detailSub.id = "ops-wh-detail-sub";
    detailTitle.appendChild(detailSub);
    detailHead.appendChild(detailTitle);

    const closeBtn = el("button", "btn btn-sm", "Close");
    closeBtn.type = "button";
    closeBtn.addEventListener("click", function () {
      opsState.selectedDeliveryDetail = null;
      detailCard.classList.add("hidden");
    });
    detailHead.appendChild(closeBtn);
    detailCard.appendChild(detailHead);

    const headersBox = el("div", "info-list");
    headersBox.id = "ops-wh-detail-headers";
    detailCard.appendChild(headersBox);

    const attWrap = el("div", "table-wrap");
    const attTable = el("table");
    const attHead = el("thead");
    const ahr = el("tr");
    ["Attempt", "Time (UTC)", "Outcome", "HTTP", "Duration", "Redacted Diagnostic"].forEach(
      function (h) {
        ahr.appendChild(el("th", "", h));
      }
    );
    attHead.appendChild(ahr);
    attTable.appendChild(attHead);
    const attBody = el("tbody");
    attBody.id = "ops-wh-attempts-tbody";
    attTable.appendChild(attBody);
    attWrap.appendChild(attTable);
    detailCard.appendChild(attWrap);
    section.appendChild(detailCard);

    return section;
  }

  async function loadWebhookDeliveries() {
    await syncSessionRole();
    const tbody = document.getElementById("ops-wh-tbody");
    if (!roleAllows("admin")) {
      if (tbody) {
        const tr = el("tr");
        const td = el("td", "muted", "Admin role required to inspect webhook deliveries.");
        td.colSpan = 7;
        tr.appendChild(td);
        tbody.replaceChildren(tr);
      }
      return;
    }
    const statusParam =
      opsState.webhookStatusFilter && opsState.webhookStatusFilter !== "all"
        ? "&status=" + encodeURIComponent(opsState.webhookStatusFilter)
        : "";
    const res = await opsFetch("/api/ops/webhooks?limit=100" + statusParam);
    if (!res.ok || !res.data) {
      showOpsToast(buildErrorText(res.data, "Failed to load webhook queue."), true);
      return;
    }
    opsState.webhookStats = res.data.stats || null;
    opsState.webhookDeliveries = Array.isArray(res.data.deliveries)
      ? res.data.deliveries
      : [];
    renderWebhookStats();
    renderWebhookTable();
  }

  function renderWebhookStats() {
    const st = opsState.webhookStats;
    if (!st) return;
    const setTxt = function (id, txt) {
      const node = document.getElementById(id);
      if (node) node.textContent = String(txt);
    };
    setTxt("ops-wh-kpi-active", st.active_total);
    setTxt("ops-wh-kpi-cap", "Queue cap: " + st.max_pending_queue);
    setTxt("ops-wh-kpi-delivered", st.delivered);
    setTxt("ops-wh-kpi-hosts", "Allowed hosts: " + st.allowed_hosts_count);
    setTxt("ops-wh-kpi-retrying", st.retrying);
    setTxt(
      "ops-wh-kpi-backoff",
      "Backoff: " + st.initial_backoff_secs + "s - " + st.max_backoff_secs + "s"
    );
    setTxt("ops-wh-kpi-dead", String(st.dead_letter) + " / " + String(st.expired));
    setTxt("ops-wh-kpi-ttl", "Default TTL: " + st.default_ttl_secs + "s");
  }

  function webhookStatusBadgeClass(status) {
    if (status === "delivered") return "badge badge-ok";
    if (status === "pending" || status === "retrying" || status === "in_flight") {
      return "badge badge-warn";
    }
    if (status === "dead_letter" || status === "expired") return "badge badge-danger";
    return "badge badge-muted";
  }

  function renderWebhookTable() {
    const tbody = document.getElementById("ops-wh-tbody");
    if (!tbody) return;
    if (opsState.webhookDeliveries.length === 0) {
      const tr = el("tr");
      const td = el("td", "muted", "No webhook deliveries match this filter.");
      td.colSpan = 7;
      tr.appendChild(td);
      tbody.replaceChildren(tr);
      return;
    }
    const rows = opsState.webhookDeliveries.map(function (d) {
      const tr = el("tr");
      tr.appendChild(el("td", "mono", d.delivery_id));
      tr.appendChild(el("td", "", d.resource));
      tr.appendChild(el("td", "mono", d.method + " " + d.redacted_url));

      const stTd = el("td");
      stTd.appendChild(el("span", webhookStatusBadgeClass(d.status), d.status));
      tr.appendChild(stTd);

      tr.appendChild(el("td", "mono", String(d.attempts) + " / " + String(d.max_attempts)));
      const diagSummary =
        (d.last_http_status ? "HTTP " + d.last_http_status + " · " : "") +
        (d.last_error || "Queued");
      tr.appendChild(el("td", "muted", diagSummary));

      const actTd = el("td");
      const group = el("div", "action-group");
      const inspectBtn = el("button", "btn btn-sm", "Inspect");
      inspectBtn.type = "button";
      inspectBtn.addEventListener("click", function () {
        loadWebhookDetail(d.delivery_id);
      });
      group.appendChild(inspectBtn);

      if (
        d.status === "dead_letter" ||
        d.status === "expired" ||
        d.status === "retrying" ||
        d.status === "cancelled"
      ) {
        const retryBtn = el("button", "btn btn-sm btn-primary", "Retry");
        retryBtn.type = "button";
        retryBtn.addEventListener("click", function () {
          triggerWebhookRetry(d.delivery_id);
        });
        group.appendChild(retryBtn);
      }
      if (d.status === "pending" || d.status === "retrying") {
        const cancelBtn = el("button", "btn btn-sm btn-danger", "Cancel");
        cancelBtn.type = "button";
        cancelBtn.addEventListener("click", function () {
          triggerWebhookCancel(d.delivery_id);
        });
        group.appendChild(cancelBtn);
      }
      actTd.appendChild(group);
      tr.appendChild(actTd);
      return tr;
    });
    tbody.replaceChildren.apply(tbody, rows);
  }

  async function loadWebhookDetail(deliveryId) {
    const res = await opsFetch(
      "/api/ops/webhooks/detail?id=" + encodeURIComponent(deliveryId)
    );
    if (!res.ok || !res.data || !res.data.delivery) {
      showOpsToast(buildErrorText(res.data, "Failed to load delivery detail."), true);
      return;
    }
    opsState.selectedDeliveryDetail = res.data;
    const card = document.getElementById("ops-wh-detail-card");
    const title = document.getElementById("ops-wh-detail-title");
    const sub = document.getElementById("ops-wh-detail-sub");
    const hdrBox = document.getElementById("ops-wh-detail-headers");
    const attBody = document.getElementById("ops-wh-attempts-tbody");
    if (!card || !title || !sub || !hdrBox || !attBody) return;

    const d = res.data.delivery;
    title.textContent = "Delivery " + d.delivery_id;
    sub.textContent =
      d.method +
      " " +
      d.redacted_url +
      " · Created " +
      formatUtcTimestamp(d.created_at_unix) +
      " · Expires " +
      formatUtcTimestamp(d.expires_at_unix);

    const hdrRows = (d.headers || []).map(function (h) {
      const row = el("div", "info-row");
      row.appendChild(el("span", "muted", h.name));
      row.appendChild(el("span", "mono", h.value));
      return row;
    });
    if (hdrRows.length === 0) {
      hdrRows.push(el("p", "muted", "No custom headers attached."));
    }
    hdrBox.replaceChildren.apply(hdrBox, hdrRows);

    const attempts = Array.isArray(res.data.attempts) ? res.data.attempts : [];
    if (attempts.length === 0) {
      const tr = el("tr");
      const td = el("td", "muted", "No delivery attempts executed yet.");
      td.colSpan = 6;
      tr.appendChild(td);
      attBody.replaceChildren(tr);
    } else {
      const rows = attempts.map(function (a) {
        const tr = el("tr");
        tr.appendChild(el("td", "mono", "#" + a.attempt_no));
        tr.appendChild(el("td", "mono", formatUtcTimestamp(a.attempted_at_unix)));
        tr.appendChild(el("td", "", a.outcome));
        tr.appendChild(el("td", "mono", a.http_status ? String(a.http_status) : "—"));
        tr.appendChild(el("td", "mono", String(a.duration_ms) + " ms"));
        tr.appendChild(el("td", "muted", a.diagnostic || "—"));
        return tr;
      });
      attBody.replaceChildren.apply(attBody, rows);
    }
    card.classList.remove("hidden");
  }

  async function triggerWebhookRetry(deliveryId) {
    const res = await opsFetch("/api/ops/webhooks/retry", {
      method: "POST",
      body: { delivery_id: deliveryId },
    });
    if (!res.ok) {
      showOpsToast(buildErrorText(res.data, "Manual retry failed."), true);
      return;
    }
    showOpsToast("Scheduled manual retry for " + deliveryId + ".", false);
    await loadWebhookDeliveries();
  }

  async function triggerWebhookCancel(deliveryId) {
    const res = await opsFetch("/api/ops/webhooks/cancel", {
      method: "POST",
      body: { delivery_id: deliveryId },
    });
    if (!res.ok) {
      showOpsToast(buildErrorText(res.data, "Cancel failed."), true);
      return;
    }
    showOpsToast("Cancelled delivery " + deliveryId + ".", false);
    await loadWebhookDeliveries();
  }

  // ---- Live player positions and report history ----

  const overviewWindowMs = 180000;
  let overviewSamples = [];
  let overviewTimer = null;
  let overviewVisit = 0;
  let overviewPending = false;

  function playerMapPoints(players) {
    const valid = players.filter(p => p && Array.isArray(p.pos) && p.pos.length === 3 && p.pos.every(Number.isFinite));
    if (!valid.length) return [];
    const xs = valid.map(p => p.pos[0]);
    const ys = valid.map(p => p.pos[1]);
    const minX = Math.min(...xs), maxX = Math.max(...xs);
    const minY = Math.min(...ys), maxY = Math.max(...ys);
    const scale = Math.min(608 / Math.max(50, maxX - minX), 288 / Math.max(50, maxY - minY));
    return valid.map(p => ({
      player: p,
      x: 320 + (p.pos[0] - minX - (maxX - minX) / 2) * scale,
      y: 160 - (p.pos[1] - minY - (maxY - minY) / 2) * scale,
    }));
  }

  function appendTickSample(samples, time, report) {
    function milliseconds(value) {
      return Number.isFinite(value) && value >= 0 ? value / 1000 : null;
    }
    return samples.concat({ time, ema: milliseconds(report && report.tick_ema_us), p99: milliseconds(report && report.tick_p99_us) })
      .filter(s => s.time >= time - overviewWindowMs).slice(-61);
  }

  function tickSeries(samples, field, now) {
    const segments = [];
    let segment = [];
    for (const sample of samples) {
      if (sample.time < now - overviewWindowMs) continue;
      if (sample[field] === null) {
        if (segment.length) segments.push(segment);
        segment = [];
      } else {
        segment.push(sample);
      }
    }
    if (segment.length) segments.push(segment);
    return segments;
  }

  function svgNode(tag, attrs, value) {
    const node = document.createElementNS("http://www.w3.org/2000/svg", tag);
    for (const [key, val] of Object.entries(attrs)) node.setAttribute(key, String(val));
    if (value !== undefined) node.textContent = String(value);
    return node;
  }

  function overviewSvg(label, height) {
    return svgNode("svg", { viewBox: "0 0 640 " + height, width: "100%", role: "img", "aria-label": label });
  }

  function renderPlayerMap(players) {
    const host = document.getElementById("ops-player-map");
    const svg = overviewSvg("Player world coordinates, positive X right and positive Y up", 320);
    svg.appendChild(svgNode("rect", { x: 0, y: 0, width: 640, height: 320, fill: "none", stroke: "currentColor", "stroke-opacity": 0.3 }));
    for (let x = 80; x < 640; x += 80) svg.appendChild(svgNode("line", { x1: x, y1: 0, x2: x, y2: 320, stroke: "currentColor", "stroke-opacity": .12 }));
    for (let y = 80; y < 320; y += 80) svg.appendChild(svgNode("line", { x1: 0, y1: y, x2: 640, y2: y, stroke: "currentColor", "stroke-opacity": .12 }));
    const points = playerMapPoints(players);
    const rows = [];
    for (const point of points) {
      const p = point.player;
      const dot = svgNode("circle", { cx: point.x, cy: point.y, r: 5, fill: "#37a9d8", stroke: "currentColor" });
      dot.appendChild(svgNode("title", {}, "#" + p.id + " " + (p.nickname || "Player")));
      svg.appendChild(dot);
      const row = el("tr");
      row.appendChild(el("td", "", "#" + p.id + " " + (p.nickname || "Player")));
      for (const coordinate of p.pos) row.appendChild(el("td", "mono", coordinate.toFixed(2)));
      rows.push(row);
    }
    if (!points.length) svg.appendChild(svgNode("text", { x: 320, y: 160, "text-anchor": "middle", fill: "currentColor" }, "No reported player positions"));
    host.replaceChildren(svg);
    document.getElementById("ops-map-rows").replaceChildren(...rows);
    document.getElementById("ops-map-count").textContent = points.length + " of " + players.length + " player positions";
  }

  function renderTickHistory(now) {
    const host = document.getElementById("ops-tick-history");
    const svg = overviewSvg("Server average and p99 tick time in milliseconds over the last three minutes", 220);
    const values = overviewSamples.flatMap(s => [s.ema, s.p99]).filter(Number.isFinite);
    const max = Math.max(1, ...values);
    const x = t => 48 + Math.max(0, Math.min(1, (t - now + overviewWindowMs) / overviewWindowMs)) * 572;
    const y = ms => 190 - ms / max * 170;
    for (const fraction of [0, .5, 1]) {
      const lineY = y(max * fraction);
      svg.appendChild(svgNode("line", { x1: 48, x2: 620, y1: lineY, y2: lineY, stroke: "currentColor", "stroke-opacity": 0.2 }));
      svg.appendChild(svgNode("text", { x: 42, y: lineY + 4, "text-anchor": "end", fill: "currentColor", "font-size": 12 }, (max * fraction).toFixed(1)));
    }
    svg.appendChild(svgNode("text", { x: 48, y: 210, fill: "currentColor", "font-size": 12 }, "3 min ago"));
    svg.appendChild(svgNode("text", { x: 620, y: 210, "text-anchor": "end", fill: "currentColor", "font-size": 12 }, "Now"));
    for (const [field, color] of [["ema", "#37a9d8"], ["p99", "#eab65b"]]) {
      for (const segment of tickSeries(overviewSamples, field, now)) {
        svg.appendChild(svgNode("polyline", { points: segment.map(s => x(s.time) + "," + y(s[field])).join(" "), stroke: color, "stroke-width": 2, fill: "none" }));
        for (const s of segment) svg.appendChild(svgNode("circle", { cx: x(s.time), cy: y(s[field]), r: 2, fill: color }));
      }
    }
    if (!values.length) svg.appendChild(svgNode("text", { x: 320, y: 100, "text-anchor": "middle", fill: "currentColor" }, "Waiting for performance measurements"));
    host.replaceChildren(svg);
    const last = overviewSamples[overviewSamples.length - 1];
    const value = n => Number.isFinite(n) ? n.toFixed(2) + " ms" : "Unavailable";
    document.getElementById("ops-tick-summary").textContent = last ? "Average " + value(last.ema) + " · p99 " + value(last.p99) : "No samples";
  }

  function buildOverviewSection() {
    const section = el("section", "view ops-view-section hidden");
    section.id = "view-ops-live-overview";
    const map = el("div", "card panel-card");
    map.appendChild(el("h3", "", "Live player map"));
    map.appendChild(el("p", "muted", "Server coordinates, auto-scaled. All reported players share the same plot; instance boundaries and street geography are unavailable."));
    const count = el("p", "muted", "Waiting for positions");
    count.id = "ops-map-count";
    count.setAttribute("role", "status");
    map.appendChild(count);
    const mapHost = el("div");
    mapHost.id = "ops-player-map";
    map.appendChild(mapHost);
    const wrap = el("div", "table-wrap");
    const table = el("table");
    const header = el("thead");
    const columns = el("tr");
    for (const label of ["Player", "X", "Y", "Z"]) columns.appendChild(el("th", "", label));
    header.appendChild(columns);
    table.appendChild(header);
    const body = el("tbody");
    body.id = "ops-map-rows";
    table.appendChild(body);
    wrap.appendChild(table);
    map.appendChild(wrap);
    section.appendChild(map);
    const performance = el("div", "card panel-card");
    performance.appendChild(el("h3", "", "Server tick history"));
    performance.appendChild(el("p", "muted", "Average (blue) and p99 (amber), milliseconds. Refreshed every three seconds while this view is open."));
    const summary = el("p", "mono", "Waiting for performance data");
    summary.id = "ops-tick-summary";
    performance.appendChild(summary);
    const history = el("div");
    history.id = "ops-tick-history";
    performance.appendChild(history);
    section.appendChild(performance);
    return section;
  }

  function overviewVisible() {
    const shell = document.getElementById("app-shell");
    const view = document.getElementById("view-ops-live-overview");
    return opsState.activeOpsView === "live-overview" && shell && !shell.classList.contains("hidden") && view && !view.classList.contains("hidden");
  }

  function stopOverview() {
    window.clearTimeout(overviewTimer);
    overviewVisit++;
    overviewPending = false;
    overviewSamples = [];
    if (document.getElementById("ops-map-count")) {
      renderPlayerMap([]);
      renderTickHistory(Date.now());
    }
  }

  async function refreshOverview(visit) {
    if (visit !== overviewVisit) return;
    if (!overviewVisible()) { stopOverview(); return; }
    if (overviewPending) return;
    overviewPending = true;
    const results = await Promise.allSettled([opsFetch("/api/players"), opsFetch("/api/resmon")]);
    if (visit !== overviewVisit) return;
    overviewPending = false;
    if (!overviewVisible()) { stopOverview(); return; }
    function report(result) {
      return result.status === "fulfilled" && result.value.ok ? result.value.data : null;
    }
    const players = report(results[0]);
    renderPlayerMap(Array.isArray(players) ? players : []);
    if (!Array.isArray(players)) document.getElementById("ops-map-count").textContent = "Player positions unavailable";
    const now = Date.now();
    overviewSamples = appendTickSample(overviewSamples, now, report(results[1]));
    renderTickHistory(now);
    overviewTimer = window.setTimeout(() => refreshOverview(visit), 3000);
  }


  function mountOpsFeatures() {
    const nav = document.querySelector("#panel-nav nav.nav");
    const main = document.querySelector("main.main");
    if (!nav || !main) return;
    if (document.getElementById("ops-nav-resource-config")) return;

    // Hide ops views whenever user clicks a core sidebar button
    nav.addEventListener("click", function (ev) {
      const btn = ev.target && ev.target.closest ? ev.target.closest(".nav-btn") : null;
      if (btn && !btn.classList.contains("ops-nav-btn")) {
        hideAllOpsViews();
      }
    });

    const rcNavBtn = el("button", "nav-btn ops-nav-btn");
    rcNavBtn.id = "ops-nav-resource-config";
    rcNavBtn.type = "button";
    rcNavBtn.setAttribute("data-ops-view", "resource-config");
    rcNavBtn.appendChild(
      createSvgIcon("M4 6h16M4 12h16M4 18h16M9 4v4M15 10v4M11 16v4")
    );
    rcNavBtn.appendChild(el("span", "nav-label", "Resource config"));
    rcNavBtn.addEventListener("click", function () {
      openOpsView("resource-config");
    });
    nav.appendChild(rcNavBtn);

    const whNavBtn = el("button", "nav-btn ops-nav-btn");
    whNavBtn.id = "ops-nav-webhooks";
    whNavBtn.type = "button";
    whNavBtn.setAttribute("data-ops-view", "webhooks");
    whNavBtn.appendChild(
      createSvgIcon("M4 12h6l2-5 4 10 2-5h2M5 19h14")
    );
    whNavBtn.appendChild(el("span", "nav-label", "Webhooks"));
    whNavBtn.addEventListener("click", function () {
      openOpsView("webhooks");
    });
    nav.appendChild(whNavBtn);

    const overviewNav = el("button", "nav-btn ops-nav-btn");
    overviewNav.id = "ops-nav-live-overview";
    overviewNav.type = "button";
    overviewNav.setAttribute("data-ops-view", "live-overview");
    overviewNav.appendChild(createSvgIcon("M3 3h18v18H3zM7 16h3l3-6 3 3 2-4"));
    overviewNav.appendChild(el("span", "nav-label", "Live overview"));
    overviewNav.addEventListener("click", () => openOpsView("live-overview"));
    nav.appendChild(overviewNav);
    main.appendChild(buildOverviewSection());
    main.appendChild(buildResourceConfigSection());
    main.appendChild(buildWebhooksSection());
  }

  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", mountOpsFeatures);
  } else {
    mountOpsFeatures();
  }
})();
