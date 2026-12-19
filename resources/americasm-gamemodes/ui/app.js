"use strict";

// Game modes NUI: the Page Up menu, the round HUD, results and the vote.
// No inline scripts, no eval, no innerHTML; messages only from the host shell.
(function () {
  const ORIGIN = "https://americasm-nui.local";
  const STATE_TEXT = {
    waiting: "Waiting for players",
    countdown: "Starting",
    running: "Live",
    results: "Results",
    voting: "Vote",
  };
  let nextReqId = 1;
  let hud = null;
  let hudAt = 0;
  let menuOpen = false;
  let checkpoint = null;

  function byId(id) {
    return document.getElementById(id);
  }

  function el(tag, cls, text) {
    const node = document.createElement(tag);
    if (cls) node.className = cls;
    if (text !== undefined && text !== null) node.textContent = String(text);
    return node;
  }

  function clear(node) {
    while (node.firstChild) node.removeChild(node.firstChild);
  }

  function postNui(callbackName, payload) {
    const envelope = { callback: callbackName, reqId: nextReqId++, payload: payload || {} };
    if (window.parent && window.parent !== window) {
      window.parent.postMessage(envelope, ORIGIN);
    } else if (window.chrome && window.chrome.webview && typeof window.chrome.webview.postMessage === "function") {
      window.chrome.webview.postMessage(JSON.stringify(envelope));
    }
  }

  function clock(secs) {
    const s = Math.max(0, Math.floor(Number(secs) || 0));
    return Math.floor(s / 60) + ":" + String(s % 60).padStart(2, "0");
  }

  function secondsLeft() {
    if (!hud || typeof hud.timeLeft !== "number") return null;
    return Math.max(0, hud.timeLeft - (Date.now() - hudAt) / 1000);
  }

  // ---- Menu ------------------------------------------------------------------------------

  function showMenu(open) {
    menuOpen = open;
    byId("menu").classList.toggle("hidden", !open);
  }

  function renderModes(list, inLobby) {
    const box = byId("mode-list");
    clear(box);
    (Array.isArray(list) ? list : []).forEach(function (m) {
      if (!m || typeof m.id !== "string") return;
      const card = el("button", "mode");
      card.type = "button";
      card.appendChild(el("span", "name", m.label || m.id));
      card.appendChild(el("span", "desc", m.description || ""));
      const people = m.minPlayers > 1 ? m.minPlayers + "-" + m.maxPlayers + " players" : "Up to " + m.maxPlayers + " players";
      const busy = (m.playing || 0) + (m.waiting || 0);
      card.appendChild(el("span", "meta", people + (busy > 0 ? " · " + busy + " in game" : "")));
      card.appendChild(el("span", "play", inLobby ? "Switch" : "Play"));
      card.addEventListener("click", function () {
        postNui("join", { id: m.id });
      });
      box.appendChild(card);
    });
    byId("leave-btn").classList.toggle("hidden", !inLobby);
  }

  // ---- HUD -------------------------------------------------------------------------------

  function renderHud() {
    const root = byId("hud");
    if (!hud) {
      root.classList.add("hidden");
      // The results card sits outside the HUD box: close it too when the lobby ends.
      renderResults();
      return;
    }
    root.classList.remove("hidden");
    byId("hud-mode").textContent = hud.label || hud.mode || "";
    const state = byId("hud-state");
    state.textContent = STATE_TEXT[hud.state] || hud.state;
    state.classList.toggle("wait", hud.state !== "running");
    let goal = hud.goal || "";
    if (hud.state === "waiting") {
      goal = hud.players + " of " + hud.minPlayers + " players. The round starts when enough join.";
    } else if (hud.state === "countdown") {
      goal = "Get ready. " + (hud.goal || "");
    }
    byId("hud-goal").textContent = goal;
    tickTimer();

    const teams = byId("hud-teams");
    clear(teams);
    if (Array.isArray(hud.teams)) {
      teams.classList.remove("hidden");
      hud.teams.forEach(function (t) {
        const cls = "team " + t.id + (hud.myTeam === t.id ? " mine" : "");
        teams.appendChild(el("div", cls, t.label + "  " + t.score));
      });
    } else {
      teams.classList.add("hidden");
    }

    const cp = byId("hud-cp");
    if (checkpoint && hud.state === "running") {
      cp.classList.remove("hidden");
      cp.textContent = "Checkpoint " + checkpoint.index + " / " + checkpoint.total + ": " + (checkpoint.label || "");
    } else {
      cp.classList.add("hidden");
    }

    const board = byId("hud-board");
    clear(board);
    const rows = Array.isArray(hud.board) ? hud.board.slice(0, 5) : [];
    rows.forEach(function (r, i) {
      const li = el("li", r.id === hud.me ? "me" : "");
      li.appendChild(el("span", "pos", i + 1));
      const who = el("span", "who");
      if (r.team) who.appendChild(el("span", "dot " + r.team));
      who.appendChild(document.createTextNode(r.name || "Player " + r.id));
      li.appendChild(who);
      li.appendChild(el("span", "pts", r.note && hud.mode === "race" ? r.note : r.score));
      board.appendChild(li);
    });

    renderResults();
  }

  function tickTimer() {
    const left = secondsLeft();
    byId("hud-timer").textContent = left === null ? "" : clock(Math.ceil(left));
    const vt = byId("vote-timer");
    if (vt) vt.textContent = left === null || !hud || hud.state !== "voting" ? "" : "(" + Math.ceil(left) + "s)";
  }

  // ---- Results and vote ------------------------------------------------------------------

  function renderResults() {
    const box = byId("results");
    const show = hud && hud.results && (hud.state === "results" || hud.state === "voting");
    box.classList.toggle("hidden", !show);
    if (!show) return;
    const res = hud.results;
    let title = res.label + " results";
    if (res.winnerTeam) title = (res.winnerTeam === "red" ? "Red" : "Blue") + " team wins";
    else if (res.players && res.players[0]) title = res.players[0].name + " wins";
    byId("results-title").textContent = title;
    byId("results-sub").textContent = res.label;
    byId("results-col").textContent = res.mode === "race" ? "Time" : "Score";
    const body = byId("results-rows");
    clear(body);
    (res.players || []).forEach(function (p) {
      const tr = el("tr", (p.id === hud.me ? "me " : "") + (p.place === 1 ? "first" : ""));
      tr.appendChild(el("td", "", p.place));
      const who = el("td");
      if (p.team) who.appendChild(el("span", "dot " + p.team));
      who.appendChild(document.createTextNode(p.name));
      tr.appendChild(who);
      tr.appendChild(el("td", "", res.mode === "race" ? p.note || "-" : p.score));
      tr.appendChild(el("td", "", p.kills));
      tr.appendChild(el("td", "", p.deaths));
      body.appendChild(tr);
    });

    const vote = byId("vote");
    const options = byId("vote-options");
    clear(options);
    if (hud.state === "voting" && Array.isArray(hud.vote)) {
      vote.classList.remove("hidden");
      hud.vote.forEach(function (o, i) {
        const b = el("button", "vote-option" + (hud.myVote === o.id ? " picked" : ""));
        b.type = "button";
        b.appendChild(el("span", "n", i + 1 + ". " + o.label));
        b.appendChild(el("span", "v", o.votes === 1 ? "1 vote" : o.votes + " votes"));
        b.addEventListener("click", function () {
          hud.myVote = o.id;
          postNui("vote", { id: o.id });
          renderResults();
        });
        options.appendChild(b);
      });
    } else {
      vote.classList.add("hidden");
    }
  }

  // ---- Messages --------------------------------------------------------------------------

  function handleMessage(msg) {
    if (!msg || typeof msg !== "object") return;
    if (msg.action === "menu") {
      showMenu(msg.open === true);
    } else if (msg.action === "modes") {
      renderModes(msg.modes, msg.inLobby === true);
    } else if (msg.action === "hud") {
      hud = msg.hud && typeof msg.hud === "object" ? msg.hud : null;
      hudAt = Date.now();
      if (!hud) checkpoint = null;
      renderHud();
    } else if (msg.action === "checkpoint") {
      checkpoint = msg.checkpoint && typeof msg.checkpoint === "object" ? msg.checkpoint : null;
      renderHud();
    }
  }

  function wire() {
    byId("leave-btn").addEventListener("click", function () {
      postNui("leave", {});
    });
    byId("menu").addEventListener("click", function (ev) {
      if (ev.target === byId("menu")) postNui("close", {});
    });
    document.addEventListener("keydown", function (ev) {
      if (ev.key === "Escape" || (ev.key === "PageUp" && !ev.repeat && menuOpen)) {
        ev.preventDefault();
        postNui("close", {});
        return;
      }
      // 1-3 vote while the vote is up.
      if (hud && hud.state === "voting" && Array.isArray(hud.vote)) {
        const n = Number(ev.key);
        if (Number.isInteger(n) && n >= 1 && n <= hud.vote.length) {
          hud.myVote = hud.vote[n - 1].id;
          postNui("vote", { id: hud.myVote });
          renderResults();
        }
      }
    });
    setInterval(tickTimer, 250);
  }

  window.addEventListener("message", function (event) {
    if (event.origin !== window.location.origin && event.origin !== ORIGIN) return;
    if (event.source !== window.parent) return;
    handleMessage(event.data);
  });
  if (window.chrome && window.chrome.webview) {
    window.chrome.webview.addEventListener("message", function (event) {
      handleMessage(event.data);
    });
  }

  document.addEventListener("DOMContentLoaded", wire);
})();
