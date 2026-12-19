//! Globals and libraries that are not functions of the engine's API table, for `sdk.json`
//! (`americasm-api.json`): the `exports` global, `source`, `GlobalState` and `Citizen`; the
//! `lib` and `MySQL` imports; the exports that `MySQL.lua` adds (`oxmysql`, `mysql-async`,
//! `ghmattimysql`); and the functions that `americasm-compat-fivem` adds.
//!
//! Hand-written descriptions live here, next to the runtime code they describe. The compat
//! functions and the members of `lib` and `MySQL` come from the type files in `src/ts/`, so a
//! new one shows up by itself. Tests check the lists against the Lua sources.

use std::collections::HashSet;

use serde_json::{Value, json};

use americasm_scripting::ApiDocEntry;

use crate::named_natives::NamedNative;
use crate::shapes;

const SHARED_COMPAT: &str = include_str!("ts/shared-compat.d.ts");
const SERVER_COMPAT: &str = include_str!("ts/server-compat.d.ts");
const CLIENT_COMPAT: &str = include_str!("ts/client-compat.d.ts");
const LIB: &str = include_str!("ts/lib.d.ts");
const MYSQL: &str = include_str!("ts/mysql.d.ts");

/// The compatibility resource and the imports that give a resource its functions.
pub const COMPAT_RESOURCE: &str = "americasm-compat-fivem";

// ---- a small reader for the hand-written `.d.ts` files ----

/// One statement of a `.d.ts` file or interface body: its doc comment and its text.
struct Statement {
    doc: String,
    text: String,
}

/// Turns `/** ... */` text into plain lines joined by spaces.
fn clean_doc(raw: &str) -> String {
    let inner = raw.trim().trim_start_matches("/**").trim_end_matches("*/");
    inner
        .lines()
        .map(|l| l.trim().trim_start_matches('*').trim())
        .filter(|l| !l.is_empty() && !l.starts_with("```") && !l.starts_with('@'))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Collapses runs of whitespace to one space.
fn squash(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn starts(chars: &[char], at: usize, text: &str) -> bool {
    text.chars()
        .enumerate()
        .all(|(k, c)| chars.get(at + k) == Some(&c))
}

/// Splits TypeScript declarations into statements: each ends at a `;` outside brackets, or at the
/// `}` that closes an `interface`. Doc comments attach to the statement after them.
fn statements(text: &str) -> Vec<Statement> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut doc = String::new();
    let mut cur = String::new();
    let mut depth = 0i32;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let rest = |s: &str| starts(&chars, i, s);
        if depth == 0 && cur.trim().is_empty() && rest("/**") {
            let end = (i..chars.len().saturating_sub(1))
                .find(|&j| chars[j] == '*' && chars[j + 1] == '/')
                .map_or(chars.len(), |j| j + 2);
            doc = clean_doc(&chars[i..end].iter().collect::<String>());
            i = end;
            continue;
        }
        // Comments inside a statement stay in its text (an interface keeps its members' docs).
        let keep = !cur.trim().is_empty();
        if rest("/*") {
            let end = (i..chars.len().saturating_sub(1))
                .find(|&j| chars[j] == '*' && chars[j + 1] == '/')
                .map_or(chars.len(), |j| j + 2);
            if keep {
                cur.extend(&chars[i..end]);
            }
            i = end;
            continue;
        }
        if rest("//") {
            let start = i;
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            if keep {
                cur.extend(&chars[start..i]);
            }
            continue;
        }
        if c == '\'' {
            cur.push(c);
            i += 1;
            while i < chars.len() && chars[i] != '\'' {
                cur.push(chars[i]);
                i += 1;
            }
            if i < chars.len() {
                cur.push('\'');
                i += 1;
            }
            continue;
        }
        cur.push(c);
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' => depth -= 1,
            '}' => {
                depth -= 1;
                let head = cur.trim_start();
                if depth == 0
                    && (head.starts_with("interface ") || head.starts_with("declare namespace "))
                {
                    out.push(Statement {
                        doc: std::mem::take(&mut doc),
                        text: std::mem::take(&mut cur).trim().to_owned(),
                    });
                }
            }
            ';' if depth == 0 => {
                out.push(Statement {
                    doc: std::mem::take(&mut doc),
                    text: std::mem::take(&mut cur)
                        .trim()
                        .trim_end_matches(';')
                        .to_owned(),
                });
            }
            _ => {}
        }
        i += 1;
    }
    out
}

/// Splits at commas outside brackets (`=>` is not a bracket).
fn split_commas(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut parts = Vec::new();
    let mut cur = String::new();
    let mut depth = 0i32;
    for (i, &c) in chars.iter().enumerate() {
        match c {
            '(' | '[' | '{' | '<' => depth += 1,
            ')' | ']' | '}' => depth -= 1,
            '>' if i == 0 || chars[i - 1] != '=' => depth -= 1,
            ',' if depth == 0 => {
                parts.push(squash(&std::mem::take(&mut cur)));
                continue;
            }
            _ => {}
        }
        cur.push(c);
    }
    if !cur.trim().is_empty() {
        parts.push(squash(&cur));
    }
    parts
}

/// The index of the bracket that closes the one at `open`.
fn matching(chars: &[char], open: usize) -> Option<usize> {
    let mut depth = 0i32;
    for (i, &c) in chars.iter().enumerate().skip(open) {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

/// Parameters and result of a function signature such as `name<T>(this: void, a: A): R`.
/// `None` when the text is not a plain call signature.
fn parse_signature(sig: &str) -> Option<(Vec<Value>, String)> {
    let chars: Vec<char> = sig.chars().collect();
    let open = chars.iter().position(|&c| c == '(')?;
    // Whatever stands before the `(` must be a name and optional generics.
    let head: String = chars[..open].iter().collect();
    if head.contains(':') || head.contains('=') {
        return None;
    }
    let close = matching(&chars, open)?;
    let inner: String = chars[open + 1..close].iter().collect();
    let tail: String = chars[close + 1..].iter().collect();
    let returns = squash(tail.trim().strip_prefix(':')?);
    let params = split_commas(&inner)
        .into_iter()
        .filter(|p| p != "this: void")
        .map(|p| {
            let (name, ty) = p.split_once(':').unwrap_or((&p, "any"));
            let name = name.trim();
            let variadic = name.starts_with("...");
            let optional = name.ends_with('?');
            json!({
                "name": name.trim_start_matches("...").trim_end_matches('?'),
                "type": ty.trim(),
                "optional": optional || variadic,
                "variadic": variadic,
            })
        })
        .collect();
    Some((params, returns))
}

/// Members of an interface: name, `readonly`, signature text and description.
fn interface_members(text: &str, interface: &str) -> Vec<Value> {
    let Some(stmt) = statements(text).into_iter().find(|s| {
        s.text.starts_with(&format!("interface {interface} "))
            || s.text.starts_with(&format!("interface {interface}{{"))
    }) else {
        return Vec::new();
    };
    let Some(open) = stmt.text.find('{') else {
        return Vec::new();
    };
    let body = &stmt.text[open + 1..stmt.text.rfind('}').unwrap_or(stmt.text.len())];
    let mut out = Vec::new();
    for m in statements(&format!("{body};")) {
        let sig = squash(&m.text);
        let (readonly, rest) = match sig.strip_prefix("readonly ") {
            Some(r) => (true, r.to_owned()),
            None => (false, sig.clone()),
        };
        if rest.starts_with('[') || rest.is_empty() {
            continue; // an index signature
        }
        let name: String = rest
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect();
        let sides = if m.doc.starts_with("Server:") {
            json!(["server"])
        } else if m.doc.starts_with("Client:") {
            json!(["client"])
        } else {
            json!(["client", "server"])
        };
        let mut v = json!({
            "name": name,
            "readonly": readonly,
            "signature": sig,
            "description": m.doc,
            "sides": sides,
        });
        if rest[name.len()..].starts_with('(') || rest[name.len()..].starts_with('<') {
            if let Some((params, returns)) = parse_signature(&rest) {
                v["kind"] = json!("function");
                v["params"] = json!(params);
                v["returns"] = json!(returns);
            }
        } else {
            v["kind"] = json!("value");
            if let Some((_, ty)) = rest.split_once(':') {
                v["type"] = json!(ty.trim());
            }
        }
        out.push(v);
    }
    out
}

// ---- compat functions ----

/// Functions and values that `americasm-compat-fivem` adds on `side`, from the type file of that
/// side: those the API table and named natives do not already cover on that side.
fn compat_functions(side: &str, text: &str, known: &HashSet<&str>) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for s in statements(text) {
        let Some(rest) = s.text.strip_prefix("declare ") else {
            continue;
        };
        let (kind, rest) = if let Some(r) = rest.strip_prefix("function ") {
            ("function", r)
        } else if let Some(r) = ["const ", "var ", "let "]
            .iter()
            .find_map(|k| rest.strip_prefix(k))
        {
            ("value", r)
        } else {
            continue;
        };
        let name: String = rest
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect();
        if name.is_empty() || known.contains(name.as_str()) {
            continue;
        }
        let sig = squash(rest);
        let mut overload = json!({ "signature": sig });
        if kind == "function" {
            if let Some((params, returns)) = parse_signature(&sig) {
                overload["params"] = json!(params);
                overload["returns"] = json!(returns);
            }
        } else if let Some((_, ty)) = sig.split_once(':') {
            overload["type"] = json!(ty.trim());
        }
        if let Some(existing) = out.iter_mut().find(|v| v["name"] == name.as_str()) {
            existing["overloads"].as_array_mut().unwrap().push(overload);
            continue;
        }
        out.push(json!({
            "name": name,
            "kind": kind,
            "side": side,
            "description": s.doc,
            "overloads": [overload],
        }));
    }
    out
}

/// What `americasm-compat-fivem` adds, by side.
pub fn compat(entries: &[ApiDocEntry], natives: &[NamedNative]) -> Value {
    let names_on = |side: &str| {
        entries
            .iter()
            .filter(|e| e.side == side || e.side == "shared")
            .flat_map(|e| {
                std::iter::once(e.name).chain(crate::json_api::aliases_for(e.name).iter().copied())
            })
            .collect::<HashSet<_>>()
    };
    let server = names_on("server");
    let mut client = names_on("client");
    client.extend(natives.iter().map(|n| n.name.as_str()));
    // A shared helper is redundant only when both sides already provide it.
    let shared = client.intersection(&server).copied().collect();
    let mut functions = Vec::new();
    for (side, text, known) in [
        ("shared", SHARED_COMPAT, &shared),
        ("server", SERVER_COMPAT, &server),
        ("client", CLIENT_COMPAT, &client),
    ] {
        functions.extend(compat_functions(side, text, known));
    }
    json!({
        "resource": COMPAT_RESOURCE,
        "summary": "Functions and values a resource gets from americasm-compat-fivem that the engine's function list and named natives do not already cover on that side. Named natives are client-only. `shared` helpers are omitted only when both sides already cover them.",
        "requires": {
            "dependency": COMPAT_RESOURCE,
            "imports": {
                "shared": ["@americasm-compat-fivem/shared/compat.lua"],
                "server": [
                    "@americasm-compat-fivem/server/compat.lua",
                    "@americasm-compat-fivem/server/install.lua",
                ],
                "client": [
                    "@americasm-compat-fivem/client/compat.lua",
                    "@americasm-compat-fivem/client/install.lua",
                ],
            },
        },
        "typesFiles": {
            "shared": "sdk/typescript/shared-compat.d.ts",
            "server": "sdk/typescript/server-compat.d.ts",
            "client": "sdk/typescript/client-compat.d.ts",
        },
        "functions": functions,
    })
}

// ---- imports ----

/// The `lib` and `MySQL` libraries a resource imports.
pub fn imports() -> Vec<Value> {
    vec![
        json!({
            "name": "lib",
            "global": "lib",
            "resource": "americasm-lib",
            "import": "@americasm-lib/init.lua",
            "importLists": ["shared", "server", "client"],
            "sides": ["client", "server"],
            "capabilities": [],
            "requires": { "dependency": "americasm-lib" },
            "typesFile": "sdk/typescript/lib.d.ts",
            "summary": "ox_lib-style helpers: callbacks, zones, target points, notifications, text UI, context menus, progress bars, skill checks, input dialogs, blips and markers. Put the import in `[imports]` (usually `shared`) and the resource in `dependencies`.",
            "members": interface_members(LIB, "AmericasmLib"),
            "namespaces": {
                "lib.callback": interface_members(LIB, "AmericasmLibCallback"),
                "lib.zones": interface_members(LIB, "AmericasmLibZones"),
                "lib.target": interface_members(LIB, "AmericasmLibTarget"),
                "zone": interface_members(LIB, "AmericasmZoneHandle"),
            },
        }),
        json!({
            "name": "MySQL",
            "global": "MySQL",
            "resource": "americasm-mysql",
            "import": "@americasm-mysql/lib/MySQL.lua",
            "importLists": ["server"],
            "sides": ["server"],
            "capabilities": ["db"],
            "requires": { "dependency": "americasm-mysql", "capability": "db = true" },
            "typesFile": "sdk/typescript/mysql.d.ts",
            "summary": "MySQL-style database API (oxmysql, mysql-async and ghmattimysql shapes) on the server's SQLite database. On a client the file does nothing. It also adds the `oxmysql`, `mysql-async` and `ghmattimysql` exports, listed in `importExports`.",
            "members": interface_members(MYSQL, "AmericasmMySqlLibrary"),
            "namespaces": {},
        }),
    ]
}

// ---- exports that MySQL.lua adds ----

fn mysql_fn(name: &str, form: &str, params: &str, returns: &str, description: &str) -> Value {
    let list: Vec<Value> = params
        .split(',')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (n, t, _) = shapes::parse_export_param(p);
            json!({ "name": n, "type": t, "optional": p.contains('?') })
        })
        .collect();
    json!({
        "name": name,
        "form": form,
        "params": list,
        "returns": returns,
        "returnValues": shapes::parse_returns(returns).into_iter().map(|r| json!({
            "type": r.ty, "optional": r.optional, "variadic": r.variadic,
        })).collect::<Vec<_>>(),
        "description": description,
    })
}

/// The `oxmysql`, `mysql-async` and `ghmattimysql` exports of `MySQL.lua`.
pub fn import_exports() -> Vec<Value> {
    let sql = "sql: string, params?: table, callback?: fun(result: any)";
    let cb = "callback form: the result goes to `callback` on a later tick";
    let wait = "result form: returns the result at once";
    let mut ox = Vec::new();
    for (base, result) in [
        ("query", "any"),
        ("single", "table?"),
        ("scalar", "any"),
        ("insert", "integer"),
        ("update", "integer"),
        ("prepare", "any"),
        ("rawExecute", "any"),
        ("transaction", "boolean"),
    ] {
        let first = if base == "transaction" {
            "queries: table, params?: table, callback?: fun(result: boolean)"
        } else {
            sql
        };
        let first_wait = if base == "transaction" {
            "queries: table, params?: table"
        } else {
            "sql: string, params?: table"
        };
        ox.push(mysql_fn(
            base,
            "callback",
            first,
            "nil",
            &format!("{base}, {cb}."),
        ));
        ox.push(mysql_fn(
            &format!("{base}_async"),
            "result",
            first_wait,
            result,
            &format!("{base}, {wait}."),
        ));
        ox.push(mysql_fn(
            &format!("{base}Sync"),
            "result",
            first_wait,
            result,
            &format!("{base}, {wait}."),
        ));
    }
    ox.push(mysql_fn(
        "execute",
        "callback",
        sql,
        "nil",
        &format!("Same as query, {cb}."),
    ));
    ox.push(mysql_fn(
        "executeSync",
        "result",
        "sql: string, params?: table",
        "any",
        "Same as query, result form.",
    ));
    ox.push(mysql_fn(
        "fetch",
        "callback",
        sql,
        "nil",
        &format!("Same as query, {cb}."),
    ));
    ox.push(mysql_fn(
        "fetchSync",
        "result",
        "sql: string, params?: table",
        "any",
        "Same as query, result form.",
    ));
    ox.push(mysql_fn(
        "isReady",
        "info",
        "",
        "boolean",
        "Whether the database is ready.",
    ));
    ox.push(mysql_fn(
        "awaitConnection",
        "info",
        "",
        "boolean, string?",
        "Waits for the database; false and the error text if it failed.",
    ));
    ox.push(mysql_fn(
        "ready",
        "info",
        "callback: fun()",
        "nil",
        "Runs the callback once the database is ready.",
    ));
    ox.push(mysql_fn(
        "getState",
        "info",
        "",
        "string, string?",
        "The state (initializing, available or failed) and the error text.",
    ));
    ox.push(mysql_fn(
        "getLastError",
        "info",
        "",
        "string?",
        "The last error text.",
    ));
    ox.push(mysql_fn(
        "onError",
        "info",
        "callback: fun(message: string)",
        "nil",
        "Runs the callback for each database error.",
    ));

    let asy =
        |name: &str, params: &str, desc: &str| mysql_fn(name, "callback", params, "nil", desc);
    let mysql_async = vec![
        asy(
            "mysql_execute",
            sql,
            "Runs a statement; the callback gets the number of changed rows.",
        ),
        asy(
            "mysql_fetch_all",
            sql,
            "Runs a query; the callback gets the rows.",
        ),
        asy(
            "mysql_fetch_scalar",
            sql,
            "Runs a query; the callback gets the first column of the first row.",
        ),
        asy(
            "mysql_insert",
            sql,
            "Runs an insert; the callback gets the new id.",
        ),
        asy(
            "mysql_transaction",
            "queries: table, params?: table, callback?: fun(result: boolean)",
            "Runs the statements as one transaction; the callback gets whether it worked.",
        ),
        asy(
            "mysql_store",
            "query: string, callback?: fun(query: string)",
            "Gives the query back to the callback (a stored query is the text itself).",
        ),
        mysql_fn(
            "is_ready",
            "info",
            "",
            "boolean",
            "Whether the database is ready.",
        ),
    ];
    let ghmatti = vec![
        mysql_fn(
            "execute",
            "callback",
            sql,
            "nil",
            &format!("Runs a statement, {cb}."),
        ),
        mysql_fn(
            "executeSync",
            "result",
            "sql: string, params?: table",
            "any",
            "Runs a statement, result form.",
        ),
        mysql_fn(
            "scalar",
            "callback",
            sql,
            "nil",
            &format!("First column of the first row, {cb}."),
        ),
        mysql_fn(
            "scalarSync",
            "result",
            "sql: string, params?: table",
            "any",
            "First column of the first row, result form.",
        ),
        mysql_fn(
            "transaction",
            "callback",
            "queries: table, params?: table, callback?: fun(result: boolean)",
            "nil",
            &format!("Runs the statements as one transaction, {cb}."),
        ),
        mysql_fn(
            "transactionSync",
            "result",
            "queries: table, params?: table",
            "boolean",
            "Runs the statements as one transaction, result form.",
        ),
        mysql_fn(
            "store",
            "callback",
            "query: string, callback?: fun(query: string)",
            "nil",
            "Gives the query back to the callback.",
        ),
    ];
    let common = |name: &str, summary: &str, functions: Vec<Value>| {
        json!({
            "name": name,
            "provider": "@americasm-mysql/lib/MySQL.lua",
            "resource": "americasm-mysql",
            "import": "@americasm-mysql/lib/MySQL.lua",
            "sides": ["server"],
            "runtimes": ["lua", "node"],
            "calledAs": [
                format!("exports.{}.<name>(...)", name.replace('-', "_")),
                format!("exports['{name}']:<name>(...)"),
            ],
            "summary": summary,
            "registered": false,
            "notes": [
                "MySQL.lua puts these on the `exports` table of the resource that imports it. They are not registered with exports(...), so they are not in resourceExports and another resource cannot reach them through the importing resource's name.",
                "On Node, the `callback` form takes a JavaScript function and the `result` form returns the result (a function with two results, such as getState, gives an array). Both work from Node; the call must be made in an event handler, export or timer of the same resource.",
                "The `result` forms run the statement at once. Outside a Lua thread (which is where a Node call runs) a statement that hits the per-tick database budget fails instead of waiting for the next tick.",
            ],
            "functions": functions,
        })
    };
    vec![
        common(
            "oxmysql",
            "oxmysql-style exports: each query function as a callback form (`query`), a result form (`query_async`, `querySync`), plus state helpers.",
            ox,
        ),
        common(
            "mysql-async",
            "mysql-async-style exports (`mysql_*`): callback forms, plus `is_ready`.",
            mysql_async,
        ),
        common(
            "ghmattimysql",
            "ghmattimysql-style exports: `execute`, `scalar` and `transaction`, each with a `Sync` result form, plus `store`.",
            ghmatti,
        ),
    ]
}

// ---- script globals ----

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
    use americasm_scripting::BUILTIN_API_DOCS;
    use std::path::Path;

    fn repo(path: &str) -> String {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        std::fs::read_to_string(root.join(path)).unwrap_or_else(|e| panic!("{path}: {e}"))
    }

    fn lua_files(dirs: &[&str]) -> String {
        let root =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../resources/americasm-compat-fivem");
        let mut out = String::new();
        for d in dirs {
            for f in std::fs::read_dir(root.join(d)).unwrap().flatten() {
                if f.path().extension().is_some_and(|e| e == "lua") {
                    out.push_str(&std::fs::read_to_string(f.path()).unwrap());
                }
            }
        }
        out
    }

    fn has_word(text: &str, word: &str) -> bool {
        text.match_indices(word).any(|(i, _)| {
            let before = text[..i].chars().next_back();
            let after = text[i + word.len()..].chars().next();
            let ident = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_');
            !ident(before) && !ident(after)
        })
    }

    #[test]
    fn compat_functions_are_defined_in_the_lua_files_of_their_side() {
        let natives = crate::named_natives::parse_named_natives(&repo(&format!(
            "resources/{}",
            crate::named_natives::NAMED_NATIVES_FILE
        )));
        let c = compat(BUILTIN_API_DOCS, &natives);
        let list = c["functions"].as_array().unwrap();
        for side in ["shared", "server", "client"] {
            let src = if side == "shared" {
                lua_files(&["shared"])
            } else {
                lua_files(&[side, "shared"])
            };
            let names: Vec<&str> = list
                .iter()
                .filter(|f| f["side"] == side)
                .map(|f| f["name"].as_str().unwrap())
                .collect();
            assert!(!names.is_empty(), "{side}");
            for n in &names {
                assert!(has_word(&src, n), "{n} is not in the {side} Lua files");
            }
        }
        let find = |name: &str| list.iter().find(|f| f["name"] == name).unwrap();
        assert_eq!(find("vector3")["overloads"].as_array().unwrap().len(), 2);
        assert_eq!(find("GetConvarBool")["overloads"][0]["returns"], "boolean");
        assert_eq!(
            find("GetConvarBool")["overloads"][0]["params"][1]["optional"],
            true
        );
        assert_eq!(find("msgpack")["kind"], "value");
        assert_eq!(find("LocalPlayer")["side"], "client");
        // Client natives must not hide the server signature or a shared helper.
        assert_eq!(find("GetHashKey")["side"], "shared");
        assert_eq!(find("GetPlayerPed")["side"], "server");
        let player = &find("GetPlayerPed")["overloads"][0]["params"][0];
        assert_eq!(player["type"], "number | string");
        let client_has = |name: &str| {
            list.iter()
                .any(|f| f["name"] == name && f["side"] == "client")
        };
        assert!(!client_has("GetPlayerPed"));
        assert!(!client_has("AddTextComponentSubstringPlayerName"));
    }

    #[test]
    fn compat_checks_builtin_coverage_per_side() {
        let entry = |name, side| ApiDocEntry {
            name,
            side,
            ..BUILTIN_API_DOCS[0]
        };
        let entries = [
            entry("GetPlayerPed", "server"),
            entry("GetEntityCoords", "shared"),
            entry("GetHashKey", "client"),
            entry("GetHashKey", "server"),
        ];
        let c = compat(&entries, &[]);
        let list = c["functions"].as_array().unwrap();
        let has_ped = |side: &str| {
            list.iter()
                .any(|f| f["name"] == "GetPlayerPed" && f["side"] == side)
        };
        assert!(has_ped("client"));
        assert!(!has_ped("server"));
        assert!(list.iter().all(|f| f["name"] != "GetEntityCoords"));
        assert!(list.iter().all(|f| f["name"] != "GetHashKey"));
    }

    #[test]
    fn mysql_export_names_are_the_ones_in_mysql_lua() {
        let lua = repo("resources/americasm-mysql/lib/MySQL.lua");
        let all = import_exports();
        let names = |res: &str| -> Vec<String> {
            all.iter().find(|e| e["name"] == res).unwrap()["functions"]
                .as_array()
                .unwrap()
                .iter()
                .map(|f| f["name"].as_str().unwrap().to_owned())
                .collect()
        };
        for n in names("mysql-async") {
            assert!(
                lua.contains(&format!("{n} = ")) || n == "is_ready",
                "mysql-async {n}"
            );
            assert!(lua.contains(&n), "{n}");
        }
        for n in names("ghmattimysql") {
            assert!(lua.contains(&format!("        {n} = ")), "ghmattimysql {n}");
        }
        // oxmysql: the base names, `<name>_async`, `<name>Sync` and the few extras.
        for n in names("oxmysql") {
            let base = n.trim_end_matches("_async").trim_end_matches("Sync");
            let base_in_lua = lua.contains(&format!("\"{base}\""))
                || lua.contains(&format!("{n} = "))
                || lua.contains(&format!("    {n} = "));
            assert!(
                base_in_lua || lua.contains(&format!("oxExports.{n} ")),
                "oxmysql {n}"
            );
        }
        assert!(names("oxmysql").contains(&"querySync".to_owned()));
        assert!(lua.contains("oxExports[name .. \"_async\"]"));
        assert!(lua.contains("oxExports[name .. \"Sync\"]"));
    }

    #[test]
    fn lib_and_mysql_members_come_from_the_type_files() {
        let imports = imports();
        let lib = &imports[0];
        let members = lib["namespaces"]["lib.callback"].as_array().unwrap();
        let names: Vec<&str> = members
            .iter()
            .map(|m| m["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["register", "await", "awaitWithTimeout", "trigger"]);
        let wait = &members[1];
        assert_eq!(wait["sides"], json!(["client"]));
        assert_eq!(wait["params"][0]["name"], "name");
        assert_eq!(wait["params"].as_array().unwrap().len(), 2);
        let zone = lib["namespaces"]["zone"].as_array().unwrap();
        assert_eq!(
            zone.iter().find(|m| m["name"] == "remove").unwrap()["returns"],
            "boolean"
        );
        assert!(
            lib["members"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["name"] == "notify")
        );
        let mysql = &imports[1];
        assert_eq!(mysql["sides"], json!(["server"]));
        assert!(
            mysql["members"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["name"] == "transaction")
        );
    }

    #[test]
    fn exports_global_has_register_and_call_forms_for_each_runtime() {
        let g = script_globals();
        let exports = g.iter().find(|g| g["name"] == "exports").unwrap();
        let forms = exports["forms"].as_array().unwrap();
        for runtime in ["lua", "node", "quickjs"] {
            for role in ["register", "call"] {
                assert!(
                    forms
                        .iter()
                        .any(|f| f["runtime"] == runtime && f["role"] == role),
                    "{runtime} {role}"
                );
            }
        }
        let call = |rt: &str| {
            forms
                .iter()
                .find(|f| f["runtime"] == rt && f["role"] == "call")
                .unwrap()
        };
        assert_eq!(call("lua")["multipleResults"], "values");
        assert_eq!(call("node")["multipleResults"], "array");
        assert_eq!(call("quickjs")["multipleResults"], "array");
        assert_eq!(exports["failures"].as_array().unwrap().len(), 4);
        for name in ["source", "GlobalState", "Citizen"] {
            assert!(g.iter().any(|g| g["name"] == name), "{name}");
        }
    }

    #[test]
    fn statements_reader_handles_docs_overloads_and_multiline_signatures() {
        let text = "/** One. */\ndeclare function a(this: void, x?: number): string;\n/** Two. */\ndeclare function b<T extends A | B>(\n  this: void,\n  v: T\n): T;\ninterface I {\n  /** Hi. */\n  m(f: (x: number) => void, ...r: any[]): void;\n  readonly k: 'a' | 'b';\n}\ndeclare const c: typeof a;\n";
        let s = statements(text);
        assert_eq!(s.len(), 4);
        assert_eq!(s[0].doc, "One.");
        let (params, returns) = parse_signature(&squash(
            s[1].text.strip_prefix("declare function ").unwrap(),
        ))
        .unwrap();
        assert_eq!(returns, "T");
        assert_eq!(params.len(), 1);
        let members = interface_members(text, "I");
        assert_eq!(members.len(), 2);
        assert_eq!(members[0]["params"][1]["variadic"], true);
        assert_eq!(members[1]["type"], "'a' | 'b'");
    }
}
