//! Lua type annotations, as the API table and `[exports]` have them, written as TypeScript.

use crate::ApiParamDoc;

/// What runs the TypeScript.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Dialect {
    /// Node.js: nil is `null` and several return values are an array.
    Js,
    /// Compiled to Lua: nil is `undefined`, several return values are a `LuaMultiReturn`, and
    /// functions take no `self`.
    Lua,
}

impl Dialect {
    fn nil(self) -> &'static str {
        match self {
            Self::Js => "null",
            Self::Lua => "undefined",
        }
    }

    /// Marks a parameter list as a function without `self`.
    pub fn no_self(self, params: &str) -> String {
        match (self, params) {
            (Self::Js, _) => params.to_owned(),
            (Self::Lua, "") => "this: void".to_owned(),
            (Self::Lua, _) => format!("this: void, {params}"),
        }
    }
}

/// Text that is safe inside a `/** */` comment.
pub fn sanitize_jsdoc(raw: &str) -> String {
    raw.replace("*/", "* /")
}

fn sanitize_ts_param_name(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('?');
    match trimmed {
        "default" | "function" | "class" | "var" | "let" | "const" | "new" | "delete" | "in"
        | "of" | "export" | "import" | "typeof" | "void" | "switch" | "case" | "return"
        | "package" | "interface" | "enum" => format!("{trimmed}_"),
        other => other.to_owned(),
    }
}

/// The parameter list of a documented function.
pub fn format_ts_api_params(params: &[ApiParamDoc], d: Dialect) -> String {
    let parsed: Vec<(String, bool, bool, String)> = params
        .iter()
        .flat_map(|p| {
            if p.name == "..." {
                vec![(
                    "args".to_owned(),
                    false,
                    true,
                    lua_type_to_ts(p.lua_type, d),
                )]
            } else {
                let optional = p.name.ends_with('?') || p.lua_type.trim().ends_with('?');
                let ty = lua_type_to_ts(p.lua_type.trim_end_matches('?'), d);
                // One doc row may name several numbers ("x1, y1, z1").
                p.name
                    .split(',')
                    .map(|n| {
                        (
                            sanitize_ts_param_name(n.trim()),
                            optional,
                            false,
                            ty.clone(),
                        )
                    })
                    .collect()
            }
        })
        .collect();
    render_ts_param_list(&parsed)
}

/// A parameter list from `name: type` texts, as `[exports]` has them.
pub fn format_ts_export_params(params: &[String], d: Dialect) -> String {
    let parsed: Vec<(String, bool, bool, String)> = params
        .iter()
        .map(|raw| {
            let trimmed = raw.trim();
            if trimmed == "..." || trimmed.starts_with("...:") {
                let ty = trimmed
                    .split_once(':')
                    .map(|(_, t)| lua_type_to_ts(t.trim(), d))
                    .unwrap_or_else(|| "any".to_owned());
                ("args".to_owned(), false, true, ty)
            } else if let Some((name_part, type_part)) = trimmed.split_once(':') {
                let optional = name_part.trim().ends_with('?') || type_part.trim().ends_with('?');
                let clean = sanitize_ts_param_name(name_part);
                let ty = lua_type_to_ts(type_part.trim().trim_end_matches('?'), d);
                (clean, optional, false, ty)
            } else {
                let optional = trimmed.ends_with('?');
                let clean = sanitize_ts_param_name(trimmed);
                (clean, optional, false, "any".to_owned())
            }
        })
        .collect();
    render_ts_param_list(&parsed)
}

fn render_ts_param_list(params: &[(String, bool, bool, String)]) -> String {
    let mut out = Vec::with_capacity(params.len());
    for (idx, (name, optional, is_rest, ty)) in params.iter().enumerate() {
        if *is_rest {
            let elem = if ty.contains('|') || ty.contains("=>") {
                format!("({ty})")
            } else {
                ty.clone()
            };
            out.push(format!("...{name}: {elem}[]"));
            continue;
        }
        // TypeScript forbids `a?: T, b: U` (optional parameter before required non-rest parameter)
        // or `a?: T, ...args: U[]`. Convert earlier optional params to `a: T | undefined` if needed.
        let has_following_required_or_rest = params[idx + 1..]
            .iter()
            .any(|(_, next_opt, next_rest, _)| !next_opt || *next_rest);
        if *optional && has_following_required_or_rest {
            out.push(format!("{name}: {ty} | undefined"));
        } else if *optional {
            out.push(format!("{name}?: {ty}"));
        } else {
            out.push(format!("{name}: {ty}"));
        }
    }
    out.join(", ")
}

/// A return type; several values separated by `,`.
pub fn lua_return_to_ts(raw: &str, d: Dialect) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "nil" {
        return "void".to_owned();
    }
    let parts = split_top_level(trimmed, ',');
    if parts.len() > 1 {
        let elems = parts
            .into_iter()
            .map(|p| lua_type_to_ts(p.trim(), d))
            .collect::<Vec<_>>()
            .join(", ");
        match d {
            Dialect::Js => format!("[{elems}]"),
            Dialect::Lua => format!("LuaMultiReturn<[{elems}]>"),
        }
    } else {
        lua_type_to_ts(trimmed, d)
    }
}

/// A Lua type annotation as TypeScript.
pub fn lua_type_to_ts(raw: &str, d: Dialect) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "any".to_owned();
    }
    // Top-level union `A | B`
    let union_parts = split_top_level(trimmed, '|');
    if union_parts.len() > 1 {
        return union_parts
            .into_iter()
            .map(|p| lua_type_to_ts(p.trim(), d))
            .collect::<Vec<_>>()
            .join(" | ");
    }
    // Optional suffix `T?`
    if let Some(inner) = trimmed.strip_suffix('?') {
        let inner_ts = lua_type_to_ts(inner, d);
        return format!("{inner_ts} | {}", d.nil());
    }
    // Array suffix `T[]`
    if let Some(inner) = trimmed.strip_suffix("[]") {
        let inner_ts = lua_type_to_ts(inner, d);
        if inner_ts.contains('|') || inner_ts.contains("=>") {
            return format!("({inner_ts})[]");
        }
        return format!("{inner_ts}[]");
    }
    // Function type `fun(params): ret` or `fun(params)`
    if let Some(rest) = trimmed.strip_prefix("fun(")
        && let Some(close_idx) = find_matching_paren(rest)
    {
        let params_raw = &rest[..close_idx];
        let after_paren = rest[close_idx + 1..].trim();
        let ret_ts = if let Some(ret_raw) = after_paren.strip_prefix(':') {
            lua_return_to_ts(ret_raw, d)
        } else {
            "void".to_owned()
        };
        let params_ts = if params_raw.trim().is_empty() {
            String::new()
        } else {
            let param_items: Vec<String> = split_top_level(params_raw, ',')
                .into_iter()
                .map(|s| s.trim().to_owned())
                .collect();
            format_ts_export_params(&param_items, d)
        };
        return format!("({}) => {ret_ts}", d.no_self(&params_ts));
    }
    // Generic `table<K, V>`
    if let Some(inner) = trimmed
        .strip_prefix("table<")
        .and_then(|s| s.strip_suffix('>'))
    {
        let kv = split_top_level(inner, ',');
        if kv.len() == 2 {
            let k = lua_type_to_ts(kv[0].trim(), d);
            let v = lua_type_to_ts(kv[1].trim(), d);
            return format!("Record<{k}, {v}>");
        }
        return "Record<string, any>".to_owned();
    }

    match trimmed {
        "integer" | "number" => "number".to_owned(),
        "string" => "string".to_owned(),
        "boolean" => "boolean".to_owned(),
        "nil" => d.nil().to_owned(),
        "any" | "..." => "any".to_owned(),
        "table" => "Record<string, any>".to_owned(),
        // Lua-only type names are not TypeScript types; an unknown name made the whole
        // americasm.d.ts fail to load in editors.
        "function" | "fun" => format!("({}) => any", d.no_self("...args: any[]")),
        "userdata" | "lightuserdata" | "thread" | "unknown" => "any".to_owned(),
        other => other.to_owned(),
    }
}

fn find_matching_paren(after_open: &str) -> Option<usize> {
    let mut depth = 1usize;
    for (idx, ch) in after_open.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(idx);
                }
            }
            _ => {}
        }
    }
    None
}

fn split_top_level(input: &str, sep: char) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut paren_depth = 0usize;
    let mut angle_depth = 0usize;
    let mut start = 0usize;
    for (idx, ch) in input.char_indices() {
        match ch {
            '(' => paren_depth += 1,
            ')' => paren_depth = paren_depth.saturating_sub(1),
            '<' => angle_depth += 1,
            '>' => angle_depth = angle_depth.saturating_sub(1),
            c if c == sep && paren_depth == 0 && angle_depth == 0 => {
                parts.push(&input[start..idx]);
                start = idx + c.len_utf8();
            }
            _ => {}
        }
    }
    parts.push(&input[start..]);
    parts
}
