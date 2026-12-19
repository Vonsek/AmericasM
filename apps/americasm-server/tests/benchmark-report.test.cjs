const { test } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const vm = require('node:vm');
const path = require('node:path');
const source = fs.readFileSync(path.join(__dirname, '../src/admin_http.rs'), 'utf8');
const js = source.split('pub const BUILTIN_PANEL_JS: &str = r#"')[1].split('"#;')[0];

function helpers(context = {}) {
  const start = js.indexOf('  function benchmarkReport(');
  const end = js.indexOf('  // End local benchmark viewer.', start);
  assert.ok(start >= 0 && end > start, 'local benchmark viewer exists');
  return vm.runInNewContext(js.slice(start, end) + '\n({benchmarkReport, benchmarkMetric, wireBenchmarkReport})', context);
}
const fixture = {schema: 'americasm.loadtest.qualification/1', configured_player_cap: 128,
  largest_qualified_simulated_stage: 64, longest_observed_crash_free_hours: 0.125,
  stages: [{stage: 'steady64', requested_players: 64, observed_crash_free_hours: 0.125,
    tick_p99_ms_max: 22.25, tick_samples: 60, rtt_p95_ms: 85, rtt_samples: 100,
    added_rtt_p95_ms: 0, added_rtt_samples: 100, qualified_simulated_stage: true}]};

test('archived qualification fields are displayed with units and scope', () => {
  const { benchmarkReport } = helpers();
  const report = benchmarkReport(fixture);
  assert.deepEqual(Array.from(report.summary), ['128', '64', '0.125 h']);
  assert.deepEqual(Array.from(report.rows[0]), ['steady64', '64', 'Qualified', '0.125 h', '22.25 ms (60 samples)', '85 ms (100 samples)', '0 ms (100 samples)']);
});
test('unknown differs from actual zero and invalid types do not coerce', () => {
  const { benchmarkReport, benchmarkMetric } = helpers();
  const report = benchmarkReport({...fixture, configured_player_cap: null, largest_qualified_simulated_stage: null,
    longest_observed_crash_free_hours: null, stages: [{stage: 'incomplete', requested_players: 0, qualified_simulated_stage: false,
      tick_p99_ms_max: null, tick_samples: 0, rtt_p95_ms: 0, rtt_samples: 0, added_rtt_p95_ms: 0, added_rtt_samples: 1}]});
  assert.deepEqual(Array.from(report.summary), ['Not measured', 'Not measured', 'Not measured']);
  assert.deepEqual(Array.from(report.rows[0]), ['incomplete', '0', 'Not qualified', 'Not measured', 'Not measured', 'Not measured', '0 ms (1 sample)']);
  for (const value of [undefined, null, false, '0', Infinity, -1, NaN]) assert.equal(benchmarkMetric(value, ' ms'), 'Not measured');
  assert.equal(benchmarkMetric(0, ' ms'), '0 ms');
});
test('reject malformed report and never expose arbitrary strings', () => {
  const { benchmarkReport } = helpers();
  assert.throws(() => benchmarkReport({...fixture, schema: 'other'}));
  assert.throws(() => benchmarkReport({...fixture, stages: [{}]}));
  assert.throws(() => benchmarkReport({...fixture, stages: [{stage: '<img src=x onerror=alert(1)>'}]}));
  assert.throws(() => benchmarkReport({...fixture, stages: null}));
  const report = benchmarkReport({...fixture, scope:'secret', limitations:'secret', stages: [{...fixture.stages[0], qualification_blockers:['secret']}]});
  assert.doesNotMatch(JSON.stringify(report), /secret/);
});
test('built-in panel has local accessible file controls and text-only rendering', () => {
  assert.match(source, /id="benchmark-report-file"[^>]*type="file"/);
  assert.match(source, /id="benchmark-report-status"[^>]*role="status"/);
  const start = js.indexOf('  function benchmarkReport(');
  const end = js.indexOf('  // End local benchmark viewer.', start);
  const viewer = js.slice(start, end);
  assert.match(viewer, /\.textContent/);
  assert.match(viewer, /file\.text\(\)/);
  assert.doesNotMatch(viewer, /innerHTML|fetch\(|api\(|appendLog\(|sessionStorage|localStorage/);
  assert.doesNotThrow(() => new vm.Script(js));
});

test('file selection renders only the current read and hides stale results after failure', async () => {
  const elements = new Map();
  function element() {
    const classes = new Set(['hidden']);
    return {textContent: '', children: [], files: [], classList: {
      add: value => classes.add(value), remove: value => classes.delete(value), contains: value => classes.has(value)
    }, appendChild(child) { this.children.push(child); }, replaceChildren() { this.children = []; },
    addEventListener(event, handler) { assert.equal(event, 'change'); this.change = handler; }};
  }
  function el(id) {
    if (!elements.has(id)) elements.set(id, element());
    return elements.get(id);
  }
  const { wireBenchmarkReport } = helpers({el, document: {createElement: element}});
  wireBenchmarkReport();
  const input = el('benchmark-report-file');
  const status = el('benchmark-report-status');
  const results = el('benchmark-report-results');
  const rows = el('benchmark-report-rows');
  let finishOldRead;
  input.files = [{size: 1, text: () => new Promise(resolve => { finishOldRead = resolve; })}];
  const old = input.change();
  input.files = [{size: 1, text: async () => JSON.stringify(fixture)}];
  await input.change();
  assert.equal(results.classList.contains('hidden'), false);
  assert.equal(el('benchmark-report-qualified').textContent, '64');
  assert.equal(rows.children[0].children[6].textContent, '0 ms (100 samples)');
  finishOldRead('invalid stale JSON');
  await old;
  assert.match(status.textContent, /^Loaded 1 stages/);
  assert.equal(results.classList.contains('hidden'), false);
  input.files = [{size: 1, text: async () => 'invalid'}];
  await input.change();
  assert.equal(results.classList.contains('hidden'), true);
  assert.equal(rows.children.length, 0);
  assert.match(status.textContent, /Could not read/);
  input.files = [{size: 2 * 1024 * 1024 + 1, text: () => assert.fail('oversize file read')}];
  await input.change();
  assert.match(status.textContent, /exceeds/);
  input.files = undefined;
  await input.change();
  assert.equal(status.textContent, 'No report loaded.');
});

test('panel rejects array root/stages, huge unsafe metrics, and enforces flat UI without gradients or box-shadow', () => {
  const { benchmarkReport, benchmarkMetric } = helpers();
  const arrRoot = [];
  arrRoot.schema = 'americasm.loadtest.qualification/1';
  arrRoot.stages = [];
  assert.throws(() => benchmarkReport(arrRoot));
  const arrStage = [];
  arrStage.stage = 'p0064';
  assert.throws(() => benchmarkReport({ ...fixture, stages: [arrStage] }));
  assert.equal(benchmarkMetric(Number.MAX_SAFE_INTEGER + 1, ' ms'), 'Not measured');
  assert.equal(benchmarkMetric(-0, ' ms'), '0 ms');
  const css = source.split('pub const BUILTIN_PANEL_CSS: &str = r#"')[1].split('"#;')[0];
  const html = source.split('pub const BUILTIN_PANEL_HTML: &str = r#"')[1].split('"#;')[0];
  for (const part of [css, html, js]) {
    assert.doesNotMatch(part, /gradient\(|box-shadow/i);
  }
  const benchReport = benchmarkReport({
    schema: 'americasm.loadtest.qualification/1',
    configured_player_cap: null,
    largest_qualified_simulated_stage: null,
    longest_observed_crash_free_hours: null,
    recorded_git_sha: null,
    stages: [{
      stage: 'p0064',
      requested_players: 64,
      observed_crash_free_hours: null,
      tick_p99_ms_max: 2.0938,
      tick_samples: 2,
      rtt_p95_ms: null,
      rtt_samples: null,
      added_rtt_p95_ms: null,
      added_rtt_samples: null,
      qualified_simulated_stage: false
    }]
  });
  assert.deepEqual(Array.from(benchReport.summary), ['Not measured', 'Not measured', 'Not measured']);
  assert.equal(benchReport.revision, 'Not recorded');
  assert.deepEqual(Array.from(benchReport.rows[0]), ['p0064', '64', 'Not qualified', 'Not measured', '2.0938 ms (2 samples)', 'Not measured', 'Not measured']);
});
