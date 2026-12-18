//! Globals that are not functions of the engine's API table, for `sdk.json`
//! (`americasm-api.json`): the `exports` global, `source`, `GlobalState` and `Citizen`.
//!
//! Hand-written descriptions live here, next to the runtime code they describe. Tests in the
//! interop and script crates check what they say.

use serde_json::{Value, json};

fn param(name: &str, ty: &str, optional: bool, description: &str) -> Value {
    json!({ "name": name, "type": ty, "optional": optional, "description": description })
}

/// `exports`, `source`, `GlobalState` and `Citizen`: globals every script of a side has, with
/// no import.
pub fn script_globals() -> Vec<Value> {
    let any_rest = json!([{
        "name": "...", "type": "any", "optional": true, "variadic": true,
        "description": "Every value the export returned.",
    }]);
    let failures = json!([
        {
            "when": "the resource is not running (or has no VM on this side)",
            "behaviour": "error",
            "message": "export target resource '<resource>' is not loaded",
        },
        {
            "when": "the resource is running but registered no export with that name",
            "behaviour": "error",
            "message": "export '<resource>:<name>' not found",
        },
        {
            "when": "the export raises an error",
            "behaviour": "error",
            "message": "export '<resource>:<name>' failed: <original error>",
        },
        {
            "when": "the export calls back into a resource that is waiting on it",
            "behaviour": "error",
            "message": "re-entrant cross-resource export cycle calling '<resource>:<name>'",
        },
    ]);
    vec![
        json!({
            "name": "exports",
            "kind": "function",
            "sides": ["client", "server"],
            "runtimes": ["lua", "node", "quickjs"],
            "requires": null,
            "summary": "Registers this resource's exports and calls those of other resources. An export belongs to one side: a server script calls server exports, a client script client exports; a shared script that registers one registers it on both sides, each with its own copy. Looking up `exports.res` or `exports.res.name` never fails: the lookup gives a function, and a missing resource or export raises an error when it is called (never nil).",
            "forms": [
                {
                    "runtime": "lua",
                    "sides": ["client", "server"],
                    "role": "register",
                    "usage": "exports(name, fn)",
                    "params": [
                        param("name", "string", false, "Export name. Registering a name again replaces the function."),
                        param("fn", "function", false, "Called with the caller's arguments; its results go back to the caller."),
                    ],
                    "returns": "nil",
                    "returnValues": [],
                    "example": "exports('price', function(item) return 100 end)",
                },
                {
                    "runtime": "lua",
                    "sides": ["client", "server"],
                    "role": "call",
                    "usage": "exports[resource].name(...)",
                    "alternatives": ["exports.resource.name(...)", "exports.resource:name(...)", "exports[resource]:name(...)"],
                    "params": [param("...", "any", true, "Arguments for the export. Functions cannot cross to another resource.")],
                    "returns": "...",
                    "returnValues": any_rest,
                    "multipleResults": "values",
                    "description": "A caller in Lua gets every value the export returns (`return ok, n` gives both), as with a local call. Zero results give nothing. A Node export gives one value.",
                    "example": "local ok, balance = exports['asx-core']:AddMoney(src, 'cash', 10)",
                },
                {
                    "runtime": "node",
                    "sides": ["server"],
                    "role": "register",
                    "usage": "exports(name, fn)",
                    "params": [
                        param("name", "string", false, "Export name."),
                        param("fn", "function", false, "May be async: the caller gets what the promise settles to, or nil when it stays pending past a short wait."),
                    ],
                    "returns": "nil",
                    "returnValues": [],
                    "example": "exports('price', (item) => 100);",
                },
                {
                    "runtime": "node",
                    "sides": ["server"],
                    "role": "call",
                    "usage": "exports.resource.name(...)",
                    "alternatives": ["exports['resource'].name(...)"],
                    "params": [param("...", "any", true, "Arguments for the export.")],
                    "returns": "any",
                    "returnValues": [{ "name": "result", "type": "any", "optional": true, "variadic": false, "description": "No result gives undefined, one result that value, several results an array of all of them." }],
                    "multipleResults": "array",
                    "description": "A Lua export with several results gives an array in Node (`const [ok, balance] = exports['asx-core'].AddMoney(...)`). Node exports return one value.",
                    "example": "const [ok, balance] = exports['asx-core'].AddMoney(source, 'cash', 10);",
                },
                {
                    "runtime": "quickjs",
                    "sides": ["client"],
                    "role": "register",
                    "usage": "exports(name, fn)",
                    "params": [
                        param("name", "string", false, "Export name."),
                        param("fn", "function", false, "The function other client resources call."),
                    ],
                    "returns": "nil",
                    "returnValues": [],
                    "example": "exports('price', (item) => 100);",
                },
                {
                    "runtime": "quickjs",
                    "sides": ["client"],
                    "role": "call",
                    "usage": "exports.resource.name(...)",
                    "alternatives": ["exports['resource'].name(...)"],
                    "params": [param("...", "any", true, "Arguments for the export.")],
                    "returns": "any",
                    "returnValues": [{ "name": "result", "type": "any", "optional": true, "variadic": false, "description": "No result gives undefined, one result that value, several results an array of all of them." }],
                    "multipleResults": "array",
                    "description": "Client JavaScript gets the results as server JavaScript does.",
                    "example": "const [ok, text] = exports.shop.describe(item);",
                },
            ],
            "failures": failures,
            "failureNotes": "Lua raises a Lua error (catch it with pcall). Node and client JavaScript throw an Error with the same message. A missing export is found when the call runs, so `typeof exports.res.name` is always 'function'.",
        }),
        json!({
            "name": "source",
            "kind": "value",
            "sides": ["client", "server"],
            "runtimes": ["lua", "node", "quickjs"],
            "requires": null,
            "type": "integer",
            "summary": "The player behind the event or command being handled. In Lua it is set before each handler runs: the sender's server id for a network event, 0 for a local event. It keeps its last value after the handler returns and is nil before the first handler. In Node it is the sender's id inside a handler or command and null otherwise; in client JavaScript it is undefined outside handlers. Read it before the first `await`.",
            "forms": [
                { "runtime": "lua", "sides": ["client", "server"], "role": "read", "usage": "source", "returns": "integer?", "example": "AddEventHandler('shop:buy', function(item) print(source, item) end)" },
                { "runtime": "node", "sides": ["server"], "role": "read", "usage": "source", "returns": "integer?", "example": "onNet('shop:buy', (item) => console.log(source, item));" },
                { "runtime": "quickjs", "sides": ["client"], "role": "read", "usage": "source", "returns": "integer?", "example": "on('shop:buy', () => console.log(source));" },
            ],
        }),
        json!({
            "name": "GlobalState",
            "kind": "table",
            "sides": ["client", "server"],
            "runtimes": ["lua"],
            "requires": null,
            "type": "AmericasmStateBag",
            "summary": "The global state bag. `GlobalState.key` reads a key and `GlobalState.key = value` writes it and replicates it, as GetStateBag('global', key) and SetStateBag('global', key, value, true) do. Only Lua has it: Node and client JavaScript do not define `GlobalState` (the type file americasm.d.ts declares it for plain TypeScript); they call GetStateBag and SetStateBag instead.",
            "forms": [
                { "runtime": "lua", "sides": ["client", "server"], "role": "read", "usage": "GlobalState.key", "returns": "any", "example": "local open = GlobalState.shopOpen" },
                { "runtime": "lua", "sides": ["client", "server"], "role": "write", "usage": "GlobalState.key = value", "returns": "nil", "example": "GlobalState.shopOpen = true" },
            ],
        }),
        json!({
            "name": "Citizen",
            "kind": "table",
            "sides": ["client", "server"],
            "runtimes": ["lua", "node", "quickjs"],
            "requires": null,
            "type": "table",
            "summary": "FiveM-style helper table. Lua: CreateThread, Wait and SetTimeout (the same functions as the globals), and InvokeNative on a client. americasm-compat-fivem adds Await, Trace and CreateThreadNow. Node: trace, wait, setTick and clearTick. Client JavaScript: trace, wait, setTick, clearTick and createThread.",
            "members": {
                "lua": ["CreateThread", "Wait", "SetTimeout", "InvokeNative (client)"],
                "luaWithCompat": ["Await", "Trace", "CreateThreadNow"],
                "node": ["trace", "wait", "setTick", "clearTick"],
                "quickjs": ["trace", "wait", "setTick", "clearTick", "createThread"],
            },
            "forms": [
                { "runtime": "lua", "sides": ["client", "server"], "role": "read", "usage": "Citizen.CreateThread(fn)", "returns": "table", "example": "Citizen.CreateThread(function() Citizen.Wait(1000) end)" },
                { "runtime": "node", "sides": ["server"], "role": "read", "usage": "Citizen.trace(text)", "returns": "table", "example": "Citizen.trace('ready');" },
                { "runtime": "quickjs", "sides": ["client"], "role": "read", "usage": "Citizen.trace(text)", "returns": "table", "example": "Citizen.trace('ready');" },
            ],
        }),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exports_global_has_register_and_call_forms_for_each_runtime() {
        let g = script_globals();
        let exports = g.iter().find(|g| g["name"] == "exports").unwrap();
        let forms = exports["forms"].as_array().unwrap();
        for runtime in ["lua", "node", "quickjs"] {
            for role in ["register", "call"] {
                assert!(
                    forms.iter().any(|f| f["runtime"] == runtime && f["role"] == role),
                    "{runtime} {role}"
                );
            }
        }
        let call = |rt: &str| forms.iter().find(|f| f["runtime"] == rt && f["role"] == "call").unwrap();
        assert_eq!(call("lua")["multipleResults"], "values");
        assert_eq!(call("node")["multipleResults"], "array");
        assert_eq!(call("quickjs")["multipleResults"], "array");
        assert_eq!(exports["failures"].as_array().unwrap().len(), 4);
        for name in ["source", "GlobalState", "Citizen"] {
            assert!(g.iter().any(|g| g["name"] == name), "{name}");
        }
    }
}
