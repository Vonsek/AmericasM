//! The game's type files, for the compiler and for editors.

use std::collections::BTreeMap;

use americasm_resources::{ExportSignatureDoc, FileKind, ResourceBundle, ResourceManifest};
use americasm_scripting::ts_types::{
    Dialect, format_ts_export_params, lua_return_to_ts, sanitize_jsdoc,
};

macro_rules! sdk {
    ($name:literal) => {
        (
            $name,
            include_str!(concat!("../../../sdk/typescript/", $name)),
        )
    };
}

/// TypeScriptToLua's own types (`LuaMultiReturn`...). The compiler has them built in.
pub(crate) const LANGUAGE: (&str, &str) = sdk!("lua.d.ts");
const SHARED: (&str, &str) = sdk!("shared.d.ts");
const SERVER: (&str, &str) = sdk!("server.d.ts");
const CLIENT: (&str, &str) = sdk!("client.d.ts");
const SHARED_COMPAT: (&str, &str) = sdk!("shared-compat.d.ts");
const SERVER_COMPAT: (&str, &str) = sdk!("server-compat.d.ts");
const CLIENT_COMPAT: (&str, &str) = sdk!("client-compat.d.ts");
const LIB: (&str, &str) = sdk!("lib.d.ts");
const MYSQL: (&str, &str) = sdk!("mysql.d.ts");

/// Every type file.
pub(crate) const ALL: [(&str, &str); 9] = [
    LANGUAGE,
    SHARED,
    SERVER,
    CLIENT,
    SHARED_COMPAT,
    SERVER_COMPAT,
    CLIENT_COMPAT,
    LIB,
    MYSQL,
];

pub(crate) const SERVER_EXPORTS: &str = "server-exports.d.ts";
pub(crate) const CLIENT_EXPORTS: &str = "client-exports.d.ts";

/// The type files a script of this kind gets, which depends on the libraries its resource
/// imports.
pub(crate) fn files_for(manifest: &ResourceManifest, kind: FileKind) -> Vec<(&'static str, &'static str)> {
    let i = &manifest.imports;
    let side = match kind {
        FileKind::ServerScript => &i.server,
        FileKind::ClientScript => &i.client,
        _ => &i.shared,
    };
    let imports = |prefix: &str| {
        i.shared
            .iter()
            .chain(side)
            .any(|spec| spec.starts_with(prefix))
    };
    let compat = imports("@americasm-compat-");
    let mut out = vec![SHARED];
    if compat {
        out.push(SHARED_COMPAT);
    }
    match kind {
        FileKind::ServerScript => {
            out.push(SERVER);
            if compat {
                out.push(SERVER_COMPAT);
            }
            if imports("@americasm-mysql/") {
                out.push(MYSQL);
            }
        }
        FileKind::ClientScript => {
            out.push(CLIENT);
            if compat {
                out.push(CLIENT_COMPAT);
            }
        }
        _ => {}
    }
    if imports("@americasm-lib/") {
        out.push(LIB);
    }
    out
}

/// Types the exports that every resource lists under `[exports]`, for one side.
pub(crate) fn exports<'a>(
    resources: impl Iterator<Item = &'a ResourceBundle>,
    side: FileKind,
) -> String {
    let mut out = String::from(
        "// The exports that the resources on this server list in resource.toml.\n\
         interface AmericasmExports {\n",
    );
    for bundle in resources {
        let list: Vec<&ExportSignatureDoc> = match side {
            FileKind::ServerScript => bundle.manifest.exports.on_server().collect(),
            _ => bundle.manifest.exports.on_client().collect(),
        };
        if list.is_empty() {
            continue;
        }
        let by_name: BTreeMap<&str, &ExportSignatureDoc> =
            list.into_iter().map(|e| (e.name.as_str(), e)).collect();
        out.push_str(&format!("  '{}': {{\n", bundle.name()));
        for (name, e) in by_name {
            if !e.description.is_empty() {
                out.push_str(&format!("    /** {} */\n", sanitize_jsdoc(&e.description)));
            }
            let returns = match e.returns.trim() {
                "" => "any".to_owned(),
                r => lua_return_to_ts(r, Dialect::Lua),
            };
            let params = format_ts_export_params(&e.params, Dialect::Lua);
            out.push_str(&format!(
                "    '{name}'({}): {returns};\n",
                Dialect::Lua.no_self(&params)
            ));
        }
        out.push_str("    [name: string]: any;\n  };\n");
    }
    out.push_str("}\n");
    out
}
