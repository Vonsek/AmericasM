//! Machine-readable API and SDK reference (`americasm-api.json`) for tools, editor plugins
//! and the website: every scripting function, built-in event, typed resource export and
//! named game native, plus where the SDK files live. Same source as the Markdown and stubs.

use serde_json::{Value, json};

use americasm_scripting::ApiDocEntry;

use crate::ResourceExportsEntry;
use crate::events::BuiltinEvent;
use crate::named_natives::{self, NamedNative};
use crate::shapes::{self, Slot};

/// File name inside the output folder.
pub const JSON_FILE: &str = "americasm-api.json";

/// Version of this file's layout. Bump it when a field is renamed or removed.
pub const SCHEMA_VERSION: u32 = 1;

/// Fields added without changing existing ones (readers of `schemaVersion` 1 keep working).
/// `schemaRevision` counts these additions.
/// Revision 3: `runtimes` on each function and the `nodeGlobals` list. Revision 4: the
/// `pageMessages` and `pageGlobals` lists. Revision 5: `scope`, `otherSide`, `resultCount` and
/// `callerReceives` on each resource export; the `scriptGlobals`, `imports`, `importExports`
/// and `compat` sections. Revision 6: `optional` and `optionalSlots` in `callerReceives`.
pub const SCHEMA_REVISION: u32 = 6;

/// `returnValues` entries for a `returns` string, with names and table types where known.
fn return_values(owner: &str, returns: &str) -> Vec<Value> {
    let names = shapes::RETURN_NAMES
        .iter()
        .find(|(n, _)| *n == owner)
        .map(|(_, v)| *v);
    shapes::parse_returns(returns)
        .into_iter()
        .enumerate()
        .map(|(i, r)| {
            let (name, description) = match names.and_then(|v| v.get(i)) {
                Some((n, d)) => (*n, *d),
                None => ("", ""),
            };
            let mut v = json!({
                "name": if r.variadic { "..." } else { name },
                "type": r.ty,
                "optional": r.optional,
                "variadic": r.variadic,
                "description": description,
            });
            if let Some(t) = shapes::type_at(Slot::Return(owner, i)) {
                v["typeRef"] = json!(t);
            }
            v
        })
        .collect()
}

/// `returnValues` of a named native: its own result (if any), then its out-values.
fn native_return_values(ret: Option<&str>, outs: &[&str]) -> Vec<Value> {
    ret.map(|t| json!({ "name": "result", "type": t }))
        .into_iter()
        .chain(
            outs.iter()
                .enumerate()
                .map(|(i, t)| json!({ "name": format!("out{}", i + 1), "type": t })),
        )
        .collect()
}

fn types_json() -> Vec<Value> {
    shapes::TYPES
        .iter()
        .map(|t| {
            json!({
                "name": t.name,
                "description": t.description,
                "fields": t.fields.iter().map(|f| json!({
                    "name": f.name,
                    "type": f.ty,
                    "optional": f.optional,
                    "description": f.description,
                })).collect::<Vec<_>>(),
            })
        })
        .collect()
}

/// Other names a script can call a function by (same behaviour).
const ALIASES: &[(&str, &[&str])] = &[(
    "AddTextComponentString",
    &[
        "AddTextComponentSubstringPlayerName",
        "AddTextComponentSubstringPlainText",
        "AddTextComponentSubstringWebsite",
        "AddTextComponentSubstringKeyboardDisplay",
    ],
)];

/// Every alias of every function.
pub fn aliases_of_all() -> Vec<&'static str> {
    ALIASES.iter().flat_map(|(_, a)| a.iter().copied()).collect()
}

/// Published file names (minified) made from the full JSON: everything, everything but the
/// natives, and only the natives.
pub const PUBLISH_FULL: &str = "sdk.json";
pub const PUBLISH_CORE: &str = "sdk-core.json";
pub const PUBLISH_NATIVES: &str = "sdk-natives.json";

/// True when a parameter may be left out: `name?`, `type?` or a description that says so.
fn is_optional(name: &str, ty: &str, description: &str) -> bool {
    name.ends_with('?')
        || ty.ends_with('?')
        || description.starts_with("Optional")
        || description.starts_with("(optional")
        || description.starts_with("Defaults to")
}

/// Placeholder parameter names of unresearched natives: `p0`, `p1`, ...
fn is_placeholder(name: &str) -> bool {
    let rest = name.trim_end_matches('?');
    rest.len() > 1 && rest.starts_with('p') && rest[1..].chars().all(|c| c.is_ascii_digit())
}

/// SDK files published next to the JSON, relative to the repository root.
const SDK_FILES: &[(&str, &str)] = &[
    ("lua", "sdk/americasm_natives.lua"),
    ("luaNamedNatives", "sdk/americasm_named_natives.lua"),
    ("typescript", "sdk/americasm.d.ts"),
    ("typescriptToLua", "sdk/typescript"),
    ("csharp", "dotnet/AmericasM.Runtime/API.g.cs"),
    ("markdown", "docs/AMERICASM_LUA_API.md"),
];

/// Renders the reference as pretty-printed JSON ending in a newline. Output is
/// deterministic (no timestamps) so `--check` can compare it.
pub fn render_json(
    version: &str,
    entries: &[ApiDocEntry],
    events: &[BuiltinEvent],
    exports: &[ResourceExportsEntry],
    natives: &[NamedNative],
) -> String {
    let functions: Vec<Value> = entries
        .iter()
        .map(|e| {
            json!({
                "name": e.name,
                "category": e.category,
                "side": e.side,
                "runtimes": crate::node_api::runtimes(e.name, e.side),
                "summary": e.summary,
                "params": e.params.iter().map(|p| {
                    let mut v = json!({
                        "name": p.name,
                        "type": p.lua_type,
                        "description": p.description,
                        "optional": is_optional(p.name, p.lua_type, p.description),
                    });
                    if let Some(t) = shapes::type_at(Slot::Param(e.name, p.name)) {
                        v["typeRef"] = json!(t);
                    }
                    v
                }).collect::<Vec<_>>(),
                "returns": e.returns,
                "returnValues": return_values(e.name, e.returns),
                "example": e.example,
                "aliases": ALIASES.iter().find(|(n, _)| *n == e.name).map_or(&[][..], |(_, a)| *a),
                "overloads": shapes::OVERLOADS.iter().find(|(n, _)| *n == e.name).map_or_else(Vec::new, |(_, list)| {
                    list.iter().map(|o| json!({
                        "description": o.description,
                        "params": o.params.iter().map(|(name, ty, optional)| json!({
                            "name": name,
                            "type": ty,
                            "optional": optional,
                        })).collect::<Vec<_>>(),
                        "returns": o.returns,
                        "returnValues": return_values("", o.returns),
                    })).collect::<Vec<_>>()
                }),
            })
        })
        .collect();
    let events: Vec<Value> = events
        .iter()
        .map(|e| {
            json!({
                "name": e.name,
                "side": e.side.tag(),
                "cancellable": e.cancellable,
                "params": e.params.iter().map(|(name, ty)| {
                    let mut v = json!({ "name": name, "type": ty });
                    if let Some(t) = shapes::type_at(Slot::EventParam(e.name, name)) {
                        v["typeRef"] = json!(t);
                    }
                    v
                }).collect::<Vec<_>>(),
                "description": e.description,
            })
        })
        .collect();
    // `scope` is where the export is registered: `server`, `client`, or `shared` (a shared script
    // registers it on both sides). A server or client export that also exists on the other side
    // carries that side's signature as `otherSide`; the two are one export only when `shared`.
    let export_list = |list: &[americasm_resources::ExportSignatureDoc],
                       scope: &str,
                       other: &[americasm_resources::ExportSignatureDoc]|
     -> Vec<Value> {
        list.iter()
            .map(|x| {
                let values = return_values("", &x.returns);
                let (mut lua, mut node) = match values.len() {
                    0 => (json!({ "kind": "none" }), json!({ "kind": "none", "type": "undefined" })),
                    1 => (
                        json!({ "kind": "value", "type": values[0]["type"] }),
                        json!({ "kind": "value", "type": values[0]["type"] }),
                    ),
                    _ => (
                        json!({ "kind": "values", "types": values.iter().map(|v| v["type"].clone()).collect::<Vec<_>>() }),
                        json!({ "kind": "array", "items": values.iter().map(|v| v["type"].clone()).collect::<Vec<_>>() }),
                    ),
                };
                // Keep the existing type strings intact for readers of older revisions.
                if values.iter().any(|v| v["optional"] == true) {
                    let (key, flags) = if values.len() == 1 {
                        ("optional", Value::Bool(true))
                    } else {
                        ("optionalSlots", values.iter().map(|v| v["optional"].clone()).collect())
                    };
                    lua[key] = flags.clone();
                    node[key] = flags;
                }
                let mut v = json!({
                    "name": x.name,
                    "scope": scope,
                    "params": x.params,
                    "parameters": x.params.iter().map(|p| {
                        let (name, ty, optional) = shapes::parse_export_param(p);
                        json!({ "name": name, "type": ty, "optional": optional })
                    }).collect::<Vec<_>>(),
                    "returns": x.returns,
                    "returnValues": values,
                    "resultCount": values.len(),
                    // What a caller in another resource gets: a Lua caller every value, a
                    // JavaScript caller (Node, client) an array when there are several.
                    "callerReceives": { "lua": lua, "node": node },
                    "description": x.description,
                });
                if scope != "shared" {
                    v["otherSide"] = match other.iter().find(|o| o.name == x.name) {
                        Some(o) => json!({
                            "scope": if scope == "server" { "client" } else { "server" },
                            "params": o.params,
                            "returns": o.returns,
                            "sameSignature": o.params == x.params && o.returns == x.returns,
                        }),
                        None => Value::Null,
                    };
                }
                v
            })
            .collect()
    };
    let resources: Vec<Value> = exports
        .iter()
        .map(|r| {
            json!({
                "resource": r.resource,
                "version": r.version,
                "description": r.description,
                "server": export_list(&r.server, "server", &r.client),
                "client": export_list(&r.client, "client", &r.server),
                "shared": export_list(&r.shared, "shared", &[]),
            })
        })
        .collect();
    let natives_ref = natives;
    let natives: Vec<Value> = natives
        .iter()
        .map(|n| {
            let (params, outs) = named_natives::signature(n);
            // A client function of the same name is installed first, so a script gets that.
            let shadowed = entries
                .iter()
                .any(|e| e.name == n.name && e.side != "server");
            json!({
                "name": n.name,
                "hash": n.hash,
                "side": "client",
                "params": params.iter().map(|(name, ty)| json!({ "name": name, "type": ty })).collect::<Vec<_>>(),
                "returns": named_natives::return_type(n),
                "outReturns": outs,
                "returnValues": native_return_values(named_natives::return_type(n), &outs),
                // Names like p0 mark parameters nobody has researched yet.
                "placeholderParams": params.iter().filter(|(name, _)| is_placeholder(name)).map(|(name, _)| name.as_str()).collect::<Vec<_>>(),
                "shadowedByFunction": shadowed,
            })
        })
        .collect();
    let globals = |list: &[crate::node_api::NodeGlobal]| -> Vec<Value> {
        list.iter()
            .map(|g| {
                json!({
                    "name": g.name,
                    "kind": g.kind,
                    "aliases": g.aliases,
                    "summary": g.summary,
                    "params": g.params.iter().map(|(name, ty, optional, description)| json!({
                        "name": name,
                        "type": ty,
                        "description": description,
                        "optional": optional,
                    })).collect::<Vec<_>>(),
                    "returns": g.returns,
                    "returnValues": return_values("", g.returns),
                    "example": g.example,
                })
            })
            .collect()
    };
    let node_globals = globals(crate::node_api::NODE_GLOBALS);
    let page_globals = globals(crate::page_api::PAGE_GLOBALS);
    let page_messages: Vec<Value> = crate::page_api::PAGE_MESSAGES
        .iter()
        .map(|m| {
            json!({
                "name": m.name,
                "direction": m.direction,
                "pages": m.pages,
                "description": m.description,
                "fields": m.fields.iter().map(|f| json!({
                    "name": f.name,
                    "type": f.ty,
                    "optional": f.optional,
                    "description": f.description,
                })).collect::<Vec<_>>(),
            })
        })
        .collect();
    let script_globals = crate::script_api::script_globals();
    let imports = crate::script_api::imports();
    let import_exports = crate::script_api::import_exports();
    let compat = crate::script_api::compat(entries, natives_ref);
    let sdk: serde_json::Map<String, Value> = SDK_FILES
        .iter()
        .map(|(key, path)| {
            (
                (*key).to_owned(),
                json!(format!(
                    "https://github.com/Vonsek/AmericasM/tree/v{version}/{path}"
                )),
            )
        })
        .collect();
    let doc = json!({
        "schemaVersion": SCHEMA_VERSION,
        "schemaRevision": SCHEMA_REVISION,
        "version": version,
        "source": "https://github.com/Vonsek/AmericasM",
        "counts": {
            "functions": functions.len(),
            "events": events.len(),
            "resources": resources.len(),
            "natives": natives.len(),
            "types": shapes::TYPES.len(),
            "nodeGlobals": node_globals.len(),
            "pageMessages": page_messages.len(),
            "pageGlobals": page_globals.len(),
            "scriptGlobals": script_globals.len(),
            "imports": imports.len(),
            "importExports": import_exports.len(),
            "compatFunctions": compat["functions"].as_array().map_or(0, Vec::len),
        },
        "sdk": sdk,
        "types": types_json(),
        "functions": functions,
        "events": events,
        "resourceExports": resources,
        "natives": natives,
        "nodeGlobals": node_globals,
        "pageMessages": page_messages,
        "pageGlobals": page_globals,
        "scriptGlobals": script_globals,
        "imports": imports,
        "importExports": import_exports,
        "compat": compat,
    });
    let mut out = serde_json::to_string_pretty(&doc).expect("JSON values always serialize");
    out.push('\n');
    out
}

/// The minified files published at `americasm.tech/api/v1/`: the full reference, the same
/// without `natives`, and only the natives (with `schemaVersion` and `version`).
pub fn publish_files(full_json: &str) -> Vec<(&'static str, String)> {
    let full: Value = serde_json::from_str(full_json).expect("render_json makes valid JSON");
    let mut core = full.clone();
    if let Some(map) = core.as_object_mut() {
        map.remove("natives");
    }
    let natives = json!({
        "schemaVersion": full["schemaVersion"],
        "version": full["version"],
        "natives": full["natives"],
    });
    [
        (PUBLISH_FULL, full),
        (PUBLISH_CORE, core),
        (PUBLISH_NATIVES, natives),
    ]
    .into_iter()
    .map(|(name, v)| {
        (
            name,
            serde_json::to_string(&v).expect("JSON values always serialize"),
        )
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use americasm_scripting::BUILTIN_API_DOCS;

    #[test]
    fn json_lists_every_function_and_event() {
        let natives = named_natives::parse_named_natives(
            "\"WaypointRecordingGetCoord\", 0xA36F4C9ED04768BF, \"b\", \"iiV\",\n",
        );
        let text = render_json(
            "4.0.0",
            BUILTIN_API_DOCS,
            crate::events::BUILTIN_EVENTS,
            &[],
            &natives,
        );
        let v: Value = serde_json::from_str(&text).expect("valid JSON");
        assert_eq!(v["schemaVersion"], SCHEMA_VERSION);
        assert_eq!(v["version"], "4.0.0");
        assert_eq!(
            v["functions"].as_array().unwrap().len(),
            BUILTIN_API_DOCS.len()
        );
        assert_eq!(
            v["events"].as_array().unwrap().len(),
            crate::events::BUILTIN_EVENTS.len()
        );
        let native = &v["natives"][0];
        assert_eq!(native["name"], "WaypointRecordingGetCoord");
        assert_eq!(native["returns"], "boolean");
        assert_eq!(native["outReturns"][0], "vector3");
        assert_eq!(native["params"].as_array().unwrap().len(), 2);
        assert!(
            v["sdk"]["typescript"]
                .as_str()
                .unwrap()
                .contains("/v4.0.0/sdk/americasm.d.ts")
        );
        assert!(text.ends_with("}\n"));
        let text_fn = v["functions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["name"] == "AddTextComponentString")
            .unwrap();
        assert_eq!(text_fn["aliases"][0], "AddTextComponentSubstringPlayerName");
        let blip = v["functions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["name"] == "AddBlipForCoord")
            .unwrap();
        assert_eq!(blip["params"][0]["optional"], false);
        assert_eq!(blip["params"][3]["optional"], true);
        assert_eq!(native["shadowedByFunction"], false);
        assert_eq!(native["returnValues"][0]["type"], "boolean");
        assert_eq!(native["returnValues"][1]["type"], "vector3");
        assert_eq!(v["schemaRevision"], SCHEMA_REVISION);
        assert!(!v["types"].as_array().unwrap().is_empty());
        let find = |name: &str| {
            v["functions"]
                .as_array()
                .unwrap()
                .iter()
                .find(|f| f["name"] == name)
                .unwrap()
                .clone()
        };
        let state = find("GetVehicleState");
        assert_eq!(state["returnValues"][0]["typeRef"], "VehicleState");
        assert_eq!(state["returnValues"][0]["optional"], true);
        assert_eq!(find("GetPlayerCoords")["returnValues"][2]["name"], "z");
        assert!(find("RemoveBlip")["returnValues"].as_array().is_some());
        assert_eq!(
            find("PerformHttpRequest")["overloads"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        let explosion = v["events"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["name"] == "explosionEvent")
            .unwrap();
        assert_eq!(explosion["params"][1]["typeRef"], "ExplosionEventData");
        // Parameters and fields read the way the code reads them.
        let shop = find("SubmitShopAppearance");
        assert_eq!(shop["params"][2]["name"], "patchTable");
        assert_eq!(shop["params"][2]["optional"], false);
        let field = |ty: &str, name: &str| {
            let t = v["types"]
                .as_array()
                .unwrap()
                .iter()
                .find(|t| t["name"] == ty)
                .unwrap_or_else(|| panic!("no type {ty}"));
            t["fields"]
                .as_array()
                .unwrap()
                .iter()
                .find(|f| f["name"] == name)
                .unwrap_or_else(|| panic!("no field {ty}.{name}"))["type"]
                .clone()
        };
        assert_eq!(field("ScreenEffect", "group"), "integer");
        assert_eq!(field("WorldMarkerOptions", "kind"), "integer");
        assert_eq!(field("WorldMarkerOptions", "scale"), "table");
        assert_eq!(field("ServerVehicleOptions", "color_primary"), "integer");
        // What Node scripts get: the same server functions, and their own globals.
        assert_eq!(
            find("TriggerClientEvent")["runtimes"],
            json!(["lua", "node"])
        );
        assert_eq!(find("CreateThread")["runtimes"], json!(["lua"]));
        assert_eq!(find("Wait")["runtimes"], json!(["lua"]));
        let node = v["nodeGlobals"].as_array().unwrap();
        assert_eq!(v["counts"]["nodeGlobals"], node.len());
        let global = |name: &str| node.iter().find(|g| g["name"] == name).unwrap().clone();
        assert_eq!(global("on")["aliases"][0], "AddEventHandler");
        assert_eq!(global("Wait")["returns"], "promise");
        assert_eq!(global("Wait")["params"][0]["optional"], true);
        assert_eq!(global("source")["kind"], "value");
        for name in [
            "onNet",
            "emit",
            "emitNet",
            "setTick",
            "clearTick",
            "exports",
        ] {
            assert_eq!(global(name)["kind"], "function", "{name}");
        }
        // What pages send and get.
        let pages = v["pageMessages"].as_array().unwrap();
        assert_eq!(v["counts"]["pageMessages"], pages.len());
        let message = |name: &str| pages.iter().find(|m| m["name"] == name).unwrap().clone();
        assert_eq!(message("callback")["direction"], "pageToHost");
        assert_eq!(message("callback")["fields"][0]["name"], "callback");
        assert_eq!(message("refusedReply")["fields"][3]["name"], "status");
        assert_eq!(message("americasm:loading")["pages"], json!(["loadscreen"]));
        assert_eq!(message("loadProgress")["fields"][1]["name"], "loadFraction");
        assert_eq!(v["pageGlobals"][0]["name"], "GetParentResourceName");
        assert_eq!(v["pageGlobals"][0]["returns"], "string");

        let published = publish_files(&text);
        assert_eq!(published.len(), 3);
        for (name, body) in &published {
            assert!(!body.contains('\n'), "{name} is minified");
            let p: Value = serde_json::from_str(body).unwrap();
            assert_eq!(p["version"], "4.0.0");
        }
        let core: Value = serde_json::from_str(&published[1].1).unwrap();
        assert!(core.get("natives").is_none());
        let nat: Value = serde_json::from_str(&published[2].1).unwrap();
        assert_eq!(nat["natives"][0]["name"], "WaypointRecordingGetCoord");
    }

    fn sig(name: &str, params: &[&str], returns: &str) -> americasm_resources::ExportSignatureDoc {
        americasm_resources::ExportSignatureDoc {
            name: name.to_owned(),
            params: params.iter().map(|p| (*p).to_owned()).collect(),
            returns: returns.to_owned(),
            description: String::new(),
        }
    }

    /// Issues #309 and #310: every export says where it is registered, whether the other side
    /// has the same name with the same signature, and what a caller in another resource gets.
    #[test]
    fn exports_carry_scope_other_side_and_what_callers_receive() {
        let entry = ResourceExportsEntry {
            resource: "demo".to_owned(),
            version: "1.0.0".to_owned(),
            description: String::new(),
            server: vec![
                sig("Notify", &["target: integer", "message: string"], "boolean"),
                sig("Same", &["a: string"], "table"),
                sig("AddMoney", &["src: integer"], "boolean, integer|string"),
                sig("GetPlayerIdentifier", &[], "string?"),
                sig("SetJob", &[], "boolean, string | nil"),
                sig("Nothing", &[], "nil"),
                sig("OnlyServer", &[], "string"),
            ],
            client: vec![
                sig("Notify", &["text: string"], "boolean"),
                sig("Same", &["a: string"], "table"),
            ],
            shared: vec![sig("fmt", &["n: number"], "string")],
        };
        let text = render_json("4.0.0", &[], &[], &[entry], &[]);
        let v: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["schemaVersion"], 1);
        assert_eq!(v["schemaRevision"], SCHEMA_REVISION);
        let r = &v["resourceExports"][0];
        let by = |side: &str, name: &str| {
            r[side].as_array().unwrap().iter().find(|e| e["name"] == name).unwrap().clone()
        };
        let notify = by("server", "Notify");
        assert_eq!(notify["scope"], "server");
        assert_eq!(notify["otherSide"]["scope"], "client");
        assert_eq!(notify["otherSide"]["sameSignature"], false);
        assert_eq!(notify["otherSide"]["params"][0], "text: string");
        assert_eq!(by("client", "Notify")["otherSide"]["scope"], "server");
        assert_eq!(by("server", "Same")["otherSide"]["sameSignature"], true);
        assert!(by("server", "OnlyServer")["otherSide"].is_null());
        let shared = by("shared", "fmt");
        assert_eq!(shared["scope"], "shared");
        assert!(shared.get("otherSide").is_none());
        // A caller in Lua gets every value, a caller in Node or client JavaScript an array.
        let add = by("server", "AddMoney");
        assert_eq!(add["resultCount"], 2);
        assert_eq!(add["callerReceives"]["lua"]["kind"], "values");
        assert_eq!(add["callerReceives"]["lua"]["types"], json!(["boolean", "integer|string"]));
        assert_eq!(add["callerReceives"]["node"]["kind"], "array");
        assert_eq!(by("server", "Same")["callerReceives"]["node"]["kind"], "value");
        assert_eq!(by("server", "Nothing")["callerReceives"]["lua"]["kind"], "none");
        assert_eq!(by("server", "Nothing")["resultCount"], 0);
        let id = by("server", "GetPlayerIdentifier");
        let job = by("server", "SetJob");
        for caller in ["lua", "node"] {
            assert_eq!(
                id["callerReceives"][caller],
                json!({ "kind": "value", "type": "string", "optional": true })
            );
            assert_eq!(
                job["callerReceives"][caller]["optionalSlots"],
                json!([false, true])
            );
            assert!(
                by("server", "Same")["callerReceives"][caller]
                    .get("optional")
                    .is_none()
            );
            assert!(add["callerReceives"][caller].get("optionalSlots").is_none());
        }
        assert_eq!(
            job["callerReceives"]["lua"]["types"],
            json!(["boolean", "string"])
        );
        assert_eq!(
            job["callerReceives"]["node"]["items"],
            json!(["boolean", "string"])
        );
        // The new sections.
        let globals = v["scriptGlobals"].as_array().unwrap();
        assert_eq!(v["counts"]["scriptGlobals"], globals.len());
        assert!(globals.iter().any(|g| g["name"] == "exports"));
        assert_eq!(v["imports"][0]["name"], "lib");
        assert_eq!(v["imports"][1]["name"], "MySQL");
        assert_eq!(v["importExports"].as_array().unwrap().len(), 3);
        assert_eq!(v["compat"]["resource"], "americasm-compat-fivem");
        assert!(!v["compat"]["functions"].as_array().unwrap().is_empty());
    }

    #[test]
    fn every_function_name_is_listed_once() {
        let mut seen = std::collections::HashSet::new();
        for e in BUILTIN_API_DOCS {
            assert!(seen.insert(e.name), "{} is documented twice", e.name);
        }
    }

    #[test]
    fn placeholders_are_p_and_digits() {
        assert!(is_placeholder("p0"));
        assert!(is_placeholder("p12"));
        assert!(!is_placeholder("ped"));
        assert!(!is_placeholder("p"));
    }
}
