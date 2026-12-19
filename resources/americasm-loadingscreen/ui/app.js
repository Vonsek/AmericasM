"use strict";

// AmericasM Customizable NUI Loading Screen controller.
// Safe DOM only (zero innerHTML, zero eval, zero CSS gradients).
(function () {
  const startedAt = Date.now();
  let tips = [
    "Press F8 to open the console.",
    "Press T to chat. Hold N to talk to nearby players.",
    "Hold Z to see who is online.",
  ];
  let tipIndex = 0;
  let closed = false;
  let elapsedTimer = null;
  const MAX_ELAPSED_SECS = 300;

  function stopElapsedTimer() {
    if (elapsedTimer !== null) {
      window.clearInterval(elapsedTimer);
      elapsedTimer = null;
    }
  }

  function shutdownScreen() {
    closed = true;
    stopElapsedTimer();
    const root = byId("ls-root");
    if (root) {
      root.classList.add("hidden");
    }
  }

  function byId(id) {
    return document.getElementById(id);
  }

  function sanitizeHex(raw, fallback) {
    const clean = String(raw || "").trim().replace(/^#/, "");
    return /^[0-9a-fA-F]{6}$/.test(clean) ? "#" + clean.toUpperCase() : fallback;
  }

  function applyAccessibility(profile) {
    if (!profile || typeof profile !== "object") {
      return;
    }
    const root = document.documentElement;
    const rawScale = Number(profile.textScale);
    const scale = Number.isFinite(rawScale) ? Math.max(0.85, Math.min(1.5, rawScale)) : 1;
    const rawInset = Number(profile.safeAreaInsetPx);
    const inset = Number.isFinite(rawInset) ? Math.max(0, Math.min(64, Math.round(rawInset))) : 0;
    root.style.setProperty("--ui-text-scale", String(scale));
    root.style.setProperty("--ui-safe-inset", String(inset) + "px");
    if (profile.highContrast) {
      root.setAttribute("data-high-contrast", "true");
    } else {
      root.removeAttribute("data-high-contrast");
    }
    if (profile.reducedMotion) {
      root.setAttribute("data-reduced-motion", "true");
    } else {
      root.removeAttribute("data-reduced-motion");
    }
  }

  function applyConfig(cfg) {
    if (!cfg || typeof cfg !== "object") {
      return;
    }
    const root = byId("ls-root");
    if (cfg.enabled === false) {
      // A server can enable the screen again until loading:shutdown.
      root.classList.add("hidden");
      stopElapsedTimer();
      return;
    }
    root.classList.remove("hidden");
    startElapsedTimer();

    const accent = sanitizeHex(cfg.accent_hex, "#5B8E1C");
    const bg = sanitizeHex(cfg.bg_hex, "#171A21");
    document.documentElement.style.setProperty("--ls-accent", accent);
    document.documentElement.style.setProperty("--ls-bg", bg);

    if (typeof cfg.title === "string" && cfg.title.trim()) {
      byId("ls-title").textContent = cfg.title.trim();
    }
    if (typeof cfg.subtitle === "string") {
      byId("ls-subtitle").textContent = cfg.subtitle.trim();
    }

    if (Array.isArray(cfg.tips) && cfg.tips.length > 0) {
      tips = cfg.tips.map(String).filter(function (s) { return s.trim().length > 0; });
      tipIndex = 0;
      if (tips.length > 0) {
        byId("ls-tip-text").textContent = tips[0];
      }
    }

    if (Array.isArray(cfg.rules) && cfg.rules.length > 0) {
      const list = byId("ls-rules-list");
      const frag = document.createDocumentFragment();
      cfg.rules.slice(0, 8).forEach(function (rule) {
        const text = String(rule || "").trim();
        if (!text) {
          return;
        }
        const li = document.createElement("li");
        li.textContent = text;
        frag.appendChild(li);
      });
      list.replaceChildren(frag);
    }

    const linksWrap = byId("ls-links");
    const frag = document.createDocumentFragment();
    if (typeof cfg.discord_url === "string" && cfg.discord_url.trim()) {
      const b = document.createElement("span");
      b.className = "ls-badge";
      b.textContent = "Discord · " + cfg.discord_url.trim();
      frag.appendChild(b);
    }
    if (typeof cfg.website_url === "string" && cfg.website_url.trim()) {
      const b = document.createElement("span");
      b.className = "ls-badge";
      b.textContent = "Website · " + cfg.website_url.trim();
      frag.appendChild(b);
    }
    linksWrap.replaceChildren(frag);
  }

  function applyProgress(msg) {
    const pct = Math.max(0, Math.min(100, Math.round(Number(msg.pct) || 0)));
    const synced = Number(msg.synced) || 0;
    const total = Number(msg.total) || 0;
    let label = String(msg.stage || "Connecting");
    if (total > 0) {
      label += " (" + Math.min(synced, total) + "/" + total + ")";
    }
    byId("ls-stage").textContent = label;
    byId("ls-pct").textContent = String(pct) + "%";
    byId("ls-bar-fill").style.width = String(pct) + "%";
  }

  window.addEventListener("message", function (ev) {
    const data = ev && ev.data;
    if (closed || !data || typeof data !== "object") {
      return;
    }
    if (data.type === "ui:accessibility") {
      applyAccessibility(data);
    } else if (data.type === "loading:config") {
      let merged = {};
      if (typeof data.raw_json === "string" && data.raw_json.trim()) {
        try {
          merged = JSON.parse(data.raw_json);
          if (!merged || typeof merged !== "object" || Array.isArray(merged)) return;
        } catch (error) {
          console.warn("Could not read the loading screen settings.", error);
          return;
        }
      } else if (data.config && typeof data.config === "object") {
        merged = Object.assign({}, data.config);
      }
      if (typeof data.links_json === "string" && data.links_json.trim()) {
        try {
          const links = JSON.parse(data.links_json);
          if (!merged.discord_url && links.discord_url) {
            merged.discord_url = links.discord_url;
          }
          if (!merged.website_url && links.website_url) {
            merged.website_url = links.website_url;
          }
        } catch (error) {
          console.warn("Could not read the server links.", error);
        }
      }
      if ((!Array.isArray(merged.tips) || merged.tips.length === 0) && Array.isArray(data.tips) && data.tips.length > 0) {
        merged.tips = data.tips;
      }
      if ((!Array.isArray(merged.rules) || merged.rules.length === 0) && Array.isArray(data.rules) && data.rules.length > 0) {
        merged.rules = data.rules;
      }
      applyConfig(merged);
    } else if (data.type === "loading:progress") {
      applyProgress(data);
    } else if (data.type === "loading:shutdown") {
      shutdownScreen();
    }
  });

  window.addEventListener("pagehide", stopElapsedTimer);
  window.addEventListener("beforeunload", stopElapsedTimer);
  window.addEventListener("unload", stopElapsedTimer);

  function startElapsedTimer() {
    if (!closed && elapsedTimer === null && Date.now() - startedAt < MAX_ELAPSED_SECS * 1000) {
      elapsedTimer = window.setInterval(updateElapsed, 1000);
    }
  }

  function updateElapsed() {
    const root = byId("ls-root");
    if (closed || !root || root.classList.contains("hidden")) {
      stopElapsedTimer();
      return;
    }
    const secs = Math.floor((Date.now() - startedAt) / 1000);
    if (secs >= MAX_ELAPSED_SECS) {
      stopElapsedTimer();
      return;
    }
    const mm = String(Math.floor(secs / 60)).padStart(2, "0");
    const ss = String(secs % 60).padStart(2, "0");
    const elapsedEl = byId("ls-elapsed");
    if (elapsedEl) {
      elapsedEl.textContent = "Elapsed " + mm + ":" + ss;
    }
    if (tips.length > 0) {
      const nextIdx = Math.floor(secs / 4) % tips.length;
      if (nextIdx !== tipIndex) {
        tipIndex = nextIdx;
        const tipEl = byId("ls-tip-text");
        if (tipEl) {
          tipEl.textContent = tips[tipIndex];
        }
      }
    }
  }

  startElapsedTimer();
})();
