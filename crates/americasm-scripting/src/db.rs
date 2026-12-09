//! Parameterized SQLite bridge traits and strict resource-namespace SQL validation for Lua 5.4.
//!
//! Every server resource is confined to its own `res_<sanitized_name>_*` table namespace and
//! MUST use positional `?` parameters (`DbQuery` / `DbExecute`). Core server tables
//! (`characters`, `economy`, `economy_accounts`, `bans`, `schema_migrations`) and SQLite
//! system/pragma statements are strictly forbidden.

/// Maximum SQL statement length accepted from a Lua resource.
pub const MAX_DB_SQL_LEN: usize = 2048;

/// Maximum positional `?` parameters accepted per query/execute call.
pub const MAX_DB_PARAMS: usize = 32;

/// Maximum rows returned by a single `DbQuery` call.
pub const MAX_DB_QUERY_ROWS: usize = 256;

/// Maximum byte length of a single returned text/blob cell in `DbQuery`.
pub const MAX_DB_CELL_BYTES: usize = 16_384;

/// Parameter / cell value exchanged across the Lua <-> SQLite bridge.
#[derive(Clone, Debug, PartialEq)]
pub enum DbValue {
    Null,
    Int(i64),
    Float(f64),
    Text(String),
    Blob(Vec<u8>),
}

/// Ordered column `(name, value)` pairs for a single returned SQL row.
pub type DbRow = Vec<(String, DbValue)>;

/// Host-supplied SQLite execution bridge invoked by server-side Lua `DbQuery` / `DbExecute`.
pub trait DbBridge: Send + Sync {
    fn query(&self, resource: &str, sql: &str, params: &[DbValue]) -> Result<Vec<DbRow>, String>;
    fn execute(&self, resource: &str, sql: &str, params: &[DbValue]) -> Result<u64, String>;
}

/// Computes the canonical SQL table prefix `res_<sanitized_name>__` for `resource`.
///
/// Non-alphanumeric characters (such as `-` in `cta-shop`) are normalized to `_`, consecutive
/// underscores are collapsed so `<clean>` never contains `__`, and the prefix is terminated with
/// a double underscore (`__`) so `"cta"` (`res_cta__`) can never prefix-collide with `"cta-shop"`
/// (`res_cta_shop__`).
pub fn resource_db_table_prefix(resource: &str) -> String {
    let mut sanitized = String::with_capacity(resource.len());
    let mut prev_underscore = false;
    for ch in resource.chars() {
        if ch.is_ascii_alphanumeric() {
            sanitized.push(ch.to_ascii_lowercase());
            prev_underscore = false;
        } else if (ch == '-' || ch == '_') && !prev_underscore {
            sanitized.push('_');
            prev_underscore = true;
        }
    }
    let clean = sanitized.trim_matches('_');
    if clean.is_empty() {
        "res_unnamed__".to_owned()
    } else {
        format!("res_{clean}__")
    }
}

/// Returns `true` if `table_lc` (lowercased SQL identifier) belongs strictly to `canonical_prefix`
/// (`res_<clean>__*`) or its collision-free legacy single-word suffix (`res_<clean>_<word>` with
/// zero underscores in `<word>`).
fn is_table_in_resource_namespace(table_lc: &str, canonical_prefix: &str) -> bool {
    if let Some(rest) = table_lc.strip_prefix(canonical_prefix) {
        return !rest.is_empty() && !rest.starts_with('_');
    }
    if let Some(legacy_prefix) = canonical_prefix.strip_suffix('_')
        && let Some(rest) = table_lc.strip_prefix(legacy_prefix)
    {
        return !rest.is_empty() && !rest.contains('_');
    }
    false
}

/// Strictly validates a Lua resource SQL statement before execution:
/// - Rejects empty/oversized SQL, comments (`--`, `/*`), and multi-statement `;` chains.
/// - Rejects `PRAGMA`, `ATTACH`, `DETACH`, `VACUUM`, `REINDEX`, `LOAD_EXTENSION`,
///   SQLite catalog tables, and core server tables (`characters`, `economy`, `economy_accounts`,
///   `bans`, `schema_migrations`).
/// - Enforces read-only `SELECT` for `is_query == true`, and `CREATE TABLE`/`INSERT`/`UPDATE`/
///   `DELETE`/`DROP TABLE` for `is_query == false`.
/// - Enforces that EVERY referenced table identifier begins with `res_<resource>_`.
/// - Verifies positional `?` placeholder count matches `param_count` and `<= MAX_DB_PARAMS`.
pub fn validate_resource_sql(
    resource: &str,
    sql: &str,
    param_count: usize,
    is_query: bool,
) -> Result<(), String> {
    if param_count > MAX_DB_PARAMS {
        return Err(format!(
            "too many SQL parameters ({param_count} > {MAX_DB_PARAMS})"
        ));
    }
    let trimmed = sql.trim();
    if trimmed.is_empty() {
        return Err("empty SQL statement".to_owned());
    }
    if trimmed.len() > MAX_DB_SQL_LEN {
        return Err(format!(
            "SQL statement length {} exceeds limit {MAX_DB_SQL_LEN}",
            trimmed.len()
        ));
    }

    // Tokenize SQL safely (tracking single-quoted literals, rejecting unquoted `;`/`--`/`/*`/`*/`,
    // and counting unquoted `?` placeholders).
    let (tokens, placeholders) = tokenize_sql(trimmed)?;
    if tokens.is_empty() {
        return Err("empty SQL statement".to_owned());
    }
    if placeholders != param_count {
        return Err(format!(
            "SQL parameter mismatch: statement has {placeholders} '?' placeholder(s), got {param_count} parameter(s)"
        ));
    }

    let prefix = resource_db_table_prefix(resource);
    let upper: Vec<String> = tokens.iter().map(|t| t.to_ascii_uppercase()).collect();

    // 1. Check statement verb allowlist.
    if is_query {
        if upper[0] != "SELECT" {
            return Err("DbQuery only permits read-only SELECT statements".to_owned());
        }
    } else {
        let allowed_verb = upper[0] == "INSERT"
            || upper[0] == "UPDATE"
            || upper[0] == "DELETE"
            || (upper.len() >= 2 && upper[0] == "CREATE" && upper[1] == "TABLE")
            || (upper.len() >= 2 && upper[0] == "DROP" && upper[1] == "TABLE");
        if !allowed_verb {
            return Err(
                "DbExecute only permits CREATE TABLE, INSERT, UPDATE, DELETE, or DROP TABLE"
                    .to_owned(),
            );
        }
    }

    // 2. Reject forbidden keywords, system catalogs, OOM blob functions, and core server tables.
    const FORBIDDEN_TOKENS: &[&str] = &[
        "PRAGMA",
        "ATTACH",
        "DETACH",
        "VACUUM",
        "REINDEX",
        "ANALYZE",
        "ALTER",
        "LOAD_EXTENSION",
        "FTS3_TOKENIZER",
        "ZEROBLOB",
        "RANDOMBLOB",
        "RECURSIVE",
        "SQLITE_MASTER",
        "SQLITE_SCHEMA",
        "SQLITE_TEMP_MASTER",
        "SQLITE_TEMP_SCHEMA",
        "SQLITE_STAT1",
        "SQLITE_STAT4",
        "SQLITE_SEQUENCE",
        "SCHEMA_MIGRATIONS",
        "SCHEMA_META",
        "CHARACTERS",
        "ECONOMY",
        "ECONOMY_ACCOUNTS",
        "BANS",
        "WHITELIST",
        "TRIGGER",
        "VIEW",
        "VIRTUAL",
        "INDEXED",
    ];
    for tok in &upper {
        if FORBIDDEN_TOKENS.contains(&tok.as_str())
            || tok.starts_with("PRAGMA_")
            || tok.starts_with("SQLITE_MASTER")
            || tok.starts_with("SQLITE_SCHEMA")
            || tok.starts_with("SQLITE_TEMP_")
            || tok.starts_with("SQLITE_STAT")
            || tok == "WITH"
        {
            return Err(format!("forbidden SQL keyword or protected table: {tok}"));
        }
        // Reject schema-qualified prefixes like `main.characters` or `temp.x`.
        if tok.contains('.') && (tok.starts_with("MAIN.") || tok.starts_with("TEMP.")) {
            return Err(format!("schema-qualified table reference forbidden: {tok}"));
        }
        // Defense-in-depth: ANY qualified table reference (`tbl.col`) or resource-scoped
        // identifier (`res_*_*` / `res_*__*`, single OR double underscore) MUST belong strictly
        // to this resource's own namespace (while allowing ordinary column names like `res_id`).
        let tok_lc = tok.to_ascii_lowercase();
        if let Some((lhs, _rhs)) = tok_lc.split_once('.') {
            if lhs.starts_with("res_") && !is_table_in_resource_namespace(lhs, &prefix) {
                return Err(format!(
                    "cross-resource identifier '{tok}' is outside namespace '{prefix}*'"
                ));
            }
        } else if tok_lc.starts_with("res_")
            && tok_lc.bytes().filter(|&b| b == b'_').count() >= 2
            && !is_table_in_resource_namespace(&tok_lc, &prefix)
        {
            return Err(format!(
                "cross-resource identifier '{tok}' is outside namespace '{prefix}*'"
            ));
        }
    }

    // 3. Validate EVERY table identifier following FROM, JOIN (including comma-joins at ANY
    //    nesting depth via an explicit depth stack!), INTO, UPDATE, TABLE, and REFERENCES.
    let mut found_table = false;
    let mut paren_depth = 0usize;
    let mut table_list_depths: Vec<usize> = Vec::new();
    let mut i = 0usize;
    while i < upper.len() {
        let kw = upper[i].as_str();
        if kw == "(" {
            paren_depth = paren_depth.saturating_add(1);
            i += 1;
            continue;
        }
        if kw == ")" {
            paren_depth = paren_depth.saturating_sub(1);
            while table_list_depths.last().is_some_and(|&d| d > paren_depth) {
                table_list_depths.pop();
            }
            i += 1;
            continue;
        }
        if table_list_depths.last() == Some(&paren_depth) {
            if kw == "," {
                let comma_table_idx = i + 1;
                validate_table_token(tokens.get(comma_table_idx), "FROM/JOIN ,", &prefix)?;
                found_table = true;
                i = comma_table_idx + 1;
                continue;
            }
            if matches!(
                kw,
                "WHERE"
                    | "GROUP"
                    | "ORDER"
                    | "HAVING"
                    | "LIMIT"
                    | "OFFSET"
                    | "UNION"
                    | "EXCEPT"
                    | "INTERSECT"
                    | "SET"
                    | "VALUES"
                    | "RETURNING"
                    | "SELECT"
            ) {
                table_list_depths.pop();
            }
        }

        let next_idx = match kw {
            "FROM" | "JOIN" | "INTO" | "REFERENCES" => Some(i + 1),
            "UPDATE" => {
                // Skip optional `OR REPLACE` / `OR IGNORE` / `OR ABORT` / `OR FAIL` / `OR ROLLBACK`
                if upper.get(i + 1).map(String::as_str) == Some("OR") {
                    Some(i + 3)
                } else {
                    Some(i + 1)
                }
            }
            "TABLE" => {
                // Skip optional `IF NOT EXISTS` or `IF EXISTS`
                if upper.get(i + 1).map(String::as_str) == Some("IF") {
                    if upper.get(i + 2).map(String::as_str) == Some("NOT")
                        && upper.get(i + 3).map(String::as_str) == Some("EXISTS")
                    {
                        Some(i + 4)
                    } else if upper.get(i + 2).map(String::as_str) == Some("EXISTS") {
                        Some(i + 3)
                    } else {
                        Some(i + 1)
                    }
                } else {
                    Some(i + 1)
                }
            }
            _ => None,
        };
        if let Some(tidx) = next_idx {
            validate_table_token(tokens.get(tidx), kw, &prefix)?;
            found_table = true;
            if kw == "FROM" || kw == "JOIN" {
                if table_list_depths.last() != Some(&paren_depth) {
                    table_list_depths.push(paren_depth);
                }
            } else if table_list_depths.last() == Some(&paren_depth) {
                table_list_depths.pop();
            }
            i = tidx + 1;
            continue;
        }
        i += 1;
    }

    if !found_table {
        return Err("SQL statement must target a resource-namespaced table".to_owned());
    }
    Ok(())
}

/// Lightweight SQL tokenizer that rejects quoted identifier bypasses (`"`, `` ` ``, `[...]`)
/// and named/numbered parameter tricks (`:name`, `@name`, `$name`, `?1`), while safely
/// skipping single-quoted literals and counting positional `?` placeholders.
fn tokenize_sql(sql: &str) -> Result<(Vec<String>, usize), String> {
    let bytes = sql.as_bytes();
    let mut tokens = Vec::new();
    let mut placeholders = 0usize;
    let mut i = 0usize;

    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b == b'\'' {
            // Single-quoted SQL string literal (skip safely; handles escaped `''`).
            i += 1;
            let mut closed = false;
            while i < bytes.len() {
                if bytes[i] == b'\'' {
                    if bytes.get(i + 1) == Some(&b'\'') {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                return Err("unterminated SQL string literal".to_owned());
            }
            continue;
        }
        if matches!(b, b'"' | b'`' | b'[' | b']') {
            return Err(
                "quoted SQL identifiers are forbidden; use unquoted res_<name>__* identifiers"
                    .to_owned(),
            );
        }
        if b == b';' {
            if bytes[i + 1..].iter().all(u8::is_ascii_whitespace) {
                break;
            }
            return Err("multi-statement SQL is forbidden".to_owned());
        }
        if (b == b'-' && bytes.get(i + 1) == Some(&b'-'))
            || (b == b'/' && bytes.get(i + 1) == Some(&b'*'))
            || (b == b'*' && bytes.get(i + 1) == Some(&b'/'))
        {
            return Err("SQL comments are forbidden".to_owned());
        }
        if b == b'?' {
            if bytes.get(i + 1).is_some_and(u8::is_ascii_digit) {
                return Err("numbered placeholders (?1) are forbidden; use plain '?'".to_owned());
            }
            placeholders += 1;
            i += 1;
            continue;
        }
        if matches!(b, b':' | b'@' | b'$') {
            return Err("named SQL parameters are forbidden; use positional '?'".to_owned());
        }
        if b.is_ascii_alphanumeric() || b == b'_' || b == b'.' {
            let start = i;
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'.')
            {
                i += 1;
            }
            tokens.push(sql[start..i].to_owned());
            continue;
        }
        if b == b'(' {
            tokens.push("(".to_owned());
            i += 1;
            continue;
        }
        if b == b')' {
            tokens.push(")".to_owned());
            i += 1;
            continue;
        }
        if b == b',' {
            tokens.push(",".to_owned());
            i += 1;
            continue;
        }
        // Other punctuation (`=`, `<`, `>`, `+`, `-`, `*`, etc.)
        i += 1;
    }

    Ok((tokens, placeholders))
}

fn validate_table_token(raw_opt: Option<&String>, kw: &str, prefix: &str) -> Result<(), String> {
    let Some(raw_table) = raw_opt else {
        return Err(format!("missing table name after {kw}"));
    };
    let table_lc = raw_table.to_ascii_lowercase();
    if table_lc.starts_with('(') {
        return Err("subqueries in FROM/JOIN are not permitted".to_owned());
    }
    if !table_lc
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    {
        return Err(format!("invalid SQL table identifier '{raw_table}'"));
    }
    if !is_table_in_resource_namespace(&table_lc, prefix) {
        let legacy = prefix.strip_suffix('_').unwrap_or(prefix);
        return Err(format!(
            "table '{raw_table}' is outside resource namespace '{prefix}*' (or legacy '{legacy}<word>' with no further '_')"
        ));
    }
    Ok(())
}
