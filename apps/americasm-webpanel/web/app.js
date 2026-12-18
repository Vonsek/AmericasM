"use strict";

// AmericasM Admin Control SPA controller.
// Strict CSP (default-src 'self'): zero inline scripts, zero dynamic code execution, safe DOM only.
// All dynamic DOM mutations use document.createElement, textContent, and replaceChildren.
(function () {
  const state = {
    authenticated: false,
    username: "",
    role: "viewer",
    capabilities: [],
    activeView: "dashboard",
    players: [],
    playerHistory: [],
    resources: [],
    bans: [],
    admins: [],
    schedule: null,
    supervisor: null,
    whitelistOnly: false,
    whitelistIds: [],
    switches: null,
    world: {
      active_preset: "custom",
      traffic_density: 100,
      ped_density: 100,
      pvp_friendly_fire: true,
      clock_frozen: false,
      hour: 12,
      minute: 0,
      weather: "CLEAR",
    },
    presetVerified: null,
    audit: [],
    resmon: null,
    resmonSort: "avg_us",
    logs: [],
    logsSinceSeq: 0,
    logsPaused: false,
    logsLevel: "ALL",
    logsTarget: "",
    logsHasMore: false,
    consoleHistory: [],
    consoleHistoryIdx: -1,
    pollTimer: null,
    enterAppShellDone: false,
    loadingScreen: null,
    pendingModal: null,
  };

  const PRESET_LABELS = {
    rp_starter: "RP Starter",
    freeroam: "Freeroam",
    blank_sandbox: "Blank Sandbox",
    custom: "Custom",
  };

  const OPTIONAL_ADDONS = [
    {
      name: "americasm-character-creator",
      title: "Character creation",
      desc: "New players choose their name, appearance and outfit.",
    },
    {
      name: "americasm-economy",
      title: "Server economy",
      desc: "Tracks cash, bank balances and transfers.",
    },
    {
      name: "americasm-permissions",
      title: "Permissions and roles",
      desc: "Sets what each staff group can do.",
    },
    {
      name: "americasm-shops",
      title: "Shops",
      desc: "Checks balances when players buy goods or change their look.",
    },
    {
      name: "americasm-vehicles",
      title: "Vehicles and locks",
      desc: "Lets players spawn vehicles, lock their own cars and remove them.",
    },
    {
      name: "americasm-voice-ui",
      title: "Voice indicators",
      desc: "Shows voice range, push-to-talk status and the current radio channel.",
    },
    {
      name: "americasm-chat",
      title: "Chat and commands",
      desc: "Adds chat channels, nearby roleplay messages and commands.",
    },
    {
      name: "americasm-lib",
      title: "Shared Lua library",
      desc: "Provides callbacks and formatting functions for other scripts.",
    },
    {
      name: "americasm-spawnmanager",
      title: "Spawn points",
      desc: "Chooses where players enter and return to Harbor City.",
    },
    {
      name: "americasm-inventory",
      title: "Inventory limits",
      desc: "Checks item transfers and drops against slot and weight limits.",
    },
    {
      name: "americasm-jobs-starter",
      title: "Jobs and shifts",
      desc: "Players can go on duty, complete routes and collect pay.",
    },
    {
      name: "americasm-garage",
      title: "Personal garages",
      desc: "Stores owned vehicles and checks plates before releasing them.",
    },
    {
      name: "americasm-death-respawn",
      title: "Medical response",
      desc: "Gives medics and staff time to revive a downed player.",
    },
    {
      name: "americasm-admin-menu",
      title: "Staff menu",
      desc: "Shows moderation tools according to each staff member’s permissions.",
    },
    {
      name: "americasm-resmon",
      title: "Resource monitor",
      desc: "Use /resmon to see script timings and network activity.",
    },
    {
      name: "americasm-queue",
      title: "Join queue",
      desc: "Sets join priority for owners, admins, VIPs and other players.",
    },
  ];

  const SWITCH_DEFS = [
    {
      key: "disable_wanted",
      title: "Disable wanted levels",
      desc: "Turns off wanted stars and police dispatch.",
    },
    {
      key: "server_controls_time_weather",
      title: "Sync time and weather",
      desc: "Players share the server’s clock and weather.",
    },
    {
      key: "server_controls_population",
      title: "Server population",
      desc: "The server sets traffic and pedestrian density.",
    },
    {
      key: "disable_sp_economy",
      title: "Server economy",
      desc: "The server tracks item ownership and cash balances.",
    },
    {
      key: "server_controls_respawn",
      title: "Server respawn points",
      desc: "Uses spawn points from americasm-spawnmanager when players return.",
    },
    {
      key: "disable_sp_criminal_profile",
      title: "Keep story progress separate",
      desc: "Leaves the story profile and unlocks out of multiplayer.",
    },
    {
      key: "disable_sp_story_hud",
      title: "Hide story prompts",
      desc: "Hides mission prompts, story subtitles and banners.",
    },
  ];

  function byId(id) {
    return document.getElementById(id);
  }

  function showToast(message, isError) {
    const el = byId("toast");
    el.textContent = String(message);
    el.className = "toast " + (isError ? "err" : "ok");
    window.clearTimeout(el._hideTimer);
    // Errors stay up longer: they usually need reading, not just noticing.
    el._hideTimer = window.setTimeout(function () {
      el.classList.add("hidden");
    }, isError ? 7000 : 3500);
  }

  // The live views re-render every poll. Rebuilding a table under a keyboard user would drop
  // their focus, so controls carry a stable data-focus-key and focus moves to the new copy.
  function replaceKeepingFocus(container, nodes) {
    // The same cells stack on phones. Reuse the column names so table and list stay in sync.
    if (container.tagName === "TBODY") {
      const labels = Array.from(container.closest("table").tHead.rows[0].cells, cell => cell.textContent.trim());
      for (const row of nodes) {
        for (const cell of row.cells) cell.dataset.label = labels[cell.cellIndex];
      }
    }
    const active = document.activeElement;
    const key = active && container.contains(active) && active.dataset ? active.dataset.focusKey : "";
    container.replaceChildren.apply(container, nodes);
    if (key) {
      const match = Array.prototype.find.call(container.querySelectorAll("[data-focus-key]"), function (el) {
        return el.dataset.focusKey === key;
      });
      if (match) {
        match.focus();
      }
    }
  }

  // Skips a re-render when nothing the user can see has changed since the last one.
  const lastRenderSig = {};
  function unchangedSince(slot, value) {
    const sig = JSON.stringify(value);
    if (lastRenderSig[slot] === sig) {
      return true;
    }
    lastRenderSig[slot] = sig;
    return false;
  }

  // Long identities keep their start and end, which is what people compare.
  function shortIdentity(id) {
    const s = String(id || "");
    return s.length > 24 ? s.slice(0, 12) + "…" + s.slice(-8) : s;
  }

  function makeIdBadge(id, variant) {
    const badge = makeBadge(shortIdentity(id), variant + " badge-id");
    badge.title = String(id);
    return badge;
  }

  function formatUptime(secs) {
    const total = Math.max(0, Math.floor(Number(secs) || 0));
    const h = Math.floor(total / 3600);
    const m = Math.floor((total % 3600) / 60);
    const s = total % 60;
    if (h > 0) {
      return h + "h " + m + "m " + s + "s";
    }
    return m + "m " + s + "s";
  }

  function formatTimestamp(unixSecs) {
    const n = Number(unixSecs) || 0;
    if (n <= 0) {
      return "—";
    }
    try {
      return new Date(n * 1000).toISOString().replace("T", " ").slice(0, 19);
    } catch (_) {
      return String(n);
    }
  }

  function formatBytes(bytes) {
    const n = Number(bytes);
    if (!Number.isFinite(n) || n <= 0) {
      return null;
    }
    if (n >= 1048576) {
      return (n / 1048576).toFixed(2) + " MiB";
    }
    return Math.round(n / 1024) + " KiB";
  }

  function makeBadge(text, variant) {
    const span = document.createElement("span");
    span.className = "badge " + variant;
    span.textContent = String(text);
    return span;
  }

  function makeSwitchButton(checked, label, onToggle) {
    const toggle = document.createElement("button");
    toggle.type = "button";
    toggle.className = "toggle-btn";
    toggle.setAttribute("role", "switch");
    toggle.setAttribute("aria-checked", checked ? "true" : "false");
    toggle.setAttribute("aria-label", label);
    const knob = document.createElement("span");
    knob.className = "toggle-knob";
    toggle.appendChild(knob);
    toggle.addEventListener("click", function () {
      onToggle(toggle);
    });
    return toggle;
  }

  const roles = ["viewer", "moderator", "admin", "superadmin"];
  const roleCapabilities = {
    viewer: ["status.read"],
    moderator: ["status.read", "moderation.act"],
    admin: [
      "status.read",
      "moderation.act",
      "resources.manage",
      "world.manage",
      "access.manage",
      "logs.read",
      "supervision.manage",
      "backup.create",
    ],
    superadmin: [
      "status.read",
      "moderation.act",
      "resources.manage",
      "world.manage",
      "access.manage",
      "logs.read",
      "supervision.manage",
      "backup.create",
      "console.execute",
      "admins.manage",
    ],
  };
  const viewCapabilities = {
    dashboard: "status.read",
    players: "status.read",
    resources: "status.read",
    resmon: "status.read",
    bans: "moderation.act",
    presets: "world.manage",
    whitelist: "access.manage",
    console: "logs.read",
    switches: "world.manage",
    schedule: "supervision.manage",
    audit: "logs.read",
    admins: "admins.manage",
  };

  function hasCapability(cap) {
    return state.authenticated && Array.isArray(state.capabilities) && state.capabilities.includes(cap);
  }

  function can(role) {
    return state.authenticated && roles.indexOf(state.role) >= roles.indexOf(role);
  }

  function reportFailure(error) {
    if (error.message !== "unauthorized" && state.authenticated) {
      showToast(error.message || "Panel request failed.", true);
    }
  }

  async function apiFetch(path, options) {
    const opts = Object.assign({ credentials: "same-origin", cache: "no-store" }, options || {});
    let resp;
    try {
      resp = await fetch(path, opts);
    } catch (error) {
      if (path === "/api/login") {
        throw error;
      }
      return { status: 0, ok: false, data: { error: "Panel connection lost. Refresh to retry." } };
    }
    let data = null;
    try {
      data = await resp.json();
    } catch (_) {
      data = null;
    }
    if (resp.status === 401 && path !== "/api/login") {
      enterLoginScreen("Your session expired. Sign in again.");
      return { status: 401, ok: false, data: null };
    }
    return { status: resp.status, ok: resp.ok, data: data };
  }

  function enterLoginScreen(errMsg) {
    if (state.authenticated) {
      // Discard the DOM, cached audit, token fields and any pending callbacks before
      // letting another account use this browser.
      byId("app-shell").classList.add("hidden");
      byId("action-modal").classList.add("hidden");
      window.location.reload();
      return;
    }
    state.authenticated = false;
    if (state.pollTimer) {
      window.clearInterval(state.pollTimer);
      state.pollTimer = null;
    }
    byId("app-shell").classList.add("hidden");
    byId("login-screen").classList.remove("hidden");
    const errEl = byId("login-error");
    if (errMsg) {
      errEl.textContent = String(errMsg);
      errEl.classList.remove("hidden");
    } else {
      errEl.textContent = "";
      errEl.classList.add("hidden");
    }
  }

  function enterAppShell(sessionInfo) {
    if (!sessionInfo || sessionInfo.authenticated !== true || !sessionInfo.username ||
        !roles.includes(sessionInfo.role)) {
      enterLoginScreen("Could not verify the account. Sign in again.");
      return;
    }
    state.authenticated = true;
    state.username = sessionInfo.username;
    state.role = sessionInfo.role;
    state.capabilities = Array.isArray(sessionInfo.capabilities)
      ? sessionInfo.capabilities.filter(function (c) { return typeof c === "string"; })
      : (roleCapabilities[state.role] || []).slice();
    byId("login-screen").classList.add("hidden");
    byId("app-shell").classList.remove("hidden");
    if (sessionInfo && sessionInfo.api_url) {
      byId("info-api-url").textContent = String(sessionInfo.api_url);
    }
    const roleBadge = byId("session-role-badge");
    if (roleBadge) {
      roleBadge.textContent = state.username + " · " + state.role;
      roleBadge.className =
        "badge sec-badge " +
        (state.role === "superadmin"
          ? "badge-ok"
          : state.role === "admin"
            ? "badge-info"
            : state.role === "moderator"
              ? "badge-warn"
              : "badge-muted");
    }
    document.querySelectorAll(".nav-btn").forEach(function (btn) {
      const requiredCap = viewCapabilities[btn.dataset.view] || "status.read";
      btn.classList.toggle("hidden", !hasCapability(requiredCap));
      if (btn.dataset.view === "console" && !hasCapability("console.execute")) {
        btn.querySelector(".nav-label").textContent = "Live logs";
      }
    });
    byId("announce-form").closest(".card").classList.toggle("hidden", !hasCapability("moderation.act"));
    byId("loading-screen-card").classList.toggle("hidden", !hasCapability("world.manage"));
    byId("console-form").closest(".card").classList.toggle("hidden", !hasCapability("console.execute"));
    byId("bot-controls-card").classList.toggle("hidden", !hasCapability("console.execute"));
    const backupCard = byId("backup-card");
    if (backupCard) {
      backupCard.classList.toggle("hidden", !hasCapability("backup.create"));
    }
    refreshAll();
    if (hasCapability("world.manage")) {
      loadLoadingScreen();
    }
    if (!state.pollTimer) {
      state.pollTimer = window.setInterval(refreshLive, 2500);
    }
  }

  function switchView(viewName) {
    if (!hasCapability(viewCapabilities[viewName] || "status.read")) {
      return;
    }
    state.activeView = viewName;
    if (byId("panel-nav").classList.contains("open")) setNavigation(false);
    const views = [
      "dashboard",
      "presets",
      "players",
      "resources",
      "resmon",
      "bans",
      "whitelist",
      "console",
      "schedule",
      "switches",
      "admins",
      "audit",
    ];
    for (const v of views) {
      const el = byId("view-" + v);
      if (el) {
        if (v === viewName) {
          el.classList.remove("hidden");
        } else {
          el.classList.add("hidden");
        }
      }
    }
    document.querySelectorAll(".nav-btn").forEach(function (btn) {
      if (btn.dataset.view === viewName) {
        btn.classList.add("active");
        btn.setAttribute("aria-current", "page");
        // Keep the current section visible on short screens.
        btn.scrollIntoView({ block: "nearest", inline: "nearest" });
      } else {
        btn.classList.remove("active");
        btn.removeAttribute("aria-current");
      }
    });
    if (viewName === "presets") {
      loadWorld();
      loadSwitches();
      renderAddonsMatrix();
    } else if (viewName === "players") {
      loadPlayerHistory();
    } else if (viewName === "resmon") {
      loadResmon();
    } else if (viewName === "bans") {
      loadBans();
    } else if (viewName === "whitelist") {
      loadWhitelist();
    } else if (viewName === "schedule") {
      loadSchedule();
      loadSupervisor();
    } else if (viewName === "admins") {
      loadAdmins();
    } else if (viewName === "switches") {
      loadSwitches();
    } else if (viewName === "audit") {
      loadAudit();
      loadMasterlist();
    } else if (viewName === "console") {
      loadLogs();
      if (can("superadmin")) byId("console-input").focus();
    }
  }

  function renderAccessMode(whitelisted, count) {
    const pill = byId("nav-whitelist-pill");
    pill.textContent = whitelisted ? (Number.isInteger(count) ? "WL · " + count : "Private") : "Public";
    const badge = byId("access-mode-badge");
    badge.textContent = whitelisted ? "Whitelisted" : "Public";
    badge.className = "badge " + (whitelisted ? "badge-warn" : "badge-ok");
  }

  // #290: a banner on every page while this server runs behind the latest stable release; a
  // quiet note when the check is off or failed before it ever succeeded.
  function renderUpdate(update) {
    const box = byId("update-banner");
    if (!box) {
      return;
    }
    box.textContent = "";
    box.className = "update-banner hidden";
    if (!update) {
      return;
    }
    if (update.behind && update.latest) {
      box.className = "update-banner";
      box.appendChild(document.createTextNode(
        "AmericasM " + String(update.latest) + " is out; this server runs " + String(update.running) + ". "));
      const url = String(update.url || "");
      if (url.indexOf("https://github.com/") === 0) {
        const link = document.createElement("a");
        link.href = url;
        link.target = "_blank";
        link.rel = "noopener noreferrer";
        link.textContent = "See the release";
        box.appendChild(link);
      }
      return;
    }
    if (update.disabled || (update.last_error && !update.latest)) {
      box.className = "update-banner quiet";
      box.textContent = update.disabled
        ? "Update check is off (update_check = false)."
        : "Could not check for a newer AmericasM release: " + String(update.last_error);
    }
  }

  function renderStatus(status) {
    if (!status) {
      return;
    }
    renderUpdate(status.update);
    byId("server-name").textContent = String(status.name || "AmericasM Dedicated Server");
    const versionBadge = byId("version-badge");
    if (versionBadge) {
      versionBadge.textContent = status.version ? "v" + String(status.version) : "—";
    }
    if (typeof status.whitelist_only === "boolean") {
      renderAccessMode(status.whitelist_only, status.whitelist_count);
    }
    const rawProfile = String(status.profile || "").toLowerCase();
    const isStandardTier = rawProfile === "standard" || rawProfile.endsWith("-s");
    const profile = isStandardTier ? "Standard" : rawProfile === "high" ? "High" : "";
    const maxPlayers = Number(status.max_players);
    const slots = Number.isInteger(maxPlayers) && maxPlayers > 0
      ? maxPlayers + (maxPlayers === 1 ? " slot" : " slots") : "";
    const profileLabel = [profile, slots].filter(Boolean).join(" · ") || "—";
    const profileClass = "badge " + (!profile ? "badge-muted" : isStandardTier ? "badge-s" : "badge-x");
    const profileBadge = byId("profile-badge");
    profileBadge.textContent = profileLabel;
    profileBadge.className = profileClass;
    const swBadge = byId("switches-profile-badge");
    if (swBadge) {
      swBadge.textContent = profileLabel;
      swBadge.className = profileClass;
    }

    const players = Number(status.players) || 0;
    const bots = Number(status.bots) || 0;
    const bans = Number(status.active_bans) || 0;

    byId("kpi-players").textContent = slots ? players + " / " + maxPlayers : String(players);
    byId("kpi-players-bar").style.width = slots ? Math.min(100, Math.round((players / maxPlayers) * 100)) + "%" : "0%";
    byId("kpi-bots").textContent = bots + " AI bots · " + bans + " active bans";
    byId("nav-players-count").textContent = String(players);
    byId("nav-bans-count").textContent = String(bans);

    const hz = status.tick_rate_hz;
    byId("kpi-tick-hz").textContent = Number.isFinite(hz) ? hz + " Hz" : "—";
    byId("kpi-tick-count").textContent = "Server tick #" + String(Number(status.server_tick) || 0);

    const resCount = Number(status.running_resources) || 0;
    byId("kpi-resources").textContent = String(resCount);
    byId("nav-resources-count").textContent = String(resCount);

    byId("kpi-uptime").textContent = formatUptime(status.uptime_secs);

    const capNodes = (Array.isArray(status.capacity) ? status.capacity : []).map(function (c) {
      const used = Number(c.used) || 0;
      const cap = Math.max(1, Number(c.cap) || 1);
      const span = document.createElement("div");
      span.className = used * 100 >= cap * 80 ? "badge badge-warn" : "badge badge-ok";
      span.textContent = String(c.name) + " " + used + "/" + cap;
      return span;
    });
    byId("kpi-capacity").replaceChildren.apply(byId("kpi-capacity"), capNodes);
  }

  function renderWorldControls() {
    const w = state.world;
    const presetKey = String(w.active_preset || "custom");
    const presetLabel = PRESET_LABELS[presetKey] || "Custom";

    byId("nav-preset-pill").textContent = presetLabel;
    byId("active-preset-badge").textContent = "Preset: " + presetLabel;

    document.querySelectorAll(".preset-card").forEach(function (card) {
      if (card.dataset.presetCard === presetKey) {
        card.classList.add("active");
      } else {
        card.classList.remove("active");
      }
    });

    const verifyBadge = byId("preset-verify-badge");
    if (state.presetVerified === true) {
      verifyBadge.textContent = "Verified · " + presetLabel;
      verifyBadge.className = "badge badge-ok";
    } else if (state.presetVerified === false) {
      verifyBadge.textContent = "Partial · " + presetLabel;
      verifyBadge.className = "badge badge-warn";
    } else {
      verifyBadge.textContent = "Active: " + presetLabel;
      verifyBadge.className = "badge badge-info";
    }

    byId("slider-traffic").value = String(Number(w.traffic_density) || 0);
    byId("val-traffic").textContent = String(Number(w.traffic_density) || 0) + "%";
    byId("slider-peds").value = String(Number(w.ped_density) || 0);
    byId("val-peds").textContent = String(Number(w.ped_density) || 0) + "%";
    byId("chk-clock-freeze").checked = Boolean(w.clock_frozen);
    byId("world-hour").value = String(Number(w.hour) || 0);
    byId("world-minute").value = String(Number(w.minute) || 0);
    byId("world-weather").value = String(w.weather || "CLEAR");
    byId("toggle-pvp").setAttribute("aria-checked", w.pvp_friendly_fire ? "true" : "false");

    if (state.switches) {
      const policeOn = !Boolean(state.switches.disable_wanted);
      const storyPurgeOn = Boolean(state.switches.disable_sp_criminal_profile) || Boolean(state.switches.disable_sp_story_hud);
      const econOn = Boolean(state.switches.disable_sp_economy);
      byId("toggle-police").setAttribute("aria-checked", policeOn ? "true" : "false");
      byId("toggle-story-purge").setAttribute("aria-checked", storyPurgeOn ? "true" : "false");
      byId("toggle-econ-override").setAttribute("aria-checked", econOn ? "true" : "false");
    }
  }

  function renderAddonsMatrix() {
    const grid = byId("addons-grid");
    const statusMap = new Map();
    for (const r of state.resources) {
      statusMap.set(r.name, r.state === "running");
    }

    if (unchangedSince("addons", Array.from(statusMap.entries()))) {
      return;
    }

    let activeCount = 0;
    const cards = [];
    for (const addon of OPTIONAL_ADDONS) {
      const running = statusMap.get(addon.name) === true;
      if (running) {
        activeCount += 1;
      }

      const card = document.createElement("div");
      card.className = "switch-card";

      const meta = document.createElement("div");
      meta.className = "switch-meta";
      const title = document.createElement("div");
      title.className = "switch-title";
      title.textContent = addon.title;
      const keySpan = document.createElement("div");
      keySpan.className = "switch-key";
      keySpan.textContent = addon.name + " · " + (running ? "ON" : "OFF");
      const desc = document.createElement("div");
      desc.className = "switch-desc";
      desc.textContent = addon.desc;
      meta.appendChild(title);
      meta.appendChild(keySpan);
      meta.appendChild(desc);

      const toggle = makeSwitchButton(running, addon.title, function (btn) {
        resourceAction(addon.name, running ? "stop" : "start", btn);
      });
      toggle.dataset.focusKey = "addon:" + addon.name;

      card.appendChild(meta);
      card.appendChild(toggle);
      cards.push(card);
    }

    byId("addons-summary").textContent = activeCount + " / " + OPTIONAL_ADDONS.length + " active";
    byId("addons-summary").className = "badge " + (activeCount === 0 ? "badge-muted" : "badge-ok");
    replaceKeepingFocus(grid, cards);
  }

  async function loadWorld() {
    try {
      const res = await apiFetch("/api/world");
      if (res.ok && res.data && typeof res.data === "object") {
        state.world = Object.assign({}, state.world, res.data);
        renderWorldControls();
      }
    } catch (error) {
      reportFailure(error);
    }
  }

  async function applyWorldControls() {
    const payload = {
      traffic_density: Number(byId("slider-traffic").value) || 0,
      ped_density: Number(byId("slider-peds").value) || 0,
      pvp_friendly_fire: byId("toggle-pvp").getAttribute("aria-checked") === "true",
      clock_frozen: Boolean(byId("chk-clock-freeze").checked),
      hour: Math.max(0, Math.min(23, Number(byId("world-hour").value) || 0)),
      minute: Math.max(0, Math.min(59, Number(byId("world-minute").value) || 0)),
      weather: String(byId("world-weather").value || "CLEAR"),
    };
    try {
      const res = await apiFetch("/api/world", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(payload),
      });
      if (res.ok && res.data) {
        state.world = Object.assign({}, state.world, res.data);
        state.presetVerified = null;
        renderWorldControls();
        if (res.data.partial || res.data.upstream_supported === false || res.data.warning) {
          const unsupported = Array.isArray(res.data.unsupported_fields) && res.data.unsupported_fields.length > 0
            ? " Unsupported: " + res.data.unsupported_fields.join(", ") + "."
            : "";
          showToast(
            String(res.data.warning || "World controls applied partially.") + unsupported,
            true
          );
        } else {
          showToast("World controls applied.", false);
        }
        loadSwitches();
        loadAudit();
      } else {
        showToast("World update failed: " + String((res.data && res.data.error) || res.status), true);
      }
    } catch (e) {
      if (e.message !== "unauthorized") {
        showToast("World update error: " + e.message, true);
      }
    }
  }

  async function applyPreset(presetName, btn) {
    const startup = btn.dataset.startup === "true";
    const origText = btn.textContent;
    const buttons = document.querySelectorAll(".preset-apply-btn");
    buttons.forEach(function (button) { button.disabled = true; });
    btn.textContent = startup ? "Saving..." : "Applying...";
    try {
      const res = await apiFetch("/api/preset", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(startup ? { starter: presetName } : { preset: presetName }),
      });
      if (startup) {
        const saved = res.ok && res.data && res.data.restart_required === true;
        const message = saved
          ? PRESET_LABELS[presetName] + " saved for next start. Running resources are unchanged."
          : "Startup list not confirmed. " + String((res.data && res.data.error) || "Check the server version and server.toml.");
        byId("startup-result").textContent = message;
        showToast(message, !saved);
        return;
      }
      if (res.ok && res.data) {
        if (res.data.world) {
          state.world = Object.assign({}, state.world, res.data.world);
        }
        state.presetVerified = Boolean(res.data.verified);
        renderWorldControls();
        const startedCount = Array.isArray(res.data.resources_started) ? res.data.resources_started.length : 0;
        const stoppedCount = Array.isArray(res.data.resources_stopped) ? res.data.resources_stopped.length : 0;
        showToast(
          "Preset " + (PRESET_LABELS[presetName] || presetName) + " applied (" + startedCount + " started, " + stoppedCount + " stopped).",
          false
        );
        await refreshAll();
      } else {
        showToast("Preset failed: " + String((res.data && res.data.error) || res.status), true);
      }
    } catch (e) {
      if (e.message !== "unauthorized") {
        showToast("Preset error: " + e.message, true);
      }
    } finally {
      buttons.forEach(function (button) { button.disabled = false; });
      btn.textContent = origText;
    }
  }

  function renderPlayers() {
    const tbody = byId("players-tbody");
    const q = (byId("player-search").value || "").trim().toLowerCase();
    const filtered = state.players.filter(function (p) {
      if (!q) {
        return true;
      }
      const hay = [
        String(p.id || ""),
        String(p.nickname || ""),
        String(p.identity_id || ""),
      ]
        .join(" ")
        .toLowerCase();
      return hay.includes(q);
    });

    if (unchangedSince("players", [q, filtered])) {
      return;
    }

    if (filtered.length === 0) {
      const tr = document.createElement("tr");
      const td = document.createElement("td");
      td.colSpan = 6;
      td.className = "empty";
      td.textContent = state.players.length === 0
        ? "No connected players online."
        : "No players match the current filter.";
      tr.appendChild(td);
      tbody.replaceChildren(tr);
      return;
    }

    const rows = [];
    for (const p of filtered) {
      const tr = document.createElement("tr");

      const tdId = document.createElement("td");
      tdId.className = "mono";
      tdId.textContent = "#" + String(p.id);
      tr.appendChild(tdId);

      const tdName = document.createElement("td");
      tdName.textContent = String(p.nickname || "Player");
      tr.appendChild(tdName);

      const tdCta = document.createElement("td");
      const ctaId = String(p.identity_id || "unverified");
      tdCta.appendChild(makeIdBadge(ctaId, ctaId.startsWith("cta:") ? "badge-ok" : "badge-muted"));
      tr.appendChild(tdCta);

      const tdPing = document.createElement("td");
      const pingMs = Number(p.rtt_ms != null ? p.rtt_ms : p.ping) || 0;
      const pingVariant = pingMs <= 60 ? "badge-ok" : pingMs <= 140 ? "badge-warn" : "badge-danger";
      tdPing.appendChild(makeBadge(pingMs + " ms", pingVariant + " badge-value"));
      tr.appendChild(tdPing);

      const tdRp = document.createElement("td");
      const hasExplicit = typeof p.rp_locked === "boolean";
      const isLocked = hasExplicit
        ? p.rp_locked
        : Boolean(p.ped_model && p.ped_model !== "0x0000000000000000" && ctaId.startsWith("cta:"));
      tdRp.appendChild(makeBadge(isLocked ? "RP Locked" : "Unlocked", isLocked ? "badge-info" : "badge-warn"));
      tr.appendChild(tdRp);

      const tdAct = document.createElement("td");
      const grp = document.createElement("div");
      grp.className = "action-group";

      const rowKey = "player:" + String(p.id) + ":";

      const moneyBtn = document.createElement("button");
      moneyBtn.type = "button";
      moneyBtn.className = "btn btn-sm";
      moneyBtn.textContent = "Give money";
      moneyBtn.dataset.focusKey = rowKey + "money";
      moneyBtn.addEventListener("click", function () {
        openActionModal("givecash", p);
      });

      const freezeBtn = document.createElement("button");
      freezeBtn.type = "button";
      freezeBtn.className = "btn btn-sm";
      freezeBtn.textContent = "Freeze";
      freezeBtn.dataset.focusKey = rowKey + "freeze";
      freezeBtn.addEventListener("click", async function () {
        freezeBtn.disabled = true;
        const ok = await runConsoleCommand("freeze " + String(Number(p.id)));
        freezeBtn.disabled = false;
        showToast(
          ok
            ? "Freeze toggled for #" + String(p.id) + "."
            : "Couldn't toggle freeze for #" + String(p.id) + ". Check the console for details.",
          !ok
        );
      });

      const bucketBtn = document.createElement("button");
      bucketBtn.type = "button";
      bucketBtn.className = "btn btn-sm";
      bucketBtn.textContent = "Bucket";
      bucketBtn.dataset.focusKey = rowKey + "bucket";
      bucketBtn.addEventListener("click", function () {
        openActionModal("bucket", p);
      });

      const warnBtn = document.createElement("button");
      warnBtn.type = "button";
      warnBtn.className = "btn btn-sm";
      warnBtn.textContent = "Warn";
      warnBtn.dataset.focusKey = rowKey + "warn";
      warnBtn.addEventListener("click", function () {
        openActionModal("warn", p);
      });

      const kickBtn = document.createElement("button");
      kickBtn.type = "button";
      kickBtn.className = "btn btn-warn btn-sm";
      kickBtn.textContent = "Kick";
      kickBtn.dataset.focusKey = rowKey + "kick";
      kickBtn.addEventListener("click", function () {
        openActionModal("kick", p);
      });

      const banBtn = document.createElement("button");
      banBtn.type = "button";
      banBtn.className = "btn btn-danger btn-sm";
      banBtn.textContent = "Ban";
      banBtn.dataset.focusKey = rowKey + "ban";
      banBtn.addEventListener("click", function () {
        openActionModal("ban", p);
      });

      if (hasCapability("console.execute")) {
        grp.append(moneyBtn, freezeBtn, bucketBtn);
      }
      if (hasCapability("moderation.act")) {
        grp.append(warnBtn, kickBtn, banBtn);
        tdAct.appendChild(grp);
      } else {
        tdAct.textContent = "Read only";
      }
      tr.appendChild(tdAct);

      rows.push(tr);
    }
    replaceKeepingFocus(tbody, rows);
  }

  function normalizeResources(payload) {
    if (!payload) {
      return [];
    }
    if (Array.isArray(payload.resources)) {
      return payload.resources.map(function (r) {
        return {
          name: String(r.name || ""),
          state: String(r.state || "running"),
          tick_us: r.tick_us != null ? Number(r.tick_us) : null,
          memory_bytes: r.memory_bytes != null ? Number(r.memory_bytes) : null,
        };
      });
    }
    const runningSet = new Set(Array.isArray(payload.running) ? payload.running : []);
    const allNames = new Set(runningSet);
    if (Array.isArray(payload.discovered)) {
      for (const name of payload.discovered) {
        allNames.add(String(name));
      }
    }
    const list = [];
    allNames.forEach(function (name) {
      list.push({
        name: name,
        state: runningSet.has(name) ? "running" : "stopped",
        tick_us: null,
        memory_bytes: null,
      });
    });
    list.sort(function (a, b) {
      return a.name.localeCompare(b.name);
    });
    return list;
  }

  function renderResources() {
    const tbody = byId("resources-tbody");
    const q = (byId("resource-search").value || "").trim().toLowerCase();
    const filtered = state.resources.filter(function (r) {
      return !q || r.name.toLowerCase().includes(q);
    });

    if (unchangedSince("resources", [q, filtered])) {
      return;
    }

    if (filtered.length === 0) {
      const tr = document.createElement("tr");
      const td = document.createElement("td");
      td.colSpan = 4;
      td.className = "empty";
      td.textContent = state.resources.length === 0
        ? "No Lua 5.4 resources discovered."
        : "No resources match the current filter.";
      tr.appendChild(td);
      tbody.replaceChildren(tr);
      return;
    }

    const rows = [];
    for (const r of filtered) {
      const tr = document.createElement("tr");

      const tdName = document.createElement("td");
      tdName.className = "mono";
      tdName.textContent = r.name;
      tr.appendChild(tdName);

      const tdState = document.createElement("td");
      const running = r.state === "running";
      tdState.appendChild(makeBadge(running ? "running" : "stopped", running ? "badge-ok" : "badge-muted"));
      tr.appendChild(tdState);

      const tdMetrics = document.createElement("td");
      tdMetrics.className = "mono";
      const tickStr = r.tick_us != null ? r.tick_us + " µs" : "Lua 5.4 sandbox";
      const memStr = formatBytes(r.memory_bytes);
      tdMetrics.textContent = memStr ? tickStr + " · " + memStr : tickStr;
      tr.appendChild(tdMetrics);

      const tdAct = document.createElement("td");
      const grp = document.createElement("div");
      grp.className = "action-group";

      const toggle = makeSwitchButton(running, (running ? "Stop " : "Start ") + r.name, function (btn) {
        resourceAction(r.name, running ? "stop" : "start", btn);
      });
      toggle.dataset.focusKey = "res:" + r.name + ":toggle";

      const restartBtn = document.createElement("button");
      restartBtn.type = "button";
      restartBtn.className = "btn btn-sm";
      restartBtn.textContent = "Restart";
      restartBtn.dataset.focusKey = "res:" + r.name + ":restart";
      restartBtn.disabled = !running;
      restartBtn.title = running ? "Reload " + r.name + " without disconnecting players" : "Start it first";
      restartBtn.addEventListener("click", function () {
        resourceAction(r.name, "restart", restartBtn);
      });

      if (hasCapability("resources.manage")) {
        grp.append(toggle, restartBtn);
        tdAct.appendChild(grp);
      } else {
        tdAct.textContent = "Read only";
      }
      tr.appendChild(tdAct);

      rows.push(tr);
    }
    replaceKeepingFocus(tbody, rows);
  }

  function renderAudit() {
    const tbody = byId("audit-tbody");
    if (!Array.isArray(state.audit) || state.audit.length === 0) {
      const tr = document.createElement("tr");
      const td = document.createElement("td");
      td.colSpan = 6;
      td.className = "empty";
      td.textContent = "No actions match these filters.";
      tr.appendChild(td);
      tbody.replaceChildren(tr);
      return;
    }

    const rows = [];
    for (const entry of state.audit) {
      const tr = document.createElement("tr");

      const tdTime = document.createElement("td");
      tdTime.className = "mono";
      tdTime.textContent = formatTimestamp(entry.unix_secs);
      tr.appendChild(tdTime);

      const tdActor = document.createElement("td");
      tdActor.textContent = String(entry.actor || "system");
      tr.appendChild(tdActor);

      const tdRole = document.createElement("td");
      const roleStr = String(entry.role || "admin");
      tdRole.appendChild(makeBadge(roleStr, roleStr === "superadmin" ? "badge-ok" : "badge-muted"));
      tr.appendChild(tdRole);

      const tdAction = document.createElement("td");
      const act = String(entry.action || "event");
      const variant =
        act === "ban" || act === "rbac_denied"
          ? "badge-danger"
          : act === "kick" || act === "warn"
            ? "badge-warn"
            : "badge-info";
      tdAction.appendChild(makeBadge(act, variant));
      tr.appendChild(tdAction);

      const tdTarget = document.createElement("td");
      tdTarget.className = "mono";
      tdTarget.textContent = String(entry.target || "—");
      tr.appendChild(tdTarget);

      const tdDetail = document.createElement("td");
      tdDetail.textContent = String(entry.detail || "");
      tr.appendChild(tdDetail);

      rows.push(tr);
    }
    replaceKeepingFocus(tbody, rows);
  }

  function renderPlayerHistory() {
    const tbody = byId("history-tbody");
    if (!tbody) {
      return;
    }
    if (!Array.isArray(state.playerHistory) || state.playerHistory.length === 0) {
      const tr = document.createElement("tr");
      const td = document.createElement("td");
      td.colSpan = 6;
      td.className = "empty";
      td.textContent = state.playerHistory ? "No player history matching filter." : "Player history unavailable.";
      tr.appendChild(td);
      tbody.replaceChildren(tr);
      return;
    }
    const rows = [];
    for (const rec of state.playerHistory) {
      const tr = document.createElement("tr");

      const tdTime = document.createElement("td");
      tdTime.className = "mono";
      tdTime.textContent = formatTimestamp(rec.created_unix_secs);
      tr.appendChild(tdTime);

      const tdEv = document.createElement("td");
      const ev = String(rec.event_type || "event");
      const variant =
        ev === "ban"
          ? "badge-danger"
          : ev === "kick" || ev === "warn"
            ? "badge-warn"
            : ev === "unban"
              ? "badge-ok"
              : "badge-info";
      tdEv.appendChild(makeBadge(ev, variant));
      tr.appendChild(tdEv);

      const tdPlayer = document.createElement("td");
      tdPlayer.className = "mono";
      const nick = rec.nickname ? String(rec.nickname) + " · " : "";
      tdPlayer.textContent = nick + String(rec.identity_id || "—");
      tr.appendChild(tdPlayer);

      const tdActor = document.createElement("td");
      tdActor.textContent = String(rec.actor || "system");
      tr.appendChild(tdActor);

      const tdDur = document.createElement("td");
      tdDur.className = "mono";
      tdDur.textContent =
        rec.duration_secs != null && Number(rec.duration_secs) > 0
          ? formatUptime(rec.duration_secs)
          : ev === "ban"
            ? "Permanent"
            : "—";
      tr.appendChild(tdDur);

      const tdReason = document.createElement("td");
      tdReason.textContent = String(rec.reason || "");
      tr.appendChild(tdReason);

      rows.push(tr);
    }
    replaceKeepingFocus(tbody, rows);
  }

  async function loadPlayerHistory() {
    try {
      const q = (byId("history-search") && byId("history-search").value.trim()) || "";
      const evType = (byId("history-type-filter") && byId("history-type-filter").value) || "all";
      const params = ["limit=100"];
      if (q) {
        params.push("q=" + encodeURIComponent(q));
      }
      if (evType && evType !== "all") {
        params.push("type=" + encodeURIComponent(evType));
      }
      const res = await apiFetch("/api/players/history?" + params.join("&"));
      state.playerHistory = res.ok && Array.isArray(res.data) ? res.data : null;
      renderPlayerHistory();
    } catch (error) {
      reportFailure(error);
    }
  }

  function policyAvailable(name, available, message) {
    const form = byId(name + "-form");
    form.querySelectorAll("input, button").forEach(function (control) {
      control.disabled = !available;
    });
    if (!available) {
      const badge = byId(name + "-status-badge");
      badge.textContent = message;
      badge.className = "badge badge-muted";
      const fields = name === "schedule"
        ? ["sched-next-display", "nav-schedule-pill"]
        : ["sup-pid", "sup-crashes", "sup-last-crash"];
      fields.forEach(function (id) { byId(id).textContent = "—"; });
    }
  }

  function renderSchedule(statusOnly = false) {
    const s = state.schedule;
    const badge = byId("schedule-status-badge");
    const navPill = byId("nav-schedule-pill");
    const nextEl = byId("sched-next-display");
    if (!s || !badge) {
      return;
    }
    if (!statusOnly) {
      byId("sched-enabled").checked = Boolean(s.enabled && s.in_secs == null);
      byId("sched-interval").value = String(Number(s.interval_mins) || 360);
      if (Array.isArray(s.countdown_secs)) {
        byId("sched-countdowns").value = s.countdown_secs.join(",");
      }
      if (s.reason) {
        byId("sched-reason").value = String(s.reason);
      }
    }
    if (s.enabled && s.remaining_secs != null) {
      badge.textContent = (s.in_secs == null ? "Recurring · " : "Once · ") + formatUptime(s.remaining_secs);
      badge.className = "badge badge-warn";
      if (navPill) {
        navPill.textContent = formatUptime(s.remaining_secs);
      }
      nextEl.textContent =
        formatTimestamp(s.next_restart_unix_secs) + " (in " + formatUptime(s.remaining_secs) + ")";
    } else {
      badge.textContent = "Disabled";
      badge.className = "badge badge-muted";
      if (navPill) {
        navPill.textContent = "Off";
      }
      nextEl.textContent = "Not scheduled";
    }
  }

  async function loadSchedule(refresh = false) {
    const previous = state.schedule;
    if (!refresh) policyAvailable("schedule", false, "Loading…");
    const result = await apiFetch("/api/schedule");
    if (!state.authenticated || state.schedule !== previous) return;
    if (!result.ok || !result.data || !(typeof result.data.enabled === "boolean")) {
      state.schedule = null;
      policyAvailable("schedule", false, "Unavailable");
      return;
    }
    state.schedule = result.data;
    renderSchedule(refresh && previous !== null);
    policyAvailable("schedule", true);
  }

  function renderSupervisor(statusOnly = false) {
    const sup = state.supervisor;
    const badge = byId("supervisor-status-badge");
    if (!sup || !badge) {
      return;
    }
    if (!statusOnly) {
      byId("sup-auto-restart").checked = Boolean(sup.auto_restart_on_crash);
      byId("sup-max-restarts").value = String(Number(sup.max_restarts_per_hour) || 5);
      byId("sup-backoff").value = String(Number(sup.backoff_secs) || 10);
    }
    byId("sup-pid").textContent = String(sup.pid || "—");
    byId("sup-crashes").textContent = String(Number(sup.crash_count) || 0);
    byId("sup-last-crash").textContent = sup.last_crash_unix_secs
      ? formatTimestamp(sup.last_crash_unix_secs)
      : "None";
    const st = String(sup.status || "Unknown");
    badge.textContent = st;
    badge.className =
      "badge " + (st === "healthy" ? "badge-ok" : st === "restarting" ? "badge-warn" : "badge-danger");
  }

  async function loadSupervisor(refresh = false) {
    const previous = state.supervisor;
    if (!refresh) policyAvailable("supervisor", false, "Loading…");
    const result = await apiFetch("/api/supervisor");
    if (!state.authenticated || state.supervisor !== previous) return;
    if (!result.ok || !result.data || !(typeof result.data.status === "string" && result.data.status.length > 0)) {
      state.supervisor = null;
      policyAvailable("supervisor", false, "Unavailable");
      return;
    }
    state.supervisor = result.data;
    renderSupervisor(refresh && previous !== null);
    policyAvailable("supervisor", true);
  }

  function renderAdmins() {
    const tbody = byId("admins-tbody");
    if (!tbody) {
      return;
    }
    if (!Array.isArray(state.admins) || state.admins.length === 0) {
      const tr = document.createElement("tr");
      const td = document.createElement("td");
      td.colSpan = 5;
      td.className = "empty";
      td.textContent = "No admin accounts to show. Only superadmins can manage accounts.";
      tr.appendChild(td);
      tbody.replaceChildren(tr);
      return;
    }
    const rows = [];
    for (const acc of state.admins) {
      const tr = document.createElement("tr");

      const tdUser = document.createElement("td");
      tdUser.className = "mono";
      tdUser.textContent = String(acc.username || "");
      tr.appendChild(tdUser);

      const tdRole = document.createElement("td");
      const roleStr = String(acc.role || "viewer");
      const rVar =
        roleStr === "superadmin"
          ? "badge-ok"
          : roleStr === "admin"
            ? "badge-info"
            : roleStr === "moderator"
              ? "badge-warn"
              : "badge-muted";
      tdRole.appendChild(makeBadge(roleStr, rVar));
      tr.appendChild(tdRole);

      const tdType = document.createElement("td");
      tdType.textContent = acc.builtin ? "Owner" : "Staff";
      tr.appendChild(tdType);

      const tdCreated = document.createElement("td");
      tdCreated.className = "mono";
      tdCreated.textContent = acc.created_unix_secs ? formatTimestamp(acc.created_unix_secs) : "—";
      tr.appendChild(tdCreated);

      const tdAct = document.createElement("td");
      if (!acc.builtin) {
        const delBtn = document.createElement("button");
        delBtn.type = "button";
        delBtn.className = "btn btn-danger btn-sm";
        delBtn.textContent = "Delete";
        delBtn.addEventListener("click", async function () {
          delBtn.disabled = true;
          try {
            const res = await apiFetch("/api/admins/delete", {
              method: "POST",
              headers: { "Content-Type": "application/json" },
              body: JSON.stringify({ username: String(acc.username) }),
            });
            if (res.ok) {
              showToast("Deleted admin account " + acc.username, false);
              loadAdmins();
            } else {
              showToast("Delete failed: " + String((res.data && res.data.error) || res.status), true);
            }
          } finally {
            delBtn.disabled = false;
          }
        });
        tdAct.appendChild(delBtn);
      } else {
        tdAct.className = "muted";
        tdAct.textContent = "Protected";
      }
      tr.appendChild(tdAct);
      rows.push(tr);
    }
    replaceKeepingFocus(tbody, rows);
  }

  async function loadAdmins() {
    if (state.role !== "superadmin") {
      return;
    }
    try {
      const res = await apiFetch("/api/admins");
      if (res.ok && Array.isArray(res.data)) {
        state.admins = res.data;
        renderAdmins();
      }
    } catch (error) {
      reportFailure(error);
    }
  }

  function renderMasterlist(info) {
    const summary = byId("masterlist-summary");
    const badge = byId("masterlist-badge");
    const link = byId("masterlist-link");

    if (!info || !info.configured) {
      summary.textContent = "Start americasm-webpanel with --masterlist-url to see the directory here.";
      badge.textContent = "Not set";
      badge.className = "badge badge-muted";
      link.classList.add("hidden");
      return;
    }

    if (info.online) {
      summary.textContent = "Connected to " + String(info.url);
      badge.textContent = "Online · " + String(info.servers || 0) + (info.servers === 1 ? " server" : " servers");
      badge.className = "badge badge-ok";
    } else {
      summary.textContent = "Directory unreachable at " + String(info.url) + ".";
      badge.textContent = "Offline";
      badge.className = "badge badge-danger";
    }

    const safeUrl = String(info.url || "");
    if (safeUrl.startsWith("http://") || safeUrl.startsWith("https://")) {
      link.href = safeUrl;
      link.classList.remove("hidden");
    } else {
      link.classList.add("hidden");
    }
  }

  function openActionModal(kind, player) {
    const opener = document.activeElement;
    state.pendingModal = {
      kind: kind,
      player: player,
      returnKey: opener && opener.dataset ? opener.dataset.focusKey || "" : "",
      returnEl: opener,
    };
    const titleEl = byId("modal-title");
    const labelEl = byId("modal-field-label");
    const input = byId("modal-reason");
    const confirmBtn = byId("modal-confirm");
    const durWrap = byId("modal-duration-wrap");
    const durSel = byId("modal-duration");

    if (durWrap) {
      if (kind === "ban") {
        durWrap.classList.remove("hidden");
        if (durSel) {
          durSel.value = "15";
        }
      } else {
        durWrap.classList.add("hidden");
      }
    }

    byId("modal-desc").textContent =
      "Target: " + String(player.nickname || "Player") + " (#" + String(player.id) + " · " + String(player.identity_id || "unknown") + ")";

    if (kind === "ban") {
      titleEl.textContent = "Ban player #" + String(player.id);
      labelEl.textContent = "Reason for ban";
      input.type = "text";
      input.value = "Rule violation";
      confirmBtn.textContent = "Ban player";
      confirmBtn.className = "btn btn-danger";
    } else if (kind === "warn") {
      titleEl.textContent = "Warn player #" + String(player.id);
      labelEl.textContent = "Warning message (sent to this player and logged)";
      input.type = "text";
      input.value = "Please follow server rules";
      confirmBtn.textContent = "Send warning";
      confirmBtn.className = "btn btn-warn";
    } else if (kind === "kick") {
      titleEl.textContent = "Kick player #" + String(player.id);
      labelEl.textContent = "Reason for kick";
      input.type = "text";
      input.value = "Kicked by administrator";
      confirmBtn.textContent = "Kick player";
      confirmBtn.className = "btn btn-warn";
    } else if (kind === "givecash") {
      titleEl.textContent = "Give money to #" + String(player.id);
      labelEl.textContent = "Cash amount (USD)";
      input.type = "number";
      input.value = "500";
      confirmBtn.textContent = "Give cash";
      confirmBtn.className = "btn btn-primary";
    } else if (kind === "bucket") {
      titleEl.textContent = "Change routing bucket for #" + String(player.id);
      labelEl.textContent = "Routing bucket ID (0 for the default world)";
      input.type = "number";
      input.value = "0";
      confirmBtn.textContent = "Move player";
      confirmBtn.className = "btn btn-primary";
    }

    confirmBtn.disabled = false;
    byId("action-modal").classList.remove("hidden");
    input.focus();
    input.select();
  }

  function closeActionModal() {
    const pending = state.pendingModal;
    state.pendingModal = null;
    byId("action-modal").classList.add("hidden");
    // Give focus back to the button that opened the dialog, or to its re-rendered copy.
    if (!pending) {
      return;
    }
    let target = pending.returnEl && document.body.contains(pending.returnEl) ? pending.returnEl : null;
    if (!target && pending.returnKey) {
      target = Array.prototype.find.call(document.querySelectorAll("[data-focus-key]"), function (el) {
        return el.dataset.focusKey === pending.returnKey;
      });
    }
    if (target) {
      target.focus();
    }
  }

  // Escape closes the dialog, a click on the dimmed backdrop too, and Tab stays inside it.
  document.addEventListener("keydown", function (ev) {
    if (!state.pendingModal) {
      return;
    }
    if (ev.key === "Escape") {
      ev.preventDefault();
      closeActionModal();
    } else if (ev.key === "Tab") {
      const items = Array.prototype.filter.call(
        byId("action-modal").querySelectorAll("input, button"),
        function (el) {
          return !el.disabled;
        }
      );
      if (items.length === 0) {
        return;
      }
      const first = items[0];
      const last = items[items.length - 1];
      if (ev.shiftKey && document.activeElement === first) {
        ev.preventDefault();
        last.focus();
      } else if (!ev.shiftKey && document.activeElement === last) {
        ev.preventDefault();
        first.focus();
      }
    }
  });
  byId("action-modal").addEventListener("mousedown", function (ev) {
    if (ev.target === ev.currentTarget) {
      closeActionModal();
    }
  });

  async function resourceAction(resourceName, action, btn) {
    const isSwitch = btn.getAttribute("role") === "switch";
    const origLabel = btn.textContent;
    btn.disabled = true;
    if (!isSwitch) {
      btn.textContent = "Working…";
    }
    try {
      const res = await apiFetch("/api/resource/" + action, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ resource: resourceName }),
      });
      if (res.ok) {
        const extra =
          action === "restart" && res.data && res.data.modified != null
            ? " (modified=" + res.data.modified + ")"
            : "";
        showToast("Resource " + action + ": " + resourceName + extra, false);
        refreshLive();
      } else {
        showToast("Resource " + action + " failed: " + String((res.data && res.data.error) || res.status), true);
      }
    } catch (e) {
      if (e.message !== "unauthorized") {
        showToast("Resource error: " + e.message, true);
      }
    } finally {
      btn.disabled = false;
      if (!isSwitch) {
        btn.textContent = origLabel;
      }
    }
  }

  async function loadAudit() {
    if (!can("admin")) return;
    try {
      const q = (byId("audit-search") && byId("audit-search").value.trim()) || "";
      const act = (byId("audit-action-filter") && byId("audit-action-filter").value) || "all";
      const params = ["limit=100"];
      if (q) {
        params.push("q=" + encodeURIComponent(q));
      }
      if (act && act !== "all") {
        params.push("action=" + encodeURIComponent(act));
      }
      const res = await apiFetch("/api/audit?" + params.join("&"));
      if (res.ok && Array.isArray(res.data)) {
        state.audit = res.data;
        renderAudit();
      }
    } catch (error) {
      reportFailure(error);
    }
  }

  async function loadMasterlist() {
    try {
      const res = await apiFetch("/api/masterlist");
      if (res.ok && res.data) {
        renderMasterlist(res.data);
      }
    } catch (error) {
      reportFailure(error);
    }
  }

  function renderBans() {
    const tbody = byId("bans-tbody");
    const q = (byId("bans-search").value || "").trim().toLowerCase();
    const filtered = state.bans.filter(function (b) {
      if (!q) {
        return true;
      }
      const hay = [
        String(b.identity_id || ""),
        String(b.ip || ""),
        String(b.reason || ""),
      ]
        .join(" ")
        .toLowerCase();
      return hay.includes(q);
    });

    byId("nav-bans-count").textContent = String(state.bans.length);

    if (filtered.length === 0) {
      const tr = document.createElement("tr");
      const td = document.createElement("td");
      td.colSpan = 5;
      td.className = "empty";
      td.textContent = state.bans.length === 0
        ? "No active bans recorded."
        : "No bans match the current filter.";
      tr.appendChild(td);
      tbody.replaceChildren(tr);
      return;
    }

    const rows = [];
    for (const b of filtered) {
      const tr = document.createElement("tr");

      const tdId = document.createElement("td");
      const ctaId = b.identity_id ? String(b.identity_id) : "";
      if (ctaId) {
        tdId.appendChild(makeIdBadge(ctaId, "badge-danger"));
      } else {
        tdId.className = "muted";
        tdId.textContent = "—";
      }
      tr.appendChild(tdId);

      const tdIp = document.createElement("td");
      tdIp.className = "mono";
      tdIp.textContent = b.ip ? String(b.ip) : "—";
      tr.appendChild(tdIp);

      const tdReason = document.createElement("td");
      tdReason.textContent = String(b.reason || "Banned");
      tr.appendChild(tdReason);

      const tdExp = document.createElement("td");
      const exp = b.expires_unix_secs != null ? Number(b.expires_unix_secs) : (b.expires != null ? Number(b.expires) : 0);
      if (exp > 0) {
        tdExp.className = "mono";
        tdExp.textContent = formatTimestamp(exp);
      } else {
        tdExp.appendChild(makeBadge("Permanent", "badge-warn"));
      }
      tr.appendChild(tdExp);

      const tdAct = document.createElement("td");
      const target = ctaId || (b.ip ? String(b.ip) : "");
      const unbanBtn = document.createElement("button");
      unbanBtn.type = "button";
      unbanBtn.className = "btn btn-primary btn-sm";
      unbanBtn.textContent = "Unban";
      unbanBtn.disabled = !target;
      unbanBtn.addEventListener("click", function () {
        unbanTarget(target, unbanBtn);
      });
      tdAct.appendChild(unbanBtn);
      tr.appendChild(tdAct);

      rows.push(tr);
    }
    replaceKeepingFocus(tbody, rows);
  }

  function renderWhitelist() {
    const wl = Boolean(state.whitelistOnly);
    const ids = Array.isArray(state.whitelistIds) ? state.whitelistIds : [];

    renderAccessMode(wl, ids.length);
    const stBadge = byId("whitelist-status-badge");
    if (stBadge) {
      stBadge.textContent = wl ? "Approved players only (" + ids.length + ")" : "Public";
      stBadge.className = "badge " + (wl ? "badge-warn" : "badge-ok");
    }
    const toggle = byId("toggle-whitelist-only");
    if (toggle) {
      toggle.setAttribute("aria-checked", wl ? "true" : "false");
    }

    const tbody = byId("whitelist-tbody");
    if (!tbody) {
      return;
    }
    if (ids.length === 0) {
      const tr = document.createElement("tr");
      const td = document.createElement("td");
      td.colSpan = 2;
      td.className = "empty";
      td.textContent = "No players on the access list yet.";
      tr.appendChild(td);
      tbody.replaceChildren(tr);
      return;
    }

    const rows = [];
    for (const id of ids) {
      const tr = document.createElement("tr");
      const tdId = document.createElement("td");
      tdId.className = "mono";
      tdId.textContent = String(id);
      tr.appendChild(tdId);

      const tdAct = document.createElement("td");
      const remBtn = document.createElement("button");
      remBtn.type = "button";
      remBtn.className = "btn btn-danger btn-sm";
      remBtn.textContent = "Remove";
      remBtn.addEventListener("click", function () {
        mutateWhitelist({ action: "remove", identity_id: String(id) }, remBtn, "Removed " + id);
      });
      tdAct.appendChild(remBtn);
      tr.appendChild(tdAct);
      rows.push(tr);
    }
    replaceKeepingFocus(tbody, rows);
  }

  async function loadWhitelist() {
    try {
      const res = await apiFetch("/api/whitelist");
      if (res.ok && res.data && typeof res.data === "object") {
        state.whitelistOnly = Boolean(res.data.whitelist_only);
        const list = res.data.whitelist_ids || res.data.allowed_ids || res.data.ids || [];
        state.whitelistIds = Array.isArray(list) ? list.map(String) : [];
        renderWhitelist();
      }
    } catch (error) {
      reportFailure(error);
    }
  }

  async function mutateWhitelist(payload, btn, okMsg) {
    if (btn) {
      btn.disabled = true;
    }
    try {
      const res = await apiFetch("/api/whitelist", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(payload),
      });
      if (res.ok) {
        if (res.data && typeof res.data === "object") {
          if (typeof res.data.whitelist_only === "boolean") {
            state.whitelistOnly = res.data.whitelist_only;
          }
          const list = res.data.whitelist_ids || res.data.allowed_ids || res.data.ids;
          if (Array.isArray(list)) {
            state.whitelistIds = list.map(String);
          }
        }
        showToast(okMsg, false);
        await loadWhitelist();
        loadAudit();
      } else {
        showToast("Couldn't update the access list. " + String((res.data && res.data.error) || res.status), true);
      }
    } catch (e) {
      if (e.message !== "unauthorized") {
        showToast("Couldn't load the access list. " + e.message, true);
      }
    } finally {
      if (btn) {
        btn.disabled = false;
      }
    }
  }

  async function loadBans() {
    try {
      const res = await apiFetch("/api/bans");
      if (res.ok && res.data) {
        state.bans = Array.isArray(res.data)
          ? res.data
          : Array.isArray(res.data.bans)
            ? res.data.bans
            : [];
        renderBans();
      }
    } catch (error) {
      reportFailure(error);
    }
  }

  async function unbanTarget(target, btn) {
    btn.disabled = true;
    btn.textContent = "Removing ban…";
    try {
      const res = await apiFetch("/api/unban", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ target: target }),
      });
      if (res.ok) {
        showToast("Unbanned " + target, false);
        loadBans();
        refreshLive();
      } else {
        showToast("Unban failed: " + String((res.data && res.data.error) || res.status), true);
      }
    } catch (e) {
      if (e.message !== "unauthorized") {
        showToast("Unban error: " + e.message, true);
      }
    } finally {
      btn.disabled = false;
      btn.textContent = "Unban";
    }
  }

  function appendConsoleLine(text, kind) {
    const out = byId("console-output");
    const line = document.createElement("div");
    line.className = "console-line" + (kind ? " " + kind : "");
    line.textContent = String(text);
    out.appendChild(line);
    while (out.childNodes.length > 300) {
      out.removeChild(out.firstChild);
    }
    out.scrollTop = out.scrollHeight;
  }

  // Runs one console command and echoes it in the Live Console. Resolves to true only when the
  // server accepted it, so buttons that use the console can report failure honestly.
  async function runConsoleCommand(cmd) {
    const trimmed = String(cmd || "").trim();
    if (!trimmed) {
      return false;
    }
    state.consoleHistory.push(trimmed);
    if (state.consoleHistory.length > 50) {
      state.consoleHistory.shift();
    }
    state.consoleHistoryIdx = state.consoleHistory.length;
    appendConsoleLine("> " + trimmed, "cmd");
    try {
      const res = await apiFetch("/api/console", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ command: trimmed }),
      });
      if (res.ok && res.data) {
        if (Array.isArray(res.data.lines)) {
          for (const ln of res.data.lines) {
            appendConsoleLine(ln, "");
          }
        } else if (res.data.output != null) {
          for (const ln of String(res.data.output).split("\n")) {
            appendConsoleLine(ln, "");
          }
        } else if (res.data.result != null) {
          appendConsoleLine(res.data.result, "");
        } else {
          appendConsoleLine("OK", "sys");
        }
        refreshLive();
        return true;
      }
      appendConsoleLine(
        "ERROR: " + String((res.data && res.data.error) || "HTTP " + res.status),
        "err"
      );
    } catch (e) {
      if (e.message !== "unauthorized") {
        appendConsoleLine("ERROR: " + e.message, "err");
      }
    }
    return false;
  }

  function renderSwitches() {
    const grid = byId("switches-grid");
    if (!state.switches) {
      const empty = document.createElement("div");
      empty.className = "empty";
      empty.textContent = "Couldn't load policies. Check that the server supports /v1/switches.";
      grid.replaceChildren(empty);
      return;
    }

    const cards = [];
    for (const def of SWITCH_DEFS) {
      const enabled = Boolean(state.switches[def.key]);
      const card = document.createElement("div");
      card.className = "switch-card";

      const meta = document.createElement("div");
      meta.className = "switch-meta";
      const title = document.createElement("div");
      title.className = "switch-title";
      title.textContent = def.title;
      const keySpan = document.createElement("div");
      keySpan.className = "switch-key";
      keySpan.textContent = def.key + " = " + String(enabled);
      const desc = document.createElement("div");
      desc.className = "switch-desc";
      desc.textContent = def.desc;
      meta.appendChild(title);
      meta.appendChild(keySpan);
      meta.appendChild(desc);

      const toggle = makeSwitchButton(enabled, def.title, function (btn) {
        toggleWorldSwitch(def.key, !enabled, btn);
      });

      card.appendChild(meta);
      card.appendChild(toggle);
      cards.push(card);
    }
    grid.replaceChildren.apply(grid, cards);
    renderWorldControls();
  }

  async function loadSwitches() {
    try {
      const res = await apiFetch("/api/switches");
      if (res.ok && res.data && typeof res.data === "object") {
        state.switches = res.data;
        renderSwitches();
      } else {
        state.switches = null;
        renderSwitches();
      }
    } catch (error) {
      reportFailure(error);
    }
  }

  async function updateSwitchesPatch(patch, btn, label) {
    if (btn) {
      btn.disabled = true;
    }
    try {
      const res = await apiFetch("/api/switches", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(patch),
      });
      if (res.ok) {
        state.switches = Object.assign({}, state.switches || {}, res.data && typeof res.data === "object" ? res.data : patch);
        renderSwitches();
        showToast("Updated " + label, false);
      } else {
        showToast("Policy update failed: " + String((res.data && res.data.error) || res.status), true);
      }
    } catch (e) {
      if (e.message !== "unauthorized") {
        showToast("Policy error: " + e.message, true);
      }
    } finally {
      if (btn) {
        btn.disabled = false;
      }
    }
  }

  async function toggleWorldSwitch(key, nextVal, btn) {
    const patch = {};
    patch[key] = Boolean(nextVal);
    await updateSwitchesPatch(patch, btn, key + " -> " + String(nextVal));
  }

  async function refreshLive() {
    if (!state.authenticated) {
      return;
    }
    try {
      const [statusRes, playersRes, resourcesRes] = await Promise.all([
        apiFetch("/api/status"),
        apiFetch("/api/players"),
        apiFetch("/api/resources"),
      ]);

      const dot = byId("status-dot");
      const statusText = byId("status-text");

      if (statusRes.ok && statusRes.data) {
        dot.classList.remove("err");
        statusText.textContent = "Live · updated " + new Date().toLocaleTimeString();
        renderStatus(statusRes.data);
      } else {
        dot.classList.add("err");
        statusText.textContent = "Admin API unreachable (" + statusRes.status + ")";
      }

      if (playersRes.ok && Array.isArray(playersRes.data)) {
        state.players = playersRes.data;
        renderPlayers();
      }

      if (resourcesRes.ok && resourcesRes.data) {
        state.resources = normalizeResources(resourcesRes.data);
        renderResources();
        renderAddonsMatrix();
      }

      if (state.activeView === "schedule") {
        await Promise.all([loadSchedule(true), loadSupervisor(true)]);
      }
      if (state.activeView === "resmon" || !state.resmon) {
        loadResmon();
      }
      if (state.activeView === "console" && !state.logsPaused) {
        loadLogs();
      }
    } catch (error) {
      reportFailure(error);
    }
  }

  function renderResmon() {
    const tbody = byId("resmon-tbody");
    const data = state.resmon;
    if (!tbody) {
      return;
    }
    const report = data || {};
    const ema = report.tick_ema_us;
    const hz = report.tick_rate_hz;
    const p99 = report.tick_p99_us;
    byId("nav-resmon-pill").textContent = Number.isFinite(ema) ? ema.toFixed(0) + " µs" : "—";
    byId("resmon-tick-ema").textContent = Number.isFinite(ema) ? ema.toFixed(1) + " µs" : "—";
    byId("resmon-tick-hz").textContent = Number.isFinite(hz) ? hz + " Hz target" : "—";
    byId("resmon-tick-p99").textContent = Number.isFinite(p99) ? p99 + " µs" : "—";
    byId("resmon-tick-seq").textContent = Number.isFinite(report.server_tick) ? "Tick #" + report.server_tick : "—";
    const veh = report.active_vehicles;
    const props = report.active_world_props;
    const peds = report.active_server_peds;
    const hasCounts = [veh, props, peds].every(Number.isFinite);
    byId("resmon-entities").textContent = hasCounts ? String(veh + props + peds) : "—";
    byId("resmon-entities-sub").textContent = hasCounts
      ? veh + " vehicles · " + props + " props · " + peds + " peds" : "—";
    byId("resmon-state-bags").textContent = Number.isFinite(report.state_bag_count) ? String(report.state_bag_count) : "—";
    if (!data) {
      const tr = document.createElement("tr");
      const td = document.createElement("td");
      td.colSpan = 8;
      td.className = "empty";
      td.textContent = "Performance data unavailable. Try Refresh.";
      tr.appendChild(td);
      tbody.replaceChildren(tr);
      return;
    }
    const list = Array.isArray(data.resources) ? data.resources.slice() : [];
    const sortBy = state.resmonSort || "avg_us";
    list.sort(function (a, b) {
      if (sortBy === "name") {
        return String(a.name || "").localeCompare(String(b.name || ""));
      }
      return Number(b[sortBy] || 0) - Number(a[sortBy] || 0);
    });
    if (list.length === 0) {
      const tr = document.createElement("tr");
      const td = document.createElement("td");
      td.colSpan = 8;
      td.className = "empty";
      td.textContent = "No running Lua resources.";
      tr.appendChild(td);
      tbody.replaceChildren(tr);
      return;
    }
    const rows = [];
    for (const r of list) {
      const tr = document.createElement("tr");
      const tdName = document.createElement("td");
      tdName.className = "mono";
      tdName.textContent = String(r.name || "");
      const tdAvg = document.createElement("td");
      tdAvg.className = "mono";
      tdAvg.textContent = Number(r.avg_us || 0).toFixed(1);
      const tdPeak = document.createElement("td");
      tdPeak.className = "mono";
      tdPeak.textContent = String(Number(r.peak_us || 0));
      const tdP99 = document.createElement("td");
      tdP99.className = "mono";
      tdP99.textContent = String(Number(r.p99_us || 0));
      const tdMem = document.createElement("td");
      tdMem.className = "mono";
      tdMem.textContent = Number(r.memory_kb || 0).toFixed(1);
      const tdHandles = document.createElement("td");
      tdHandles.className = "mono";
      tdHandles.textContent = String(Number(r.handles || 0));
      const tdStatus = document.createElement("td");
      const badge = document.createElement("span");
      const st = String(r.status || "running");
      badge.className =
        "badge " +
        (st === "quarantined" ? "badge-danger" : st === "warning" ? "badge-warn" : "badge-ok");
      badge.textContent = st;
      tdStatus.appendChild(badge);
      const tdAct = document.createElement("td");
      if (hasCapability("resources.manage")) {
        const grp = document.createElement("div");
        grp.className = "action-group";
        const btnRestart = document.createElement("button");
        btnRestart.type = "button";
        btnRestart.className = "btn btn-sm";
        btnRestart.textContent = "Restart";
        btnRestart.dataset.focusKey = "resmon:" + String(r.name || "") + ":restart";
        btnRestart.addEventListener("click", function () {
          resourceAction(String(r.name || ""), "restart", btnRestart);
        });
        const btnStop = document.createElement("button");
        btnStop.type = "button";
        btnStop.className = "btn btn-sm btn-danger";
        btnStop.textContent = "Stop";
        btnStop.dataset.focusKey = "resmon:" + String(r.name || "") + ":stop";
        btnStop.addEventListener("click", function () {
          resourceAction(String(r.name || ""), "stop", btnStop);
        });
        grp.appendChild(btnRestart);
        grp.appendChild(btnStop);
        tdAct.appendChild(grp);
      } else {
        tdAct.textContent = "Read only";
      }
      tr.appendChild(tdName);
      tr.appendChild(tdAvg);
      tr.appendChild(tdPeak);
      tr.appendChild(tdP99);
      tr.appendChild(tdMem);
      tr.appendChild(tdHandles);
      tr.appendChild(tdStatus);
      tr.appendChild(tdAct);
      rows.push(tr);
    }
    replaceKeepingFocus(tbody, rows);
  }

  async function loadResmon() {
    try {
      const res = await apiFetch("/api/resmon");
      state.resmon = res.ok && res.data && typeof res.data === "object" ? res.data : null;
    } catch (error) {
      state.resmon = null;
      reportFailure(error);
    }
    renderResmon();
  }

  function renderLiveLogs() {
    const out = byId("live-logs-output");
    if (!out) {
      return;
    }
    const search = byId("logs-message-search").value.trim().toLowerCase();
    const filtered = search ? state.logs.filter(entry =>
      String(entry.message || "").toLowerCase().includes(search)) : state.logs;
    byId("logs-older-btn").disabled = !state.logsHasMore;
    if (filtered.length === 0) {
      const empty = document.createElement("div");
      empty.className = "console-line sys";
      empty.textContent = search ? "No loaded log entries match this search." : "No log entries match these filters.";
      out.replaceChildren(empty);
      return;
    }
    const nodes = [];
    for (const entry of filtered) {
      const line = document.createElement("div");
      const lvl = String(entry.level || "INFO").toUpperCase();
      line.className =
        "console-line log-line" +
        (lvl === "ERROR" ? " err" : lvl === "WARN" ? " warn" : "");
      const ts = entry.unix_secs ? new Date(Number(entry.unix_secs) * 1000).toISOString().slice(11, 19) : "--:--:--";
      line.textContent =
        "[" + ts + "] [" + lvl + "] [" + String(entry.target || "server") + "] " + String(entry.message || "");
      nodes.push(line);
    }
    out.replaceChildren.apply(out, nodes);
    out.scrollTop = out.scrollHeight;
  }

  function logFilterQuery() {
    let q = "";
    if (state.logsLevel && state.logsLevel !== "ALL") {
      q += "&level=" + encodeURIComponent(state.logsLevel);
    }
    if (state.logsTarget) {
      q += "&target=" + encodeURIComponent(state.logsTarget);
    }
    return q;
  }

  // older=true pages backwards from the oldest loaded entry; otherwise tails from the cursor.
  async function loadLogs(older) {
    try {
      const first = state.logs.length > 0 ? state.logs[0].seq : 0;
      if (older && !first) {
        return;
      }
      const url = older
        ? "/api/logs?before=" + String(first) + "&limit=100" + logFilterQuery()
        : "/api/logs?since=" + String(state.logsSinceSeq || 0) + "&limit=100" + logFilterQuery();
      const res = await apiFetch(url);
      if (res.ok && res.data && Array.isArray(res.data.entries)) {
        if (older) {
          state.logs = res.data.entries.concat(state.logs);
          state.logsHasMore = res.data.has_more === true;
          renderLiveLogs();
          return;
        }
        if (typeof res.data.latest_seq === "number" && res.data.latest_seq > state.logsSinceSeq) {
          state.logsSinceSeq = res.data.latest_seq;
        }
        if (state.logs.length === 0) {
          state.logsHasMore = res.data.has_more === true;
        }
        if (res.data.entries.length > 0) {
          for (const e of res.data.entries) {
            state.logs.push(e);
          }
          if (state.logs.length > 400) {
            state.logs = state.logs.slice(state.logs.length - 400);
            state.logsHasMore = true;
          }
          renderLiveLogs();
        } else if (state.logs.length === 0) {
          renderLiveLogs();
        }
      }
    } catch (error) {
      reportFailure(error);
    }
  }

  function resetLogs() {
    state.logs = [];
    state.logsSinceSeq = 0;
    state.logsHasMore = false;
    renderLiveLogs();
    loadLogs();
  }

  function resetLogs() {
    state.logs = [];
    state.logsSinceSeq = 0;
    state.logsHasMore = false;
    renderLiveLogs();
    loadLogs();
  }

  async function refreshAll() {
    await refreshLive();
    if (!state.authenticated) return;
    if (state.activeView === "players") await loadPlayerHistory();
    if (can("moderator") && state.activeView === "bans") await loadBans();
    if (can("admin")) {
      await Promise.all([loadWorld(), loadSwitches(), loadMasterlist()]);
      if (state.activeView === "whitelist") await loadWhitelist();
      if (state.activeView === "audit") await loadAudit();
      if (state.activeView === "schedule") await Promise.all([loadSchedule(), loadSupervisor()]);
    }
    if (state.activeView === "admins" && can("superadmin")) await loadAdmins();
  }

  // Wire up DOM events (strict CSP: zero inline handlers).
  byId("login-form").addEventListener("submit", async function (ev) {
    ev.preventDefault();
    const userInput = byId("login-username");
    const tokenInput = byId("login-token");
    const errEl = byId("login-error");
    const submitBtn = byId("login-submit");
    errEl.classList.add("hidden");
    submitBtn.disabled = true;
    submitBtn.textContent = "Signing in…";
    try {
      const payload = { token: tokenInput.value };
      if (userInput && userInput.value.trim()) {
        payload.username = userInput.value.trim();
      }
      const res = await apiFetch("/api/login", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(payload),
      });
      if (res.ok) {
        tokenInput.value = "";
        const sess = await apiFetch("/api/session");
        enterAppShell(sess.data);
      } else if (res.status === 429) {
        errEl.textContent = "Too many attempts. Wait a minute, then try again.";
        errEl.classList.remove("hidden");
      } else if (res.status === 401 || res.status === 403) {
        errEl.textContent = "That token isn't right. Check it and try again.";
        errEl.classList.remove("hidden");
        tokenInput.select();
      } else {
        errEl.textContent = String((res.data && res.data.error) || "Sign-in failed (HTTP " + res.status + ").");
        errEl.classList.remove("hidden");
      }
    } catch (e) {
      errEl.textContent = "Can't reach the panel. Check that americasm-webpanel is still running.";
      errEl.classList.remove("hidden");
    } finally {
      submitBtn.disabled = false;
      submitBtn.textContent = "Sign in";
    }
  });

  byId("logout-btn").addEventListener("click", async function () {
    try {
      const result = await apiFetch("/api/logout", { method: "POST" });
      if (!result.ok) {
        showToast("Sign out failed. Retry before leaving the panel.", true);
        return;
      }
    } catch (error) {
      reportFailure(error);
      return;
    }
    enterLoginScreen("");
  });

  document.querySelectorAll(".nav-btn").forEach(function (btn) {
    btn.addEventListener("click", function () {
      switchView(btn.dataset.view || "dashboard");
    });
  });

  const compatReportStatuses = {
    works: { label: "Statically mapped (works)", badge: "badge-ok" },
    partly: { label: "Partly mapped", badge: "badge-warn" },
    missing: { label: "Missing", badge: "badge-danger" },
  };

  function parseCompatibilityReport(text) {
    const report = JSON.parse(text);
    if (!report || report.version !== 1 || !Array.isArray(report.resources)) {
      throw new Error("Expected a version 1 compatibility report with a resources array.");
    }
    const isStringArray = value => Array.isArray(value) && value.every(item => typeof item === "string");
    for (const [index, resource] of report.resources.entries()) {
      if (!resource || typeof resource.name !== "string" ||
          typeof resource.status !== "string" || !Object.hasOwn(compatReportStatuses, resource.status) ||
          !isStringArray(resource.missing) || !isStringArray(resource.notes)) {
        throw new Error("Invalid resource entry " + (index + 1) + ".");
      }
    }
    return report.resources;
  }

  function renderCompatibilityReport(resources) {
    const body = byId("compat-report-body");
    const rows = resources.map(resource => {
      const row = document.createElement("tr");
      row.insertCell().textContent = resource.name;
      const status = compatReportStatuses[resource.status];
      const badge = document.createElement("span");
      badge.className = "badge " + status.badge;
      badge.textContent = status.label;
      row.insertCell().append(badge);
      for (const values of [resource.missing, resource.notes]) {
        const cell = row.insertCell();
        cell.textContent = values.length ? values.join("\n") : "—";
      }
      return row;
    });
    replaceKeepingFocus(body, rows);
    byId("compat-report-results").classList.toggle("hidden", resources.length === 0);
    byId("compat-report-status").textContent = resources.length + " resources in report.";
  }

  let compatReportSelection = 0;
  byId("compat-report-file").addEventListener("change", async function () {
    const generation = ++compatReportSelection;
    const file = this.files[0];
    byId("compat-report-body").replaceChildren();
    byId("compat-report-results").classList.add("hidden");
    byId("compat-report-error").classList.add("hidden");
    byId("compat-report-status").textContent = file ? "Reading report…" : "No report loaded.";
    if (!file) return;
    try {
      // A local file may be untrusted. Bound parsing and never send its contents to the panel API.
      if (file.size > 5 * 1024 * 1024) throw new Error("Report exceeds the 5 MB limit.");
      const resources = parseCompatibilityReport(await file.text());
      if (generation === compatReportSelection) renderCompatibilityReport(resources);
    } catch (error) {
      if (generation !== compatReportSelection) return;
      byId("compat-report-status").textContent = "Could not import report.";
      byId("compat-report-error").textContent =
        error instanceof SyntaxError ? "Invalid JSON report." : error.message;
      byId("compat-report-error").classList.remove("hidden");
    }
  });

  byId("refresh-all-btn").addEventListener("click", refreshAll);
  byId("refresh-audit-btn").addEventListener("click", loadAudit);
  byId("refresh-bans-btn").addEventListener("click", loadBans);
  byId("refresh-whitelist-btn").addEventListener("click", loadWhitelist);
  byId("refresh-switches-btn").addEventListener("click", loadSwitches);
  byId("refresh-resmon-btn").addEventListener("click", loadResmon);

  const mobileNavBtn = byId("mobile-nav-toggle");
  const sidebar = byId("panel-nav");
  function setNavigation(open) {
    sidebar.classList.toggle("open", open);
    mobileNavBtn.setAttribute("aria-expanded", String(open));
    const target = open ? sidebar.querySelector(".nav-btn.active") : mobileNavBtn;
    target.focus();
  }
  mobileNavBtn.addEventListener("click", () => setNavigation(!sidebar.classList.contains("open")));
  byId("nav-close").addEventListener("click", () => setNavigation(false));
  sidebar.addEventListener("keydown", event => {
    if (event.key === "Escape" && sidebar.classList.contains("open")) {
      event.preventDefault();
      setNavigation(false);
    }
  });

  if (byId("refresh-history-btn")) {
    byId("refresh-history-btn").addEventListener("click", loadPlayerHistory);
    byId("history-type-filter").addEventListener("change", loadPlayerHistory);
    byId("history-search").addEventListener("keydown", function (ev) {
      if (ev.key === "Enter") {
        loadPlayerHistory();
      }
    });
  }

  if (byId("audit-search")) {
    byId("audit-action-filter").addEventListener("change", loadAudit);
    byId("audit-search").addEventListener("keydown", function (ev) {
      if (ev.key === "Enter") {
        loadAudit();
      }
    });
  }

  if (byId("schedule-form")) {
    byId("schedule-form").addEventListener("submit", async function (ev) {
      ev.preventDefault();
      const rawCsv = byId("sched-countdowns").value || "900,300,60,30";
      const countdowns = rawCsv
        .split(",")
        .map(function (s) { return parseInt(s.trim(), 10); })
        .filter(function (n) { return Number.isFinite(n) && n > 0; });
      const payload = {
        enabled: Boolean(byId("sched-enabled").checked),
        interval_mins: Math.max(1, parseInt(byId("sched-interval").value, 10) || 360),
        countdown_secs: countdowns.length > 0 ? countdowns : [900, 300, 60, 30],
        reason: byId("sched-reason").value.trim() || "Scheduled server maintenance restart",
      };
      const res = await apiFetch("/api/schedule", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(payload),
      });
      if (res.ok && res.data && typeof res.data.enabled === "boolean") {
        state.schedule = res.data;
        renderSchedule();
        showToast("Restart schedule saved.", false);
      } else {
        showToast("Schedule save failed: " + String((res.data && res.data.error) || res.status), true);
      }
    });
    byId("sched-quick-5m-btn").addEventListener("click", async function () {
      const res = await apiFetch("/api/schedule", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          enabled: true,
          in_secs: 300,
          countdown_secs: [300, 60, 30, 10],
          reason: byId("sched-reason").value.trim() || "Quick 5-minute maintenance restart",
        }),
      });
      if (res.ok && res.data && typeof res.data.enabled === "boolean") {
        state.schedule = res.data;
        renderSchedule();
        showToast("The server will restart in five minutes. Players will see a countdown.", false);
      } else {
        showToast("Quick schedule failed: " + String((res.data && res.data.error) || res.status), true);
      }
    });
    byId("sched-cancel-btn").addEventListener("click", async function () {
      const res = await apiFetch("/api/schedule", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ cancel: true }),
      });
      if (res.ok && res.data && typeof res.data.enabled === "boolean") {
        state.schedule = res.data;
        renderSchedule();
        showToast("Scheduled restart cancelled.", false);
      } else {
        showToast("Cancel failed: " + String((res.data && res.data.error) || res.status), true);
      }
    });
  }

  if (byId("supervisor-form")) {
    byId("supervisor-form").addEventListener("submit", async function (ev) {
      ev.preventDefault();
      const payload = {
        auto_restart_on_crash: Boolean(byId("sup-auto-restart").checked),
        max_restarts_per_hour: Math.max(1, parseInt(byId("sup-max-restarts").value, 10) || 5),
        backoff_secs: Math.max(1, parseInt(byId("sup-backoff").value, 10) || 10),
      };
      const res = await apiFetch("/api/supervisor", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(payload),
      });
      if (res.ok && res.data && typeof res.data.status === "string") {
        state.supervisor = res.data;
        renderSupervisor();
        showToast("Crash recovery settings saved.", false);
      } else {
        showToast("Supervisor save failed: " + String((res.data && res.data.error) || res.status), true);
      }
    });
  }

  if (byId("admin-upsert-form")) {
    byId("refresh-admins-btn").addEventListener("click", loadAdmins);
    byId("admin-upsert-form").addEventListener("submit", async function (ev) {
      ev.preventDefault();
      const username = byId("admin-username").value.trim();
      const role = byId("admin-role").value;
      const token = byId("admin-token").value;
      const res = await apiFetch("/api/admins", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ username: username, role: role, token: token }),
      });
      if (res.ok) {
        byId("admin-username").value = "";
        byId("admin-token").value = "";
        showToast("Saved admin account " + username + " (" + role + ").", false);
        loadAdmins();
      } else {
        showToast("Admin save failed: " + String((res.data && res.data.error) || res.status), true);
      }
    });
  }
  byId("resmon-sort").addEventListener("change", function (ev) {
    state.resmonSort = String(ev.target.value || "avg_us");
    renderResmon();
  });
  byId("logs-level-filter").addEventListener("change", function (ev) {
    state.logsLevel = String(ev.target.value || "ALL");
    resetLogs();
  });
  byId("logs-target-filter").addEventListener("change", function (ev) {
    state.logsTarget = String(ev.target.value || "").trim();
    resetLogs();
  });
  byId("logs-message-search").addEventListener("input", renderLiveLogs);
  byId("logs-older-btn").addEventListener("click", function () {
    loadLogs(true);
  });
  byId("logs-pause-btn").addEventListener("click", function (ev) {
    state.logsPaused = !state.logsPaused;
    ev.currentTarget.textContent = state.logsPaused ? "Resume updates" : "Pause updates";
    if (!state.logsPaused) {
      loadLogs();
    }
  });
  byId("logs-clear-btn").addEventListener("click", function () {
    state.logs = [];
    renderLiveLogs();
  });

  byId("toggle-whitelist-only").addEventListener("click", function (ev) {
    const btn = ev.currentTarget;
    const nextVal = btn.getAttribute("aria-checked") !== "true";
    mutateWhitelist(
      { whitelist_only: nextVal },
      btn,
      nextVal ? "Server set to Whitelisted mode" : "Server set to Public mode"
    );
  });

  byId("whitelist-add-form").addEventListener("submit", async function (ev) {
    ev.preventDefault();
    const input = byId("whitelist-id-input");
    const id = input.value.trim();
    if (!id) {
      return;
    }
    await mutateWhitelist({ action: "add", identity_id: id }, null, "Added " + id + " to whitelist");
    input.value = "";
  });
  byId("player-search").addEventListener("input", renderPlayers);
  byId("resource-search").addEventListener("input", renderResources);
  byId("bans-search").addEventListener("input", renderBans);

  byId("slider-traffic").addEventListener("input", function (ev) {
    byId("val-traffic").textContent = String(ev.target.value) + "%";
  });
  byId("slider-peds").addEventListener("input", function (ev) {
    byId("val-peds").textContent = String(ev.target.value) + "%";
  });
  byId("world-apply-btn").addEventListener("click", applyWorldControls);

  byId("toggle-police").addEventListener("click", function (ev) {
    const btn = ev.currentTarget;
    const currentlyOn = btn.getAttribute("aria-checked") === "true";
    updateSwitchesPatch({ disable_wanted: currentlyOn }, btn, "Police & Wanted -> " + (!currentlyOn ? "ON" : "OFF"));
  });

  byId("toggle-story-purge").addEventListener("click", function (ev) {
    const btn = ev.currentTarget;
    const nextOn = btn.getAttribute("aria-checked") !== "true";
    updateSwitchesPatch(
      { disable_sp_criminal_profile: nextOn, disable_sp_story_hud: nextOn },
      btn,
      "Story Purge -> " + (nextOn ? "ON" : "OFF")
    );
  });

  byId("toggle-econ-override").addEventListener("click", function (ev) {
    const btn = ev.currentTarget;
    const nextOn = btn.getAttribute("aria-checked") !== "true";
    updateSwitchesPatch({ disable_sp_economy: nextOn }, btn, "Economy Override -> " + (nextOn ? "ON" : "OFF"));
  });

  byId("toggle-pvp").addEventListener("click", function (ev) {
    const btn = ev.currentTarget;
    const nextOn = btn.getAttribute("aria-checked") !== "true";
    btn.setAttribute("aria-checked", nextOn ? "true" : "false");
    applyWorldControls();
  });

  // A preset starts and stops add-ons for everyone on the server, so it takes a second click.
  document.querySelectorAll(".preset-apply-btn").forEach(function (btn) {
    let disarmTimer = 0;
    let label = btn.textContent;
    function disarm() {
      window.clearTimeout(disarmTimer);
      if (btn.dataset.armed === "1") {
        btn.dataset.armed = "";
        btn.textContent = label;
      }
    }
    btn.addEventListener("click", function () {
      const preset = btn.dataset.preset || "";
      if (!preset || btn.disabled) {
        return;
      }
      if (btn.dataset.armed !== "1") {
        label = btn.textContent;
        btn.dataset.armed = "1";
        btn.textContent = btn.dataset.startup === "true" ? "Click again to save" : "Click again to apply";
        disarmTimer = window.setTimeout(disarm, 4000);
        return;
      }
      disarm();
      applyPreset(preset, btn);
    });
    btn.addEventListener("blur", disarm);
  });

  document.querySelectorAll(".quick-cmd").forEach(function (btn) {
    btn.addEventListener("click", function () {
      runConsoleCommand(btn.dataset.cmd || "");
    });
  });

  document.querySelectorAll(".bot-cmd-btn").forEach(function (btn) {
    btn.addEventListener("click", async function () {
      const cmd = btn.dataset.botCmd || "";
      if (!cmd) {
        return;
      }
      const origText = btn.textContent;
      btn.disabled = true;
      btn.textContent = "Running…";
      try {
        const ok = await runConsoleCommand(cmd);
        showToast(ok ? "Done: " + cmd : "'" + cmd + "' failed. Check the console for details.", !ok);
      } finally {
        btn.disabled = false;
        btn.textContent = origText;
      }
    });
  });

  byId("console-clear-btn").addEventListener("click", function () {
    byId("console-output").replaceChildren();
    appendConsoleLine("Console cleared.", "sys");
  });

  byId("console-form").addEventListener("submit", function (ev) {
    ev.preventDefault();
    const input = byId("console-input");
    const cmd = input.value;
    input.value = "";
    runConsoleCommand(cmd);
  });

  byId("console-input").addEventListener("keydown", function (ev) {
    if (ev.key === "ArrowUp" && state.consoleHistory.length > 0) {
      ev.preventDefault();
      state.consoleHistoryIdx = Math.max(0, state.consoleHistoryIdx - 1);
      ev.target.value = state.consoleHistory[state.consoleHistoryIdx] || "";
    } else if (ev.key === "ArrowDown") {
      ev.preventDefault();
      state.consoleHistoryIdx = Math.min(state.consoleHistory.length, state.consoleHistoryIdx + 1);
      ev.target.value = state.consoleHistory[state.consoleHistoryIdx] || "";
    }
  });

  appendConsoleLine("AmericasM Live Server Console ready. Type 'help' or click a quick command.", "sys");

  function normalizeHexColor(raw, fallback) {
    const clean = String(raw || "").trim().replace(/^#/, "");
    if (/^[0-9a-fA-F]{6}$/.test(clean)) {
      return "#" + clean.toUpperCase();
    }
    return fallback;
  }

  function splitLinesBounded(raw, maxItems) {
    return String(raw || "")
      .split(/\r?\n/)
      .map(function (s) { return s.trim(); })
      .filter(function (s) { return s.length > 0; })
      .slice(0, maxItems);
  }

  function updateLoadingScreenPreview() {
    const titleEl = byId("ls-title");
    const subEl = byId("ls-subtitle");
    const accEl = byId("ls-accent-hex");
    const bgEl = byId("ls-bg-hex");
    const discEl = byId("ls-discord-url");
    const webEl = byId("ls-website-url");
    const tipsEl = byId("ls-tips");
    const preview = byId("ls-preview");
    if (!titleEl || !preview) {
      return;
    }
    const accent = normalizeHexColor(accEl.value, "#5B8E1C");
    const bg = normalizeHexColor(bgEl.value, "#171A21");
    preview.style.backgroundColor = bg;
    preview.style.borderColor = accent;
    const barFill = byId("ls-preview-bar-fill");
    if (barFill) {
      barFill.style.backgroundColor = accent;
    }
    byId("ls-preview-title").textContent = titleEl.value.trim() || "AmericasM Dedicated Server";
    byId("ls-preview-subtitle").textContent =
      subEl.value.trim() || "AmericasM multiplayer";
    const links = [];
    if (discEl.value.trim()) {
      links.push(discEl.value.trim());
    }
    if (webEl.value.trim()) {
      links.push(webEl.value.trim());
    }
    byId("ls-preview-links").textContent = links.join("  ·  ") || "No community links set";
    const tips = splitLinesBounded(tipsEl.value, 8);
    byId("ls-preview-tip").textContent =
      tips.length > 0 ? tips[0] : "Add a tip above to preview it here.";
  }

  function applyLoadingScreenToForm(cfg) {
    if (!cfg || typeof cfg !== "object") {
      return;
    }
    state.loadingScreen = cfg;
    const enabledEl = byId("ls-enabled");
    if (!enabledEl) {
      return;
    }
    enabledEl.checked = cfg.enabled !== false;
    byId("ls-title").value = String(cfg.title || "");
    byId("ls-subtitle").value = String(cfg.subtitle || "");
    const accent = normalizeHexColor(cfg.accent_hex, "#5B8E1C");
    const bg = normalizeHexColor(cfg.bg_hex, "#171A21");
    byId("ls-accent-hex").value = accent;
    byId("ls-accent-picker").value = accent;
    byId("ls-bg-hex").value = bg;
    byId("ls-bg-picker").value = bg;
    byId("ls-discord-url").value = String(cfg.discord_url || "");
    byId("ls-website-url").value = String(cfg.website_url || "");
    byId("ls-tips").value = Array.isArray(cfg.tips) ? cfg.tips.join("\n") : "";
    byId("ls-rules").value = Array.isArray(cfg.rules) ? cfg.rules.join("\n") : "";
    updateLoadingScreenPreview();
  }

  async function fetchLoadingScreenEndpoint(options) {
    let res = await apiFetch("/api/loading-screen", options);
    if (res.status === 404) {
      res = await apiFetch("/v1/loading-screen", options);
    }
    return res;
  }

  async function loadLoadingScreen() {
    if (!byId("ls-form")) {
      return;
    }
    try {
      const res = await fetchLoadingScreenEndpoint();
      if (res.ok && res.data) {
        applyLoadingScreenToForm(res.data);
      }
    } catch (_) {
      updateLoadingScreenPreview();
    }
  }

  if (byId("ls-form")) {
    ["ls-title", "ls-subtitle", "ls-accent-hex", "ls-bg-hex", "ls-discord-url", "ls-website-url", "ls-tips", "ls-rules"].forEach(function (id) {
      const el = byId(id);
      if (el) {
        el.addEventListener("input", updateLoadingScreenPreview);
      }
    });
    byId("ls-accent-picker").addEventListener("input", function (ev) {
      byId("ls-accent-hex").value = String(ev.target.value || "#5B8E1C").toUpperCase();
      updateLoadingScreenPreview();
    });
    byId("ls-bg-picker").addEventListener("input", function (ev) {
      byId("ls-bg-hex").value = String(ev.target.value || "#171A21").toUpperCase();
      updateLoadingScreenPreview();
    });
    byId("ls-reload-btn").addEventListener("click", function () {
      loadLoadingScreen();
      showToast("Loading screen settings reloaded.", false);
    });
    byId("ls-form").addEventListener("submit", async function (ev) {
      ev.preventDefault();
      const payload = {
        enabled: Boolean(byId("ls-enabled").checked),
        title: byId("ls-title").value.trim(),
        subtitle: byId("ls-subtitle").value.trim(),
        accent_hex: normalizeHexColor(byId("ls-accent-hex").value, "#5B8E1C"),
        bg_hex: normalizeHexColor(byId("ls-bg-hex").value, "#171A21"),
        discord_url: byId("ls-discord-url").value.trim(),
        website_url: byId("ls-website-url").value.trim(),
        tips: splitLinesBounded(byId("ls-tips").value, 8),
        rules: splitLinesBounded(byId("ls-rules").value, 8),
      };
      try {
        const res = await fetchLoadingScreenEndpoint({
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify(payload),
        });
        if (res.ok) {
          const updated = (res.data && res.data.loading_screen) || payload;
          applyLoadingScreenToForm(updated);
          const savedNote = res.data && res.data.saved_file ? " (saved to server.toml)" : " (current session only)";
          showToast("Loading screen updated" + savedNote, false);
        } else {
          showToast("Save failed: " + String((res.data && res.data.error) || res.status), true);
        }
      } catch (e) {
        if (e.message !== "unauthorized") {
          showToast("Loading screen save error: " + e.message, true);
        }
      }
    });
    updateLoadingScreenPreview();
  }

  byId("announce-form").addEventListener("submit", async function (ev) {
    ev.preventDefault();
    const input = byId("announce-input");
    const msg = input.value.trim();
    if (!msg) {
      return;
    }
    try {
      const res = await apiFetch("/api/announce", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ message: msg }),
      });
      if (res.ok) {
        input.value = "";
        showToast("Announcement recorded: " + msg, false);
        loadAudit();
      } else {
        showToast("Announcement failed: " + String((res.data && res.data.error) || res.status), true);
      }
    } catch (e) {
      if (e.message !== "unauthorized") {
        showToast("Announcement error: " + e.message, true);
      }
    }
  });

  byId("modal-cancel").addEventListener("click", closeActionModal);
  byId("modal-form").addEventListener("submit", async function (ev) {
    ev.preventDefault();
    const pending = state.pendingModal;
    if (!pending) {
      return;
    }
    const rawVal = byId("modal-reason").value.trim();
    const pid = Number(pending.player.id);
    const confirmBtn = byId("modal-confirm");
    if (confirmBtn.disabled) {
      return;
    }

    if (pending.kind === "givecash" || pending.kind === "bucket") {
      const isCash = pending.kind === "givecash";
      const amount = isCash
        ? Math.max(1, Math.floor(Number(rawVal) || 0))
        : Math.max(0, Math.floor(Number(rawVal) || 0));
      confirmBtn.disabled = true;
      const ok = await runConsoleCommand((isCash ? "givecash " : "bucket ") + pid + " " + amount);
      confirmBtn.disabled = false;
      if (ok) {
        showToast(
          isCash ? "Gave $" + amount + " to #" + pid + "." : "Moved #" + pid + " to routing bucket " + amount + ".",
          false
        );
        closeActionModal();
      } else {
        showToast(
          (isCash ? "Couldn't give money to #" : "Couldn't move #") + pid + ". Check the console for details.",
          true
        );
      }
      return;
    }

    const endpoint =
      pending.kind === "ban"
        ? "/api/ban"
        : pending.kind === "warn"
          ? "/api/warn"
          : "/api/kick";
    const bodyObj = { player_id: pid, reason: rawVal };
    if (pending.kind === "ban") {
      const duration = byId("modal-duration").value;
      if (!["0", "15", "60", "360", "1440", "10080", "43200"].includes(duration)) {
        showToast("Choose a ban duration.", true);
        return;
      }
      if (duration !== "0") {
        bodyObj.minutes = Number(duration);
      }
    }
    confirmBtn.disabled = true;
    try {
      const res = await apiFetch(endpoint, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(bodyObj),
      });
      if (res.ok) {
        const verb =
          pending.kind === "ban"
            ? "Banned #"
            : pending.kind === "warn"
              ? "Warning queued for #"
              : "Kicked #";
        showToast(verb + pid + " (" + rawVal + ")", false);
        closeActionModal();
        refreshAll();
      } else {
        showToast(
          pending.kind + " failed: " + String((res.data && res.data.error) || res.status),
          true
        );
      }
    } catch (e) {
      if (e.message !== "unauthorized") {
        showToast("Action error: " + e.message, true);
      }
    } finally {
      confirmBtn.disabled = false;
    }
  });

  async function triggerHotBackup() {
    if (!hasCapability("backup.create")) {
      return;
    }
    const btn = byId("backup-now-btn");
    const badge = byId("backup-status-badge");
    const receipt = byId("backup-receipt");
    if (btn) btn.disabled = true;
    try {
      const res = await apiFetch("/api/backup", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: "{}",
      });
      if (res.ok && res.data && res.data.ok !== false) {
        const savedPath = String(res.data.path || res.data.file || "backup created");
        if (badge) {
          badge.textContent = "Verified receipt";
          badge.className = "badge badge-ok";
        }
        if (receipt) {
          receipt.textContent = savedPath + " (" + new Date().toISOString() + ")";
        }
        showToast("Hot backup saved: " + savedPath, false);
        loadAudit();
      } else {
        const errMsg = String((res.data && res.data.error) || ("HTTP " + res.status));
        if (badge) {
          badge.textContent = "Failed";
          badge.className = "badge badge-danger";
        }
        if (receipt) {
          receipt.textContent = "Backup failed: " + errMsg;
        }
        showToast("Backup failed: " + errMsg, true);
      }
    } catch (error) {
      reportFailure(error);
    } finally {
      if (btn) btn.disabled = false;
    }
  }

  byId("backup-now-btn").addEventListener("click", triggerHotBackup);

  // Check existing HttpOnly session on boot.
  (async function init() {
    try {
      const res = await fetch("/api/session", { credentials: "same-origin", cache: "no-store" });
      if (res.ok) {
        const info = await res.json();
        enterAppShell(info);
        return;
      }
    } catch (error) {
      enterLoginScreen("Unable to check the session. Sign in again.");
      return;
    }
    enterLoginScreen("");
  })();
})();
