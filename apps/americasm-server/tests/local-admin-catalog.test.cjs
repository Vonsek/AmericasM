const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const source = fs.readFileSync(path.join(__dirname, "../src/admin_http.rs"), "utf8");
const script = source.split('pub const BUILTIN_PANEL_JS: &str = r#"')[1].split('"#;')[0];
function catalog() {
  const part = script.slice(script.indexOf("  const SCRIPTS_API"),script.indexOf("  async function gh("));
  const controls = new Map();
  function el(id) {
    if (!controls.has(id)) controls.set(id,{value:"",appendChild(){}});
    return controls.get(id);
  }
  let pending = [];
  function fetch(url) {
    return new Promise(resolve => pending.push({url, resolve: data => resolve({ok:true,json:async()=>data})}));
  }
  function node() {return {appendChild() {},addEventListener() {}};}
  const panel = vm.runInNewContext(part + "\n({scSearch, scRating})", {
    URL,
    document: {createElement:node},
    el,
    fetch,
    api: async () => ({status: 200, data: {packages: {}}}),
    describe: (res) => `HTTP ${res.status}`,
    setMsg:(element,msg)=>{element.textContent=msg;}
  });
  return {el, pending, ...panel};
}
test("browser labels user votes separately from repository stars", () => {
  const {scRating} = catalog();
  assert.equal(scRating({stars:99}), "—");
  assert.equal(scRating({rating_average:null,rating_count:0}), "—");
  assert.equal(scRating({rating_average:6,rating_count:3}), "—");
  assert.equal(scRating({rating_average:4.25,rating_count:2}), "4.3 / 5 (2)");
});
test("category and paging ignore stale responses", async () => {
  const {el,pending,scSearch} = catalog();
  el("sc-category").value="maps";
  el("sc-q").value="bank & cars";
  const old = scSearch(2);
  el("sc-category").value="vehicles";
  const current = scSearch(1);
  const first=new URL(pending[0].url);
  assert.equal(first.searchParams.get("category"),"maps");
  assert.equal(first.searchParams.get("q"),"bank & cars");
  assert.equal(first.searchParams.get("page"),"2");
  assert.equal(new URL(pending[1].url).searchParams.get("category"),"vehicles");
  pending[1].resolve({scripts:[],page:1,pages:3}); await current;
  pending[0].resolve({scripts:[],page:2,pages:2}); await old;
  assert.equal(el("sc-page").textContent,"Page 1 of 3");
  assert.equal(el("sc-next").disabled,false);
  assert.equal(el("sc-prev").disabled,true);
});
