const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const source = fs.readFileSync(path.join(__dirname, "../src/admin_http.rs"), "utf8");
const js = source.split('pub const BUILTIN_PANEL_JS: &str = r#"')[1].split('"#;')[0];
function actions(calls) {
  const part = js.slice(js.indexOf("  function stoppedResources("), js.indexOf("  // #290:"));
  assert.ok(part.includes("function stoppedResources("));
  return vm.runInNewContext(part + "\n({stoppedResources,resourceAction,packageLabel})", {
    api: async (method, path, body) => { calls.push([method, path, body.resource]); return {ok:true}; },
    appendLog: text => calls.push(text), refresh() {}
  });
}
test("display names stay compatible with old servers and retain dependency constraints", () => {
  const {packageLabel} = actions([]);
  assert.equal(packageLabel("bank", {}), "bank");
  assert.equal(packageLabel("bank", {bank:{version:"1.5.0",dependencies:["core >=1.0.0","db"]}}),
    "bank · 1.5.0 · Requires core >=1.0.0, db");
});
test("only stopped resources have a start action, including those absent from live metrics", () => {
  const {stoppedResources} = actions([]);
  const data = {running:["running","new"], discovered:["stopped","running","old","new","old","",null]};
  assert.deepEqual([...stoppedResources(data, [{name:"old"}])], ["stopped"]);
  assert.deepEqual([...stoppedResources({discovered:["unknown"]}, [])], []);
  assert.deepEqual([...stoppedResources(undefined, [])], []);
});
test("start uses the authenticated resource endpoint and reports the right action", async () => {
  const calls = [];
  const {resourceAction} = actions(calls);
  const button = {};
  await resourceAction("start", "bank", button);
  assert.deepEqual(calls, [["POST", "/v1/resource/start", "bank"], "Started bank"]);
  assert.equal(button.disabled, false);
});
