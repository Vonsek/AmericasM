// Offline UI checks. Run with Node and Playwright installed in the test environment.
const { before, after, test } = require("node:test");
const assert = require("node:assert/strict");
const { chromium } = require("playwright");
const { pathToFileURL } = require("node:url");
const path = require("node:path");
const fs = require("node:fs");
const root = path.resolve(__dirname, "../../..");
const capture = process.env.AMERICASM_UI_CAPTURE;
let browser;
before(async () => { browser = await chromium.launch({channel: process.env.BROWSER_CHANNEL}); });
after(async () => { await browser.close(); });

async function visit(t, filename, width = 1280, height = 720) {
  const page = await browser.newPage({ viewport: {width, height}, reducedMotion: "reduce" });
  page.setDefaultTimeout(2500);
  const errors = [];
  page.on("pageerror", e => errors.push(e.message));
  page.on("requestfailed", r => errors.push(r.url()));
  t.after(async () => {
    await page.close();
    assert.deepEqual(errors, []);
  });
  await page.route(/^https?:/, route => {
    // The game serves this library from its in-process NUI origin.
    if (route.request().url() === "https://americasm-nui.local/americasm-lib/ui/theme.js") {
      return route.fulfill({ path: path.join(root, "resources/americasm-lib/ui/theme.js") });
    }
    return route.abort();
  });
  await page.goto(pathToFileURL(path.resolve(root, filename)).href);
  await page.evaluate(() => document.fonts.ready);
  return page;
}

async function send(page, payload) {
  await page.evaluate(data => {
    window.dispatchEvent(new MessageEvent("message", { data, source: window.parent }));
  }, payload);
}

async function snapshot(page, name) {
  if (!capture) return;
  const {width, height} = page.viewportSize();
  await page.screenshot({path: path.join(capture, name + "-" + width + "x" + height + ".png")});
}

const loadingPage = "resources/americasm-loadingscreen/ui/loading.html";
test("the loading screen applies the packaged server theme", async t => {
  const page = await visit(t, loadingPage);
  await page.evaluate(() => window.dispatchEvent(new MessageEvent("message", {
    origin: "https://americasm-nui.local", source: window.parent,
    data: {type: "ui:theme", brand: "#5588AA"}
  })));
  await page.waitForFunction(() => document.documentElement.style.getPropertyValue("--ls-accent") === "#5588AA");
});

test("idle progress starts at zero and the bar follows the server", async t => {
  const page = await visit(t, loadingPage);
  const bar = page.locator("#ls-bar-fill");
  assert.equal(await bar.evaluate(b => b.clientWidth), 0);
  await send(page, {type:"loading:progress", pct:43, stage:"Loading resources", synced:3, total:7});
  assert.equal(await page.locator("#ls-pct").textContent(), "43%");
  const pct = await bar.evaluate(b => b.clientWidth / b.parentNode.clientWidth);
  assert.ok(Math.abs(pct - 0.43) < 0.01, String(pct));
});

test("disabling a theme or closing loading leaves the game visible", async t => {
  const page = await visit(t, loadingPage);
  for (const [type, enabled, show] of [["loading:config", false, false], ["loading:config", true, true],
      ["loading:shutdown", false, false], ["loading:config", true, false]]) {
    await send(page, {type, config: {enabled}});
    assert.equal(await page.locator("#ls-root").isVisible(), show);
    const bg = await page.evaluate(() => [document.body, document.documentElement].map(el => getComputedStyle(el).backgroundColor));
    if (!show) assert.ok(bg.every(s => s === "rgba(0, 0, 0, 0)"), JSON.stringify(bg));
  }
});

test("host rules and links stay legible in a short loading screen", async t => {
  const page = await visit(t, loadingPage);
  await send(page, {type:"loading:config", config:{
    title:"Harbor City", subtitle:"Sunday night races", accent_hex:"#65D19C", bg_hex:"#13273A",
    tips:["Press T to chat."], rules:["Stay on the marked route.", "Wait for the start signal.", "Give other drivers space."],
    website_url:"https://city.example.org", discord_url:"https://discord.gg/example"
  }});
  await send(page, {type:"loading:progress", stage:"Loading resources", pct:43, synced:3, total:7});
  assert.equal(await page.locator("#ls-rules-list li").count(), 3);
  assert.equal(await page.locator("#ls-title").innerText(), "Harbor City");
  assert.equal(await page.locator("#ls-bar-fill").evaluate(e => getComputedStyle(e).backgroundColor), "rgb(101, 209, 156)");
  await snapshot(page, "loading");
  await page.setViewportSize({width:960,height:540});
  await snapshot(page, "loading");
  await send(page, {type:"loading:config", config:{
    title:"A".repeat(64), subtitle:"Long name ".repeat(9), rules:Array(8).fill("Long text ".repeat(10)),
    website_url:"https://directory.example.org/" + "x".repeat(60)
  }});
  const dims = await page.locator("#ls-card").evaluate(el => {
    const rect = el.getBoundingClientRect();
    return [rect.top >= 0, rect.bottom <= innerHeight, el.scrollWidth <= el.clientWidth];
  });
  assert.deepEqual(dims, [true, true, true]);
});
