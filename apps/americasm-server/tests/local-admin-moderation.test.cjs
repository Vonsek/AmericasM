const { test } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const vm = require('node:vm');
const path = require('node:path');
const source = fs.readFileSync(path.join(__dirname, '../src/admin_http.rs'), 'utf8');
const js = source.split('pub const BUILTIN_PANEL_JS: &str = r#"')[1].split('"#;')[0];
function helpers() {
  const start = js.indexOf('  function moderationTargetValid(');
  const end = js.indexOf('  let moderationPlayers', start);
  assert.ok(start >= 0 && end > start, 'moderation helpers exist in actual panel');
  return vm.runInNewContext(js.slice(start, end) + '\n({moderationTargetValid, moderationBody, executeModeration})', { TextEncoder });
}
const target = {id: 12, nickname: 'Player', identity_id: 'identity-a'};
test('requires a valid identity and an exact, bounded reason and duration', () => {
  const { moderationTargetValid, moderationBody } = helpers();
  assert.equal(moderationTargetValid(target), true);
  assert.equal(moderationTargetValid({...target, identity_id: ''}), false);
  assert.equal(moderationTargetValid({...target, id: 1.5}), false);
  assert.throws(() => moderationBody(target, 'kick', '  ', 60, false));
  assert.throws(() => moderationBody(target, 'warn', 'a\nb', 60, false));
  assert.throws(() => moderationBody(target, 'warn', 'å'.repeat(129), 60, false));
  assert.throws(() => moderationBody(target, 'ban', 'Reason', 0, false));
  assert.throws(() => moderationBody(target, 'ban', 'Reason', 525601, false));
  assert.throws(() => moderationBody(target, 'other', 'Reason', 60, false));
  assert.equal(JSON.stringify(moderationBody(target, 'ban', ' Reason ', 60, false)), '{"player_id":12,"expected_identity_id":"identity-a","reason":"Reason","minutes":60}');
  assert.equal(JSON.stringify(moderationBody(target, 'ban', 'Reason', 60, true)), '{"player_id":12,"expected_identity_id":"identity-a","reason":"Reason"}');
  assert.equal(JSON.stringify(moderationBody(target, 'warn', 'Reason', 60, false)), '{"player_id":12,"expected_identity_id":"identity-a","reason":"Reason"}');
});
test('does not send a write when confirmation is cancelled or target is stale', async () => {
  const { executeModeration } = helpers();
  const calls = [];
  const request = async (method, url, body) => { calls.push([method, url, body]); return {ok: true, data: [{...target, identity_id: 'identity-b'}]}; };
  const body = {player_id:12, reason:'Reason'};
  const cancelled = await executeModeration(target, 'kick', body, () => false, request, () => true);
  assert.equal(cancelled.kind, 'cancelled');
  assert.deepEqual(calls, []);
  const stale = await executeModeration(target, 'kick', body, () => true, request, () => true);
  assert.equal(stale.kind, 'stale');
  assert.equal(calls.length, 1);
  assert.deepEqual(calls[0].slice(0,2), ['GET','/v1/players']);
});
test('each supported action sends exactly one write to its existing endpoint after confirmation', async () => {
  const { moderationBody, executeModeration } = helpers();
  for (const action of ['warn', 'kick', 'ban']) {
    const body = moderationBody(target, action, 'Reason', 60, false);
    const calls = [];
    const result = await executeModeration(target, action, body, message => {
      assert.ok(message.includes('Player (player 12)'));
      assert.ok(message.includes('Reason'));
      return true;
    }, async (method, url, sent) => {
      calls.push([method, url]);
      if (method === 'GET') return {ok:true,data:[target]};
      assert.equal(sent, body);
      return {ok:true,status:200,data:{ok:true}};
    }, () => true);
    assert.deepEqual(calls, [['GET','/v1/players'], ['POST','/v1/' + action]]);
    assert.equal(result.stage, 'action');
  }
});
test('preserves failed revalidation, changed token and server approval errors', async () => {
  const { executeModeration } = helpers();
  const calls = [];
  const body = {player_id:12, reason:'Reason'};
  const failure = await executeModeration(target, 'warn', body, () => true, async (method) => {calls.push(method); return {ok:false,status:403,data:{}};}, () => true);
  assert.equal(failure.kind, 'result'); assert.equal(failure.result.status, 403);
  assert.deepEqual(calls, ['GET']);
  const changed = await executeModeration(target, 'warn', body, () => true, async (method) => {calls.push(method); return {ok:true,data:[target]};}, () => false);
  assert.equal(changed.kind, 'stale'); assert.deepEqual(calls, ['GET','GET']);
  const blocked = await executeModeration(target, 'ban', body, () => true, async (method, url, sent) => {
    calls.push(method);
    if (method === 'GET') return {ok:true,data:[target]};
    assert.equal(url, '/v1/ban'); assert.equal(sent, body);
    return {ok:false,status:409,data:{requires_approval:true}};
  }, () => true);
  assert.deepEqual(calls, ['GET','GET','GET','POST']);
  assert.equal(blocked.result.data.requires_approval, true);
});
test('local controls include explicit reason and no bypass or raw-string terminator', () => {
  for (const id of ['moderation-form','moderation-player','moderation-action','moderation-reason','moderation-permanent','moderation-minutes']) {
    assert.ok(source.includes('id="' + id + '"'));
  }
  assert.doesNotThrow(() => new vm.Script(js));
  assert.doesNotMatch(js, /"#/);
});
