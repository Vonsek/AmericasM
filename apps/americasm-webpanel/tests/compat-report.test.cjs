const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const apps = path.resolve(__dirname, "../..");
const standalone = fs.readFileSync(path.join(apps, "americasm-webpanel/web/index.html"), "utf8");
const builtin = fs.readFileSync(path.join(apps, "americasm-server/src/admin_http.rs"), "utf8");
const routes = fs.readFileSync(path.join(apps, "americasm-webpanel/src/lib.rs"), "utf8");
test("both panel HTML entry points and static routes expose the same local report reader", () => {
  for (const html of [standalone, builtin.match(/BUILTIN_PANEL_HTML: &str = r#"([\s\S]*?)"#;/)[1]]) {
    assert.match(html, /<script src="\/compat_report\.js"><\/script>/);
    for (const id of ["file", "status", "error", "results", "body"]) {
      assert.match(html, new RegExp('id="compat-report-' + id + '"'));
    }
  }
  assert.ok(builtin.indexOf('id="compat-report"') < builtin.indexOf("Upload Resource Pack"));
  for (const route of [routes, builtin]) {
    assert.match(route, /\("GET", "\/compat_report\.js"\)/);
    assert.match(route, /include_str!\("[^"\n]*\/web\/compat_report\.js"\)/);
  }
});

async function builtinPanel(t, reportResponse = async route => route.fulfill({ json: {available:false} }), signedIn = true) {
  const { chromium } = require("playwright");
  const browser = await chromium.launch({ channel: process.env.BROWSER_CHANNEL });
  t.after(() => browser.close());
  const page = await browser.newPage();
  const errors = [];
  page.on("pageerror", error => errors.push(error.message));
  const requests = [];
  await page.route("**/*", route => {
    const url = new URL(route.request().url());
    if (url.origin !== "http://panel.test") return route.abort();
    const staticAsset = { "/": "HTML", "/panel.js": "JS", "/panel.css": "CSS" }[url.pathname];
    if (staticAsset) {
      return route.fulfill({ contentType: { HTML: "text/html", JS: "application/javascript", CSS: "text/css" }[staticAsset],
        body: builtin.match(new RegExp('BUILTIN_PANEL_' + staticAsset + ': &str = r#"([\\s\\S]*?)"#;'))[1],
        headers: { "Content-Security-Policy": "default-src 'self'; script-src 'self'; style-src 'self'" } });
    }
    if (url.pathname === "/compat_report.js") return route.fulfill({ path: path.join(apps, "americasm-webpanel/web/compat_report.js") });
    if (url.pathname === "/v1/import-report") return reportResponse(route);
    if (route.request().method() !== "GET") requests.push(url.pathname);
    return route.fulfill({ json: {} });
  });
  if (signedIn) await page.addInitScript(() => sessionStorage.setItem("americasm_builtin_token", "fixture"));
  await page.goto("http://panel.test/");
  const picker = page.locator("#compat-report-file");
  if (signedIn) await picker.waitFor();
  return { page, picker, errors, requests };
}

test("built-in resource card reads local reports and clears invalid results", async t => {
  const { page, picker, errors, requests } = await builtinPanel(t);
  const literal = "<img src=x onerror=alert(1)>";
  async function load(text) {
    await picker.setInputFiles({ name: "compat.json", mimeType: "application/json", buffer: Buffer.from(text) });
  }
  await load(JSON.stringify({version: 1, resources: [
    {name: literal, status: "works", missing: [], notes: ["Static only"]},
    {name: "jobs", status: "missing", missing: ["Native"], notes: []},
  ]}));
  const rows = page.locator("#compat-report-body tr");
  await rows.nth(1).waitFor();
  assert.match(await rows.nth(0).innerText(), /Statically mapped/);
  assert.ok((await rows.nth(0).innerText()).includes(literal));
  assert.equal(await rows.locator("img").count(), 0);
  await load("{");
  await page.locator("#compat-report-error").waitFor();
  assert.equal(await rows.count(), 0);
  assert.equal(await page.locator("#compat-report-results").isVisible(), false);
  assert.deepEqual(requests, []);
  assert.deepEqual(errors, []);
});

const report = name => ({ version: 1, resources: [{name, status: "works", missing: [], notes: []}] });

test("import report keeps common resource and native names readable next to long notes", async t => {
  const { page, picker } = await builtinPanel(t);
  await page.setViewportSize({ width: 1280, height: 800 });
  const payload = { version: 1, resources: [
    { name: "importprobe", status: "partly", missing: [], notes: ["Review MySQL compatibility before starting the server. ".repeat(5)] },
    { name: "missingprobe", status: "missing", missing: ["MissingMigrationNative"], notes: [] },
  ] };
  await picker.setInputFiles({ name: "report.json", mimeType: "application/json", buffer: Buffer.from(JSON.stringify(payload)) });
  const row = page.locator("#compat-report-body tr").last();
  await row.waitFor();
  const lines = await row.locator("td:first-child, td:nth-child(3)").evaluateAll(cells => cells.map(cell => {
    const range = document.createRange();
    range.selectNodeContents(cell);
    return range.getClientRects().length;
  }));
  assert.deepEqual(lines, [1, 1]);
  assert.ok(await page.locator("#compat-report-results").evaluate(el => el.scrollWidth <= el.clientWidth));
});

test("authenticated built-in panel loads the imported server report once", async t => {
  let calls = 0;
  const {page, errors} = await builtinPanel(t, route => {
    calls++;
    assert.equal(route.request().headers().authorization, "Bearer fixture");
    return route.fulfill({json:report("server-resource")});
  });
  await page.locator("#compat-report-body tr").first().waitFor({timeout:4000});
  assert.match(await page.locator("#compat-report-body").innerText(), /server-resource/);
  await page.locator("#btn-refresh").click();
  await page.waitForTimeout(2800);
  assert.equal(calls, 1);
  assert.deepEqual(errors, []);
});

test("manual selection wins over a pending server report", async t => {
  let release;
  const gate = new Promise(resolve => { release = resolve; });
  let calls = 0;
  const {page, picker, errors} = await builtinPanel(t, async route => {
    calls++;
    await gate;
    return route.fulfill({json:report("stale-server")});
  });
  t.after(release);
  await picker.setInputFiles({name:"manual.json", mimeType:"application/json", buffer:Buffer.from(JSON.stringify(report("manual-resource")))});
  await page.locator("#compat-report-body tr").first().waitFor();
  release();
  await page.waitForTimeout(300);
  assert.equal(calls, 1);
  assert.match(await page.locator("#compat-report-body").innerText(), /manual-resource/);
  assert.deepEqual(errors, []);
});

test("server import report is requested only after sign-in and bounded before rendering", async t => {
  let calls = 0;
  const {page, picker, errors} = await builtinPanel(t, route => {
    calls++;
    return route.fulfill({json:report("x".repeat(5 * 1024 * 1024))});
  }, false);
  assert.equal(calls, 0);
  assert.equal(await picker.isVisible(), false);
  await page.locator("#token-input").fill("fixture");
  await page.locator("#auth-btn").click();
  await page.locator("#compat-report-error").waitFor();
  assert.match(await page.locator("#compat-report-error").innerText(), /5 MB/);
  assert.equal(calls, 1);
  assert.equal(await page.locator("#compat-report-body tr").count(), 0);
  await picker.setInputFiles({name:"manual.json", mimeType:"application/json", buffer:Buffer.from(JSON.stringify(report("fallback")))});
  await page.locator("#compat-report-body tr").first().waitFor();
  assert.match(await page.locator("#compat-report-body").innerText(), /fallback/);
  assert.deepEqual(errors, []);
});
