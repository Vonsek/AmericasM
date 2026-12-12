// Generate the site first with --html-site target/docs-site. Use the same
// Playwright installation as the browser checks in apps/americasm-webpanel.
const { test, before, after } = require("node:test");
const assert = require("node:assert/strict");
const path = require("node:path");
const { pathToFileURL } = require("node:url");
const { chromium } = require("playwright");

const site = process.env.DOCS_SITE_DIR || path.resolve(__dirname, "../../../target/docs-site");
let browser;
before(async () => { browser = await chromium.launch({ channel: process.env.BROWSER_CHANNEL }); });
after(async () => { await browser?.close(); });

async function readPage(t, name, width = 1280) {
  const page = await browser.newPage({ viewport: { width, height: 850 } });
  page.setDefaultTimeout(3000);
  const errors = [];
  page.on("pageerror", e => errors.push(e.message));
  page.on("requestfailed", request => errors.push(request.url()));
  t.after(async () => {
    await page.close();
    assert.deepEqual(errors, []);
  });
  await page.goto(pathToFileURL(path.join(site, name + ".html")).href);
  await page.evaluate(() => document.fonts.ready);
  return page;
}

test("closed navigation stays out of the tab order and Escape returns focus", async t => {
  const page = await readPage(t, "index", 375);
  const menu = page.locator("#menuToggle");
  const sidebar = page.locator("#sidebar");
  assert.equal(await sidebar.isVisible(), false);
  await menu.click();
  const first = sidebar.locator("a").first();
  await first.focus();
  await page.keyboard.press("Escape");
  assert.equal(await sidebar.isVisible(), false);
  assert.equal(await menu.evaluate(b => b === document.activeElement), true);
  assert.equal(await menu.getAttribute("aria-expanded"), "false");
});

test("search hides links to empty sections and offers a way back", async t => {
  const page = await readPage(t, "api", 375);
  const search = page.locator("#apiSearch");
  const total = await page.locator("[data-api-item]").count();
  assert.ok(total > 0);
  await search.fill("RegisterNUICallback");
  assert.ok(await page.locator("[data-api-item]:visible").count() > 0);
  const deadLinks = await page.locator(".cat-jump a:visible").evaluateAll(links =>
    links.filter(a => !document.getElementById(a.hash.slice(1))?.getClientRects().length).map(a => a.hash));
  assert.deepEqual(deadLinks, []);
  await page.locator('[data-side-filter="server"]').click();
  await search.fill("no-results-in-this-reference");
  assert.equal(await page.locator("[data-api-item]:visible").count(), 0);
  await page.getByRole("button", { name: "Clear filters" }).click();
  assert.equal(await page.locator('[data-side-filter="all"]').getAttribute("aria-pressed"), "true");
  assert.equal(await search.inputValue(), "");
  assert.equal(await page.locator("[data-api-item]:visible").count(), total);
  assert.equal(await search.evaluate(s => document.activeElement === s), true);
});

for (const name of ["index", "api", "starter-framework", "examples", "modding-sdk", "sdk",
  "server-admin", "migrating-from-fivem", "compatibility"]) {
  test(name + " works offline with one page title and a marked current page", async t => {
    const page = await readPage(t, name);
    assert.equal(await page.locator("h1").count(), 1);
    assert.equal(await page.locator('#sidebar [aria-current="page"]').getAttribute("href"), name + ".html");
    for (const width of [320, 375, 768, 1024, 1440]) {
      await page.setViewportSize({ width, height: 850 });
      assert.equal(await page.evaluate(() => document.documentElement.scrollWidth), width);
    }
    assert.equal(await page.locator("img").evaluateAll(els => els.every(img => img.naturalWidth)), true);
  });
}

for (const name of ["starter-framework", "api", "server-admin"]) {
  test(name + " keeps table values and labels together on narrow screens", async t => {
    const page = await readPage(t, name, 320);
    const results = await page.locator(".table-wrap").evaluateAll(wrappers =>
      wrappers.filter(w => w.clientWidth > 0).map(w => {
        const headers = Array.from(w.querySelectorAll("th"), cell => cell.textContent.trim());
        const cells = Array.from(w.querySelectorAll("tbody td"));
        const missing = cells.filter((cell, index) => {
          const label = getComputedStyle(cell, "::before").content;
          const header = headers[index % headers.length];
          return !label.includes(header) || cell.clientWidth < 100;
        });
        return {overflow: w.scrollWidth - w.clientWidth, missing: missing.length};
      }));
    assert.ok(results.length > 0);
    for (const result of results) assert.deepEqual(result, {overflow: 0, missing: 0});
  });
}

test("all feature badges share the value column on phones", async t => {
  const page = await readPage(t, "starter-framework", 375);
  const positions = await page.locator("tbody tr").first().evaluate(row => {
    const value = row.querySelector("code").getBoundingClientRect().x;
    return Array.from(row.querySelectorAll(".badge"), b => b.getBoundingClientRect().x - value);
  });
  assert.ok(positions.length > 1);
  assert.ok(positions.every(x => x >= -1), JSON.stringify(positions));
});
