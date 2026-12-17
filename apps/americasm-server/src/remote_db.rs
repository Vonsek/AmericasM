//! The database of record behind the local SQLite copy: PostgreSQL ([`crate::pg_wire`]) or
//! MySQL / MariaDB ([`crate::mysql_wire`]). [`crate::pg_mirror`] and [`crate::pg_script_mirror`]
//! talk to either through [`RemoteConn`] and write SQL that both understand, with the few
//! differences ([`Dialect`]) filled in here.
//!
//! SQL in this crate is written PostgreSQL style: `$1`, `$2`... placeholders in order, identifiers
//! in double quotes. MySQL sessions run with `ANSI_QUOTES`, and [`Dialect::sql`] turns the
//! placeholders into `?`.

use std::borrow::Cow;

use crate::mysql_wire::{MyConfig, MyConn, MyError, SslMode};
use crate::pg_wire::{PgConfig, PgConn, PgError};
use crate::storage_pg::StorageDsn;

/// One result row: column values in text form (`None` = SQL NULL).
pub type Row = Vec<Option<String>>;

/// A database error or a transport failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DbError {
    pub message: String,
    /// The connection failed (reconnect), as opposed to the SQL.
    pub connection: bool,
}

impl std::fmt::Display for DbError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl DbError {
    /// A failure on the local side (reading SQLite), never a connection problem.
    pub fn local(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            connection: false,
        }
    }
    pub fn is_connection(&self) -> bool {
        self.connection
    }
}

impl From<PgError> for DbError {
    fn from(e: PgError) -> Self {
        Self {
            connection: e.is_connection(),
            message: e.to_string(),
        }
    }
}

impl From<MyError> for DbError {
    fn from(e: MyError) -> Self {
        Self {
            connection: e.is_connection(),
            message: e.to_string(),
        }
    }
}

/// Which SQL the database speaks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dialect {
    Postgres,
    MySql,
    MariaDb,
}

impl Dialect {
    /// The product name, for messages.
    pub fn name(self) -> &'static str {
        match self {
            Self::Postgres => "PostgreSQL",
            Self::MySql => "MySQL",
            Self::MariaDb => "MariaDB",
        }
    }

    fn is_mysql(self) -> bool {
        self != Self::Postgres
    }

    /// `sql` with its `$n` placeholders as this database wants them. Placeholders must appear in
    /// order, each once.
    pub fn sql(self, sql: &str) -> Cow<'_, str> {
        if !self.is_mysql() || !sql.contains('$') {
            return Cow::Borrowed(sql);
        }
        let mut out = String::with_capacity(sql.len());
        let mut chars = sql.chars().peekable();
        let mut next = 1u32;
        while let Some(c) = chars.next() {
            if c == '$' && chars.peek().is_some_and(char::is_ascii_digit) {
                let mut n = 0u32;
                while let Some(d) = chars.peek().and_then(|d| d.to_digit(10)) {
                    n = n * 10 + d;
                    chars.next();
                }
                debug_assert_eq!(n, next, "placeholders out of order in {sql}");
                next += 1;
                out.push('?');
            } else {
                out.push(c);
            }
        }
        Cow::Owned(out)
    }

    /// Type of a text column that is (part of) a key: MySQL can't index unbounded `TEXT`.
    pub fn key_text(self) -> &'static str {
        if self.is_mysql() {
            "VARCHAR(255)"
        } else {
            "TEXT"
        }
    }

    pub fn text(self) -> &'static str {
        if self.is_mysql() { "LONGTEXT" } else { "TEXT" }
    }

    /// Type of a column holding JSON text. MySQL's `JSON` type rewrites numbers and reorders
    /// keys, so there it is plain text (`JSON_VALUE` and `JSON_EXTRACT` still read it); MariaDB's
    /// `JSON` keeps the text as written.
    pub fn json(self) -> &'static str {
        match self {
            Self::Postgres => "JSONB",
            Self::MySql => "LONGTEXT",
            Self::MariaDb => "JSON",
        }
    }

    pub fn double(self) -> &'static str {
        if self.is_mysql() {
            "DOUBLE"
        } else {
            "DOUBLE PRECISION"
        }
    }

    /// Ends `CREATE TABLE`: InnoDB (transactions), and a collation that compares text byte by
    /// byte without ignoring trailing spaces, so `cta:AB`, `cta:ab` and `cta:ab ` stay three keys.
    pub fn table_options(self) -> &'static str {
        match self {
            Self::Postgres => "",
            Self::MySql => " ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_bin",
            Self::MariaDb => " ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_nopad_bin",
        }
    }

    /// `DEFAULT <literal>` for a column of `ty` (MySQL wants a text default in parentheses).
    pub fn default_clause(self, literal: &str, is_text: bool) -> String {
        if self == Self::MySql && is_text {
            format!(" DEFAULT ({literal})")
        } else {
            format!(" DEFAULT {literal}")
        }
    }

    /// The end of an `INSERT` that updates `update_cols` when a row with the same `key_cols`
    /// exists (or does nothing when `update_cols` is empty).
    pub fn upsert_tail(self, key_cols: &[String], update_cols: &[String]) -> String {
        if self.is_mysql() {
            let sets: Vec<String> = if update_cols.is_empty() {
                vec![format!("{0} = {0}", key_cols[0])]
            } else {
                update_cols
                    .iter()
                    .map(|c| format!("{c} = VALUES({c})"))
                    .collect()
            };
            format!(" ON DUPLICATE KEY UPDATE {}", sets.join(", "))
        } else if update_cols.is_empty() {
            format!(" ON CONFLICT ({}) DO NOTHING", key_cols.join(", "))
        } else {
            let sets: Vec<String> = update_cols
                .iter()
                .map(|c| format!("{c} = EXCLUDED.{c}"))
                .collect();
            format!(
                " ON CONFLICT ({}) DO UPDATE SET {}",
                key_cols.join(", "),
                sets.join(", ")
            )
        }
    }
}

/// Connection settings for the database of record.
#[derive(Clone, Debug)]
pub enum RemoteConfig {
    Postgres(PgConfig),
    MySql(MyConfig),
}

impl RemoteConfig {
    /// Settings from a `postgres://`, `mysql://` or `mariadb://` URL; `None` for SQLite.
    pub fn from_dsn(dsn: &StorageDsn) -> Result<Option<Self>, String> {
        match dsn {
            StorageDsn::Sqlite { .. } => Ok(None),
            StorageDsn::Postgres { .. } => PgConfig::from_dsn(dsn).map(|c| Some(Self::Postgres(c))),
            StorageDsn::MySql {
                host,
                port,
                database,
                username,
                password,
                ssl_mode,
                ..
            } => Ok(Some(Self::MySql(MyConfig {
                host: host
                    .trim_start_matches('[')
                    .trim_end_matches(']')
                    .to_owned(),
                port: *port,
                database: crate::pg_wire::percent_decode(database)?,
                user: crate::pg_wire::percent_decode(username.as_deref().unwrap_or("root"))?,
                password: password
                    .as_deref()
                    .map(crate::pg_wire::percent_decode)
                    .transpose()?,
                ssl_mode: SslMode::parse(ssl_mode.as_deref())?,
                connect_timeout: std::time::Duration::from_secs(5),
                io_timeout: std::time::Duration::from_secs(15),
            }))),
        }
    }

    /// `host:port`, for messages.
    pub fn target(&self) -> String {
        match self {
            Self::Postgres(c) => format!("{}:{}", c.host, c.port),
            Self::MySql(c) => format!("{}:{}", c.host, c.port),
        }
    }

    /// The product named in the URL (MySQL and MariaDB are told apart once connected).
    pub fn product(&self) -> &'static str {
        match self {
            Self::Postgres(_) => "PostgreSQL",
            Self::MySql(_) => "MySQL/MariaDB",
        }
    }
}

/// One open connection to the database of record.
pub enum RemoteConn {
    Postgres(PgConn),
    MySql(MyConn, Dialect),
}

impl RemoteConn {
    pub fn connect(cfg: &RemoteConfig) -> Result<Self, DbError> {
        Ok(match cfg {
            RemoteConfig::Postgres(c) => Self::Postgres(PgConn::connect(c)?),
            RemoteConfig::MySql(c) => {
                let conn = MyConn::connect(c)?;
                let dialect = if conn.server_version.to_ascii_lowercase().contains("mariadb") {
                    Dialect::MariaDb
                } else {
                    Dialect::MySql
                };
                Self::MySql(conn, dialect)
            }
        })
    }

    pub fn dialect(&self) -> Dialect {
        match self {
            Self::Postgres(_) => Dialect::Postgres,
            Self::MySql(_, d) => *d,
        }
    }

    pub fn is_broken(&self) -> bool {
        match self {
            Self::Postgres(c) => c.is_broken(),
            Self::MySql(c, _) => c.is_broken(),
        }
    }

    /// Runs one or more parameterless statements.
    pub fn batch(&mut self, sql: &str) -> Result<(), DbError> {
        match self {
            Self::Postgres(c) => Ok(c.batch(sql)?),
            Self::MySql(c, _) => Ok(c.batch(sql)?),
        }
    }

    /// Runs one statement (`$n` placeholders) and returns its rows.
    pub fn query(&mut self, sql: &str, params: &[Option<&str>]) -> Result<Vec<Row>, DbError> {
        match self {
            Self::Postgres(c) => Ok(c.query(sql, params)?),
            Self::MySql(c, d) => Ok(c.query(&d.sql(sql), params)?),
        }
    }

    /// Runs one statement once per parameter set.
    pub fn pipeline(
        &mut self,
        sql: &str,
        param_sets: &[Vec<Option<&str>>],
    ) -> Result<Vec<Vec<Row>>, DbError> {
        match self {
            Self::Postgres(c) => Ok(c.pipeline(sql, param_sets)?),
            Self::MySql(c, d) => Ok(c.pipeline(&d.sql(sql), param_sets)?),
        }
    }

    /// The columns `table` has now (lower case), for adding the ones a newer server version needs.
    pub fn columns(&mut self, table: &str) -> Result<Vec<String>, DbError> {
        let sql = match self {
            Self::Postgres(_) => {
                "SELECT column_name FROM information_schema.columns \
                 WHERE table_schema = current_schema() AND table_name = $1"
            }
            Self::MySql(..) => {
                "SELECT column_name FROM information_schema.columns \
                 WHERE table_schema = DATABASE() AND table_name = $1"
            }
        };
        Ok(self
            .query(sql, &[Some(table)])?
            .into_iter()
            .filter_map(|r| r.into_iter().next().flatten())
            .map(|c| c.to_ascii_lowercase())
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placeholders_follow_the_database() {
        let sql = "INSERT INTO t (a, b) VALUES ($1, $2) -- '$x'";
        assert_eq!(Dialect::Postgres.sql(sql), sql);
        assert_eq!(
            Dialect::MariaDb.sql(sql),
            "INSERT INTO t (a, b) VALUES (?, ?) -- '$x'"
        );
        assert_eq!(Dialect::MySql.sql("SELECT 1"), "SELECT 1");
    }

    #[test]
    fn upserts_follow_the_database() {
        let k = vec!["\"key\"".to_owned()];
        let v = vec!["\"value\"".to_owned()];
        assert_eq!(
            Dialect::Postgres.upsert_tail(&k, &v),
            " ON CONFLICT (\"key\") DO UPDATE SET \"value\" = EXCLUDED.\"value\""
        );
        assert_eq!(
            Dialect::MySql.upsert_tail(&k, &v),
            " ON DUPLICATE KEY UPDATE \"value\" = VALUES(\"value\")"
        );
        assert_eq!(
            Dialect::MariaDb.upsert_tail(&k, &[]),
            " ON DUPLICATE KEY UPDATE \"key\" = \"key\""
        );
        assert_eq!(
            Dialect::Postgres.upsert_tail(&k, &[]),
            " ON CONFLICT (\"key\") DO NOTHING"
        );
    }

    #[test]
    fn text_defaults_follow_the_database() {
        assert_eq!(Dialect::MySql.default_clause("'x'", true), " DEFAULT ('x')");
        assert_eq!(Dialect::MySql.default_clause("0", false), " DEFAULT 0");
        assert_eq!(Dialect::MariaDb.default_clause("'x'", true), " DEFAULT 'x'");
    }
}
