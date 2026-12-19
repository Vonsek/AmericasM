const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

const source = fs.readFileSync(path.join(__dirname, '../web/ops_features.js'), 'utf8');
function loadFunctions(overrides = {}) {
  const context = { document: { readyState: 'loading', addEventListener() {} }, ...overrides };
  vm.createContext(context);
  vm.runInContext(source.replace(/\}\)\(\);\s*$/, 'globalThis.opsTest = { playerMapPoints, appendTickSample, tickSeries, openOpsView, hideAllOpsViews };})();'), context);
  return context.opsTest;
}
function plain(value) { return JSON.parse(JSON.stringify(value)); }

test('world coordinates retain direction and equal map scale when plotted', () => {
  const { playerMapPoints } = loadFunctions();
  const points = plain(playerMapPoints([
    { id: 1, nickname: 'One', pos: [0, 0, 5] },
    { id: 2, nickname: 'Two', pos: [100, 0, 0] },
    { id: 3, nickname: 'Three', pos: [0, 100, 0] },
    { id: 4, nickname: 'No position', pos: [null, 100, 0] },
  ]));
  assert.equal(points.length, 3);
  assert.ok(points[1].x > points[0].x);
  assert.ok(points[2].y < points[0].y);
  assert.equal(points[1].x - points[0].x, points[0].y - points[2].y);
  assert.ok(points.every(p => p.x >= 16 && p.x <= 624 && p.y >= 16 && p.y <= 304));
});

test('single player has a finite centered point and empty reports have no points', () => {
  const { playerMapPoints } = loadFunctions();
  const points = plain(playerMapPoints([{ id: 1, pos: [-1000, 1500, 10] }]));
  assert.deepEqual([points[0].x, points[0].y], [320, 160]);
  assert.equal(playerMapPoints([]).length, 0);
});

test('tick history uses real timestamps, bounded samples, and gaps instead of zeros', () => {
  const { appendTickSample, tickSeries } = loadFunctions();
  let samples = [];
  samples = appendTickSample(samples, 1000, { tick_ema_us: 0, tick_p99_us: 2250 });
  samples = appendTickSample(samples, 2000, null);
  samples = appendTickSample(samples, 3000, { tick_ema_us: 300, tick_p99_us: null });
  assert.deepEqual(plain(samples.map(s => [s.ema, s.p99])), [[0, 2.25], [null, null], [0.3, null]]);
  assert.equal(tickSeries(samples, 'ema', 3000).length, 2);
  for (let i = 4; i < 100; i++) samples = appendTickSample(samples, i * 3000, { tick_ema_us: 100 });
  assert.ok(samples.length <= 61);
  assert.ok(samples.every(s => s.time >= 99 * 3000 - 180000));
});

class Element {
  constructor() {
    this.children = [];
    this.textContent = '';
    const classes = new Set();
    this.classList = { add: c => classes.add(c), remove: c => classes.delete(c), contains: c => classes.has(c) };
  }
  appendChild(e) { this.children.push(e); }
  replaceChildren(...e) { this.children = e; }
  setAttribute() {}
  removeAttribute() {}
}

test('live overview fetches reports, renders measurements, and ignores a late poll after navigation', async () => {
  const ids = new Map();
  const get = id => { if (!ids.has(id)) ids.set(id, new Element()); return ids.get(id); };
  const document = { readyState: 'loading', addEventListener() {}, getElementById: get, querySelectorAll: () => [], querySelector: () => null, createElementNS: () => new Element(), createElement: () => new Element() };
  const timers = new Map();
  const window = { setTimeout(fn) { timers.set(1, fn); return 1; }, clearTimeout(id) { timers.delete(id); } };
  let release;
  let delayed = false;
  const calls = [];
  const fetch = async path => {
    calls.push(path);
    if (delayed && path === '/api/players') await new Promise(resolve => { release = resolve; });
    return { ok: true, status: 200, json: async () => path === '/api/players' ? [{ id: 8, nickname: '<player>', pos: [1, 2, 3] }] : { tick_ema_us: 1000, tick_p99_us: 1500 } };
  };
  const { openOpsView, hideAllOpsViews } = loadFunctions({ document, window, fetch });
  const flush = () => new Promise(resolve => setImmediate(resolve));
  openOpsView('live-overview');
  await flush();
  assert.deepEqual(calls, ['/api/players', '/api/resmon']);
  assert.equal(get('ops-map-count').textContent, '1 of 1 player positions');
  assert.equal(get('ops-map-rows').children[0].children[0].textContent, '#8 <player>');
  assert.equal(get('ops-tick-summary').textContent, 'Average 1.00 ms · p99 1.50 ms');
  assert.equal(timers.size, 1);
  delayed = true;
  const next = timers.get(1)();
  await flush();
  hideAllOpsViews();
  release();
  await next;
  assert.equal(get('ops-map-rows').children.length, 0);
  assert.equal(get('ops-tick-summary').textContent, 'No samples');
  assert.equal(timers.size, 0);
});
