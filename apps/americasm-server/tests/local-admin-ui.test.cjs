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
