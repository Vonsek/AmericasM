//! Translation of MySQL-dialect statements, as FiveM-style resources send them through
//! oxmysql-style and mysql-async-style APIs, into the SQLite dialect and the shared table
//! namespace of the resource database (`res_mysql__<table>`).
//!
//! The output is ordinary resource SQL: the database bridge checks it with
//! [`crate::validate_resource_sql`] like any other statement, so this module adds a dialect, not
//! new database access. Every MySQL-style call shares the `res_mysql__*` tables, the way every
//! FiveM resource shares one MySQL database.

use std::collections::HashMap;

use crate::db::{ColumnChange, DbValue, resource_db_table_prefix};

/// Resource name whose table namespace (`res_mysql__*`) all MySQL-style calls share.
pub const MYSQL_SHARED_RESOURCE: &str = "mysql";

/// Suffix given to columns that SQLite or the resource SQL rules cannot take by their own name
/// (`group`, `order`, `view`, ...). Results drop it again with [`restore_column_name`], so scripts
/// keep reading `row.group`.
pub const RESERVED_COLUMN_SUFFIX: &str = "_amkw";

/// SQLite keywords that cannot be used as bare identifiers. Backtick-quoted names in this list get
/// [`RESERVED_COLUMN_SUFFIX`].
const SQLITE_RESERVED: &[&str] = &[
    "add",
    "all",
    "alter",
    "and",
    "as",
    "autoincrement",
    "between",
    "case",
    "check",
    "collate",
    "commit",
    "constraint",
    "create",
    "cross",
    "default",
    "deferrable",
    "delete",
    "distinct",
    "drop",
    "else",
    "escape",
    "except",
    "exists",
    "foreign",
    "from",
    "full",
    "group",
    "having",
    "in",
    "index",
    "inner",
    "insert",
    "intersect",
    "into",
    "is",
    "isnull",
    "join",
    "left",
    "limit",
    "natural",
    "not",
    "nothing",
    "notnull",
    "null",
    "on",
    "or",
    "order",
    "outer",
    "primary",
    "references",
    "returning",
    "right",
    "rollback",
    "select",
    "set",
    "table",
    "then",
    "to",
    "transaction",
    "union",
    "unique",
    "update",
    "using",
    "values",
    "when",
    "where",
];

/// Names the resource SQL rules refuse as tokens (protected server tables and DDL keywords this
/// dialect never needs). As column names they get [`RESERVED_COLUMN_SUFFIX`], quoted or not.
const RULE_RESERVED: &[&str] = &[
    "analyze",
    "bans",
    "characters",
    "economy",
    "economy_accounts",
    "indexed",
    "schema_meta",
    "schema_migrations",
    "trigger",
    "view",
    "virtual",
    "whitelist",
];

/// Statement kind after translation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MySqlVerb {
    Select,
    Insert,
    Update,
    Delete,
    CreateTable,
    DropTable,
    /// `ALTER TABLE t ADD [COLUMN] <definition>`.
    AddColumn,
    /// `ALTER TABLE t DROP [COLUMN] c`, `RENAME COLUMN a TO b` or `RENAME TO t2`.
    AlterTable,
    /// `CREATE [UNIQUE] INDEX ... ON t (...)`.
    CreateIndex,
    /// `DROP INDEX name`.
    DropIndex,
}

impl MySqlVerb {
    /// True for statements that return rows.
    pub fn is_query(self) -> bool {
        self == Self::Select
    }
}

/// Parameters as scripts pass them: a list for `?`, or a map for `@name` / `:name`.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum MySqlParams {
    #[default]
    None,
    Positional(Vec<DbValue>),
    /// Keys as given (`"@id"`, `":id"` or `"id"`).
    Named(HashMap<String, DbValue>),
}

/// A statement ready for the resource database.
#[derive(Clone, Debug, PartialEq)]
pub struct TranslatedSql {
    pub sql: String,
    pub params: Vec<DbValue>,
    pub verb: MySqlVerb,
    /// Namespaced name of the first table the statement names (the target of an `INSERT`).
    pub main_table: Option<String>,
}

/// Table prefix shared by all MySQL-style calls (`res_mysql__`).
pub fn shared_table_prefix() -> String {
    resource_db_table_prefix(MYSQL_SHARED_RESOURCE)
}

/// Column name as the script wrote it (drops [`RESERVED_COLUMN_SUFFIX`]).
pub fn restore_column_name(name: &str) -> &str {
    name.strip_suffix(RESERVED_COLUMN_SUFFIX).unwrap_or(name)
}

/// Translates every statement of one MySQL-style transaction before any of them runs, so an
/// untranslatable statement rejects the whole transaction instead of stopping it half-way. The
/// result is meant for one atomic database call (all statements commit, or none).
pub fn translate_mysql_transaction(
    steps: &[(String, MySqlParams)],
) -> Result<Vec<TranslatedSql>, String> {
    steps
        .iter()
        .enumerate()
        .map(|(idx, (sql, params))| {
            translate_mysql(sql, params).map_err(|e| format!("statement {}: {e}", idx + 1))
        })
        .collect()
}

/// Translates one MySQL-dialect statement. Errors name what is not supported and what to do.
pub fn translate_mysql(sql: &str, params: &MySqlParams) -> Result<TranslatedSql, String> {
    let prefix = shared_table_prefix();
    let mut toks = lex(sql)?;
    if toks.is_empty() {
        return Err("empty SQL statement".to_owned());
    }
    rewrite_functions(&mut toks)?;
    let verb = normalize_verb(&mut toks)?;
    match verb {
        MySqlVerb::Insert => {
            rewrite_insert_set(&mut toks)?;
            rewrite_on_duplicate(&mut toks);
        }
        MySqlVerb::CreateTable => rewrite_create_table(&mut toks)?,
        MySqlVerb::AddColumn => rewrite_add_column(&mut toks)?,
        MySqlVerb::CreateIndex => rewrite_create_index(&mut toks, &prefix)?,
        MySqlVerb::DropIndex => rewrite_drop_index(&mut toks, &prefix)?,
        MySqlVerb::AlterTable => rewrite_alter_change(&mut toks, &prefix)?,
        MySqlVerb::Select => strip_locking_reads(&mut toks),
        MySqlVerb::Update | MySqlVerb::Delete | MySqlVerb::DropTable => {}
    }
    let tables = rewrite_tables(&mut toks, &prefix);
    let (sql, params) = emit(&toks, params)?;
    Ok(TranslatedSql {
        sql,
        params,
        verb,
        main_table: tables.into_iter().next(),
    })
}

// ------------------------------------------------------------------------------------------------
// Tokens
// ------------------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
enum Tok {
    /// Keyword, unquoted identifier or number.
    Word(String),
    /// Backtick-quoted identifier, unescaped.
    Ident(String),
    /// String literal content, unescaped.
    Str(String),
    /// `?` (`None`) or `@name` / `:name`.
    Param(Option<String>),
    /// Punctuation or operator.
    Sym(String),
}

impl Tok {
    fn word(w: &str) -> Self {
        Self::Word(w.to_owned())
    }

    fn sym(s: &str) -> Self {
        Self::Sym(s.to_owned())
    }

    fn is_kw(&self, kw: &str) -> bool {
        matches!(self, Self::Word(w) if w.eq_ignore_ascii_case(kw))
    }

    fn is_sym(&self, s: &str) -> bool {
        matches!(self, Self::Sym(x) if x == s)
    }

    /// The name of an identifier-like token.
    fn name(&self) -> Option<&str> {
        match self {
            Self::Word(w) | Self::Ident(w) => Some(w),
            _ => None,
        }
    }
}

fn is_kw_at(toks: &[Tok], idx: usize, kw: &str) -> bool {
    toks.get(idx).is_some_and(|t| t.is_kw(kw))
}

fn is_sym_at(toks: &[Tok], idx: usize, s: &str) -> bool {
    toks.get(idx).is_some_and(|t| t.is_sym(s))
}

fn lex(sql: &str) -> Result<Vec<Tok>, String> {
    lex_with(sql, SqlSource::Statement)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SqlSource {
    Statement,
    Resource,
    Export,
}

/// In `.sql` files, `;` becomes a token instead of ending the input.
fn lex_with(sql: &str, source: SqlSource) -> Result<Vec<Tok>, String> {
    let chars: Vec<char> = sql.chars().collect();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        let next = chars.get(i + 1).copied();
        // Comments: `# ...`, `-- ...`, `/* ... */`.
        if c == '#'
            || (c == '-' && next == Some('-') && chars.get(i + 2).is_none_or(|n| n.is_whitespace()))
        {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if c == '/' && next == Some('*') {
            let mut j = i + 2;
            while j + 1 < chars.len() && !(chars[j] == '*' && chars[j + 1] == '/') {
                j += 1;
            }
            if j + 1 >= chars.len() {
                return Err("unterminated /* comment */".to_owned());
            }
            if source == SqlSource::Export {
                let comment: String = chars[i + 2..j].iter().collect();
                if let Some(body) = comment
                    .strip_prefix('!')
                    .or_else(|| comment.strip_prefix("M!"))
                {
                    // mysqldump also wraps executable SQL in comments. Ignore only its
                    // session setup and index maintenance, never rows or stored programs.
                    let body = body.trim_start_matches(|c: char| c.is_ascii_digit()).trim();
                    let words = body.to_ascii_uppercase();
                    if body.contains(';')
                        || !(words.starts_with("SET ")
                            || (words.starts_with("ALTER TABLE ")
                                && (words.ends_with(" DISABLE KEYS")
                                    || words.ends_with(" ENABLE KEYS"))))
                    {
                        return Err("unsupported executable comment".to_owned());
                    }
                }
            }
            i = j + 2;
            continue;
        }
        if c == '\'' || c == '"' {
            let (s, end) = lex_string(&chars, i, c)?;
            out.push(Tok::Str(s));
            i = end;
            continue;
        }
        if c == '`' {
            let mut s = String::new();
            let mut j = i + 1;
            let mut closed = false;
            while j < chars.len() {
                if chars[j] == '`' {
                    if chars.get(j + 1) == Some(&'`') {
                        s.push('`');
                        j += 2;
                        continue;
                    }
                    closed = true;
                    j += 1;
                    break;
                }
                s.push(chars[j]);
                j += 1;
            }
            if !closed {
                return Err("unterminated `identifier`".to_owned());
            }
            out.push(Tok::Ident(s));
            i = j;
            continue;
        }
        if c == '?' {
            out.push(Tok::Param(None));
            i += 1;
            continue;
        }
        if (c == '@' || c == ':') && next.is_some_and(|n| n.is_ascii_alphanumeric() || n == '_') {
            let start = i + 1;
            let mut j = start;
            while j < chars.len() && (chars[j].is_ascii_alphanumeric() || chars[j] == '_') {
                j += 1;
            }
            out.push(Tok::Param(Some(chars[start..j].iter().collect())));
            i = j;
            continue;
        }
        if c.is_ascii_alphanumeric() || c == '_' {
            let start = i;
            while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            out.push(Tok::Word(chars[start..i].iter().collect()));
            continue;
        }
        if c == ';' && source != SqlSource::Statement {
            out.push(Tok::sym(";"));
            i += 1;
            continue;
        }
        if c == ';' {
            if chars[i + 1..].iter().all(|n| n.is_whitespace()) {
                break;
            }
            return Err(
                "send one statement per call (remove the ';' between statements)".to_owned(),
            );
        }
        let two: String = chars[i..(i + 2).min(chars.len())].iter().collect();
        if ["<=", ">=", "<>", "!=", "==", "||", "&&", "<<", ">>", ":=", "->"].contains(&two.as_str())
        {
            if two == "->" && chars.get(i + 2) == Some(&'>') {
                out.push(Tok::sym("->>"));
                i += 3;
            } else {
                out.push(Tok::Sym(two));
                i += 2;
            }
            continue;
        }
        if "(),.=<>+-*/%!~&|^".contains(c) {
            out.push(Tok::Sym(c.to_string()));
            i += 1;
            continue;
        }
        return Err(format!("unexpected character '{c}' in SQL"));
    }
    Ok(out)
}

/// Reads a `'...'` or `"..."` literal (MySQL treats both as strings) with backslash escapes.
fn lex_string(chars: &[char], start: usize, quote: char) -> Result<(String, usize), String> {
    let mut s = String::new();
    let mut j = start + 1;
    while j < chars.len() {
        let c = chars[j];
        if c == '\\' {
            let Some(&n) = chars.get(j + 1) else {
                break;
            };
            match n {
                'n' => s.push('\n'),
                't' => s.push('\t'),
                'r' => s.push('\r'),
                'b' => s.push('\u{8}'),
                'Z' => s.push('\u{1a}'),
                '0' => {}
                // `\%` and `\_` keep their backslash (LIKE patterns).
                '%' | '_' => {
                    s.push('\\');
                    s.push(n);
                }
                other => s.push(other),
            }
            j += 2;
            continue;
        }
        if c == quote {
            if chars.get(j + 1) == Some(&quote) {
                s.push(quote);
                j += 2;
                continue;
            }
            return Ok((s, j + 1));
        }
        s.push(c);
        j += 1;
    }
    Err("unterminated string literal".to_owned())
}

/// Index of the `)` matching the `(` at `open`.
fn matching_paren(toks: &[Tok], open: usize) -> Result<usize, String> {
    let mut depth = 0usize;
    for (idx, t) in toks.iter().enumerate().skip(open) {
        if t.is_sym("(") {
            depth += 1;
        } else if t.is_sym(")") {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                return Ok(idx);
            }
        }
    }
    Err("unbalanced parentheses".to_owned())
}

/// Splits `toks` at commas outside parentheses.
fn split_top_level(toks: &[Tok]) -> Vec<Vec<Tok>> {
    let mut parts = vec![Vec::new()];
    let mut depth = 0usize;
    for t in toks {
        if t.is_sym("(") {
            depth += 1;
        } else if t.is_sym(")") {
            depth = depth.saturating_sub(1);
        } else if depth == 0 && t.is_sym(",") {
            parts.push(Vec::new());
            continue;
        }
        if let Some(last) = parts.last_mut() {
            last.push(t.clone());
        }
    }
    parts
}

fn join_with_commas(parts: Vec<Vec<Tok>>) -> Vec<Tok> {
    let mut out = Vec::new();
    for (idx, part) in parts.into_iter().enumerate() {
        if idx > 0 {
            out.push(Tok::sym(","));
        }
        out.extend(part);
    }
    out
}

// ------------------------------------------------------------------------------------------------
// Rewrites
// ------------------------------------------------------------------------------------------------

/// MySQL date and helper functions with SQLite equivalents.
fn rewrite_functions(toks: &mut Vec<Tok>) -> Result<(), String> {
    let mut i = 0usize;
    while i < toks.len() {
        let Some(name) = toks[i].name().map(str::to_ascii_uppercase) else {
            i += 1;
            continue;
        };
        if !matches!(toks[i], Tok::Word(_)) || !is_sym_at(toks, i + 1, "(") {
            i += 1;
            continue;
        }
        let close = matching_paren(toks, i + 1)?;
        let empty = close == i + 2;
        let replacement: Option<Vec<Tok>> = match name.as_str() {
            "NOW" | "CURRENT_TIMESTAMP" | "UTC_TIMESTAMP" | "LOCALTIME" | "LOCALTIMESTAMP"
            | "SYSDATE"
                if empty =>
            {
                Some(vec![Tok::word("CURRENT_TIMESTAMP")])
            }
            "CURDATE" | "CURRENT_DATE" | "UTC_DATE" if empty => {
                Some(vec![Tok::word("CURRENT_DATE")])
            }
            "CURTIME" | "CURRENT_TIME" | "UTC_TIME" if empty => {
                Some(vec![Tok::word("CURRENT_TIME")])
            }
            "UNIX_TIMESTAMP" => {
                let mut v = vec![
                    Tok::word("CAST"),
                    Tok::sym("("),
                    Tok::word("strftime"),
                    Tok::sym("("),
                    Tok::Str("%s".to_owned()),
                    Tok::sym(","),
                ];
                if empty {
                    v.push(Tok::Str("now".to_owned()));
                } else {
                    v.extend(toks[i + 2..close].iter().cloned());
                }
                v.extend([
                    Tok::sym(")"),
                    Tok::word("AS"),
                    Tok::word("INTEGER"),
                    Tok::sym(")"),
                ]);
                Some(v)
            }
            "LAST_INSERT_ID" if empty => Some(vec![
                Tok::word("last_insert_rowid"),
                Tok::sym("("),
                Tok::sym(")"),
            ]),
            "RAND" if empty => Some(vec![Tok::word("random"), Tok::sym("("), Tok::sym(")")]),
            "IF" => {
                toks[i] = Tok::word("iif");
                None
            }
            _ => None,
        };
        if let Some(rep) = replacement {
            let len = rep.len();
            toks.splice(i..=close, rep);
            i += len;
        } else {
            i += 1;
        }
    }
    Ok(())
}

fn normalize_verb(toks: &mut Vec<Tok>) -> Result<MySqlVerb, String> {
    let first = toks[0]
        .name()
        .map(str::to_ascii_uppercase)
        .unwrap_or_default();
    let drop_modifiers = |toks: &mut Vec<Tok>, mods: &[&str]| {
        while toks.get(1).is_some_and(|t| mods.iter().any(|m| t.is_kw(m))) {
            toks.remove(1);
        }
    };
    match first.as_str() {
        "SELECT" => Ok(MySqlVerb::Select),
        "INSERT" => {
            drop_modifiers(toks, &["LOW_PRIORITY", "DELAYED", "HIGH_PRIORITY"]);
            if is_kw_at(toks, 1, "IGNORE") {
                toks[1] = Tok::word("OR");
                toks.insert(2, Tok::word("IGNORE"));
            }
            Ok(MySqlVerb::Insert)
        }
        "REPLACE" => {
            drop_modifiers(toks, &["LOW_PRIORITY", "DELAYED"]);
            toks[0] = Tok::word("INSERT");
            toks.insert(1, Tok::word("OR"));
            toks.insert(2, Tok::word("REPLACE"));
            Ok(MySqlVerb::Insert)
        }
        "UPDATE" => {
            drop_modifiers(toks, &["LOW_PRIORITY"]);
            if is_kw_at(toks, 1, "IGNORE") {
                toks[1] = Tok::word("OR");
                toks.insert(2, Tok::word("IGNORE"));
            }
            Ok(MySqlVerb::Update)
        }
        "DELETE" => {
            drop_modifiers(toks, &["LOW_PRIORITY", "QUICK", "IGNORE"]);
            Ok(MySqlVerb::Delete)
        }
        "TRUNCATE" => {
            let rest_at = if is_kw_at(toks, 1, "TABLE") { 2 } else { 1 };
            let rest = toks.split_off(rest_at);
            *toks = vec![Tok::word("DELETE"), Tok::word("FROM")];
            toks.extend(rest);
            Ok(MySqlVerb::Delete)
        }
        "CREATE" if is_kw_at(toks, 1, "TABLE") => Ok(MySqlVerb::CreateTable),
        "CREATE"
            if is_kw_at(toks, 1, "INDEX")
                || (is_kw_at(toks, 1, "UNIQUE") && is_kw_at(toks, 2, "INDEX")) =>
        {
            Ok(MySqlVerb::CreateIndex)
        }
        "CREATE" => Err(
            "only CREATE TABLE and CREATE [UNIQUE] INDEX are available".to_owned(),
        ),
        "DROP" if is_kw_at(toks, 1, "TABLE") => Ok(MySqlVerb::DropTable),
        "DROP" if is_kw_at(toks, 1, "INDEX") => Ok(MySqlVerb::DropIndex),
        "ALTER" if is_add_column_statement(toks) => Ok(MySqlVerb::AddColumn),
        "ALTER" if is_alter_change_statement(toks) => Ok(MySqlVerb::AlterTable),
        "ALTER" if is_column_change_statement(toks) => Err(
            "ALTER TABLE ... MODIFY / CHANGE runs as a statement of its own (MySQL.query, MySQL.update, ...), not inside a transaction"
                .to_owned(),
        ),
        "ALTER" if is_kw_at(toks, alter_action_at(toks), "ALTER") => Err(
            "ALTER TABLE ... ALTER [COLUMN] (SET / DROP DEFAULT) is not available; use MODIFY [COLUMN] c <full definition>"
                .to_owned(),
        ),
        "ALTER" => Err(
            "ALTER TABLE is available as ADD [COLUMN] <definition>, DROP [COLUMN] c, RENAME COLUMN a TO b, RENAME TO t, MODIFY [COLUMN] c <definition> or CHANGE [COLUMN] a b <definition>, one change per statement; put keys in the CREATE TABLE statement or use CREATE INDEX"
                .to_owned(),
        ),
        "" => Err("SQL must start with a statement keyword".to_owned()),
        other => Err(format!(
            "{other} statements are not available; use SELECT, INSERT, REPLACE, UPDATE, DELETE, TRUNCATE, CREATE TABLE or DROP TABLE"
        )),
    }
}

/// Key and index words that make an `ADD` something other than a new column.
const KEY_ACTION_WORDS: &[&str] = &[
    "PRIMARY",
    "UNIQUE",
    "KEY",
    "INDEX",
    "FULLTEXT",
    "SPATIAL",
    "CONSTRAINT",
    "FOREIGN",
    "CHECK",
];

fn is_add_column_statement(toks: &[Tok]) -> bool {
    if !is_kw_at(toks, 1, "TABLE") {
        return false;
    }
    let Some(add) = toks.iter().position(|t| t.is_kw("ADD")) else {
        return false;
    };
    let next = toks.get(add + 1);
    !is_sym_at(toks, add + 1, "(")
        && next.is_some_and(|t| !KEY_ACTION_WORDS.iter().any(|k| t.is_kw(k)))
}

/// `ALTER TABLE [db.]t DROP [COLUMN] c`, `RENAME COLUMN a TO b` or `RENAME [TO | AS] t2`.
fn is_alter_change_statement(toks: &[Tok]) -> bool {
    if !is_kw_at(toks, 1, "TABLE") {
        return false;
    }
    let at = alter_action_at(toks);
    (is_kw_at(toks, at, "DROP") && !KEY_ACTION_WORDS.iter().any(|k| is_kw_at(toks, at + 1, k)))
        || (is_kw_at(toks, at, "RENAME")
            && !is_kw_at(toks, at + 1, "INDEX")
            && !is_kw_at(toks, at + 1, "KEY"))
}

/// Puts `prefix` on the identifier at `idx` (a table or index name), dropping a `db.` part.
fn prefix_name_at(toks: &mut Vec<Tok>, idx: usize, prefix: &str) -> Result<(), String> {
    if is_sym_at(toks, idx + 1, ".") && toks.get(idx + 2).and_then(Tok::name).is_some() {
        toks.drain(idx..idx + 2);
    }
    let name = toks
        .get(idx)
        .and_then(Tok::name)
        .ok_or_else(|| "a table or index name is missing".to_owned())?
        .to_ascii_lowercase();
    if !name.starts_with(prefix) {
        toks[idx] = Tok::Word(format!("{prefix}{name}"));
    }
    Ok(())
}

/// `CREATE [UNIQUE] INDEX [IF NOT EXISTS] name [USING x] ON t [USING x] (cols)`: the index and
/// table names get the namespace; `USING` and key lengths go.
fn rewrite_create_index(toks: &mut Vec<Tok>, prefix: &str) -> Result<(), String> {
    let mut i = 0;
    while i + 1 < toks.len() {
        if toks[i].is_kw("USING") && toks[i + 1].name().is_some() {
            toks.drain(i..i + 2);
        } else {
            i += 1;
        }
    }
    let mut name_at = if is_kw_at(toks, 1, "UNIQUE") { 3 } else { 2 };
    if is_kw_at(toks, name_at, "IF") {
        name_at += 3;
    }
    prefix_name_at(toks, name_at, prefix)?;
    let on = toks
        .iter()
        .position(|t| t.is_kw("ON"))
        .ok_or_else(|| "CREATE INDEX needs ON <table>".to_owned())?;
    prefix_name_at(toks, on + 1, prefix)?;
    let rest = strip_key_lengths(&toks[on + 2..]);
    toks.truncate(on + 2);
    toks.extend(rest);
    Ok(())
}

/// `DROP INDEX [IF EXISTS] name [ON t]`: SQLite has no `ON` part.
fn rewrite_drop_index(toks: &mut Vec<Tok>, prefix: &str) -> Result<(), String> {
    let name_at = if is_kw_at(toks, 2, "IF") { 4 } else { 2 };
    if let Some(on) = toks.iter().position(|t| t.is_kw("ON")) {
        toks.truncate(on);
    }
    prefix_name_at(toks, name_at, prefix)?;
    if toks.len() != name_at + 1 {
        return Err("DROP INDEX takes one index name".to_owned());
    }
    Ok(())
}

/// `ALTER TABLE [db.]t RENAME AS t2` becomes `RENAME TO t2`, and the new name gets the namespace.
fn rewrite_alter_change(toks: &mut Vec<Tok>, prefix: &str) -> Result<(), String> {
    let at = alter_action_at(toks);
    if is_kw_at(toks, at, "RENAME")
        && (is_kw_at(toks, at + 1, "TO") || is_kw_at(toks, at + 1, "AS"))
    {
        toks[at + 1] = Tok::word("TO");
        prefix_name_at(toks, at + 2, prefix)?;
    }
    Ok(())
}

/// `ALTER TABLE t MODIFY [COLUMN] c <definition>` or `CHANGE [COLUMN] old new <definition>`
/// (one column, `FIRST` / `AFTER x` ignored), as a [`ColumnChange`] for
/// [`crate::db::DbBridge::change_column`]. `None` when `sql` is not such a statement.
pub fn translate_mysql_column_change(sql: &str) -> Option<Result<ColumnChange, String>> {
    let toks = lex(sql).ok()?;
    is_column_change_statement(&toks).then(|| column_change(toks))
}

/// Index of the action word after `ALTER TABLE [db.]t`.
fn alter_action_at(toks: &[Tok]) -> usize {
    if is_sym_at(toks, 3, ".") { 5 } else { 3 }
}

fn is_column_change_statement(toks: &[Tok]) -> bool {
    let at = alter_action_at(toks);
    is_kw_at(toks, 0, "ALTER")
        && is_kw_at(toks, 1, "TABLE")
        && (is_kw_at(toks, at, "MODIFY") || is_kw_at(toks, at, "CHANGE"))
}

fn column_change(mut toks: Vec<Tok>) -> Result<ColumnChange, String> {
    let prefix = shared_table_prefix();
    rewrite_functions(&mut toks)?;
    prefix_name_at(&mut toks, 2, &prefix)?;
    let table = toks[2].name().unwrap_or_default().to_ascii_lowercase();
    let change = is_kw_at(&toks, 3, "CHANGE");
    let mut at = 4;
    if is_kw_at(&toks, at, "COLUMN") {
        at += 1;
    }
    let old = toks
        .get(at)
        .filter(|t| t.name().is_some())
        .cloned()
        .ok_or_else(|| "MODIFY / CHANGE needs a column name".to_owned())?;
    if change {
        at += 1;
    }
    let mut def = toks[at..].to_vec();
    if split_top_level(&def).len() > 1 {
        return Err("change one column per ALTER TABLE statement".to_owned());
    }
    if def.last().is_some_and(|t| t.is_kw("FIRST")) {
        def.pop();
    } else if def.len() >= 2 && def[def.len() - 2].is_kw("AFTER") {
        def.truncate(def.len() - 2);
    }
    if def.len() < 2 || def[0].name().is_none() {
        return Err("MODIFY / CHANGE needs a column name and type".to_owned());
    }
    let mut col = rewrite_column_def(&def)?;
    rewrite_tables(&mut col, &prefix);
    let type_end = if is_sym_at(&col, 2, "(") {
        matching_paren(&col, 2)? + 1
    } else {
        2
    };
    let name_of = |t: &Tok| emit(std::slice::from_ref(t), &MySqlParams::None).map(|(s, _)| s);
    let piece = |toks: &[Tok]| {
        emit(toks, &MySqlParams::None)
            .map(|(s, _)| s)
            .map_err(|e| format!("MODIFY / CHANGE takes no parameters: {e}"))
    };
    Ok(ColumnChange {
        table,
        column: name_of(&old)?,
        new_name: name_of(&col[0])?,
        column_type: piece(&col[1..type_end])?,
        constraints: piece(&col[type_end..])?,
    })
}
/// `ALTER TABLE t ADD [COLUMN] [IF NOT EXISTS] col def [FIRST | AFTER x]` in the form SQLite
/// accepts: one column, a constant default, `NOT NULL` only with a default.
fn rewrite_add_column(toks: &mut Vec<Tok>) -> Result<(), String> {
    let Some(add) = toks.iter().position(|t| t.is_kw("ADD")) else {
        return Err("ALTER TABLE needs ADD".to_owned());
    };
    let mut at = add + 1;
    if is_kw_at(toks, at, "COLUMN") {
        at += 1;
    }
    if is_kw_at(toks, at, "IF") && is_kw_at(toks, at + 1, "NOT") && is_kw_at(toks, at + 2, "EXISTS")
    {
        at += 3;
    }
    let mut def = toks[at..].to_vec();
    if split_top_level(&def).len() > 1 {
        return Err("add one column per ALTER TABLE statement".to_owned());
    }
    if def.last().is_some_and(|t| t.is_kw("FIRST")) {
        def.pop();
    } else if def.len() >= 2 && def[def.len() - 2].is_kw("AFTER") {
        def.truncate(def.len() - 2);
    }
    if def.len() < 2 {
        return Err("ALTER TABLE ... ADD needs a column name and type".to_owned());
    }
    let mut col = rewrite_column_def(&def)?;
    // SQLite refuses non-constant defaults on added columns.
    if let Some(d) = col.iter().position(|t| t.is_kw("DEFAULT")) {
        let dynamic = col.get(d + 1).is_some_and(|t| {
            ["CURRENT_TIMESTAMP", "CURRENT_DATE", "CURRENT_TIME"]
                .iter()
                .any(|k| t.is_kw(k))
                || t.is_sym("(")
        });
        if dynamic {
            let end = if is_sym_at(&col, d + 1, "(") {
                matching_paren(&col, d + 1)? + 1
            } else {
                d + 2
            };
            col.drain(d..end);
        }
    }
    let has_default = col.iter().any(|t| t.is_kw("DEFAULT"));
    if !has_default
        && let Some(n) =
            (0..col.len()).find(|&i| col[i].is_kw("NOT") && is_kw_at(&col, i + 1, "NULL"))
    {
        col.drain(n..n + 2);
    }
    let mut rebuilt = toks[..add].to_vec();
    rebuilt.extend([Tok::word("ADD"), Tok::word("COLUMN")]);
    rebuilt.extend(col);
    *toks = rebuilt;
    Ok(())
}

/// `INSERT INTO t SET a = 1, b = ?` becomes `INSERT INTO t (a, b) VALUES (1, ?)`.
fn rewrite_insert_set(toks: &mut Vec<Tok>) -> Result<(), String> {
    let Some(into) = toks.iter().position(|t| t.is_kw("INTO")) else {
        return Ok(());
    };
    let mut after = into + 2;
    if is_sym_at(toks, into + 2, ".") {
        after = into + 4;
    }
    if !is_kw_at(toks, after, "SET") {
        return Ok(());
    }
    let mut end = toks.len();
    let mut depth = 0usize;
    for (idx, t) in toks.iter().enumerate().skip(after + 1) {
        if t.is_sym("(") {
            depth += 1;
        } else if t.is_sym(")") {
            depth = depth.saturating_sub(1);
        } else if depth == 0 && t.is_kw("ON") {
            end = idx;
            break;
        }
    }
    let mut cols = Vec::new();
    let mut vals = Vec::new();
    for part in split_top_level(&toks[after + 1..end]) {
        let ok = part.len() >= 3 && part[0].name().is_some() && part[1].is_sym("=");
        if !ok {
            return Err("INSERT ... SET needs 'column = value' pairs".to_owned());
        }
        cols.push(vec![part[0].clone()]);
        vals.push(part[2..].to_vec());
    }
    let mut rebuilt = vec![Tok::sym("(")];
    rebuilt.extend(join_with_commas(cols));
    rebuilt.extend([Tok::sym(")"), Tok::word("VALUES"), Tok::sym("(")]);
    rebuilt.extend(join_with_commas(vals));
    rebuilt.push(Tok::sym(")"));
    toks.splice(after..end, rebuilt);
    Ok(())
}

/// `ON DUPLICATE KEY UPDATE a = VALUES(a)` becomes `ON CONFLICT DO UPDATE SET a = excluded.a`.
fn rewrite_on_duplicate(toks: &mut Vec<Tok>) {
    let Some(at) = (0..toks.len()).find(|&i| {
        is_kw_at(toks, i, "ON")
            && is_kw_at(toks, i + 1, "DUPLICATE")
            && is_kw_at(toks, i + 2, "KEY")
            && is_kw_at(toks, i + 3, "UPDATE")
    }) else {
        return;
    };
    toks.splice(
        at..at + 4,
        [
            Tok::word("ON"),
            Tok::word("CONFLICT"),
            Tok::word("DO"),
            Tok::word("UPDATE"),
            Tok::word("SET"),
        ],
    );
    let mut i = at + 5;
    while i + 3 < toks.len() + 1 {
        if is_kw_at(toks, i, "VALUES")
            && is_sym_at(toks, i + 1, "(")
            && toks.get(i + 2).and_then(Tok::name).is_some()
            && is_sym_at(toks, i + 3, ")")
        {
            let col = toks[i + 2].clone();
            toks.splice(i..i + 4, [Tok::word("excluded"), Tok::sym("."), col]);
            i += 3;
        } else {
            i += 1;
        }
    }
}

/// `SELECT ... FOR UPDATE` / `LOCK IN SHARE MODE`: SQLite has one writer, so the lock clause goes.
fn strip_locking_reads(toks: &mut Vec<Tok>) {
    let mut depth = 0usize;
    for idx in 0..toks.len() {
        if toks[idx].is_sym("(") {
            depth += 1;
        } else if toks[idx].is_sym(")") {
            depth = depth.saturating_sub(1);
        } else if depth == 0
            && ((toks[idx].is_kw("FOR")
                && (is_kw_at(toks, idx + 1, "UPDATE") || is_kw_at(toks, idx + 1, "SHARE")))
                || (toks[idx].is_kw("LOCK") && is_kw_at(toks, idx + 1, "IN")))
        {
            toks.truncate(idx);
            return;
        }
    }
}

/// MySQL `CREATE TABLE` to SQLite: table options, index entries, character sets, comments,
/// `UNSIGNED`, `ON UPDATE CURRENT_TIMESTAMP` go; `AUTO_INCREMENT` columns become `INTEGER`
/// (SQLite numbers an `INTEGER PRIMARY KEY` itself); `ENUM` / `SET` columns become `TEXT`.
fn rewrite_create_table(toks: &mut Vec<Tok>) -> Result<(), String> {
    let Some(open) = toks.iter().position(|t| t.is_sym("(")) else {
        return Err("CREATE TABLE needs a column list".to_owned());
    };
    if toks[..open]
        .iter()
        .any(|t| t.is_kw("LIKE") || t.is_kw("AS") || t.is_kw("SELECT"))
    {
        return Err(
            "CREATE TABLE ... LIKE / AS SELECT is not available; list the columns".to_owned(),
        );
    }
    let close = matching_paren(toks, open)?;
    let mut entries = Vec::new();
    for entry in split_top_level(&toks[open + 1..close]) {
        if let Some(e) = rewrite_table_entry(entry)? {
            entries.push(e);
        }
    }
    let mut rebuilt = toks[..=open].to_vec();
    rebuilt.extend(join_with_commas(entries));
    rebuilt.push(Tok::sym(")"));
    *toks = rebuilt;
    Ok(())
}

fn rewrite_table_entry(mut e: Vec<Tok>) -> Result<Option<Vec<Tok>>, String> {
    let Some(first) = e.first() else {
        return Ok(None);
    };
    if ["KEY", "INDEX", "FULLTEXT", "SPATIAL"]
        .iter()
        .any(|k| first.is_kw(k))
    {
        return Ok(None);
    }
    if first.is_kw("CONSTRAINT") {
        // `CONSTRAINT [name] UNIQUE ...` is handled like `UNIQUE ...`.
        let named = !["PRIMARY", "FOREIGN", "UNIQUE", "CHECK"]
            .iter()
            .any(|k| is_kw_at(&e, 1, k));
        let body_at = if named { 2 } else { 1 };
        if is_kw_at(&e, body_at, "UNIQUE") {
            e.drain(..body_at);
        }
    }
    let first = &e[0];
    if first.is_kw("UNIQUE") {
        let Some(open) = e.iter().position(|t| t.is_sym("(")) else {
            return Err("UNIQUE needs a column list".to_owned());
        };
        let close = matching_paren(&e, open)?;
        let mut out = vec![Tok::word("UNIQUE")];
        out.extend(strip_key_lengths(&e[open..=close]));
        return Ok(Some(out));
    }
    if first.is_kw("PRIMARY") || first.is_kw("FOREIGN") || first.is_kw("CONSTRAINT") {
        let mut out = Vec::with_capacity(e.len());
        let mut i = 0usize;
        while i < e.len() {
            // MySQL permits an index name between FOREIGN KEY and the
            // column list. SQLite accepts the constraint but not that name.
            if e[i].is_kw("FOREIGN")
                && is_kw_at(&e, i + 1, "KEY")
                && e.get(i + 2).and_then(Tok::name).is_some()
                && is_sym_at(&e, i + 3, "(")
            {
                out.extend_from_slice(&e[i..i + 2]);
                i += 3;
                continue;
            }
            if e[i].is_kw("USING") {
                i += 2;
                continue;
            }
            if e[i].is_sym("(") && i > 0 && (e[i - 1].is_kw("KEY")) {
                let close = matching_paren(&e, i)?;
                out.extend(strip_key_lengths(&e[i..=close]));
                i = close + 1;
                continue;
            }
            out.push(e[i].clone());
            i += 1;
        }
        return Ok(Some(out));
    }
    if first.is_kw("CHECK") {
        return Ok(Some(e));
    }
    rewrite_column_def(&e).map(Some)
}

/// `(name(20), other)` in a key list becomes `(name, other)`.
fn strip_key_lengths(list: &[Tok]) -> Vec<Tok> {
    let mut out = Vec::with_capacity(list.len());
    let mut i = 0usize;
    while i < list.len() {
        let length_spec = i > 0
            && list[i].is_sym("(")
            && list[i - 1].name().is_some()
            && matches!(list.get(i + 1), Some(Tok::Word(w)) if w.chars().all(|c| c.is_ascii_digit()))
            && list.get(i + 2).is_some_and(|t| t.is_sym(")"));
        if length_spec {
            i += 3;
            continue;
        }
        out.push(list[i].clone());
        i += 1;
    }
    out
}

fn rewrite_column_def(e: &[Tok]) -> Result<Vec<Tok>, String> {
    let mut out = vec![e[0].clone()];
    let Some(type_tok) = e.get(1) else {
        return Ok(out);
    };
    let type_name = type_tok
        .name()
        .map(str::to_ascii_uppercase)
        .unwrap_or_default();
    let mut i = 2usize;
    let mut type_toks = vec![type_tok.clone()];
    if is_sym_at(e, 2, "(") {
        let close = matching_paren(e, 2)?;
        type_toks.extend(e[2..=close].iter().cloned());
        i = close + 1;
    }
    if type_name == "ENUM" || type_name == "SET" {
        type_toks = vec![Tok::word("TEXT")];
    }
    if e[i..].iter().any(|t| t.is_kw("AUTO_INCREMENT")) {
        type_toks = vec![Tok::word("INTEGER")];
    }
    out.extend(type_toks);
    while i < e.len() {
        let t = &e[i];
        if [
            "UNSIGNED",
            "SIGNED",
            "ZEROFILL",
            "AUTO_INCREMENT",
            "INVISIBLE",
            "VISIBLE",
        ]
        .iter()
        .any(|k| t.is_kw(k))
        {
            i += 1;
            continue;
        }
        if t.is_kw("CHARACTER") && is_kw_at(e, i + 1, "SET") {
            i += 3;
            continue;
        }
        if t.is_kw("CHARSET") || t.is_kw("COLLATE") || t.is_kw("COMMENT") {
            i += 2;
            continue;
        }
        if t.is_kw("ON") && is_kw_at(e, i + 1, "UPDATE") && is_kw_at(e, i + 2, "CURRENT_TIMESTAMP")
        {
            i += 3;
            continue;
        }
        out.push(t.clone());
        i += 1;
    }
    Ok(out)
}

/// Clause keywords that end a table name list (and are never table aliases).
fn is_clause_keyword(t: &Tok) -> bool {
    const KW: &[&str] = &[
        "WHERE",
        "SET",
        "VALUES",
        "VALUE",
        "SELECT",
        "ON",
        "USING",
        "GROUP",
        "ORDER",
        "LIMIT",
        "HAVING",
        "UNION",
        "JOIN",
        "INNER",
        "LEFT",
        "RIGHT",
        "CROSS",
        "NATURAL",
        "OUTER",
        "FULL",
        "STRAIGHT_JOIN",
        "FOR",
        "LOCK",
        "DEFAULT",
        "RETURNING",
        "DO",
        "WINDOW",
        "AS",
        "OFFSET",
        "EXCEPT",
        "INTERSECT",
    ];
    matches!(t, Tok::Word(_)) && KW.iter().any(|k| t.is_kw(k))
}

/// Puts every table name in the shared namespace and returns the namespaced names in order.
/// Qualified columns (`users.money`) follow their table.
fn rewrite_tables(toks: &mut Vec<Tok>, prefix: &str) -> Vec<String> {
    let mut originals: Vec<String> = Vec::new();
    let mut rewritten: Vec<String> = Vec::new();
    let mut i = 0usize;
    while i < toks.len() {
        let kw_update = i == 0 && toks[i].is_kw("UPDATE");
        let is_table_kw = kw_update
            || ["FROM", "JOIN", "INTO", "REFERENCES", "TABLE"]
                .iter()
                .any(|k| toks[i].is_kw(k));
        if !is_table_kw {
            i += 1;
            continue;
        }
        let list = kw_update || toks[i].is_kw("FROM");
        let mut j = i + 1;
        if kw_update && is_kw_at(toks, j, "OR") {
            j += 2;
        }
        if toks[i].is_kw("TABLE") && is_kw_at(toks, j, "IF") {
            j += if is_kw_at(toks, j + 1, "NOT") { 3 } else { 2 };
        }
        while let Some(name) = toks
            .get(j)
            .filter(|t| !is_clause_keyword(t))
            .and_then(Tok::name)
            .map(str::to_owned)
        {
            // `database.table`: the database part goes.
            let name =
                if is_sym_at(toks, j + 1, ".") && toks.get(j + 2).and_then(Tok::name).is_some() {
                    let table = toks[j + 2].name().unwrap_or_default().to_owned();
                    toks.drain(j..j + 2);
                    table
                } else {
                    name
                };
            let lower = name.to_ascii_lowercase();
            if !lower.starts_with(prefix) {
                let full = format!("{prefix}{lower}");
                toks[j] = Tok::Word(full.clone());
                if !originals.contains(&lower) {
                    originals.push(lower);
                }
                rewritten.push(full);
            }
            if !list {
                break;
            }
            let mut k = j + 1;
            if is_kw_at(toks, k, "AS") {
                k += 1;
            }
            if toks
                .get(k)
                .is_some_and(|t| t.name().is_some() && !is_clause_keyword(t))
            {
                k += 1;
            }
            if is_sym_at(toks, k, ",") {
                j = k + 1;
                continue;
            }
            break;
        }
        i = j + 1;
    }
    for idx in 0..toks.len() {
        let qualifier = is_sym_at(toks, idx + 1, ".") && (idx == 0 || !toks[idx - 1].is_sym("."));
        if !qualifier {
            continue;
        }
        let Some(lower) = toks[idx].name().map(str::to_ascii_lowercase) else {
            continue;
        };
        if originals.contains(&lower) {
            toks[idx] = Tok::Word(format!("{prefix}{lower}"));
        }
    }
    rewritten
}

/// Writes the SQL text and collects the parameter values in placeholder order.
fn emit(toks: &[Tok], params: &MySqlParams) -> Result<(String, Vec<DbValue>), String> {
    let mut sql = String::new();
    let mut values = Vec::new();
    let mut next_positional = 0usize;
    let mut glue = true;
    for t in toks {
        let piece = match t {
            Tok::Word(w) => {
                if RULE_RESERVED.contains(&w.to_ascii_lowercase().as_str()) {
                    format!("{w}{RESERVED_COLUMN_SUFFIX}")
                } else {
                    w.clone()
                }
            }
            Tok::Ident(n) => quoted_identifier(n)?,
            Tok::Str(s) => format!("'{}'", s.replace('\'', "''")),
            Tok::Sym(s) => s.clone(),
            Tok::Param(None) => {
                let value = match params {
                    MySqlParams::Positional(list) => {
                        list.get(next_positional).cloned().ok_or_else(|| {
                            format!(
                                "the statement has more '?' than the {} parameter(s) given",
                                list.len()
                            )
                        })?
                    }
                    MySqlParams::None => {
                        return Err("the statement has '?' but no parameters were given".to_owned());
                    }
                    MySqlParams::Named(_) => {
                        return Err(
                            "pass a list for '?' placeholders, or use @name placeholders"
                                .to_owned(),
                        );
                    }
                };
                next_positional += 1;
                values.push(value);
                "?".to_owned()
            }
            Tok::Param(Some(name)) => {
                let value = match params {
                    MySqlParams::Named(map) => {
                        [format!("@{name}"), format!(":{name}"), name.clone()]
                            .iter()
                            .find_map(|k| map.get(k))
                            .cloned()
                            .unwrap_or(DbValue::Null)
                    }
                    MySqlParams::None => DbValue::Null,
                    MySqlParams::Positional(_) => {
                        return Err(format!(
                            "@{name} needs named parameters ({{ ['@{name}'] = value }}), not a list"
                        ));
                    }
                };
                values.push(value);
                "?".to_owned()
            }
        };
        let is_dot = t.is_sym(".");
        if !glue && !is_dot {
            sql.push(' ');
        }
        sql.push_str(&piece);
        glue = is_dot;
    }
    Ok((sql, values))
}

/// A backtick-quoted name as a bare SQLite identifier.
fn quoted_identifier(name: &str) -> Result<String, String> {
    let simple = name
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if !simple {
        return Err(format!(
            "identifier `{name}` must use only letters, digits and _"
        ));
    }
    let lower = name.to_ascii_lowercase();
    if SQLITE_RESERVED.contains(&lower.as_str()) || RULE_RESERVED.contains(&lower.as_str()) {
        Ok(format!("{name}{RESERVED_COLUMN_SUFFIX}"))
    } else {
        Ok(name.to_owned())
    }
}

// ------------------------------------------------------------------------------------------------
// .sql files
// ------------------------------------------------------------------------------------------------

/// Largest `.sql` file [`prepare_mysql_dump`] reads.
pub const MAX_DUMP_BYTES: usize = 2 * 1024 * 1024;
/// Most statements [`prepare_mysql_dump`] returns.
pub const MAX_DUMP_STATEMENTS: usize = 4000;
/// Rendered size an INSERT is cut down to, so its SQLite form stays under the statement limit.
const DUMP_INSERT_TARGET: usize = crate::db::MAX_DB_SQL_LEN - 256;

/// A `.sql` file, as FiveM resources ship them, ready to run statement by statement.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MySqlDump {
    /// MySQL-dialect statements for [`translate_mysql`], in file order.
    pub statements: Vec<String>,
    /// What was left out or changed, one line each.
    pub notes: Vec<String>,
}

enum DumpEntry {
    Create(String),
    Plain(Vec<Tok>),
}

struct DumpTable {
    head: Vec<Tok>,
    entries: Vec<Vec<Tok>>,
}

/// Prepares a `.sql` file for import so it can run again without harm:
///
/// - `CREATE TABLE` gets `IF NOT EXISTS`; `INSERT` becomes `INSERT IGNORE`; `DROP TABLE` and
///   session statements (`SET`, `USE`, `LOCK TABLES`, transactions) are left out, so existing data
///   is never removed.
/// - `ALTER TABLE` key and column changes on a table the file creates are folded into its
///   `CREATE TABLE` (phpMyAdmin exports put keys there); `ADD COLUMN` on other tables stays a
///   statement of its own; index-only changes are dropped.
/// - Long multi-row `INSERT`s are cut into several statements.
pub fn prepare_mysql_dump(script: &str) -> MySqlDump {
    prepare_dump(script, SqlSource::Resource)
}

/// Classification for the offline importer. A newline after a semicolon in a
/// string or a comment is not a statement boundary.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ExportBlock {
    Incomplete,
    Schema,
    Rows,
}

/// Maintain the original table order across separately processed row batches.
#[derive(Default)]
pub struct ExportScanner {
    created: std::collections::HashSet<String>,
}

impl ExportScanner {
    /// Large exports put schema commands and INSERT batches on separate lines.
    /// Only the full export parser may approve statements for execution.
    pub fn classify(&mut self, script: &str, eof: bool) -> Result<ExportBlock, String> {
        if script.len() > MAX_DUMP_BYTES || script.contains('\0') || script.contains("\\0") {
            return Err("Invalid or oversized SQL export block".to_owned());
        }
        let tokens = match lex_with(script, SqlSource::Export) {
            Ok(tokens) => tokens,
            Err(_) if !eof => return Ok(ExportBlock::Incomplete),
            Err(_) => return Err("Invalid SQL export block".to_owned()),
        };
        if !eof && !tokens.last().is_some_and(|t| t.is_sym(";")) {
            return Ok(ExportBlock::Incomplete);
        }
        let mut kind = None;
        for stmt in tokens.split(|t| t.is_sym(";")).filter(|s| !s.is_empty()) {
            let next = if stmt[0].is_kw("INSERT") {
                let (name, _) = dump_table_name(stmt, 2).ok_or("Missing INSERT table")?;
                if !self.created.contains(&name) {
                    return Err("INSERT precedes its table definition".to_owned());
                }
                ExportBlock::Rows
            } else {
                if stmt[0].is_kw("CREATE") && is_kw_at(stmt, 1, "TABLE") {
                    let (name, _) = dump_create_table(stmt).map_err(|_| "Invalid export schema")?;
                    self.created.insert(name);
                }
                ExportBlock::Schema
            };
            if kind.is_some_and(|k| k != next) {
                return Err("Separate INSERT batches from schema commands with newlines".to_owned());
            }
            kind = Some(next);
        }
        Ok(kind.unwrap_or(ExportBlock::Schema))
    }
}

/// Prepare a single-database export for a new file.
/// A skipped row, unsupported statement or conflicting key must abort the whole import.
/// Never return parser notes here: they can include fragments of the operator's data.
pub fn prepare_mysql_export(script: &str) -> Result<Vec<String>, String> {
    if script.len() > MAX_DUMP_BYTES {
        return Err(format!("SQL export exceeds {MAX_DUMP_BYTES} bytes"));
    }
    if script.contains('\0') || script.contains("\\0") {
        return Err("SQL export contains unsupported binary data".to_owned());
    }
    let dump = prepare_dump(script.trim_start_matches('\u{feff}'), SqlSource::Export);
    if !dump.notes.is_empty() || dump.statements.is_empty() {
        return Err(format!(
            "Expected one SQL export with CREATE TABLE and literal INSERT INTO statements (up to {MAX_DUMP_STATEMENTS} converted statements)"
        ));
    }
    Ok(dump.statements)
}

fn prepare_dump(script: &str, source: SqlSource) -> MySqlDump {
    let export = source == SqlSource::Export;
    let mut dump = MySqlDump::default();
    if script.len() > MAX_DUMP_BYTES {
        dump.notes.push(format!(
            "file is larger than {MAX_DUMP_BYTES} bytes; nothing imported"
        ));
        return dump;
    }
    let toks = match lex_with(script, source) {
        Ok(t) => t,
        Err(e) => {
            dump.notes.push(format!("could not read the file: {e}"));
            return dump;
        }
    };
    let mut order: Vec<DumpEntry> = Vec::new();
    let mut tables: HashMap<String, DumpTable> = HashMap::new();
    let mut declared_db = None;
    let mut skipped_session = 0usize;
    let mut skipped_index = 0usize;
    for stmt in toks.split(|t| t.is_sym(";")).filter(|s| !s.is_empty()) {
        // The resource parser ignores table options after the closing parenthesis.
        // Never lose a whole INSERT because the export lacks a statement separator.
        if export
            && stmt.windows(2).any(|w| {
                (w[0].is_kw("ON") && w[1].is_kw("CONFLICT"))
                    || ["INSERT", "SELECT", "REPLACE", "CREATE", "ALTER", "DROP"]
                        .iter()
                        .any(|kw| w[1].is_kw(kw))
            })
        {
            dump.notes
                .push("unsupported or joined statements".to_owned());
            return dump;
        }
        let verb = stmt[0]
            .name()
            .map(str::to_ascii_uppercase)
            .unwrap_or_default();
        match verb.as_str() {
            // Only a single declared database may be selected before any tables.
            // SQLite uses one destination and has no MySQL database defaults.
            "USE"
                if export
                    && tables.is_empty()
                    && stmt.len() == 2
                    && declared_db.is_some()
                    && stmt[1].name() == declared_db => {}
            "ALTER"
                if export
                    && tables.is_empty()
                    && is_kw_at(stmt, 1, "DATABASE")
                    && declared_db.is_some()
                    && stmt.get(2).and_then(Tok::name) == declared_db
                    && is_kw_at(stmt, 3, "DEFAULT")
                    && stmt.last().and_then(Tok::name).is_some()
                    && ((stmt.len() == 7
                        && is_kw_at(stmt, 4, "CHARACTER")
                        && is_kw_at(stmt, 5, "SET"))
                        || (stmt.len() == 6 && is_kw_at(stmt, 4, "COLLATE"))) => {}
            "ROLLBACK" | "USE" | "REPLACE" | "UPDATE" | "DELETE" | "TRUNCATE" if export => {
                dump.notes.push("not an export statement".to_owned());
            }
            "SET" | "USE" | "LOCK" | "UNLOCK" | "START" | "BEGIN" | "COMMIT" | "ROLLBACK" => {
                skipped_session += 1;
            }
            "CREATE" if is_kw_at(stmt, 1, "TABLE") => match dump_create_table(stmt) {
                Ok((name, table)) => {
                    if !tables.contains_key(&name) {
                        order.push(DumpEntry::Create(name.clone()));
                    } else if export {
                        dump.notes.push("duplicate table definition".to_owned());
                    }
                    tables.insert(name, table);
                }
                Err(e) => dump.notes.push(format!("CREATE TABLE skipped: {e}")),
            },
            "CREATE" if is_kw_at(stmt, 1, "DATABASE") || is_kw_at(stmt, 1, "SCHEMA") => {
                if export {
                    let at = if is_kw_at(stmt, 2, "IF")
                        && is_kw_at(stmt, 3, "NOT")
                        && is_kw_at(stmt, 4, "EXISTS")
                    {
                        5
                    } else {
                        2
                    };
                    if declared_db.is_some() || !tables.is_empty() {
                        dump.notes
                            .push("multiple database scopes in export".to_owned());
                    }
                    declared_db = stmt.get(at).and_then(Tok::name);
                    if declared_db.is_none() {
                        dump.notes.push("missing database name".to_owned());
                    }
                }
                skipped_session += 1;
            }
            "CREATE" if is_kw_at(stmt, 1, "INDEX") || is_kw_at(stmt, 2, "INDEX") => {
                dump_create_index(stmt, &mut tables, &mut skipped_index, &mut dump.notes);
            }
            "DROP" if export => {
                // A fresh file has nothing to drop. Only allow the usual dump preamble.
                let initial_drop = is_kw_at(stmt, 1, "TABLE")
                    && is_kw_at(stmt, 2, "IF")
                    && is_kw_at(stmt, 3, "EXISTS")
                    && dump_table_name(stmt, 4)
                        .is_some_and(|(t, end)| end == stmt.len() && !tables.contains_key(&t));
                if !initial_drop {
                    dump.notes.push("unexpected DROP".to_owned());
                }
            }
            "DROP" => {
                if is_kw_at(stmt, 1, "TABLE") {
                    dump.notes.push(format!(
                        "kept existing data: `{}` left out",
                        render_mysql(&stmt[..stmt.len().min(6)])
                    ));
                } else {
                    skipped_session += 1;
                }
            }
            "ALTER" if is_kw_at(stmt, 1, "TABLE") => {
                dump_alter_table(
                    stmt,
                    &mut tables,
                    &mut order,
                    &mut skipped_index,
                    &mut dump.notes,
                );
            }
            "INSERT" if export => {
                if export_values(stmt) {
                    order.push(DumpEntry::Plain(stmt.to_vec()));
                } else {
                    dump.notes.push("expected literal INSERT INTO".to_owned());
                }
            }
            "INSERT" | "REPLACE" => order.push(DumpEntry::Plain(insert_ignore(stmt))),
            "UPDATE" | "DELETE" | "TRUNCATE" => order.push(DumpEntry::Plain(stmt.to_vec())),
            other => dump.notes.push(format!(
                "{} statement left out (not available here)",
                if other.is_empty() {
                    "unreadable"
                } else {
                    other
                }
            )),
        }
    }
    if !export && skipped_session > 0 {
        dump.notes.push(format!(
            "{skipped_session} session statement(s) left out (SET, USE, LOCK TABLES, transactions, CREATE DATABASE)"
        ));
    }
    if !export && skipped_index > 0 {
        dump.notes.push(format!(
            "{skipped_index} index-only change(s) left out (indexes only change speed)"
        ));
    }
    for entry in order {
        let parts = match entry {
            DumpEntry::Create(name) => {
                let Some(t) = tables.remove(&name) else {
                    continue;
                };
                let mut out = t.head;
                out.push(Tok::sym("("));
                out.extend(join_with_commas(t.entries));
                out.push(Tok::sym(")"));
                vec![out]
            }
            DumpEntry::Plain(stmt) => split_long_insert(stmt, &mut dump.notes, export),
        };
        for part in parts {
            if dump.statements.len() >= MAX_DUMP_STATEMENTS {
                dump.notes
                    .push(format!("stopped after {MAX_DUMP_STATEMENTS} statements"));
                return dump;
            }
            dump.statements.push(render_mysql(&part));
        }
    }
    dump
}

/// Only accept exported rows, never SELECT, computed expressions, placeholders or upserts.
fn export_values(stmt: &[Tok]) -> bool {
    let Some((_, mut pos)) = dump_table_name(stmt, 2) else {
        return false;
    };
    if !is_kw_at(stmt, 1, "INTO") {
        return false;
    }
    if is_sym_at(stmt, pos, "(") {
        let Ok(end) = matching_paren(stmt, pos) else {
            return false;
        };
        pos = end + 1;
    }
    if !is_kw_at(stmt, pos, "VALUES") {
        return false;
    }
    pos += 1;
    while is_sym_at(stmt, pos, "(") {
        let Ok(end) = matching_paren(stmt, pos) else {
            return false;
        };
        for value in stmt[pos + 1..end].split(|t| t.is_sym(",")) {
            if matches!(value, [Tok::Str(_)])
                || matches!(value, [t] if t.is_kw("NULL") || t.is_kw("TRUE") || t.is_kw("FALSE"))
            {
                continue;
            }
            let number = render_mysql(value).replace(' ', "");
            if number.parse::<i64>().is_err()
                && !(number.contains(['.', 'e', 'E'])
                    && number.parse::<f64>().is_ok_and(f64::is_finite))
            {
                return false;
            }
        }
        pos = end + 1;
        if pos == stmt.len() {
            return true;
        }
        if !is_sym_at(stmt, pos, ",") {
            return false;
        }
        pos += 1;
    }
    false
}

/// Lower-case table name at `idx` (skipping a `database.` qualifier) and the index after it.
fn dump_table_name(toks: &[Tok], idx: usize) -> Option<(String, usize)> {
    let first = toks.get(idx)?.name()?;
    if is_sym_at(toks, idx + 1, ".") {
        let table = toks.get(idx + 2)?.name()?;
        return Some((table.to_ascii_lowercase(), idx + 3));
    }
    Some((first.to_ascii_lowercase(), idx + 1))
}

fn dump_create_table(stmt: &[Tok]) -> Result<(String, DumpTable), String> {
    let mut at = 2usize;
    if is_kw_at(stmt, at, "IF") {
        at += if is_kw_at(stmt, at + 1, "NOT") { 3 } else { 2 };
    }
    let (name, after) = dump_table_name(stmt, at).ok_or("no table name")?;
    if !is_sym_at(stmt, after, "(") {
        return Err(format!(
            "{name}: CREATE TABLE ... LIKE / AS SELECT is not available"
        ));
    }
    let close = matching_paren(stmt, after)?;
    let entries = split_top_level(&stmt[after + 1..close]);
    let head = vec![
        Tok::word("CREATE"),
        Tok::word("TABLE"),
        Tok::word("IF"),
        Tok::word("NOT"),
        Tok::word("EXISTS"),
        Tok::Ident(name.clone()),
    ];
    Ok((name, DumpTable { head, entries }))
}

/// `CREATE UNIQUE INDEX i ON t (cols)` folds into t's `CREATE TABLE`; plain indexes are dropped.
fn dump_create_index(
    stmt: &[Tok],
    tables: &mut HashMap<String, DumpTable>,
    skipped_index: &mut usize,
    notes: &mut Vec<String>,
) {
    let unique = is_kw_at(stmt, 1, "UNIQUE");
    let Some(on) = stmt.iter().position(|t| t.is_kw("ON")) else {
        *skipped_index += 1;
        return;
    };
    let Some((table, after)) = dump_table_name(stmt, on + 1) else {
        *skipped_index += 1;
        return;
    };
    if !unique {
        *skipped_index += 1;
        return;
    }
    match (tables.get_mut(&table), is_sym_at(stmt, after, "(")) {
        (Some(t), true) => {
            let close = matching_paren(stmt, after).unwrap_or(stmt.len() - 1);
            let mut entry = vec![Tok::word("UNIQUE")];
            entry.extend(stmt[after..=close].iter().cloned());
            t.entries.push(entry);
        }
        _ => notes.push(format!(
            "unique index on `{table}` left out: the table is not created in this file"
        )),
    }
}

fn dump_alter_table(
    stmt: &[Tok],
    tables: &mut HashMap<String, DumpTable>,
    order: &mut Vec<DumpEntry>,
    skipped_index: &mut usize,
    notes: &mut Vec<String>,
) {
    let Some((table, after)) = dump_table_name(stmt, 2) else {
        notes.push("ALTER TABLE without a table name left out".to_owned());
        return;
    };
    for action in split_top_level(&stmt[after..]) {
        let Some(first) = action.first() else {
            continue;
        };
        let word = first
            .name()
            .map(str::to_ascii_uppercase)
            .unwrap_or_default();
        let next = action
            .get(1)
            .and_then(Tok::name)
            .map(str::to_ascii_uppercase)
            .unwrap_or_default();
        match (word.as_str(), next.as_str()) {
            ("ADD", "KEY" | "INDEX" | "FULLTEXT" | "SPATIAL") => *skipped_index += 1,
            ("ADD", "PRIMARY" | "UNIQUE" | "CONSTRAINT" | "FOREIGN" | "CHECK") => {
                match tables.get_mut(&table) {
                    Some(t) => t.entries.push(action[1..].to_vec()),
                    None => notes.push(format!(
                        "`ALTER TABLE {table} ADD {next} ...` left out: the table is not created in this file"
                    )),
                }
            }
            ("ADD", _) => {
                let mut def = action[1..].to_vec();
                if def.first().is_some_and(|t| t.is_kw("COLUMN")) {
                    def.remove(0);
                }
                if is_sym_at(&def, 0, "(") {
                    let close = matching_paren(&def, 0).unwrap_or(def.len() - 1);
                    for col in split_top_level(&def[1..close]) {
                        add_dump_column(&table, col, tables, order, notes);
                    }
                } else {
                    add_dump_column(&table, def, tables, order, notes);
                }
            }
            ("MODIFY", _) | ("CHANGE", _) => {
                let mut def = action[1..].to_vec();
                if def.first().is_some_and(|t| t.is_kw("COLUMN")) {
                    def.remove(0);
                }
                let old = def.first().and_then(Tok::name).map(str::to_ascii_lowercase);
                if word == "CHANGE" && def.len() > 1 {
                    def.remove(0);
                }
                let replaced = old.zip(tables.get_mut(&table)).is_some_and(|(old, t)| {
                    let pos = t.entries.iter().position(|e| {
                        e.first()
                            .and_then(Tok::name)
                            .is_some_and(|n| n.eq_ignore_ascii_case(&old))
                    });
                    if let Some(pos) = pos {
                        t.entries[pos] = def.clone();
                    }
                    pos.is_some()
                });
                if !replaced {
                    notes.push(format!(
                        "`ALTER TABLE {table} {word} ...` left out: column changes only work on tables this file creates"
                    ));
                }
            }
            (
                "AUTO_INCREMENT" | "ENGINE" | "DEFAULT" | "CHARSET" | "CHARACTER" | "COLLATE"
                | "COMMENT" | "ROW_FORMAT",
                _,
            ) => {}
            _ => notes.push(format!(
                "`ALTER TABLE {table} {word} ...` left out (not available here)"
            )),
        }
    }
}

fn add_dump_column(
    table: &str,
    mut def: Vec<Tok>,
    tables: &mut HashMap<String, DumpTable>,
    order: &mut Vec<DumpEntry>,
    notes: &mut Vec<String>,
) {
    if let Some(t) = tables.get_mut(table) {
        let optional = is_kw_at(&def, 0, "IF")
            && is_kw_at(&def, 1, "NOT")
            && is_kw_at(&def, 2, "EXISTS");
        if optional {
            def.drain(..3);
        }
        // SQLite requires all columns before table constraints. Preserve MySQL
        // column order too, since INSERTs may omit the column list.
        let end = t.entries.iter().position(|entry| {
            ["PRIMARY", "UNIQUE", "FOREIGN", "CHECK", "CONSTRAINT", "KEY",
             "INDEX", "FULLTEXT", "SPATIAL"]
                .iter()
                .any(|kw| is_kw_at(entry, 0, kw))
        }).unwrap_or(t.entries.len());
        let position = |name: &str| {
            t.entries[..end].iter().position(|entry| {
                entry.first().and_then(Tok::name)
                    .is_some_and(|n| n.eq_ignore_ascii_case(name))
            })
        };
        let Some(name) = def.first().and_then(Tok::name) else {
            notes.push(format!("missing column name on `{table}`"));
            return;
        };
        if position(name).is_some() {
            if !optional {
                notes.push(format!("duplicate column `{name}` on `{table}`"));
            }
            return;
        }
        let at = if def.last().is_some_and(|t| t.is_kw("FIRST")) {
            def.pop();
            0
        } else if def.len() >= 2 && def[def.len() - 2].is_kw("AFTER") {
            let Some(anchor) = def.last().and_then(Tok::name).and_then(position) else {
                notes.push(format!("unknown AFTER column on `{table}`"));
                return;
            };
            def.truncate(def.len() - 2);
            anchor + 1
        } else {
            end
        };
        if def.len() < 2 {
            notes.push(format!("missing column type on `{table}`"));
            return;
        }
        t.entries.insert(at, def);
        return;
    }
    let mut stmt = vec![
        Tok::word("ALTER"),
        Tok::word("TABLE"),
        Tok::Ident(table.to_owned()),
        Tok::word("ADD"),
        Tok::word("COLUMN"),
    ];
    stmt.extend(def);
    order.push(DumpEntry::Plain(stmt));
}

/// `INSERT INTO` becomes `INSERT IGNORE INTO`, so a second import keeps the rows it finds.
fn insert_ignore(stmt: &[Tok]) -> Vec<Tok> {
    let mut out = stmt.to_vec();
    let already = out.iter().take(3).any(|t| t.is_kw("IGNORE")) || out[0].is_kw("REPLACE");
    if !already && out[0].is_kw("INSERT") {
        out.insert(1, Tok::word("IGNORE"));
    }
    out
}

/// Cuts a multi-row `INSERT ... VALUES (..), (..)` into statements whose SQLite form fits the
/// statement limit.
fn split_long_insert(stmt: Vec<Tok>, notes: &mut Vec<String>, export: bool) -> Vec<Vec<Tok>> {
    let fits = |toks: &[Tok]| {
        translate_mysql(&render_mysql(toks), &MySqlParams::None)
            .map(|t| t.sql.len() <= DUMP_INSERT_TARGET)
            .unwrap_or(true)
    };
    if !stmt[0].is_kw("INSERT") || fits(&stmt) {
        return vec![stmt];
    }
    let Some(values) = stmt
        .iter()
        .position(|t| t.is_kw("VALUES") || t.is_kw("VALUE"))
    else {
        return vec![stmt];
    };
    let mut end = stmt.len();
    let mut depth = 0usize;
    for (idx, t) in stmt.iter().enumerate().skip(values + 1) {
        if t.is_sym("(") {
            depth += 1;
        } else if t.is_sym(")") {
            depth = depth.saturating_sub(1);
        } else if depth == 0 && t.is_kw("ON") {
            end = idx;
            break;
        }
    }
    let head = &stmt[..=values];
    let tail = &stmt[end..];
    let rows = split_top_level(&stmt[values + 1..end]);
    let build = |chunk: &[Vec<Tok>]| {
        let mut out = head.to_vec();
        out.extend(join_with_commas(chunk.to_vec()));
        out.extend(tail.iter().cloned());
        out
    };
    let mut parts = Vec::new();
    let mut start = 0usize;
    while start < rows.len() {
        let mut take = 1usize;
        if export {
            // Literal export rows only add bytes. Bracket the largest fitting batch
            // before bisecting so large dumps don't retranslate every growing prefix.
            let remaining = rows.len() - start;
            let mut end = 2.min(remaining);
            while end < remaining && fits(&build(&rows[start..start + end])) {
                take = end;
                end = (end * 2).min(remaining);
            }
            while take < end {
                let mid = (take + end).div_ceil(2);
                if fits(&build(&rows[start..start + mid])) {
                    take = mid;
                } else {
                    end = mid - 1;
                }
            }
        } else {
            while start + take < rows.len() && fits(&build(&rows[start..start + take + 1])) {
                take += 1;
            }
        }
        let part = build(&rows[start..start + take]);
        if take == 1 && !fits(&part) {
            notes.push(
                "one INSERT row is longer than a statement may be; that row was left out"
                    .to_owned(),
            );
        } else {
            parts.push(part);
        }
        start += take;
    }
    parts
}

/// Tokens back to MySQL text (input for [`translate_mysql`]).
fn render_mysql(toks: &[Tok]) -> String {
    let mut out = String::new();
    let mut glue = true;
    for t in toks {
        let piece = match t {
            Tok::Word(w) => w.clone(),
            Tok::Ident(n) => format!("`{}`", n.replace('`', "``")),
            Tok::Str(s) => format!("'{}'", s.replace('\\', "\\\\").replace('\'', "''")),
            Tok::Param(None) => "?".to_owned(),
            Tok::Param(Some(n)) => format!("@{n}"),
            Tok::Sym(s) => s.clone(),
        };
        let is_dot = t.is_sym(".");
        if !glue && !is_dot {
            out.push(' ');
        }
        out.push_str(&piece);
        glue = is_dot;
    }
    out
}
#[cfg(test)]
mod tests {
    #[test]
    fn exported_multi_row_insert_preserves_every_row_in_order() {
        use super::*;
        let rows: Vec<_> = (0..400)
            .map(|id| format!("({id}, 'a long label for item {id} in this table')"))
            .collect();
        let sql = format!(
            "CREATE TABLE t (id INT, label TEXT); INSERT INTO t VALUES {};",
            rows.join(",")
        );
        let export = prepare_mysql_export(&sql).unwrap();
        assert!(export.len() > 2);
        let rebuilt = export[1..]
            .iter()
            .map(|s| s.strip_prefix("INSERT INTO t VALUES ").unwrap())
            .collect::<Vec<_>>()
            .join(" , ");
        assert_eq!(rebuilt, render_mysql(&lex(&rows.join(",")).unwrap()));
        assert!(prepare_mysql_export("CREATE TABLE t (id INT) INSERT INTO t VALUES (1);").is_err());
    }

    #[test]
    fn export_rejects_lossy_input_and_keeps_resource_seeding_idempotent() {
        use super::*;
        let valid = "CREATE TABLE t (id INT PRIMARY KEY, label TEXT);
                     INSERT INTO t VALUES (1, 'a; b'), (-2, 'O''Neil');";
        assert!(prepare_mysql_dump(valid).statements[1].starts_with("INSERT IGNORE"));
        let statements = prepare_mysql_export(valid).unwrap();
        assert!(statements[1].starts_with("INSERT INTO"));
        for extra in [
            "CREATE TABLE t (other INT);",
            "INSERT INTO t SELECT * FROM t;",
            "INSERT INTO t VALUES (1, 'a') ON DUPLICATE KEY UPDATE label='b';",
            "ROLLBACK;",
            "CREATE TRIGGER secret_marker BEFORE INSERT ON t FOR EACH ROW SET NEW.id=2;",
            "INSERT INTO t VALUES (3, 'a\\0b');",
            "INSERT INTO t VALUES (3, @name);",
            "REPLACE INTO t VALUES (1, 'a');",
        ] {
            let err = prepare_mysql_export(&format!("{valid}{extra}")).unwrap_err();
            assert!(!err.contains("secret_marker"));
        }
    }

    #[test]
    fn transaction_is_translated_whole_or_rejected_before_running() {
        use super::*;
        let ok = translate_mysql_transaction(&[
            (
                "UPDATE users SET money = money - ? WHERE identifier = ?".to_owned(),
                MySqlParams::Positional(vec![DbValue::Int(5), DbValue::Text("a".into())]),
            ),
            (
                "SELECT money FROM users WHERE identifier = ?".to_owned(),
                MySqlParams::Positional(vec![DbValue::Text("b".into())]),
            ),
        ])
        .unwrap();
        assert_eq!(ok.len(), 2);
        assert!(ok[0].sql.contains("res_mysql__users") && !ok[0].verb.is_query());
        assert!(ok[1].verb.is_query());
        let err = translate_mysql_transaction(&[
            ("UPDATE users SET money = 1".to_owned(), MySqlParams::None),
            (String::new(), MySqlParams::None),
        ])
        .unwrap_err();
        assert!(err.starts_with("statement 2:"), "{err}");
    }

    use super::*;
    use crate::db::validate_resource_sql;

    fn tr(sql: &str, params: MySqlParams) -> TranslatedSql {
        let out = translate_mysql(sql, &params).unwrap_or_else(|e| panic!("{sql}: {e}"));
        validate_resource_sql(
            MYSQL_SHARED_RESOURCE,
            &out.sql,
            out.params.len(),
            out.verb.is_query(),
        )
        .unwrap_or_else(|e| panic!("validator refused {:?}: {e}", out.sql));
        out
    }

    fn named(pairs: &[(&str, DbValue)]) -> MySqlParams {
        MySqlParams::Named(
            pairs
                .iter()
                .map(|(k, v)| ((*k).to_owned(), v.clone()))
                .collect(),
        )
    }

    #[test]
    fn select_with_named_params_backticks_and_reserved_columns() {
        let out = tr(
            "SELECT `group`, money FROM `users` WHERE identifier = @identifier",
            named(&[("@identifier", DbValue::Text("char1:abc".into()))]),
        );
        assert_eq!(
            out.sql,
            "SELECT group_amkw , money FROM res_mysql__users WHERE identifier = ?"
        );
        assert_eq!(out.params, vec![DbValue::Text("char1:abc".into())]);
        assert_eq!(out.verb, MySqlVerb::Select);
        assert_eq!(restore_column_name("group_amkw"), "group");
    }

    #[test]
    fn named_keys_may_be_bare_or_colon_and_missing_ones_are_null() {
        let out = tr(
            "UPDATE users SET money = :money, bank = @bank WHERE identifier = @id",
            named(&[("money", DbValue::Int(5)), (":bank", DbValue::Int(7))]),
        );
        assert_eq!(
            out.params,
            vec![DbValue::Int(5), DbValue::Int(7), DbValue::Null]
        );
        assert_eq!(
            out.sql,
            "UPDATE res_mysql__users SET money = ? , bank = ? WHERE identifier = ?"
        );
    }

    #[test]
    fn positional_params_joins_aliases_and_qualified_columns() {
        let out = tr(
            "SELECT users.firstname, j.label FROM users LEFT JOIN jobs j ON j.name = users.job WHERE users.identifier = ? LIMIT 1",
            MySqlParams::Positional(vec![DbValue::Text("x".into())]),
        );
        assert_eq!(
            out.sql,
            "SELECT res_mysql__users.firstname , j.label FROM res_mysql__users LEFT JOIN res_mysql__jobs j ON j.name = res_mysql__users.job WHERE res_mysql__users.identifier = ? LIMIT 1"
        );
        assert_eq!(out.main_table.as_deref(), Some("res_mysql__users"));
    }

    #[test]
    fn comma_joins_subqueries_and_database_prefixes() {
        let out = tr(
            "SELECT * FROM essentialmode.owned_vehicles v, users u WHERE v.owner = u.identifier AND u.identifier IN (SELECT owner FROM bans_list)",
            MySqlParams::None,
        );
        assert_eq!(
            out.sql,
            "SELECT * FROM res_mysql__owned_vehicles v , res_mysql__users u WHERE v.owner = u.identifier AND u.identifier IN ( SELECT owner FROM res_mysql__bans_list )"
        );
    }

    #[test]
    fn insert_forms_and_upserts() {
        let out = tr(
            "INSERT INTO `users` SET identifier = ?, money = ?",
            MySqlParams::Positional(vec![DbValue::Text("a".into()), DbValue::Int(1)]),
        );
        assert_eq!(
            out.sql,
            "INSERT INTO res_mysql__users ( identifier , money ) VALUES ( ? , ? )"
        );
        assert_eq!(out.verb, MySqlVerb::Insert);

        let out = tr(
            "INSERT IGNORE INTO jobs (name, label) VALUES ('police', 'LSPD')",
            MySqlParams::None,
        );
        assert_eq!(
            out.sql,
            "INSERT OR IGNORE INTO res_mysql__jobs ( name , label ) VALUES ( 'police' , 'LSPD' )"
        );

        let out = tr(
            "REPLACE INTO kv (k, v) VALUES (?, ?)",
            MySqlParams::Positional(vec![DbValue::Int(1), DbValue::Int(2)]),
        );
        assert!(
            out.sql.starts_with("INSERT OR REPLACE INTO res_mysql__kv"),
            "{}",
            out.sql
        );

        let out = tr(
            "INSERT INTO stats (id, kills) VALUES (?, 1) ON DUPLICATE KEY UPDATE kills = kills + 1, `group` = VALUES(`group`)",
            MySqlParams::Positional(vec![DbValue::Int(3)]),
        );
        assert_eq!(
            out.sql,
            "INSERT INTO res_mysql__stats ( id , kills ) VALUES ( ? , 1 ) ON CONFLICT DO UPDATE SET kills = kills + 1 , group_amkw = excluded.group_amkw"
        );
    }

    #[test]
    fn create_table_from_a_typical_mysql_schema() {
        let out = tr(
            "CREATE TABLE IF NOT EXISTS `owned_vehicles` (
                `id` int(11) unsigned NOT NULL AUTO_INCREMENT,
                `owner` varchar(60) CHARACTER SET utf8mb4 COLLATE utf8mb4_bin NOT NULL,
                `plate` varchar(12) NOT NULL COMMENT 'plate text',
                `vehicle` longtext DEFAULT NULL,
                `type` enum('car','boat') NOT NULL DEFAULT 'car',
                `stored` tinyint(1) NOT NULL DEFAULT 0,
                `updated` timestamp NOT NULL DEFAULT current_timestamp() ON UPDATE current_timestamp(),
                PRIMARY KEY (`id`) USING BTREE,
                UNIQUE KEY `plate` (`plate`),
                KEY `owner` (`owner`(20))
            ) ENGINE=InnoDB AUTO_INCREMENT=5 DEFAULT CHARSET=utf8mb4;",
            MySqlParams::None,
        );
        assert_eq!(
            out.sql,
            "CREATE TABLE IF NOT EXISTS res_mysql__owned_vehicles ( id INTEGER NOT NULL , owner varchar ( 60 ) NOT NULL , plate varchar ( 12 ) NOT NULL , vehicle longtext DEFAULT NULL , type TEXT NOT NULL DEFAULT 'car' , stored tinyint ( 1 ) NOT NULL DEFAULT 0 , updated timestamp NOT NULL DEFAULT CURRENT_TIMESTAMP , PRIMARY KEY ( id ) , UNIQUE ( plate ) )"
        );
        assert_eq!(out.verb, MySqlVerb::CreateTable);
    }

    #[test]
    fn functions_strings_comments_and_truncate() {
        let out = tr(
            "SELECT id FROM logs WHERE note = \"it's\" AND created < NOW() AND ts > UNIX_TIMESTAMP() - 60 # recent",
            MySqlParams::None,
        );
        assert_eq!(
            out.sql,
            "SELECT id FROM res_mysql__logs WHERE note = 'it''s' AND created < CURRENT_TIMESTAMP AND ts > CAST ( strftime ( '%s' , 'now' ) AS INTEGER ) - 60"
        );
        let out = tr("TRUNCATE TABLE logs;", MySqlParams::None);
        assert_eq!(out.sql, "DELETE FROM res_mysql__logs");
        assert_eq!(out.verb, MySqlVerb::Delete);
        let out = tr(
            "SELECT 'a\\'b' AS s FROM logs FOR UPDATE",
            MySqlParams::None,
        );
        assert_eq!(out.sql, "SELECT 'a''b' AS s FROM res_mysql__logs");
    }

    #[test]
    fn columns_the_server_rules_protect_are_renamed() {
        let out = tr("SELECT view, characters FROM settings", MySqlParams::None);
        assert_eq!(
            out.sql,
            "SELECT view_amkw , characters_amkw FROM res_mysql__settings"
        );
        // A table may have such a name: it is namespaced instead.
        let out = tr("SELECT id FROM characters", MySqlParams::None);
        assert_eq!(out.sql, "SELECT id FROM res_mysql__characters");
    }

    #[test]
    fn indexes_and_column_changes_are_namespaced() {
        let cases = [
            (
                "CREATE INDEX idx_owner ON vehicles (owner)",
                "CREATE INDEX res_mysql__idx_owner ON res_mysql__vehicles ( owner )",
            ),
            (
                "CREATE UNIQUE INDEX IF NOT EXISTS u_plate USING BTREE ON `owned_vehicles` (plate(8))",
                "CREATE UNIQUE INDEX IF NOT EXISTS res_mysql__u_plate ON res_mysql__owned_vehicles ( plate )",
            ),
            (
                "DROP INDEX idx_owner ON vehicles",
                "DROP INDEX res_mysql__idx_owner",
            ),
            (
                "ALTER TABLE users DROP COLUMN legacy",
                "ALTER TABLE res_mysql__users DROP COLUMN legacy",
            ),
            (
                "ALTER TABLE users RENAME COLUMN cash TO money",
                "ALTER TABLE res_mysql__users RENAME COLUMN cash TO money",
            ),
            (
                "ALTER TABLE users RENAME AS players_v2",
                "ALTER TABLE res_mysql__users RENAME TO res_mysql__players_v2",
            ),
        ];
        for (sql, want) in cases {
            assert_eq!(tr(sql, MySqlParams::None).sql, want, "{sql}");
        }
        assert!(translate_mysql("DROP INDEX a, b", &MySqlParams::None).is_err());
    }

    #[test]
    fn unsupported_statements_explain_themselves() {
        for (sql, needle) in [
            ("ALTER TABLE users MODIFY x INT", "ALTER TABLE"),
            ("SELECT 1; DROP TABLE users", "one statement"),
            ("SHOW TABLES", "not available"),
            ("CREATE VIEW v AS SELECT 1", "CREATE TABLE"),
            ("SELECT * FROM t WHERE a = ?", "no parameters"),
            ("SELECT * FROM t WHERE a = `odd name`", "letters, digits"),
        ] {
            let err = translate_mysql(sql, &MySqlParams::None).expect_err(sql);
            assert!(err.contains(needle), "{sql}: {err}");
        }
        let err = translate_mysql(
            "SELECT * FROM t WHERE a = ? AND b = ?",
            &MySqlParams::Positional(vec![DbValue::Int(1)]),
        )
        .expect_err("too few");
        assert!(err.contains("more '?'"), "{err}");
    }

    #[test]
    fn add_column_becomes_a_sqlite_add_column() {
        let out = tr(
            "ALTER TABLE `users` ADD COLUMN IF NOT EXISTS `phone_number` VARCHAR(10) NOT NULL AFTER `money`",
            MySqlParams::None,
        );
        assert_eq!(
            out.sql,
            "ALTER TABLE res_mysql__users ADD COLUMN phone_number VARCHAR ( 10 )"
        );
        assert_eq!(out.verb, MySqlVerb::AddColumn);
        let out = tr(
            "ALTER TABLE users ADD last_seen timestamp NOT NULL DEFAULT current_timestamp()",
            MySqlParams::None,
        );
        assert_eq!(
            out.sql,
            "ALTER TABLE res_mysql__users ADD COLUMN last_seen timestamp"
        );
        let out = tr(
            "ALTER TABLE users ADD `group` varchar(50) NOT NULL DEFAULT 'user'",
            MySqlParams::None,
        );
        assert_eq!(
            out.sql,
            "ALTER TABLE res_mysql__users ADD COLUMN group_amkw varchar ( 50 ) NOT NULL DEFAULT 'user'"
        );
        for sql in [
            "ALTER TABLE users ADD PRIMARY KEY (id)",
            "ALTER TABLE users MODIFY x INT",
            "ALTER TABLE users RENAME INDEX a TO b",
            "ALTER TABLE users ADD a INT, ADD b INT",
        ] {
            assert!(translate_mysql(sql, &MySqlParams::None).is_err(), "{sql}");
        }
        // The validator allows one ALTER action per statement, inside the namespace.
        for sql in [
            "ALTER TABLE res_mysql__users RENAME TO res_mysql__x",
            "ALTER TABLE res_mysql__users DROP COLUMN x",
        ] {
            assert!(
                validate_resource_sql(MYSQL_SHARED_RESOURCE, sql, 0, false).is_ok(),
                "{sql}"
            );
        }
        for sql in [
            "ALTER TABLE res_mysql__users RENAME TO characters",
            "ALTER TABLE res_mysql__users ADD COLUMN x INT, RENAME TO y",
            "ALTER TABLE characters ADD COLUMN x INT",
        ] {
            assert!(
                validate_resource_sql(MYSQL_SHARED_RESOURCE, sql, 0, false).is_err(),
                "{sql}"
            );
        }
    }

    #[test]
    fn phpmyadmin_style_dump_is_folded_and_safe_to_rerun() {
        let script = r#"
-- phpMyAdmin SQL Dump
SET SQL_MODE = "NO_AUTO_VALUE_ON_ZERO";
START TRANSACTION;
/*!40101 SET NAMES utf8mb4 */;
CREATE DATABASE IF NOT EXISTS `es_extended`;
USE `es_extended`;

DROP TABLE IF EXISTS `users`;
CREATE TABLE `users` (
  `id` int(11) NOT NULL,
  `identifier` varchar(60) NOT NULL,
  `accounts` longtext DEFAULT NULL,
  `group` varchar(50) DEFAULT 'user'
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;

CREATE TABLE IF NOT EXISTS `items` (
  `name` varchar(50) NOT NULL,
  `label` varchar(50) NOT NULL,
  `weight` int(11) NOT NULL DEFAULT 1,
  PRIMARY KEY (`name`)
);

INSERT INTO `items` (`name`, `label`, `weight`) VALUES
  ('bread', 'Bread', 1),
  ('water', 'Water', 1);

ALTER TABLE `users`
  ADD PRIMARY KEY (`id`),
  ADD UNIQUE KEY `identifier` (`identifier`),
  ADD KEY `group` (`group`);
ALTER TABLE `users`
  MODIFY `id` int(11) NOT NULL AUTO_INCREMENT, AUTO_INCREMENT=3;
ALTER TABLE `owned_vehicles` ADD COLUMN `stored` tinyint(1) NOT NULL DEFAULT 0;
CREATE INDEX idx_label ON items (label);
COMMIT;
"#;
        let dump = prepare_mysql_dump(script);
        assert_eq!(
            dump.statements,
            vec![
                "CREATE TABLE IF NOT EXISTS `users` ( `id` int ( 11 ) NOT NULL AUTO_INCREMENT , `identifier` varchar ( 60 ) NOT NULL , `accounts` longtext DEFAULT NULL , `group` varchar ( 50 ) DEFAULT 'user' , PRIMARY KEY ( `id` ) , UNIQUE KEY `identifier` ( `identifier` ) )",
                "CREATE TABLE IF NOT EXISTS `items` ( `name` varchar ( 50 ) NOT NULL , `label` varchar ( 50 ) NOT NULL , `weight` int ( 11 ) NOT NULL DEFAULT 1 , PRIMARY KEY ( `name` ) )",
                "INSERT IGNORE INTO `items` ( `name` , `label` , `weight` ) VALUES ( 'bread' , 'Bread' , 1 ) , ( 'water' , 'Water' , 1 )",
                "ALTER TABLE `owned_vehicles` ADD COLUMN `stored` tinyint ( 1 ) NOT NULL DEFAULT 0",
            ]
        );
        assert!(
            dump.notes.iter().any(|n| n.contains("kept existing data")),
            "{:?}",
            dump.notes
        );
        assert!(
            dump.notes.iter().any(|n| n.contains("session statement")),
            "{:?}",
            dump.notes
        );
        assert!(
            dump.notes.iter().any(|n| n.contains("index-only")),
            "{:?}",
            dump.notes
        );
        for stmt in &dump.statements {
            tr(stmt, MySqlParams::None);
        }
        let users = translate_mysql(&dump.statements[0], &MySqlParams::None).unwrap();
        assert!(users.sql.contains("id INTEGER NOT NULL"), "{}", users.sql);
    }

    #[test]
    fn long_inserts_in_a_dump_are_cut_to_fit() {
        let rows: Vec<String> = (0..400)
            .map(|i| format!("('item_{i}', 'A rather long label for item number {i}', {i})"))
            .collect();
        let script = format!(
            "INSERT INTO items (name, label, weight) VALUES {};",
            rows.join(", ")
        );
        let dump = prepare_mysql_dump(&script);
        assert!(dump.statements.len() > 1, "{}", dump.statements.len());
        let mut total = 0;
        for stmt in &dump.statements {
            let out = tr(stmt, MySqlParams::None);
            assert!(out.sql.len() <= crate::db::MAX_DB_SQL_LEN);
            total += out.sql.matches("'item_").count();
        }
        assert_eq!(total, 400);
        assert!(dump.notes.is_empty(), "{:?}", dump.notes);
    }
    #[test]
    fn output_never_reaches_tables_outside_the_shared_namespace() {
        // Whatever the input names, every table lands in res_mysql__*, and the resource rules
        // still apply on top (core tables stay out of reach).
        let out = tr(
            "DELETE FROM res_other__secrets WHERE 1 = 1",
            MySqlParams::None,
        );
        assert_eq!(
            out.sql,
            "DELETE FROM res_mysql__res_other__secrets WHERE 1 = 1"
        );
        assert!(
            validate_resource_sql(MYSQL_SHARED_RESOURCE, "SELECT * FROM characters", 0, true)
                .is_err()
        );
    }

    #[test]
    fn modify_and_change_column_become_column_changes() {
        let cc = |sql: &str| {
            translate_mysql_column_change(sql)
                .unwrap_or_else(|| panic!("not a column change: {sql}"))
                .unwrap_or_else(|e| panic!("{sql}: {e}"))
        };
        let c = cc(
            "ALTER TABLE `users` MODIFY COLUMN `money` BIGINT(20) UNSIGNED NOT NULL DEFAULT 0 AFTER `id`",
        );
        assert_eq!(c.table, "res_mysql__users");
        assert_eq!((c.column.as_str(), c.new_name.as_str()), ("money", "money"));
        assert_eq!(c.column_type, "BIGINT ( 20 )");
        assert_eq!(c.constraints, "NOT NULL DEFAULT 0");
        let c =
            cc("ALTER TABLE db.users CHANGE `group` `grade` varchar(50) NOT NULL DEFAULT 'user'");
        assert_eq!(c.table, "res_mysql__users");
        assert_eq!(
            (c.column.as_str(), c.new_name.as_str()),
            ("group_amkw", "grade")
        );
        assert_eq!(c.column_type, "varchar ( 50 )");
        assert_eq!(c.constraints, "NOT NULL DEFAULT 'user'");
        let c = cc("ALTER TABLE users MODIFY id int(11) NOT NULL AUTO_INCREMENT FIRST");
        assert_eq!(
            (c.column_type.as_str(), c.constraints.as_str()),
            ("INTEGER", "NOT NULL")
        );
        let c = cc("ALTER TABLE users MODIFY status ENUM('a','b') COLLATE utf8mb4_bin");
        assert_eq!(
            (c.column_type.as_str(), c.constraints.as_str()),
            ("TEXT", "")
        );
        let c = cc("ALTER TABLE users MODIFY price DECIMAL(10,2) NULL");
        assert_eq!(
            (c.column_type.as_str(), c.constraints.as_str()),
            ("DECIMAL ( 10 , 2 )", "NULL")
        );

        for (sql, needle) in [
            ("ALTER TABLE users MODIFY a INT, MODIFY b INT", "one column"),
            ("ALTER TABLE users MODIFY a", "name and type"),
            ("ALTER TABLE users MODIFY a INT DEFAULT ?", "no parameters"),
            ("ALTER TABLE users CHANGE a", "name and type"),
        ] {
            let err = translate_mysql_column_change(sql)
                .expect(sql)
                .expect_err(sql);
            assert!(err.contains(needle), "{sql}: {err}");
        }
        for sql in [
            "ALTER TABLE users ADD x INT",
            "ALTER TABLE users DROP COLUMN x",
            "SELECT modify FROM t",
        ] {
            assert!(translate_mysql_column_change(sql).is_none(), "{sql}");
        }
        // Inside a transaction (translate_mysql) the change is refused with a reason.
        let err =
            translate_mysql("ALTER TABLE users MODIFY x INT", &MySqlParams::None).unwrap_err();
        assert!(err.contains("not inside a transaction"), "{err}");
        let err = translate_mysql(
            "ALTER TABLE users ALTER COLUMN x SET DEFAULT 1",
            &MySqlParams::None,
        )
        .unwrap_err();
        assert!(err.contains("use MODIFY"), "{err}");
    }

    /// Runs a column change against a fake database that records the statements.
    fn plan(create: &str, indexes: &[&str], sql: &str) -> Result<Vec<String>, String> {
        use crate::db::{TableSchema, run_column_change};
        let change = translate_mysql_column_change(sql).expect("column change")?;
        let mut schema = TableSchema {
            create_sql: tr(create, MySqlParams::None).sql,
            index_sqls: indexes.iter().map(|s| (*s).to_owned()).collect(),
        };
        let ran = std::cell::RefCell::new(Vec::new());
        let renamed = std::cell::RefCell::new(None::<(String, String)>);
        run_column_change(
            MYSQL_SHARED_RESOURCE,
            &change,
            &mut |table| {
                if table != "res_mysql__users" {
                    return Ok(None);
                }
                if let Some((from, to)) = renamed.borrow().as_ref() {
                    schema.create_sql = schema
                        .create_sql
                        .replace(&format!(" {from} "), &format!(" {to} "));
                }
                Ok(Some(schema.clone()))
            },
            &mut |sql| {
                let words: Vec<&str> = sql.split_whitespace().collect();
                if words.get(3) == Some(&"RENAME") && words.get(4) == Some(&"COLUMN") {
                    *renamed.borrow_mut() = Some((words[5].to_owned(), words[7].to_owned()));
                }
                ran.borrow_mut().push(sql.to_owned());
                Ok(())
            },
        )?;
        Ok(ran.into_inner())
    }

    #[test]
    fn column_change_rebuilds_the_table_and_keeps_its_keys() {
        let users = "CREATE TABLE users (id int(11) NOT NULL AUTO_INCREMENT, identifier varchar(60) NOT NULL, money int(11) DEFAULT 0, note varchar(10), PRIMARY KEY (id), UNIQUE KEY identifier (identifier))";
        let idx = "CREATE INDEX res_mysql__idx_money ON res_mysql__users ( money )";
        let steps = plan(
            users,
            &[idx],
            "ALTER TABLE users MODIFY money BIGINT NOT NULL DEFAULT 5",
        )
        .unwrap();
        assert_eq!(
            steps,
            [
                "CREATE TABLE res_mysql__users_amrebuild (id INTEGER NOT NULL, identifier varchar ( 60 ) NOT NULL, money BIGINT NOT NULL DEFAULT 5, note varchar ( 10 ), PRIMARY KEY ( id ), UNIQUE ( identifier ))",
                "INSERT INTO res_mysql__users_amrebuild (id, identifier, money, note) SELECT id, identifier, money, note FROM res_mysql__users",
                "DROP TABLE res_mysql__users",
                "ALTER TABLE res_mysql__users_amrebuild RENAME TO res_mysql__users",
                idx,
            ]
        );
        // CHANGE renames first (SQLite updates indexes and keys), then rebuilds.
        let steps = plan(
            users,
            &[],
            "ALTER TABLE users CHANGE note memo TEXT NOT NULL DEFAULT ''",
        )
        .unwrap();
        assert_eq!(
            steps[0],
            "ALTER TABLE res_mysql__users RENAME COLUMN note TO memo"
        );
        assert!(
            steps[1].contains(", memo TEXT NOT NULL DEFAULT '',"),
            "{}",
            steps[1]
        );
        assert!(
            steps[2].contains("SELECT id, identifier, money, memo FROM"),
            "{}",
            steps[2]
        );
        // The table-level primary key stays the only one, and the id stays SQLite's row number.
        let steps = plan(
            users,
            &[],
            "ALTER TABLE users MODIFY id INT(11) NOT NULL AUTO_INCREMENT PRIMARY KEY",
        )
        .unwrap();
        assert!(
            steps[0].contains("(id INTEGER NOT NULL, identifier"),
            "{}",
            steps[0]
        );
        // An inline key stays when the new definition leaves it out.
        let inline = "CREATE TABLE users (id INTEGER PRIMARY KEY, code varchar(5) UNIQUE)";
        let steps = plan(inline, &[], "ALTER TABLE users MODIFY id INT(11) NOT NULL").unwrap();
        assert!(
            steps[0].contains("(id INTEGER NOT NULL PRIMARY KEY, code"),
            "{}",
            steps[0]
        );
        let steps = plan(inline, &[], "ALTER TABLE users MODIFY code varchar(10)").unwrap();
        assert!(
            steps[0].contains("code varchar ( 10 ) UNIQUE)"),
            "{}",
            steps[0]
        );

        for (sql, needle) in [
            ("ALTER TABLE users MODIFY nope INT", "no column 'nope'"),
            ("ALTER TABLE others MODIFY money INT", "does not exist"),
            (
                "ALTER TABLE users CHANGE note money INT",
                "already has a column 'money'",
            ),
        ] {
            let err = plan(users, &[], sql).expect_err(sql);
            assert!(err.contains(needle), "{sql}: {err}");
        }
        // Outside the namespace nothing runs.
        let change = ColumnChange {
            table: "characters".to_owned(),
            column: "money".to_owned(),
            new_name: "money".to_owned(),
            column_type: "INT".to_owned(),
            constraints: String::new(),
        };
        let mut ran = 0;
        let err = crate::db::run_column_change(
            MYSQL_SHARED_RESOURCE,
            &change,
            &mut |_| Ok(None),
            &mut |_| {
                ran += 1;
                Ok(())
            },
        )
        .unwrap_err();
        assert!(err.contains("outside resource namespace"), "{err}");
        assert_eq!(ran, 0);
    }

    #[test]
    fn column_change_preserves_multichar_operators_and_qualified_alter_drop_rename() {
        // P1-3: CHECK constraints containing >=, <=, !=, <>, ||, == must not split into `> =`, etc.
        let tbl = "CREATE TABLE users (id INT PRIMARY KEY, bal INT, code VARCHAR(16))";
        let steps = plan(
            tbl,
            &[],
            "ALTER TABLE users MODIFY bal INT NOT NULL DEFAULT 0 CHECK (bal >= 0 AND bal <= 100 AND code != 'x' AND code <> 'y' AND (code || 'z') == 'az')",
        )
        .unwrap();
        let create_sql = &steps[0];
        for op in [">=", "<=", "!=", "<>", "||", "=="] {
            assert!(
                create_sql.contains(op),
                "expected intact operator {op:?} in {create_sql}"
            );
        }
        for broken in ["> =", "< =", "! =", "< >", "| |", "= ="] {
            assert!(
                !create_sql.contains(broken),
                "found broken operator {broken:?} in {create_sql}"
            );
        }

        // P2-6: Qualified `ALTER TABLE db.t DROP COLUMN` and `RENAME` statements translate cleanly.
        assert_eq!(
            tr("ALTER TABLE main.qc_chk DROP COLUMN bal", MySqlParams::None).sql,
            "ALTER TABLE res_mysql__qc_chk DROP COLUMN bal"
        );
        assert_eq!(
            tr(
                "ALTER TABLE main.qc_chk RENAME COLUMN bal TO balance",
                MySqlParams::None
            )
            .sql,
            "ALTER TABLE res_mysql__qc_chk RENAME COLUMN bal TO balance"
        );
        assert_eq!(
            tr(
                "ALTER TABLE main.qc_chk RENAME AS main.qc_chk_v2",
                MySqlParams::None
            )
            .sql,
            "ALTER TABLE res_mysql__qc_chk RENAME TO res_mysql__qc_chk_v2"
        );
        assert_eq!(
            tr(
                "ALTER TABLE main.qc_chk RENAME TO qc_chk_v3",
                MySqlParams::None
            )
            .sql,
            "ALTER TABLE res_mysql__qc_chk RENAME TO res_mysql__qc_chk_v3"
        );
    }
}
