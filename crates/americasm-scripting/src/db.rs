//! Parameterized SQLite bridge traits and strict resource-namespace SQL validation for Lua 5.4.
//!
//! Every server resource is confined to its own `res_<sanitized_name>_*` table namespace and
//! MUST use positional `?` parameters (`DbQuery` / `DbExecute`). Core server tables
//! (`characters`, `economy`, `economy_accounts`, `bans`, `schema_migrations`) and SQLite
//! system/pragma statements are strictly forbidden.

/// Maximum SQL statement length accepted from a Lua resource.
pub const MAX_DB_SQL_LEN: usize = 16_384;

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

    /// Runs an `INSERT` into `table` and returns the affected row count and the rowid of the last
    /// inserted row (`0` when nothing was inserted). The default reads the rowid with a second
    /// call; bridges whose connection other callers share should read both in one step.
    fn execute_insert(
        &self,
        resource: &str,
        sql: &str,
        params: &[DbValue],
        table: &str,
    ) -> Result<(u64, i64), String> {
        let affected = self.execute(resource, sql, params)?;
        if affected == 0 {
            return Ok((0, 0));
        }
        let rows = self.query(
            resource,
            &format!("SELECT last_insert_rowid() AS id FROM {table} LIMIT 1"),
            &[],
        )?;
        let id = rows
            .first()
            .and_then(|row| row.first())
            .map_or(0, |(_, v)| if let DbValue::Int(i) = v { *i } else { 0 });
        Ok((affected, id))
    }

    /// Runs `steps` (`(sql, params, is_query)`) as one transaction: all commit or none. Returns
    /// each step's affected row count and last insert rowid. The default refuses, so a bridge
    /// without real transactions never runs a partial one.
    fn execute_transaction(
        &self,
        resource: &str,
        steps: Vec<(String, Vec<DbValue>, bool)>,
    ) -> Result<Vec<(u64, i64)>, String> {
        let _ = (resource, steps);
        Err("this database bridge does not support transactions".to_owned())
    }

    /// Changes one column's definition (and name) by rebuilding its table inside one
    /// transaction, with [`run_column_change`] doing the work: everything applies, or nothing
    /// does. The default refuses.
    fn change_column(&self, resource: &str, change: &ColumnChange) -> Result<(), String> {
        let _ = (resource, change);
        Err("this database bridge cannot change column definitions".to_owned())
    }
}

/// A new definition for one column (`ALTER TABLE ... MODIFY` / `CHANGE COLUMN` in MySQL).
/// SQLite cannot change a column's type, `NOT NULL` or default in place, so the table is
/// rebuilt: see [`run_column_change`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColumnChange {
    /// Table name, in the resource's namespace.
    pub table: String,
    /// The column as it is named now.
    pub column: String,
    /// The name it gets (the same as `column` when only the definition changes).
    pub new_name: String,
    /// SQLite type of the new definition (`VARCHAR ( 255 )`); empty for none.
    pub column_type: String,
    /// Column constraints after the type (`NOT NULL DEFAULT 0`); may be empty.
    pub constraints: String,
}

/// What [`run_column_change`] reads about a table: its `CREATE TABLE` statement and the
/// `CREATE INDEX` statements of its named indexes, as SQLite stores them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TableSchema {
    pub create_sql: String,
    pub index_sqls: Vec<String>,
}

/// Suffix of the scratch table a column change copies the rows into.
const REBUILD_SUFFIX: &str = "_amrebuild";

/// Applies `change`. The caller runs this inside one transaction and rolls it back on `Err`
/// (with foreign key enforcement off around it, as SQLite documents for table rebuilds: the table
/// is dropped and made again, so the caller checks the references before the commit).
/// `read_schema` returns the table's schema (`None` when there is no such table); `exec` runs one
/// statement. Every statement is checked with [`validate_resource_sql`] before it runs.
///
/// Steps: a rename (`RENAME COLUMN`, which also updates indexes and constraints) when the name
/// changes, then the rebuild SQLite documents for column changes: a new table with the new
/// definition, the rows copied over, the old table dropped, the new one renamed into its place
/// and the named indexes made again. As in MySQL, the column keeps its keys: an inline
/// `PRIMARY KEY` or `UNIQUE` stays unless the new definition says so itself, and an
/// `INTEGER PRIMARY KEY` (SQLite's own row numbering) stays `INTEGER` while the new type is a
/// whole-number type.
pub fn run_column_change(
    resource: &str,
    change: &ColumnChange,
    read_schema: &mut dyn FnMut(&str) -> Result<Option<TableSchema>, String>,
    exec: &mut dyn FnMut(&str) -> Result<(), String>,
) -> Result<(), String> {
    let prefix = resource_db_table_prefix(resource);
    for name in [&change.table, &change.column, &change.new_name] {
        if !is_simple_identifier(name) {
            return Err(format!(
                "`{name}` must use only letters, digits and _ to change a column"
            ));
        }
    }
    let table = change.table.to_ascii_lowercase();
    if !is_table_in_resource_namespace(&table, &prefix) {
        return Err(format!(
            "table '{}' is outside resource namespace '{prefix}*'",
            change.table
        ));
    }
    let mut run = |sql: String| -> Result<(), String> {
        validate_resource_sql(resource, &sql, 0, false)?;
        exec(&sql)
    };
    let schema =
        read_schema(&table)?.ok_or_else(|| format!("table '{}' does not exist", change.table))?;
    let mut column = change.column.clone();
    if !change.new_name.eq_ignore_ascii_case(&change.column) {
        let (entries, _) = split_create_table(&schema.create_sql)?;
        if entries
            .iter()
            .any(|e| column_entry_name(e).is_some_and(|n| n.eq_ignore_ascii_case(&change.new_name)))
        {
            return Err(format!(
                "table '{}' already has a column '{}'",
                change.table, change.new_name
            ));
        }
        run(format!(
            "ALTER TABLE {table} RENAME COLUMN {} TO {}",
            change.column, change.new_name
        ))?;
        column = change.new_name.clone();
    }
    let schema = if column == change.column {
        schema
    } else {
        read_schema(&table)?.ok_or_else(|| format!("table '{}' does not exist", change.table))?
    };
    for sql in plan_column_rebuild(&table, &schema, &column, change)? {
        run(sql)?;
    }
    Ok(())
}

/// The statements that rebuild `table` with `change` applied to `column` (see
/// [`run_column_change`]).
fn plan_column_rebuild(
    table: &str,
    schema: &TableSchema,
    column: &str,
    change: &ColumnChange,
) -> Result<Vec<String>, String> {
    let (entries, suffix) = split_create_table(&schema.create_sql)?;
    let table_pk_on_column = entries.iter().any(|e| {
        let w = sql_words(e);
        let at = if w
            .first()
            .is_some_and(|t| t.eq_ignore_ascii_case("CONSTRAINT"))
        {
            2
        } else {
            0
        };
        w.get(at).is_some_and(|t| t.eq_ignore_ascii_case("PRIMARY"))
            && w.get(at + 1).is_some_and(|t| t.eq_ignore_ascii_case("KEY"))
            && w.get(at + 2).is_some_and(|t| t == "(")
            && w.get(at + 3)
                .is_some_and(|t| t.eq_ignore_ascii_case(column))
            && w.get(at + 4).is_some_and(|t| t == ")")
    });
    let mut columns = Vec::new();
    let mut rebuilt = Vec::with_capacity(entries.len());
    let mut found = false;
    for entry in &entries {
        let Some(name) = column_entry_name(entry) else {
            rebuilt.push(entry.clone());
            continue;
        };
        if !is_simple_identifier(&name) {
            return Err(format!(
                "column `{name}` must use only letters, digits and _ to rebuild the table"
            ));
        }
        if name.eq_ignore_ascii_case(column) {
            found = true;
            rebuilt.push(new_column_entry(entry, change, table_pk_on_column));
        } else {
            rebuilt.push(entry.clone());
        }
        columns.push(name);
    }
    if !found {
        return Err(format!(
            "table '{}' has no column '{}'",
            change.table, change.column
        ));
    }
    let scratch = format!("{table}{REBUILD_SUFFIX}");
    let list = columns.join(", ");
    let mut steps = vec![
        format!("CREATE TABLE {scratch} ({}){suffix}", rebuilt.join(", ")),
        format!("INSERT INTO {scratch} ({list}) SELECT {list} FROM {table}"),
        format!("DROP TABLE {table}"),
        format!("ALTER TABLE {scratch} RENAME TO {table}"),
    ];
    steps.extend(schema.index_sqls.iter().cloned());
    Ok(steps)
}

/// The new definition of the changed column, keeping its keys as MySQL does.
fn new_column_entry(old_entry: &str, change: &ColumnChange, table_pk_on_column: bool) -> String {
    let old = sql_words(old_entry);
    let has = |words: &[String], kw: &str| words.iter().any(|w| w.eq_ignore_ascii_case(kw));
    let mut constraints = sql_words(&change.constraints);
    let mut column_type = change.column_type.clone();
    let old_inline_pk = has(&old, "PRIMARY");
    if table_pk_on_column {
        // The table's own `PRIMARY KEY (col)` stays; a second one would be refused.
        if let Some(p) = constraints
            .iter()
            .position(|w| w.eq_ignore_ascii_case("PRIMARY"))
            && constraints
                .get(p + 1)
                .is_some_and(|w| w.eq_ignore_ascii_case("KEY"))
        {
            constraints.drain(p..p + 2);
        }
    }
    let new_pk = has(&constraints, "PRIMARY");
    let integer_type = column_type.to_ascii_uppercase().contains("INT");
    let old_rowid = old
        .get(1)
        .is_some_and(|t| t.eq_ignore_ascii_case("INTEGER"))
        && (old_inline_pk || table_pk_on_column);
    if old_rowid && integer_type {
        column_type = "INTEGER".to_owned();
    }
    let mut extra = Vec::new();
    if old_inline_pk && !new_pk {
        extra.push("PRIMARY KEY".to_owned());
        if has(&old, "AUTOINCREMENT") && column_type.eq_ignore_ascii_case("INTEGER") {
            extra.push("AUTOINCREMENT".to_owned());
        }
    }
    if has(&old, "UNIQUE") && !has(&constraints, "UNIQUE") {
        extra.push("UNIQUE".to_owned());
    }
    let mut parts = vec![change.new_name.clone()];
    if !column_type.trim().is_empty() {
        parts.push(column_type.trim().to_owned());
    }
    parts.extend(constraints);
    parts.extend(extra);
    parts.join(" ")
}

fn is_simple_identifier(name: &str) -> bool {
    name.chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// The column name of a `CREATE TABLE` entry, or `None` for a table constraint.
fn column_entry_name(entry: &str) -> Option<String> {
    let first = sql_words(entry).into_iter().next()?;
    let constraint = ["CONSTRAINT", "PRIMARY", "UNIQUE", "CHECK", "FOREIGN"]
        .iter()
        .any(|k| first.eq_ignore_ascii_case(k));
    (!constraint).then_some(first)
}

/// Words, quoted strings, multi-character SQL operators and single punctuation marks of `sql`, in order.
fn sql_words(sql: &str) -> Vec<String> {
    let chars: Vec<char> = sql.chars().collect();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
        } else if c == '\'' {
            let start = i;
            i += 1;
            while i < chars.len() {
                if chars[i] == '\'' {
                    if chars.get(i + 1) == Some(&'\'') {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            out.push(chars[start..i].iter().collect());
        } else if c.is_ascii_alphanumeric() || c == '_' || c == '.' {
            let start = i;
            while i < chars.len()
                && (chars[i].is_ascii_alphanumeric() || chars[i] == '_' || chars[i] == '.')
            {
                i += 1;
            }
            out.push(chars[start..i].iter().collect());
        } else if let Some(&next) = chars.get(i + 1)
            && matches!(
                (c, next),
                ('<', '=')
                    | ('>', '=')
                    | ('!', '=')
                    | ('<', '>')
                    | ('|', '|')
                    | ('&', '&')
                    | ('=', '=')
                    | ('<', '<')
                    | ('>', '>')
                    | (':', '=')
                    | ('-', '>')
            )
        {
            if (c, next) == ('-', '>') && chars.get(i + 2) == Some(&'>') {
                out.push("->>".to_owned());
                i += 3;
            } else {
                let mut op = String::with_capacity(2);
                op.push(c);
                op.push(next);
                out.push(op);
                i += 2;
            }
        } else {
            out.push(c.to_string());
            i += 1;
        }
    }
    out
}

/// The entries between the outer parentheses of a `CREATE TABLE` statement, and what follows
/// the closing one (`WITHOUT ROWID`, `STRICT`).
fn split_create_table(sql: &str) -> Result<(Vec<String>, String), String> {
    let mut depth = 0usize;
    let mut in_str = false;
    let mut start = None;
    let mut entries = Vec::new();
    let mut piece = String::new();
    for (idx, c) in sql.char_indices() {
        if in_str {
            in_str = c != '\'';
            piece.push(c);
            continue;
        }
        match c {
            '\'' => {
                in_str = true;
                piece.push(c);
            }
            '(' => {
                depth += 1;
                if depth == 1 && start.is_none() {
                    start = Some(idx);
                } else {
                    piece.push(c);
                }
            }
            ')' => {
                depth = depth.saturating_sub(1);
                if depth == 0 && start.is_some() {
                    entries.push(piece.trim().to_owned());
                    let suffix = sql[idx + 1..].trim().trim_end_matches(';').trim_end();
                    if entries.iter().any(String::is_empty) {
                        return Err("could not read the table's columns".to_owned());
                    }
                    let suffix = if suffix.is_empty() {
                        String::new()
                    } else {
                        format!(" {suffix}")
                    };
                    return Ok((entries, suffix));
                }
                piece.push(c);
            }
            ',' if depth == 1 => entries.push(std::mem::take(&mut piece).trim().to_owned()),
            _ if depth >= 1 => piece.push(c),
            _ => {}
        }
    }
    Err("could not read the table's columns".to_owned())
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
///   `DELETE`/`DROP TABLE`/`ALTER TABLE ... ADD [COLUMN]` for `is_query == false`.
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
            || (upper.len() >= 2 && upper[0] == "DROP" && upper[1] == "TABLE")
            || alter_table_kind(&upper).is_some()
            || index_statement(&upper).is_some();
        if !allowed_verb {
            return Err(
                "DbExecute only permits CREATE TABLE, INSERT, UPDATE, DELETE, DROP TABLE, CREATE INDEX, DROP INDEX or ALTER TABLE ... ADD COLUMN / DROP COLUMN / RENAME"
                    .to_owned(),
            );
        }
    }
    // `ALTER TABLE` on an existing table: one ADD [COLUMN], DROP [COLUMN], RENAME [COLUMN] a TO b
    // or RENAME TO <new table> (in the same namespace), nothing more.
    let alter = alter_table_kind(&upper);
    match alter {
        Some(AlterKind::AddColumn) => {
            if upper
                .iter()
                .skip(1)
                .any(|t| matches!(t.as_str(), "ALTER" | "RENAME" | "DROP" | "TO"))
            {
                return Err("ALTER TABLE only permits ADD [COLUMN] <definition>".to_owned());
            }
        }
        Some(AlterKind::RenameTable) => {
            validate_table_token(tokens.get(5), "RENAME TO", &prefix)?;
        }
        Some(AlterKind::DropColumn | AlterKind::RenameColumn) | None => {}
    }
    let foreign_key_depth = match alter {
        Some(AlterKind::AddColumn) => Some(0),
        None if upper[0] == "CREATE" && upper[1] == "TABLE" => Some(1),
        _ => None,
    };
    let alter = alter.is_some();
    // `CREATE [UNIQUE] INDEX [IF NOT EXISTS] <name> ON <table> (...)` and
    // `DROP INDEX [IF EXISTS] <name>`: index names share the table namespace.
    let index = index_statement(&upper);
    if let Some((name_idx, on_idx)) = index {
        validate_table_token(tokens.get(name_idx), "INDEX", &prefix)?;
        if let Some(on_idx) = on_idx {
            validate_table_token(tokens.get(on_idx + 1), "ON", &prefix)?;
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
        "PLAYERS",
        "PLAYER_BLOCK_META",
        "PLAYER_BLOCKS",
        "RESOURCE_KVP",
        "RESOURCE_KV",
        "ACE_PRINCIPALS",
        "ACE_RULES",
        "WORLD_VEHICLES",
        "WORLD_PROPS",
        "SERVER_META",
        "STAFF_HISTORY",
        "RESOURCE_CONFIG_VALUES",
        "RESOURCE_CONFIG_META",
        "RESOURCE_CONFIG_HISTORY",
        "RESOURCE_CONFIG_SNAPSHOTS",
        "SERVER_RULES_CONFIG",
        "SERVER_RULES_VERSIONS",
        "SERVER_RULES_ACCEPTANCES",
        "PERSISTENT_SCHEDULED_TASKS",
        "PERSISTENT_TASK_HISTORY",
        "WEBHOOK_DELIVERIES",
        "WEBHOOK_ATTEMPT_HISTORY",
        "WHITELIST_APP_CONFIG",
        "WHITELIST_APPLICATIONS",
        "WHITELIST_APP_NOTIFICATIONS",
        "TRIGGER",
        "VIEW",
        "VIRTUAL",
        "INDEXED",
    ];
    for (idx, tok) in upper.iter().enumerate() {
        if alter && idx == 0 {
            continue;
        }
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
    let mut fk_update = None;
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
                i = skip_optional_table_alias(&upper, comma_table_idx + 1)?;
                continue;
            }
            if kw == "AS" {
                // Consume an explicit `AS <alias>` without letting keyword aliases (`AS where`,
                // `AS offset`, `AS limit`, etc.) prematurely pop `table_list_depths`.
                i = skip_optional_table_alias(&upper, i)?;
                continue;
            }
            if is_table_list_terminator(kw)
                && upper.get(i + 1).map(String::as_str) != Some(",")
            {
                table_list_depths.pop();
            }
        }

        let next_idx = match kw {
            "FROM" | "JOIN" | "INTO" | "REFERENCES" => Some(i + 1),
            // `INSERT ... ON CONFLICT DO UPDATE SET`: the upsert updates the INSERT's own table.
            "UPDATE" if i > 0 && upper.get(i - 1).map(String::as_str) == Some("DO") => None,
            "UPDATE" if fk_update == Some(i) => None,
            "UPDATE" if i > 0 && upper[i - 1] == "ON" => {
                return Err("invalid ON UPDATE foreign key action".to_owned());
            }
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
            if kw == "REFERENCES" && foreign_key_depth == Some(paren_depth) {
                fk_update = foreign_key_update_index(&upper, tidx + 1);
            }
            found_table = true;
            if kw == "FROM" || kw == "JOIN" {
                if table_list_depths.last() != Some(&paren_depth) {
                    table_list_depths.push(paren_depth);
                }
                i = skip_optional_table_alias(&upper, tidx + 1)?;
            } else {
                if table_list_depths.last() == Some(&paren_depth) {
                    table_list_depths.pop();
                }
                i = tidx + 1;
            }
            continue;
        }
        i += 1;
    }

    if index.is_some() {
        found_table = true;
    }
    if !found_table {
        return Err("SQL statement must target a resource-namespaced table".to_owned());
    }
    Ok(())
}

/// Locate the UPDATE keyword only in a foreign key clause after its parent table was
/// validated. The main scan still visits the column list and every following token.
fn foreign_key_update_index(upper: &[String], mut i: usize) -> Option<usize> {
    let at = |idx: usize| upper.get(idx).map(String::as_str);
    if at(i) == Some("(") {
        i += 1;
        loop {
            if !is_simple_identifier(at(i)?) {
                return None;
            }
            i += 1;
            match at(i)? {
                ")" => break,
                "," => i += 1,
                _ => return None,
            }
        }
        i += 1;
    }
    let action_end = |idx: usize| match (at(idx), at(idx + 1)) {
        (Some("CASCADE" | "RESTRICT"), _) => Some(idx + 1),
        (Some("SET"), Some("NULL" | "DEFAULT")) | (Some("NO"), Some("ACTION")) => Some(idx + 2),
        _ => None,
    };
    if at(i) == Some("ON") && at(i + 1) == Some("DELETE") {
        i = action_end(i + 2)?;
    }
    (at(i) == Some("ON") && at(i + 1) == Some("UPDATE") && action_end(i + 2).is_some())
        .then_some(i + 1)
}

/// The `ALTER TABLE <table> ...` forms resources may use (token 2 is the table, checked like
/// every other table position).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AlterKind {
    /// `ADD [COLUMN] <definition>`.
    AddColumn,
    /// `DROP [COLUMN] <name>`.
    DropColumn,
    /// `RENAME [COLUMN] <old> TO <new>`.
    RenameColumn,
    /// `RENAME TO <new table>`.
    RenameTable,
}

fn alter_table_kind(upper: &[String]) -> Option<AlterKind> {
    if upper.len() < 5 || upper[0] != "ALTER" || upper[1] != "TABLE" {
        return None;
    }
    let rest: Vec<&str> = upper[3..].iter().map(String::as_str).collect();
    match rest.as_slice() {
        ["ADD", ..] => Some(AlterKind::AddColumn),
        ["DROP", "COLUMN", _] | ["DROP", _] => Some(AlterKind::DropColumn),
        ["RENAME", "TO", _] => Some(AlterKind::RenameTable),
        ["RENAME", "COLUMN", _, "TO", _] | ["RENAME", _, "TO", _] => Some(AlterKind::RenameColumn),
        _ => None,
    }
}

/// For `CREATE [UNIQUE] INDEX [IF NOT EXISTS] <name> ON <table> ...` the index of the name
/// token and of `ON`; for `DROP INDEX [IF EXISTS] <name>` the name only.
fn index_statement(upper: &[String]) -> Option<(usize, Option<usize>)> {
    let at = |i: usize| upper.get(i).map(String::as_str);
    match (at(0), at(1)) {
        (Some("CREATE"), Some(_)) => {
            let mut i = if at(1) == Some("UNIQUE") { 2 } else { 1 };
            if at(i) != Some("INDEX") {
                return None;
            }
            i += 1;
            if at(i) == Some("IF") && at(i + 1) == Some("NOT") && at(i + 2) == Some("EXISTS") {
                i += 3;
            }
            (at(i + 1) == Some("ON")).then_some((i, Some(i + 1)))
        }
        (Some("DROP"), Some("INDEX")) => {
            let i = if at(2) == Some("IF") && at(3) == Some("EXISTS") {
                4
            } else {
                2
            };
            (upper.len() == i + 1).then_some((i, None))
        }
        _ => None,
    }
}

/// Clause keywords that genuinely terminate a `FROM`/`JOIN` table list (excluding `OFFSET`,
/// which in SQLite is legal as an unquoted table alias and can only appear legitimately after
/// `LIMIT`, which has already terminated the table list).
fn is_table_list_terminator(kw: &str) -> bool {
    matches!(
        kw,
        "WHERE"
            | "GROUP"
            | "ORDER"
            | "HAVING"
            | "WINDOW"
            | "LIMIT"
            | "UNION"
            | "EXCEPT"
            | "INTERSECT"
            | "SET"
            | "VALUES"
            | "RETURNING"
            | "SELECT"
    )
}

/// Consumes an optional table alias (`AS <alias>` or bare `<alias>`) immediately after a validated
/// `FROM`/`JOIN`/comma-join table name so keyword aliases (`AS offset`, `AS where`, bare `offset`)
/// can never prematurely pop `table_list_depths` and smuggle an unvalidated comma-joined table.
fn skip_optional_table_alias(upper: &[String], next_idx: usize) -> Result<usize, String> {
    let Some(tok) = upper.get(next_idx).map(String::as_str) else {
        return Ok(next_idx);
    };
    if tok == "AS" {
        let Some(alias) = upper.get(next_idx + 1).map(String::as_str) else {
            return Err("missing SQL alias after AS".to_owned());
        };
        if matches!(alias, "(" | ")" | ",") {
            return Err(format!("invalid SQL alias '{alias}' after AS"));
        }
        return Ok(next_idx + 2);
    }
    if matches!(tok, "(" | ")" | ",") {
        return Ok(next_idx);
    }
    // If the token immediately precedes a comma inside the FROM list, it MUST be a bare alias
    // (never a clause terminator), so consume it and leave the comma to be validated next.
    if upper.get(next_idx + 1).map(String::as_str) == Some(",") {
        return Ok(next_idx + 1);
    }
    if matches!(
        tok,
        "JOIN"
            | "INNER"
            | "LEFT"
            | "RIGHT"
            | "FULL"
            | "CROSS"
            | "NATURAL"
            | "OUTER"
            | "ON"
            | "USING"
    ) || is_table_list_terminator(tok)
    {
        return Ok(next_idx);
    }
    // Plain or non-reserved-keyword bare table alias (including `OFFSET`).
    Ok(next_idx + 1)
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

#[cfg(test)]
mod tests {
    use super::validate_resource_sql;

    #[test]
    fn foreign_key_update_actions_are_not_table_names() {
        for sql in [
            "CREATE TABLE res_mysql__c(id INT, FOREIGN KEY(id) REFERENCES res_mysql__p(id) ON UPDATE CASCADE)",
            "CREATE TABLE res_mysql__c(id INT REFERENCES res_mysql__p on update set null ON DELETE CASCADE)",
            "CREATE TABLE res_mysql__c(i INT, j INT, FOREIGN KEY(i,j) REFERENCES res_mysql__p(i,j) ON DELETE NO ACTION ON UPDATE RESTRICT)",
            "CREATE TABLE res_mysql__c(i INT REFERENCES res_mysql__p(i) ON UPDATE NO ACTION, j INT REFERENCES res_mysql__q ON UPDATE SET DEFAULT)",
            "ALTER TABLE res_mysql__c ADD COLUMN i INT REFERENCES res_mysql__p(i) ON UPDATE CASCADE",
        ] {
            assert_eq!(
                validate_resource_sql("mysql", sql, 0, false),
                Ok(()),
                "{sql}"
            );
        }
    }

    #[test]
    fn foreign_key_actions_require_local_tables_and_valid_update_syntax() {
        for sql in [
            "CREATE TABLE res_mysql__c(id INT REFERENCES p(id) ON UPDATE CASCADE)",
            "CREATE TABLE res_mysql__c(id INT REFERENCES res_other__p(id) ON UPDATE CASCADE)",
            "CREATE TABLE res_mysql__c(id INT REFERENCES characters(id) ON UPDATE CASCADE)",
            "CREATE TABLE res_mysql__c(id INT REFERENCES res_mysql__p(id) ON UPDATE CASCADE, j INT REFERENCES q)",
            "CREATE TABLE res_mysql__c(id INT ON UPDATE CASCADE)",
            "CREATE TABLE res_mysql__c(id INT CHECK(REFERENCES res_mysql__p ON UPDATE CASCADE))",
            "CREATE TABLE res_mysql__c(id INT REFERENCES res_mysql__p(id,) ON UPDATE CASCADE)",
            "CREATE TABLE res_mysql__c(id INT REFERENCES res_mysql__p ON DELETE SET ON UPDATE CASCADE)",
            "CREATE TABLE res_mysql__c(id INT REFERENCES res_mysql__p ON UPDATE SET NULL ON UPDATE CASCADE)",
            "CREATE TABLE res_mysql__c(id INT REFERENCES res_mysql__p, j INT ON UPDATE CASCADE)",
            "CREATE TABLE res_mysql__c(id INT REFERENCES res_mysql__p(id) ON UPDATE SET)",
            "CREATE TABLE res_mysql__c(id INT REFERENCES res_mysql__p(id) ON UPDATE NO)",
            "CREATE TABLE res_mysql__c(id INT REFERENCES res_mysql__p(id) ON UPDATE res_mysql__p)",
        ] {
            assert!(
                validate_resource_sql("mysql", sql, 0, false).is_err(),
                "{sql}"
            );
        }
    }

    #[test]
    fn standalone_update_still_checks_the_target_table() {
        for sql in [
            "UPDATE CASCADE SET id = 1",
            "UPDATE other SET id = 1",
            "UPDATE OR IGNORE res_other__c SET id = 1",
        ] {
            assert!(
                validate_resource_sql("mysql", sql, 0, false).is_err(),
                "{sql}"
            );
        }
        assert!(validate_resource_sql("mysql", "UPDATE res_mysql__c SET id = ?", 1, false).is_ok());
    }
}
