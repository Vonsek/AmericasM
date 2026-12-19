const { test } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const vm = require('node:vm');
const path = require('node:path');
const source = fs.readFileSync(path.join(__dirname, '../src/admin_http.rs'), 'utf8');
const js = source.split('pub const BUILTIN_PANEL_JS: &str = r#"')[1].split('"#;')[0];
function helpers() {
  const start = js.indexOf('  function localScheduleBody(');
  const end = js.indexOf('  function wireLocalSchedule(', start);
  assert.ok(start >= 0 && end > start, 'schedule helpers exist in embedded panel');
  return vm.runInNewContext(js.slice(start, end) + '\n({localScheduleBody, localScheduleState, executeLocalSchedule})', { TextEncoder });
}
const inactive = {enabled: false, interval_mins:360, countdown_secs:[900,300,60,30], reason:'Scheduled maintenance', remaining_secs:null, next_restart_unix_secs:null};
const active = {enabled:true,in_secs:300,countdown_secs:[300,60],reason:'Maintenance',remaining_secs:250,next_restart_unix_secs:1890000000};
test('matches strict one-time and recurring server schema and normalizes warning times', () => {
  const { localScheduleBody } = helpers();
  const once = localScheduleBody('once', 300, '60, 300, 60, 600', ' Maintenance ');
  assert.equal(JSON.stringify(once), '{"enabled":true,"in_secs":300,"countdown_secs":[300,60],"reason":"Maintenance"}');
  const recurring = localScheduleBody('repeat', 60, '900,300', 'Maintenance');
  assert.equal(recurring.interval_mins, 60);
  assert.equal(recurring.in_secs, undefined);
  assert.equal(JSON.stringify(localScheduleBody('cancel', NaN, '', '')), '{"cancel":true}');
  assert.throws(() => localScheduleBody('once', 2, '10', 'Reason'));
  assert.throws(() => localScheduleBody('once', 604801, '10', 'Reason'));
  assert.throws(() => localScheduleBody('repeat', 10081, '60', 'Reason'));
  assert.throws(() => localScheduleBody('repeat', 1.5, '60', 'Reason'));
  assert.throws(() => localScheduleBody('once', 300, '10invalid', 'Reason'));
  assert.throws(() => localScheduleBody('once', 300, '0', 'Reason'));
  assert.throws(() => localScheduleBody('once', 300, '10', 'å'.repeat(101)));
  assert.throws(() => localScheduleBody('once', 300, '10', 'reason\nline'));
});
test('recognizes valid schedule state without conflating unknown or expired timer', () => {
  const { localScheduleState } = helpers();
  assert.equal(localScheduleState(inactive).mode, 'off');
  assert.equal(localScheduleState(active).mode, 'once');
  assert.equal(localScheduleState({...active, in_secs:undefined, interval_mins:5}).mode, 'repeat');
  assert.equal(localScheduleState({...active, remaining_secs:null,next_restart_unix_secs:null}).mode, 'unarmed');
  assert.equal(localScheduleState({...active, interval_mins:5}), null);
  assert.equal(localScheduleState({...active, remaining_secs:-1}), null);
  assert.equal(localScheduleState({enabled:true}), null);
});
test('confirmation, changed token, stale schedule and unavailable supervisor prevent writes', async () => {
  const { executeLocalSchedule } = helpers();
  const calls = [];
  const request = async (method,url) => { calls.push([method,url]); return {ok:true,data:active}; };
  const payload = {enabled:true,in_secs:300,countdown_secs:[60],reason:'Maintenance'};
  let outcome = await executeLocalSchedule(payload, inactive, () => false, request, () => true);
  assert.equal(outcome.kind, 'cancelled'); assert.deepEqual(calls, []);
  outcome = await executeLocalSchedule(payload, inactive, () => true, request, () => false);
  assert.equal(outcome.kind, 'stale'); assert.equal(calls.length, 1);
  outcome = await executeLocalSchedule(payload, inactive, () => true, request, () => true);
  assert.equal(outcome.kind, 'stale'); assert.equal(calls.length, 2);
  outcome = await executeLocalSchedule(payload, inactive, () => true, async () => ({ok:false,status:503,data:{}}), () => true);
  assert.equal(outcome.kind, 'result'); assert.equal(outcome.stage,'check'); assert.equal(outcome.result.status,503);
});
test('uses current authenticated schedule endpoint once and retains blocked approval result', async () => {
  const { executeLocalSchedule } = helpers();
  const payload = {cancel:true};
  const calls = [];
  const outcome = await executeLocalSchedule(payload, active, message => { assert.match(message,/cancel/i); return true; }, async (method,url,body) => {
    calls.push([method,url]);
    if (method === 'GET') return {ok:true,data:{...active,remaining_secs:240}};
    assert.equal(body, payload);
    return {ok:false,status:409,data:{requires_approval:true}};
  }, () => true);
  assert.deepEqual(calls, [['GET','/v1/schedule'],['POST','/v1/schedule']]);
  assert.equal(outcome.result.status,409);
  assert.equal(outcome.stage,'write');
});
test('local schedule controls and embedded script are present', () => {
  for (const id of ['local-schedule-form','local-schedule-mode','local-schedule-delay','local-schedule-reason','local-schedule-countdown','local-schedule-cancel','local-schedule-refresh']) assert.ok(source.includes('id="' + id + '"'));
  assert.doesNotThrow(() => new vm.Script(js));
  assert.doesNotMatch(js, /"#/);
});
