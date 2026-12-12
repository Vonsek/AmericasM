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

for (const width of [375, 820, 1024, 1440]) {
  test("all panel views at " + width, async t => {
    const page = await panel(t, width);
    assert.equal(await page.locator("#kpi-players").innerText(), "27 / 64");
    assert.equal(await page.locator(".bot-cmd-btn:visible").count(), 5);
    const views = await page.locator(".nav-btn").evaluateAll(nodes => nodes.map(n => n.dataset.view));
    assert.equal(views.length, 12);
    const overflow = [];
    for (const view of views) {
      const menu = page.locator("#mobile-nav-toggle");
      if (await menu.isVisible()) await menu.click();
      await page.locator('[data-view="' + view + '"]').click();
      await page.locator("#view-" + view).waitFor();
      await capture(page, view);
      const size = await page.evaluate(() => document.documentElement.scrollWidth);
      if (size > width) overflow.push({view, size});
    }
    assert.deepEqual(overflow, []);
  });
}
