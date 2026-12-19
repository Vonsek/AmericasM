const { test } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const vm = require('node:vm');
const path = require('node:path');
const source = fs.readFileSync(path.join(__dirname, '../src/admin_http.rs'), 'utf8');
const js = source.split('pub const BUILTIN_PANEL_JS: &str = r#"')[1].split('"#;')[0];
function helpers() {
  const start = js.indexOf('  function playerPlotPoints(');
  const end = js.indexOf('  function drawPlayerPlot(', start);
  assert.ok(start >= 0 && end > start, 'player plot helpers exist in actual panel');
  return vm.runInNewContext(js.slice(start, end) + '\n({playerPlotPoints, tickSample, logMatches})');
}
test('player plot scales actual finite positions, retains player IDs and filters invalid positions', () => {
  const { playerPlotPoints } = helpers();
  const points = playerPlotPoints([{id: 1,pos:[-200,20,1]}, {id: 2,pos:[200,20,2]}, {id: 3,pos:[NaN,0,0]}], 600, 240);
  assert.equal(points.length, 2);
  assert.deepEqual(Array.from(points, p => p.id), [1, 2]);
  assert.ok(points[0].x < points[1].x);
  assert.equal(points[0].y, points[1].y);
  assert.ok(points.every(p => p.x >= 40 && p.x <= 560 && p.y >= 40 && p.y <= 200));
});
test('one moving player stays visible relative to their previous locations', () => {
  const { playerPlotPoints } = helpers();
  const player = {id: 4, identity_id: 'a', pos: [100, 50, 0]};
  const initial = playerPlotPoints([player], 600, 240, [], 0);
  const next = playerPlotPoints([{...player, pos:[110, 55, 0]}], 600, 240, initial, 2500);
  assert.ok(next[0].x > initial[0].x);
  assert.ok(next[0].y < initial[0].y);
  assert.equal(next[0].trail.length, 2);
  assert.ok(next[0].trail[0].x < next[0].x);
  assert.ok(next[0].trail[0].y > next[0].y);
});
test('player trails are bounded and never bridge absences, account reuse or polling gaps', () => {
  const { playerPlotPoints } = helpers();
  const sample = {id: 4, identity_id: 'a', pos: [100, 50, 0]};
  const at = (p, previous, time) => playerPlotPoints(p, 600, 240, previous, time);
  let frame = [];
  for (let t = 0; t <= 60000; t += 2500) {
    frame = at([{...sample, pos:[t, 0, 0]}], frame, t);
  }
  assert.equal(frame[0].trail.length, 13);
  assert.equal(at([{...sample, identity_id:'b'}], frame, 61000)[0].trail.length, 1);
  assert.equal(at([sample], frame, 80000)[0].trail.length, 1);
  assert.equal(at([sample], at([], frame, 61000), 62000)[0].trail.length, 1);
  const bot = {...sample, identity_id:''};
  assert.equal(at([bot], at([bot], [], 0), 2500)[0].trail.length, 1);
});
test('tick sample requires valid measured durations and time', () => {
  const { tickSample } = helpers();
  assert.equal(tickSample({tick_ema_us: 45,tick_p99_us: 70}, 5).p99, 70);
  assert.equal(tickSample({tick_ema_us: null,tick_p99_us: 70}, 5), null);
  assert.equal(tickSample({tick_ema_us: 1,tick_p99_us: -1}, 5), null);
});
test('console search case-insensitively matches displayed text', () => {
  const { logMatches } = helpers();
  assert.equal(logMatches('[WARN] server Timeout', 'timeout'), true);
  assert.equal(logMatches('[WARN] server Timeout', 'error'), false);
  assert.equal(logMatches('cmd output', ' '), true);
});
test('panel renders real data endpoints and controls', () => {
  assert.doesNotThrow(() => new vm.Script(js));
  assert.match(source, /id="player-plot"/);
  assert.match(source, /id="player-history-form"/);
  assert.match(source, /id="tick-plot"/);
  assert.match(source, /id="log-search"/);
  assert.match(js, /api\("GET", "\/v1\/players"\)/);
  assert.match(js, /api\("GET", "\/v1\/players\/history\?/);
});
test('the browser script fits the embedding Rust raw string', () => {
  assert.doesNotMatch(js, /"#/);
  assert.doesNotThrow(() => new vm.Script(js));
});

const sha = 'a'.repeat(40);
const script = { id: 8, repo: 'team/radio', title: 'Radio' };
const manifest = { path: 'resource.toml', type: 'blob', size: 3 };
test('resource labels distinguish licensed packages and show version requirements', () => {
  const part = js.slice(js.indexOf('  function packageLabel('), js.indexOf('  async function resourceAction('));
  const label = vm.runInNewContext(part + '\npackageLabel');
  const data = { version: '1.0.0', dependencies: ['core'] };
  assert.equal(label('shop', { shop: data }), 'shop · 1.0.0 · Requires core');
  assert.equal(label('shop', { shop: { ...data, protected: true } }), 'shop · 1.0.0 · Protected · Requires core');
});
function scriptsPanel({ packages = {}, tree = [manifest], truncated = false, raw, refuse, localStatus = 200, pageStatus = 200 } = {}) {
  const elements = new Map(), writes = [];
  function node() {
    return {
      value: '', children: [], setAttribute() {}, classList: { toggle() {} },
      set textContent(text) { this.text = text; this.children = []; },
      get textContent() { return (this.text || '') + this.children.map(c => c.textContent).join(''); },
      appendChild(child) { this.children.push(child); },
      addEventListener(type, cb) { this[type] = cb; },
    };
  }
  function el(id) {
    if (!elements.has(id)) elements.set(id, node());
    return elements.get(id);
  }
  async function fetch(url, opts) {
    if (url.startsWith('https://')) assert.equal(opts.headers?.Authorization, undefined);
    if (url.startsWith('https://americasm.tech/')) return Response.json({ scripts: [script] }, { status: pageStatus });
    if (url.endsWith('/commits/main')) return Response.json({ sha });
    if (url.includes('/git/trees/' + sha)) return Response.json({ truncated, tree });
    if (url.endsWith('/repos/' + script.repo)) return Response.json({ default_branch: 'main' });
    if (url.startsWith('https://raw.githubusercontent.com/' + script.repo + '/' + sha + '/')) {
      return raw ? raw() : new Response('abc');
    }
    if (url === '/v1/resources') return Response.json({ packages }, { status: localStatus });
    assert.equal(opts.method, 'POST');
    writes.push([url, typeof opts.body === 'string' ? JSON.parse(opts.body) : await opts.body.text()]);
    return refuse ? Response.json({ error: refuse }, { status: 409 }) : Response.json({ resource: 'radio', started: true });
  }
  function part(start, end) {
    const from = js.indexOf(start), to = js.indexOf(end, from);
    assert.ok(from >= 0 && to > from);
    return js.slice(from, to);
  }
  const search = vm.runInNewContext(
    part('  function authHeaders(', '  async function api(') +
    part('  async function api(', '  if (page === "setup")') +
    part('  function packageLabel(', '  async function resourceAction(') +
    part('  async function sendPack(', '  const hrToggle') +
    part('  const SCRIPTS_API', '  el("cmd-form")') + '\nscSearch',
    { el, document: { createElement: node }, fetch, token: 'test', URL, Blob,
      confirm: () => true, appendLog() {}, refresh() {} });
  async function click(label) {
    const buttons = el('sc-rows').children[0].children.at(-1).children;
    const button = buttons.find(b => b.textContent === label);
    assert.ok(button && !button.disabled, 'enabled ' + label + ' button');
    await button.click();
    await new Promise(resolve => setImmediate(resolve));
  }
  return { search, click, el, writes };
}
test('one click pins and starts the only root without replacing a local folder', async () => {
  const ui = scriptsPanel();
  await ui.search();
  await ui.click('Install');
  assert.deepEqual(ui.writes, [['/v1/resources/upload',
    'AMPACK1\nname radio\noverwrite 0\nstart 1\nstore 8 team/radio ' + sha + ' -\nfile 3 resource.toml\nabcend\n']]);
});
test('review remains optional and does not upload until confirmed', async () => {
  const ui = scriptsPanel();
  await ui.search();
  await ui.click('Review');
  assert.match(ui.el('sc-files').textContent, /resource.toml/);
  assert.equal(ui.writes.length, 0);
  await ui.el('sc-install').click();
  assert.equal(ui.writes.length, 1);
});
test('managed update and removal use the installed identity and report server refusal', async () => {
  const store = { id: 8, repo: script.repo, sha: 'b'.repeat(40) };
  const packages = { renamed: { version: '2.1', dependencies: ['core'], store } };
  const ui = scriptsPanel({ packages, refuse: 'changed on disk' });
  await ui.search();
  assert.match(ui.el('sc-rows').textContent, /renamed.*2\.1.*core/);
  await ui.click('Update');
  assert.ok(ui.writes[0][1].includes('name renamed\noverwrite 1\nstart 1\nstore 8 team/radio ' + sha + ' ' + store.sha + '\n'));
  assert.match(ui.el('sc-msg').textContent, /changed on disk/);
  await ui.click('Remove');
  assert.deepEqual(ui.writes[1], ['/v1/resources/remove', { resource: 'renamed', ...store }]);
});
test('multiple roots require an explicit choice', async () => {
  const ui = scriptsPanel({ tree: ['one', 'two'].map(dir => ({ ...manifest, path: dir + '/resource.toml' })) });
  await ui.search();
  await ui.click('Install');
  assert.equal(ui.el('sc-install').disabled, true);
  assert.equal(ui.writes.length, 0);
  ui.el('sc-root').value = 'two';
  ui.el('sc-root').change();
  await ui.el('sc-install').click();
  assert.match(ui.writes[0][1], /name two\n/);
});
test('truncated trees, incomplete files and unmanaged conflicts cannot install', async () => {
  for (const options of [{ truncated: true }, { raw: () => new Response('ab') },
    { raw: () => new Response('abc', { status: 206 }) }, { packages: { radio: { version: '1' } } }]) {
    const ui = scriptsPanel(options);
    await ui.search();
    await ui.click('Install');
    assert.equal(ui.writes.length, 0);
    assert.match(ui.el('sc-msg').textContent, /truncated|incomplete|already|206/i);
  }
});
test('a later search cancels a stale download before upload', async () => {
  const pending = Promise.withResolvers(), started = Promise.withResolvers();
  const ui = scriptsPanel({ raw: () => { started.resolve(); return pending.promise; } });
  await ui.search();
  const first = ui.click('Install');
  await Promise.race([started.promise, first]);
  await ui.search();
  pending.resolve(new Response('abc'));
  await first;
  assert.equal(ui.writes.length, 0);
  assert.equal(ui.el('sc-confirm').hidden, true);
});

test('partial package and listing responses do not authorize a catalog action', async () => {
  for (const options of [{ localStatus: 206 }, { pageStatus: 206 }]) {
    const ui = scriptsPanel(options);
    await ui.search();
    assert.equal(ui.el('sc-rows').children.length, 0);
    assert.match(ui.el('sc-msg').textContent, /206|incomplete/i);
  }
});
test('a different repository under the same listing ID cannot replace or remove an install', async () => {
  const store = { id: 8, repo: 'other/radio', sha };
  const ui = scriptsPanel({ packages: { radio: { version: '1', store } } });
  await ui.search();
  assert.doesNotMatch(ui.el('sc-rows').textContent, /Update|Remove/);
  await ui.click('Install');
  assert.equal(ui.writes.length, 0);
});
