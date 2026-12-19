// Run with Node and Playwright installed in the test environment. No panel process or network.
const { before, after, test } = require("node:test");
const assert = require("node:assert/strict");
const { chromium } = require("playwright");
const fs = require("node:fs");
const path = require("node:path");

const web = path.resolve(__dirname, "../web");
const csp = fs.readFileSync(path.resolve(__dirname, "../src/http.rs"), "utf8")
  .match(/STRICT_CSP_HEADER: &str = "([^"]+)"/)[1];
let browser;
before(async () => {
  browser = await chromium.launch({ channel: process.env.BROWSER_CHANNEL });
});
after(async () => { await browser.close(); });

const status = {
  name: "Harbor City", profile: "high", players: 27, max_players: 64, bots: 8,
  whitelist_only: false, active_bans: 2, tick_rate_hz: 30, server_tick: 91070, running_resources: 18,
  uptime_secs: 26310, capacity: [
    { name: "Vehicles", used: 86, cap: 200 }, { name: "Objects", used: 145, cap: 400 },
  ],
};
const resources = ["americasm-core-ui", "americasm-welcome", "americasm-chat", "americasm-lib"]
  .map((name, i) => ({ name, state: "running", tick_us: 24 + i, memory_bytes: 409600 }));
const fixtures = {
  status,
  players: ["Kai", "Reese", "Alma"].map((nickname, i) => ({
    id: i + 1, nickname, identity_id: "sample-identity-" + i, ping_ms: 24 + 3*i, rtt_ms: 24 + 3*i,
  })),
  resources: { resources }, world: { active_preset: "freeroam" },
  resmon: { tick_rate_hz: 30, tick_ema_us: 125, tick_p99_us: 231, resources: [] },
  admins: [], bans: [], audit: [], logs: { entries: [] },
  "loading-screen": { enabled: true, title: status.name, subtitle: "Community roleplay" },
};

async function panel(t, width, role = "superadmin", overrides = {}) {
  const page = await browser.newPage({ viewport: { width, height: 900 }, reducedMotion: "reduce" });
  const errors = [];
  t.after(async () => {
    await page.close();
    assert.deepEqual(errors, []);
  });
  page.on("pageerror", e => errors.push(e.message));
  page.on("console", msg => {
    if (msg.type() === "error" && msg.text().includes("Content Security Policy")) errors.push(msg.text());
  });
  page.setDefaultTimeout(4000);
  await page.route("**/*", async route => {
    const url = new URL(route.request().url());
    if (url.origin !== "http://panel.test") return route.abort();
    if (url.pathname === "/api/session") {
      if (!role) return route.fulfill({ status: 401, json: {} });
      return route.fulfill({ json: { authenticated: Boolean(role), username: "operator", role } });
    }
    if (url.pathname.startsWith("/api/")) {
      const key = url.pathname.slice(5);
      if (overrides[key]) return route.fulfill(overrides[key]);
      return route.fulfill({ json: fixtures[key] || {} });
    }
    const file = path.resolve(web, "." + url.pathname);
    if (!file.startsWith(web + path.sep) || !fs.existsSync(file)) return route.fulfill({ status: 404 });
    return route.fulfill({ path: file, headers: { "Content-Security-Policy": csp } });
  });
  await page.goto("http://panel.test/index.html");
  await page.locator(role ? "#app-shell" : "#login-form").waitFor();
  if (role) await page.waitForFunction(() => document.getElementById("status-text").textContent.includes("Live") ||
    document.getElementById("status-dot").classList.contains("err"));
  await page.evaluate(() => document.fonts.ready);
  return page;
}

async function capture(page, name) {
  const dir = process.env.AMERICASM_UI_CAPTURE;
  if (dir) await page.screenshot({path: path.join(dir, name + "-" + page.viewportSize().width + ".png")});
}

test("login is reachable at phone width", async t => {
  const page = await panel(t, 320, null);
  await capture(page, "login");
  assert.ok(await page.locator("#login-token").isVisible());
  assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth));
});

test("the login cover loads locally under the panel security policy", async t => {
  const page = await panel(t, 1440, null);
  const loaded = await page.evaluate(() => performance.getEntriesByName(location.origin + "/assets/causeway.webp").length);
  assert.equal(loaded, 1);
  await capture(page, "login");
});

test("viewers are not offered commands reserved for the console", async t => {
  const page = await panel(t, 1280, "viewer");
  assert.equal(await page.locator(".bot-cmd-btn:visible").count(), 0);
  assert.equal(await page.locator("#announce-form").isVisible(), false);
  assert.equal(await page.locator("#nav-admins-btn").isVisible(), false);
});

test("offline startup does not display placeholder telemetry as measurements", async t => {
  const page = await panel(t, 920, "superadmin", {status: {status: 503, json: {}}});
  assert.equal(await page.locator("#kpi-tick-hz").innerText(), "—");
  assert.equal(await page.locator("#kpi-players").innerText(), "—");
});

test("a private server is marked before opening its access settings", async t => {
  const page = await panel(t, 1024, "superadmin", {
    status: { json: { ...status, whitelist_only: true, tick_rate_hz: 0 } },
  });
  assert.equal(await page.locator("#access-mode-badge").innerText(), "Whitelisted");
  assert.equal(await page.locator("#kpi-tick-hz").innerText(), "0 Hz");
});

test("mobile navigation moves keyboard focus in and back out", async t => {
  const page = await panel(t, 375);
  const menu = page.locator("#mobile-nav-toggle");
  await menu.focus();
  await page.keyboard.press("Enter");
  assert.ok(await page.locator("#panel-nav").evaluate(nav => nav.contains(document.activeElement)));
  await page.keyboard.press("Escape");
  assert.equal(await menu.getAttribute("aria-expanded"), "false");
  assert.ok(await menu.evaluate(button => button === document.activeElement));
});

test("long names and capacity lists stay inside the dashboard", async t => {
  const page = await panel(t, 320, "superadmin", {
    status: { json: { ...status, name: "R".repeat(96), capacity: Array(12).fill(status.capacity[0]) } },
  });
  assert.equal(await page.locator("#kpi-capacity .badge").count(), 12);
  assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth));
});

test("desktop dashboard actions share a baseline and top edge", async t => {
  const page = await panel(t, 1440);
  const items = await page.locator(".quick-actions .panel-card").evaluateAll(cards =>
    cards.map(card => [card.getBoundingClientRect().top, card.getBoundingClientRect().bottom]));
  assert.equal(items.length, 2);
  assert.deepEqual(items[0], items[1]);
});

test("mobile player controls are labelled and fit the table without horizontal panning", async t => {
  const page = await panel(t, 375);
  await page.locator("#mobile-nav-toggle").click();
  await page.locator('[data-view="players"]').click();
  const table = page.locator("#players-tbody");
  const widths = await table.evaluate(body => {
    const wrap = body.closest(".table-wrap");
    return [wrap.scrollWidth, wrap.clientWidth];
  });
  assert.equal(widths[0], widths[1]);
  assert.equal(await table.locator("tr:first-child td[data-label]").count(), 6);
  assert.ok(await table.locator("button:visible").count() > 0);
});

for (const width of [320, 375, 820, 1024, 1440]) {
  test("all panel views at " + width, async t => {
    const page = await panel(t, width);
    assert.equal(await page.locator("#kpi-players").innerText(), "27 / 64");
    assert.equal(await page.locator(".bot-cmd-btn:visible").count(), 5);
    const coreViews = ["dashboard", "presets", "players", "resources", "resmon", "bans",
      "whitelist", "console", "schedule", "switches", "admins", "audit"];
    const dynamicViews = [
      ["#nav-server-rules-btn", "server-rules"],
      ["#ops-nav-resource-config", "ops-resource-config"],
      ["#ops-nav-webhooks", "ops-webhooks"],
      ["#mm-nav-btn", "map-markers"],
      ["#nav-approvals-btn", "approvals"],
      ["#nav-temp-perms-btn", "temp-perms"],
      ["#ops-nav-live-overview", "ops-live-overview"],
    ];
    const core = coreViews.map(view => ['.nav-btn[data-view="' + view + '"]', view]);
    const views = [...core, ...dynamicViews];
    assert.equal(await page.locator("#panel-nav .nav-btn").count(), views.length);
    const overflow = [];
    async function navigate([selector, view]) {
      const menu = page.locator("#mobile-nav-toggle");
      const mobile = await menu.isVisible();
      if (mobile && await menu.getAttribute("aria-expanded") !== "true") await menu.click();
      const button = page.locator(selector);
      assert.equal(await button.count(), 1, selector);
      await button.click();
      await page.locator("#view-" + view).waitFor();
      assert.equal(await page.locator("main.main > section.view:visible").count(), 1, view);
      assert.equal(await button.getAttribute("aria-current"), "page", view);
      if (mobile) assert.equal(await menu.getAttribute("aria-expanded"), "false", view);
      await capture(page, view);
      const size = await page.evaluate(() => document.documentElement.scrollWidth);
      if (size > width) overflow.push({view, size});
    }
    for (const entry of core) await navigate(entry);
    for (const entry of dynamicViews) {
      await navigate(entry);
      await navigate(core[0]);
    }
    assert.deepEqual(overflow, []);
  });
}

test("capacity badges match the configured slots, independent of the profile", async t => {
  for (const [profile, max_players, label] of [["high", 32, "High · 32 slots"], ["standard", 96, "Standard · 96 slots"]]) {
    const page = await panel(t, 1280, "superadmin", {
      status: { json: { ...status, profile, max_players } },
    });
    for (const selector of ["#profile-badge", "#switches-profile-badge"]) {
      assert.equal(await page.locator(selector).textContent(), label);
    }
    assert.equal(await page.locator("#kpi-players").innerText(), "27 / " + max_players);
  }
});

test("a missing performance report clears stale measurements", async t => {
  const page = await panel(t, 1280);
  await page.locator('[data-view="resmon"]').click();
  await page.waitForFunction(() => document.getElementById("resmon-tick-hz").textContent.includes("30 Hz"));
  await page.route("**/api/resmon", route => route.fulfill({ status: 503, json: {} }));
  const reply = page.waitForResponse(r => r.url().endsWith("/api/resmon") && r.status() === 503);
  await page.locator("#refresh-resmon-btn").click();
  await reply;
  await page.waitForFunction(() => document.querySelector("#resmon-tbody").textContent.includes("unavailable"));
  for (const id of ["nav-resmon-pill", "resmon-tick-ema", "resmon-tick-p99", "resmon-tick-hz",
    "resmon-tick-seq", "resmon-entities", "resmon-state-bags"]) {
    assert.equal(await page.locator("#" + id).textContent(), "—");
  }
});

test("partial reports keep zero values without inventing tick rates or populations", async t => {
  const page = await panel(t, 1280, "superadmin", {
    resmon: { json: {tick_ema_us: 0, tick_rate_hz: 0, state_bag_count: 0, resources: []} },
  });
  await page.locator('[data-view="resmon"]').click();
  await page.waitForFunction(() => document.getElementById("resmon-state-bags").textContent === "0");
  assert.equal(await page.locator("#resmon-tick-hz").textContent(), "0 Hz target");
  assert.equal(await page.locator("#resmon-entities").textContent(), "—");
  assert.equal(await page.locator("#resmon-tick-p99").textContent(), "—");
});

test("an outdated server shows the update banner and its version (#290)", async t => {
  const page = await panel(t, 1280, "superadmin", {
    status: { json: Object.assign({}, status, {
      version: "3.6.0",
      update: { running: "3.6.0", latest: "3.6.3", behind: true, disabled: false, last_error: null,
        last_check_unix: 1797600000, url: "https://github.com/Vonsek/AmericasM/releases/tag/v3.6.3" },
    }) },
  });
  const banner = page.locator("#update-banner");
  await banner.waitFor();
  assert.match(await banner.textContent(), /AmericasM 3\.6\.3 is out; this server runs 3\.6\.0/);
  assert.equal(await banner.locator("a").getAttribute("href"),
    "https://github.com/Vonsek/AmericasM/releases/tag/v3.6.3");
  assert.equal(await page.locator("#version-badge").textContent(), "v3.6.0");
  await capture(page, "update-banner");
});

test("an up-to-date server shows no update banner", async t => {
  const page = await panel(t, 1280, "superadmin", {
    status: { json: Object.assign({}, status, {
      version: "3.6.3",
      update: { running: "3.6.3", latest: "3.6.3", behind: false, disabled: false, last_error: null,
        last_check_unix: 1797600000, url: null },
    }) },
  });
  assert.equal(await page.locator("#update-banner").isHidden(), true);
});
test("local FiveM report shows static mappings and safely displays imported text", async t => {
  const page = await panel(t, 1280);
  await page.locator('[data-view="resources"]').click();
  const requests = [];
  page.on("request", r => { if (r.method() !== "GET") requests.push(r.url()); });
  const malicious = '<img src=x onerror=alert(1)>';
  const report = { version: 1, resources: [
    { name: malicious, status: "works", missing: [], notes: [malicious] },
    { name: "garage", status: "partly", missing: ["MissingNative"], notes: [] },
    { name: "jobs", status: "missing", missing: ["OtherNative"], notes: ["Manual review"] },
  ] };
  await page.locator("#compat-report-file").setInputFiles({
    name: "compatibility.json", mimeType: "application/json", buffer: Buffer.from(JSON.stringify(report)),
  });
  const rows = page.locator("#compat-report-results tbody tr");
  await rows.nth(2).waitFor();
  assert.equal(await rows.count(), 3);
  assert.match(await rows.nth(0).innerText(), /Statically mapped/);
  assert.match(await rows.nth(0).innerText(), /<img src=x onerror=alert\(1\)>/);
  assert.equal(await rows.locator("img").count(), 0);
  assert.match(await rows.nth(1).innerText(), /MissingNative/);
  assert.match(await rows.nth(2).innerText(), /Manual review/);
  assert.match(await page.locator("#compat-report").innerText(), /gameplay certification/i);
  assert.deepEqual(requests, []);
});

test("invalid FiveM reports clear previous results and show an error", async t => {
  const page = await panel(t, 1280);
  await page.locator('[data-view="resources"]').click();
  const picker = page.locator("#compat-report-file");
  async function importText(text) {
    await picker.setInputFiles({
      name: "report.json", mimeType: "application/json", buffer: Buffer.from(text),
    });
  }
  await importText(JSON.stringify({version: 1, resources: [
    {name:"initial", status:"works", missing:[], notes:[]},
  ]}));
  await page.locator("#compat-report-results tbody tr").waitFor();
  const invalid = [
    "{", JSON.stringify({version: 2, resources: []}),
    JSON.stringify({version: 1, resources: [{name:"bad", status:"works", missing:[4], notes:[]}]}),
    JSON.stringify({version: 1, resources: [{name:"bad", status:"unknown", missing:[], notes:[]}]}),
    JSON.stringify({version: 1, resources: [{name:"bad", status:["works"], missing:[], notes:[]}]}),
  ];
  for (const text of invalid) {
    await importText(text);
    await page.locator("#compat-report-error").waitFor();
    assert.equal(await page.locator("#compat-report-results").isVisible(), false);
  }
  await importText(JSON.stringify({version: 1, resources: []}));
  await page.locator("#compat-report-status").getByText("0 resources", {exact: false}).waitFor();
  assert.equal(await page.locator("#compat-report-error").isVisible(), false);
});

for (const action of ["Warn", "Kick", "Ban"]) {
  test("moderation retains the selected identity when a slot changes before " + action, async t => {
    const players = [{ id: 7, nickname: "Kai", identity_id: 'sample-"one"' }];
    const page = await panel(t, 1440, "superadmin", { players: { json: players } });
    await page.locator('[data-view="players"]').click();
    await page.locator("#players-tbody").getByRole("button", { name: action, exact: true }).click();
    players[0] = { id: 7, nickname: "Reese", identity_id: "sample-two" };
    await page.locator("#refresh-all-btn").evaluate(button => button.click());
    await page.locator("#players-tbody").getByText("Reese", { exact: true }).waitFor();
    assert.match(await page.locator("#modal-desc").innerText(), /sample-"one"/);
    if (action === "Ban") await page.locator("#modal-duration").selectOption("60");
    const request = page.waitForRequest("**/api/" + action.toLowerCase());
    await page.locator("#modal-confirm").click();
    const payload = (await request).postDataJSON();
    assert.equal(payload.player_id, 7);
    assert.equal(payload.expected_identity_id, 'sample-"one"');
    if (action === "Ban") assert.equal(payload.minutes, 60);
  });
}

test("moderation omits the identity for a bot without one", async t => {
  const page = await panel(t, 1440, "superadmin", { players: { json: [{ id: 8, nickname: "Bot" }] } });
  await page.locator('[data-view="players"]').click();
  await page.locator("#players-tbody").getByRole("button", { name: "Kick", exact: true }).click();
  const request = page.waitForRequest("**/api/kick");
  await page.locator("#modal-confirm").click();
  assert.deepEqual((await request).postDataJSON(), { player_id: 8, reason: "Kicked by administrator" });
});
