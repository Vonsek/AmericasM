//! Strict secret redaction for support bundles, configs, and log tails.
//!
//! Guarantees that tokens, passwords, bearer credentials, and Ed25519 private key files
//! (`identity.key`, `server_identity.key`, etc.) are NEVER leaked into collected bundles.

use std::path::Path;

/// Canonical placeholder replacing every redacted secret value.
pub const REDACTED_MARKER: &str = "[REDACTED]";

/// Exact filenames that hold private keys or credentials and must NEVER be read into a bundle.
const SECRET_FILENAMES: &[&str] = &[
    "identity.key",
    "server_identity.key",
    "rcon.key",
    "admin.key",
    "secrets.json",
    "secrets.toml",
    ".env",
];

/// File extensions that hold private key material and must NEVER be read into a bundle.
const SECRET_EXTENSIONS: &[&str] = &["key", "pem", "p12", "pfx", "jks", "secret"];

/// Lowercase key/field name tokens whose values MUST be redacted in INI/CFG/TOML/JSON/log text.
const SECRET_KEY_TOKENS: &[&str] = &[
    "token",
    "panel_token",
    "admin_api_token",
    "cta_admin_api_token",
    "americasm_masterlist_owner_token",
    "masterlist_owner_token",
    "rcon_password",
    "owner_token",
    "api_token",
    "auth_token",
    "access_token",
    "refresh_token",
    "session_token",
    "bearer_token",
    "masterlist_token",
    "signing_key",
    "private_key",
    "private",
    "secret_key",
    "ed25519_secret",
    "client_secret",
    "webhook_url",
    "discord_webhook",
    "webhook",
    "password",
    "passwd",
    "passphrase",
    "credential",
    "authorization",
    "x-api-key",
    "x-admin-token",
    "x-owner-token",
    "set-cookie",
    "cookie",
    "cta_session",
    "cta_ml_session",
    "session_id",
    "jwt",
    "hmac_key",
];

/// Returns `true` if `path` refers to a private key or secret file that must NEVER be read.
pub fn is_secret_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    let lc = name.to_ascii_lowercase();
    if SECRET_FILENAMES.contains(&lc.as_str()) || lc.starts_with(".env.") {
        return true;
    }
    if lc.contains("identity") && (lc.ends_with(".key") || lc.ends_with(".bak")) {
        return true;
    }
    if let Some(ext) = path.extension().and_then(|s| s.to_str()) {
        let ext_lc = ext.to_ascii_lowercase();
        if SECRET_EXTENSIONS.contains(&ext_lc.as_str()) {
            return true;
        }
    }
    false
}

/// Redacts all sensitive tokens, passwords, bearer headers, PEM private keys, and key-value
/// assignments across arbitrary multi-line config or log text.
pub fn redact_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_pem_block = false;

    for line in input.split_inclusive('\n') {
        let (body, ending) = if let Some(stripped) = line.strip_suffix("\r\n") {
            (stripped, "\r\n")
        } else if let Some(stripped) = line.strip_suffix('\n') {
            (stripped, "\n")
        } else {
            (line, "")
        };

        let upper = body.to_ascii_uppercase();
        if upper.contains("-----BEGIN") && upper.contains("PRIVATE KEY") {
            in_pem_block = true;
            out.push_str(REDACTED_MARKER);
            out.push_str(ending);
            continue;
        }
        if in_pem_block {
            if upper.contains("-----END") && upper.contains("PRIVATE KEY") {
                in_pem_block = false;
            }
            continue;
        }

        let redacted_line = redact_line(body);
        out.push_str(&redacted_line);
        out.push_str(ending);
    }
    out
}

/// Redacts sensitive values on a single line (supports INI/TOML `k = v`, CFG `set k v`,
/// JSON `"k": "v"`, HTTP `Authorization: Bearer ...`, URL query `?token=...`, URL basic-auth
/// `://user:pass@`, Discord/Slack webhook URLs, CLI flags `--api-token <v>`, inline `key: val`,
/// and OS home directory usernames).
pub fn redact_line(line: &str) -> String {
    let mut cur = redact_bearer_and_basic(line);
    cur = redact_webhook_urls(&cur);
    cur = redact_url_basic_auth(&cur);
    cur = redact_cli_secret_flags(&cur);
    cur = redact_json_secret_fields(&cur);
    cur = redact_kv_or_cfg_line(&cur);
    cur = redact_inline_colon_secrets(&cur);
    cur = redact_query_params(&cur);
    cur = redact_home_paths(&cur);
    cur
}

/// Redacts OS user profile names in paths (`C:\Users\<name>\`, `/home/<name>/`, `/Users/<name>/`).
pub fn redact_home_paths(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let rest = &input[i..];
        let matched_sep_prefix = if rest.len() >= 7 && rest.as_bytes()[..7].eq_ignore_ascii_case("\\users\\".as_bytes()) {
            Some((7usize, b'\\'))
        } else if rest.len() >= 7 && rest.as_bytes()[..7].eq_ignore_ascii_case("/users/".as_bytes()) {
            Some((7usize, b'/'))
        } else if rest.len() >= 6 && rest.as_bytes()[..6].eq_ignore_ascii_case("/home/".as_bytes()) {
            Some((6usize, b'/'))
        } else {
            None
        };
        if let Some((plen, _sep)) = matched_sep_prefix {
            let user_start = i + plen;
            let mut user_end = user_start;
            while user_end < bytes.len()
                && !matches!(
                    bytes[user_end],
                    b'\\'
                        | b'/'
                        | b' '
                        | b'\t'
                        | b'"'
                        | b'\''
                        | b','
                        | b';'
                        | b')'
                        | b']'
                        | b'}'
                        | b'\r'
                        | b'\n'
                )
            {
                user_end += 1;
            }
            if user_end > user_start {
                let user_seg = &input[user_start..user_end];
                out.push_str(&rest[..plen]);
                if user_seg != REDACTED_MARKER {
                    out.push_str(REDACTED_MARKER);
                } else {
                    out.push_str(user_seg);
                }
                i = user_end;
                continue;
            }
        }
        let ch = rest.chars().next().expect("non-empty rest");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn redact_webhook_urls(line: &str) -> String {
    const PREFIXES: &[&str] = &[
        "https://discord.com/api/webhooks/",
        "https://discordapp.com/api/webhooks/",
        "https://ptb.discord.com/api/webhooks/",
        "https://canary.discord.com/api/webhooks/",
        "https://hooks.slack.com/services/",
    ];
    let lower = line.to_ascii_lowercase();
    if !PREFIXES.iter().any(|p| lower.contains(p)) {
        return line.to_owned();
    }
    let mut out = String::with_capacity(line.len());
    let bytes = line.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let rest_lower = &lower[i..];
        if let Some(&prefix) = PREFIXES.iter().find(|p| rest_lower.starts_with(**p)) {
            out.push_str(&line[i..i + prefix.len()]);
            let mut j = i + prefix.len();
            while j < bytes.len()
                && !matches!(
                    bytes[j],
                    b' ' | b'\t' | b'"' | b'\'' | b',' | b')' | b']' | b'}' | b'>' | b'\r' | b'\n'
                )
            {
                j += 1;
            }
            out.push_str(REDACTED_MARKER);
            i = j;
            continue;
        }
        let ch = line[i..].chars().next().expect("non-empty");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn redact_url_basic_auth(line: &str) -> String {
    if !line.contains("://") || !line.contains('@') {
        return line.to_owned();
    }
    let mut out = String::with_capacity(line.len());
    let bytes = line.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if let Some(rel) = line[i..].find("://") {
            let auth_start = i + rel + 3;
            out.push_str(&line[i..auth_start]);
            let mut j = auth_start;
            let mut at_pos = None;
            while j < bytes.len()
                && !matches!(
                    bytes[j],
                    b'/' | b' ' | b'\t' | b'"' | b'\'' | b'?' | b'#' | b'\r' | b'\n'
                )
            {
                if bytes[j] == b'@' {
                    at_pos = Some(j);
                    break;
                }
                j += 1;
            }
            if let Some(at) = at_pos {
                let userinfo = &line[auth_start..at];
                if userinfo.contains(':') {
                    out.push_str(REDACTED_MARKER);
                    out.push('@');
                    i = at + 1;
                    continue;
                }
            }
            i = auth_start;
        } else {
            out.push_str(&line[i..]);
            break;
        }
    }
    out
}

fn redact_cli_secret_flags(line: &str) -> String {
    if !line.contains("--") {
        return line.to_owned();
    }
    const FLAGS: &[&str] = &[
        "--api-token",
        "--owner-token",
        "--admin-token",
        "--admin-api-token",
        "--rcon-password",
        "--password",
        "--token",
        "--secret",
        "--webhook",
    ];
    let lower = line.to_ascii_lowercase();
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut i = 0usize;
    while i < bytes.len() {
        let rest_lower = &lower[i..];
        let matched = FLAGS.iter().copied().find(|flag| {
            if !rest_lower.starts_with(flag) {
                return false;
            }
            let prev_ok = i == 0 || bytes[i - 1].is_ascii_whitespace() || bytes[i - 1] == b'"';
            let after = i + flag.len();
            let next_ok = after < bytes.len() && matches!(bytes[after], b' ' | b'\t' | b'=');
            prev_ok && next_ok
        });
        if let Some(flag) = matched {
            let after = i + flag.len();
            out.push_str(&line[i..after]);
            let mut j = after;
            if j < bytes.len() && bytes[j] == b'=' {
                out.push('=');
                j += 1;
            } else {
                while j < bytes.len() && matches!(bytes[j], b' ' | b'\t') {
                    out.push(bytes[j] as char);
                    j += 1;
                }
            }
            j = skip_value_token(bytes, j);
            out.push_str(REDACTED_MARKER);
            i = j;
            continue;
        }
        let ch = line[i..].chars().next().expect("non-empty");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn skip_value_token(bytes: &[u8], start: usize) -> usize {
    let mut end = start;
    if end < bytes.len() && matches!(bytes[end], b'"' | b'\'') {
        let q = bytes[end];
        end += 1;
        while end < bytes.len() {
            if bytes[end] == b'\\' && end + 1 < bytes.len() {
                end += 2;
                continue;
            }
            if bytes[end] == q {
                end += 1;
                break;
            }
            end += 1;
        }
    } else {
        while end < bytes.len()
            && !matches!(
                bytes[end],
                b' ' | b'\t' | b',' | b';' | b'&' | b')' | b']' | b'}' | b'\r' | b'\n'
            )
        {
            end += 1;
        }
    }
    end
}

fn redact_inline_colon_secrets(line: &str) -> String {
    if !line.contains(':') {
        return line.to_owned();
    }
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut idx = 0usize;
    while idx < bytes.len() {
        if let Some(rel) = line[idx..].find(':') {
            let colon = idx + rel;
            // Skip URL schemes (`http://`) and JSON strings (handled by `redact_json_secret_fields`).
            if line[colon + 1..].starts_with("//") {
                out.push_str(&line[idx..=colon]);
                idx = colon + 1;
                continue;
            }
            let mut key_start = colon;
            while key_start > idx
                && (bytes[key_start - 1].is_ascii_alphanumeric()
                    || matches!(bytes[key_start - 1], b'_' | b'-'))
            {
                key_start -= 1;
            }
            let key = &line[key_start..colon];
            let preceded_by_quote = key_start > 0 && bytes[key_start - 1] == b'"';
            if !preceded_by_quote && !key.is_empty() && is_secret_key_name(key) {
                let mut val_start = colon + 1;
                while val_start < bytes.len() && matches!(bytes[val_start], b' ' | b'\t') {
                    val_start += 1;
                }
                if val_start < bytes.len() && !line[val_start..].starts_with(REDACTED_MARKER) {
                    out.push_str(&line[idx..val_start]);
                    let val_end = skip_value_token(bytes, val_start);
                    out.push_str(REDACTED_MARKER);
                    idx = val_end;
                    continue;
                }
            }
            out.push_str(&line[idx..=colon]);
            idx = colon + 1;
        } else {
            out.push_str(&line[idx..]);
            break;
        }
    }
    out
}

fn is_secret_key_name(raw_key: &str) -> bool {
    let cleaned = raw_key
        .trim()
        .trim_matches(|c: char| matches!(c, '"' | '\'' | '-' | '[' | ']'))
        .to_ascii_lowercase();
    if cleaned.is_empty() {
        return false;
    }
    SECRET_KEY_TOKENS
        .iter()
        .any(|&tok| cleaned == tok || cleaned.ends_with(tok) || cleaned.contains("secret"))
}

fn redact_bearer_and_basic(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let bytes = line.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        let rest = &line[i..];
        let matched_scheme = if rest.len() >= 7 && rest.as_bytes()[..7].eq_ignore_ascii_case("bearer ".as_bytes()) {
            Some(7)
        } else if rest.len() >= 6 && rest.as_bytes()[..6].eq_ignore_ascii_case("basic ".as_bytes()) {
            Some(6)
        } else {
            None
        };

        if let Some(prefix_len) = matched_scheme {
            let prev_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
            if prev_ok {
                out.push_str(&rest[..prefix_len]);
                let mut j = i + prefix_len;
                while j < bytes.len() && bytes[j] == b' ' {
                    out.push(' ');
                    j += 1;
                }
                let start = j;
                while j < bytes.len()
                    && !matches!(
                        bytes[j],
                        b' ' | b'\t' | b'"' | b'\'' | b',' | b'}' | b']' | b';' | b'\r' | b'\n'
                    )
                {
                    j += 1;
                }
                if j > start {
                    out.push_str(REDACTED_MARKER);
                }
                i = j;
                continue;
            }
        }

        let ch = rest.chars().next().expect("non-empty rest");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn redact_json_secret_fields(line: &str) -> String {
    if !line.contains('"') || !line.contains(':') {
        return line.to_owned();
    }
    let mut out = String::with_capacity(line.len());
    let bytes = line.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        if bytes[i] == b'"' {
            let key_start = i + 1;
            let mut key_end = key_start;
            while key_end < bytes.len() {
                if bytes[key_end] == b'\\' && key_end + 1 < bytes.len() {
                    key_end += 2;
                    continue;
                }
                if bytes[key_end] == b'"' {
                    break;
                }
                key_end += 1;
            }
            if key_end < bytes.len() && bytes[key_end] == b'"' {
                let key_str = &line[key_start..key_end];
                let after_quote = key_end + 1;
                let mut colon = after_quote;
                while colon < bytes.len() && bytes[colon].is_ascii_whitespace() {
                    colon += 1;
                }
                if colon < bytes.len() && bytes[colon] == b':' && is_secret_key_name(key_str) {
                    let mut val_start = colon + 1;
                    while val_start < bytes.len() && bytes[val_start].is_ascii_whitespace() {
                        val_start += 1;
                    }
                    out.push_str(&line[i..val_start]);
                    if val_start < bytes.len() && bytes[val_start] == b'"' {
                        let mut val_end = val_start + 1;
                        while val_end < bytes.len() {
                            if bytes[val_end] == b'\\' && val_end + 1 < bytes.len() {
                                val_end += 2;
                                continue;
                            }
                            if bytes[val_end] == b'"' {
                                val_end += 1;
                                break;
                            }
                            val_end += 1;
                        }
                        out.push('"');
                        out.push_str(REDACTED_MARKER);
                        out.push('"');
                        i = val_end;
                        continue;
                    } else {
                        let mut val_end = val_start;
                        while val_end < bytes.len()
                            && !matches!(bytes[val_end], b',' | b'}' | b']' | b' ' | b'\t')
                        {
                            val_end += 1;
                        }
                        out.push('"');
                        out.push_str(REDACTED_MARKER);
                        out.push('"');
                        i = val_end;
                        continue;
                    }
                }
            }
        }
        let ch = line[i..].chars().next().expect("non-empty slice");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn redact_kv_or_cfg_line(line: &str) -> String {
    let trimmed = line.trim_start();
    let indent_len = line.len() - trimmed.len();
    let indent = &line[..indent_len];

    // 1. Handle server.cfg commands: `set <key> <val>`, `setr <key> <val>`, `sets <key> <val>`,
    //    `rcon_password <val>`, `admin_api_token <val>`, `owner_token <val>`.
    let mut parts = trimmed.split_whitespace();
    if let Some(first) = parts.next() {
        let first_lc = first.to_ascii_lowercase();
        if matches!(first_lc.as_str(), "set" | "setr" | "sets") {
            if let Some(key) = parts.next()
                && is_secret_key_name(key)
            {
                return format!("{indent}{first} {key} {REDACTED_MARKER}");
            }
        } else if !first.contains('=')
            && !first.contains(':')
            && is_secret_key_name(first)
            && parts.next().is_some()
        {
            return format!("{indent}{first} {REDACTED_MARKER}");
        }
    }

    // 2. Handle INI/TOML/header `key = value` or `key: value` (skip JSON objects already handled).
    if !trimmed.starts_with('{') && !trimmed.starts_with('[') {
        for sep in ['=', ':'] {
            if let Some(pos) = trimmed.find(sep) {
                let left = &trimmed[..pos];
                let right = &trimmed[pos + 1..];
                // Avoid splitting URLs (`http://...`) or timestamps (`12:34:56`) as key:value.
                if sep == ':' && right.starts_with("//") {
                    continue;
                }
                if !left.contains(' ') && is_secret_key_name(left) {
                    let ws_after = right.len() - right.trim_start().len();
                    let pad = &right[..ws_after];
                    return format!("{indent}{left}{sep}{pad}{REDACTED_MARKER}");
                }
            }
        }
    }

    // 3. Handle inline key=value tokens inside log lines (e.g. `rcon_password=abc123`).
    let mut out = String::with_capacity(line.len());
    let mut idx = 0usize;
    let bytes = line.as_bytes();
    while idx < bytes.len() {
        if let Some(eq_rel) = line[idx..].find('=') {
            let eq = idx + eq_rel;
            let mut key_start = eq;
            while key_start > idx
                && (bytes[key_start - 1].is_ascii_alphanumeric()
                    || matches!(bytes[key_start - 1], b'_' | b'-'))
            {
                key_start -= 1;
            }
            let key = &line[key_start..eq];
            if !key.is_empty() && is_secret_key_name(key) {
                out.push_str(&line[idx..=eq]);
                let val_end = skip_value_token(bytes, eq + 1);
                out.push_str(REDACTED_MARKER);
                idx = val_end;
                continue;
            }
            out.push_str(&line[idx..=eq]);
            idx = eq + 1;
        } else {
            out.push_str(&line[idx..]);
            break;
        }
    }
    out
}

fn redact_query_params(line: &str) -> String {
    if !line.contains('?') && !line.contains('&') {
        return line.to_owned();
    }
    let mut out = String::with_capacity(line.len());
    let bytes = line.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if matches!(bytes[i], b'?' | b'&') {
            out.push(bytes[i] as char);
            i += 1;
            let key_start = i;
            while i < bytes.len() && !matches!(bytes[i], b'=' | b'&' | b' ' | b'"' | b'\'') {
                i += 1;
            }
            let key = &line[key_start..i];
            out.push_str(key);
            if i < bytes.len()
                && bytes[i] == b'='
                && (key.eq_ignore_ascii_case("token") || is_secret_key_name(key))
            {
                out.push('=');
                i += 1;
                while i < bytes.len() && !matches!(bytes[i], b'&' | b' ' | b'"' | b'\'' | b'#') {
                    i += 1;
                }
                out.push_str(REDACTED_MARKER);
            }
            continue;
        }
        let ch = line[i..].chars().next().expect("non-empty");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}
