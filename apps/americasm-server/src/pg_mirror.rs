//! PostgreSQL, MySQL or MariaDB backend for the server's core tables.
//!
//! The docs below say PostgreSQL; MySQL and MariaDB (`mysql://`, `mariadb://`) work the same way
//! through [`crate::remote_db`]. When `database_url` is a `postgres://` URL, PostgreSQL is the
//! store of record for the core
//! server data: characters, economy accounts, bans, whitelist, persisted world vehicles and
//! props, and ACE principals/rules. The local SQLite file stays as the server's fast working
//! copy. Script data has its own mirror ([`crate::pg_script_mirror`]). For the core tables:
//!
//! - **Startup**: the PostgreSQL tables are created if missing (`americasm_<table>`, columns
//!   mirrored from the SQLite schema, new columns added automatically). If the database was
//!   already used by AmericasM, its rows replace the local copy; if it is new, the local data is
//!   uploaded once (so moving an existing server to PostgreSQL keeps every character and ban).
//!   If PostgreSQL cannot be reached at startup the server refuses to start rather than run on
//!   stale data.
//! - **Running**: every committed SQLite write batch marks the rows/tables it touched; a
//!   background thread pushes them to PostgreSQL in one transaction. The game loop never waits
//!   on PostgreSQL. If PostgreSQL goes away, changes are kept and pushed when it is back
//!   (retries with backoff, logged once per outage).
//! - **Shutdown**: pending changes are pushed before exit (bounded wait).
//! - **Unsynchronised changes**: every committed SQLite write batch also raises a local change
//!   counter (`server_meta.pg_local_seq`, in the same SQLite transaction), and every push records
//!   in PostgreSQL which local database it came from and up to which counter value. If the
//!   server stopped (or crashed) before PostgreSQL had everything, the next start sees a local
//!   counter ahead of PostgreSQL's record for this same database and uploads the local copy
//!   instead of pulling older rows over it. The counter also runs while `database_url` is
//!   switched off, once the local database has been used with PostgreSQL.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rusqlite::Connection;
use rusqlite::types::{Value as SqlValue, ValueRef};

use crate::remote_db::{DbError, Dialect, RemoteConfig, RemoteConn};

/// Core tables mirrored to PostgreSQL (SQLite name; PostgreSQL name is prefixed).
pub const MIRRORED_TABLES: &[&str] = &[
    "characters",
    "economy_accounts",
    "bans",
    "whitelist",
    "world_vehicles",
    "world_props",
    "ace_principals",
    "ace_rules",
];

/// Prefix of the PostgreSQL table names.
pub const PG_TABLE_PREFIX: &str = "americasm_";

pub(crate) const META_TABLE: &str = "americasm_meta";

/// `server_meta` key: this local database's identity, recorded in PostgreSQL with each push.
const INSTANCE_KEY: &str = "pg_instance_id";
/// `server_meta` key: number of committed local write batches (PostgreSQL in use).
const LOCAL_SEQ_KEY: &str = "pg_local_seq";
const SHUTDOWN_DRAIN: Duration = Duration::from_secs(10);
const MAX_BACKOFF: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ColKind {
    Int,
    Real,
    Text,
}

#[derive(Clone, Debug)]
struct Column {
    name: String,
    kind: ColKind,
    not_null: bool,
    default_sql: Option<String>,
}

#[derive(Clone, Debug)]
struct TableInfo {
    name: &'static str,
    cols: Vec<Column>,
    pk: Vec<String>,
}

impl TableInfo {
    fn pg_name(&self) -> String {
        format!("{PG_TABLE_PREFIX}{}", self.name)
    }
    fn col_list(&self) -> String {
        self.cols
            .iter()
            .map(|c| qi(&c.name))
            .collect::<Vec<_>>()
            .join(", ")
    }
    fn upsert_sql(&self, dialect: Dialect) -> String {
        let placeholders: Vec<String> = (1..=self.cols.len()).map(|i| format!("${i}")).collect();
        let updates: Vec<String> = self
            .cols
            .iter()
            .filter(|c| !self.pk.contains(&c.name))
            .map(|c| qi(&c.name))
            .collect();
        let keys: Vec<String> = self.pk.iter().map(|c| qi(c)).collect();
        format!(
            "INSERT INTO {} ({}) VALUES ({}){}",
            qi(&self.pg_name()),
            self.col_list(),
            placeholders.join(", "),
            dialect.upsert_tail(&keys, &updates)
        )
    }
}

/// Quotes an identifier (names come from the fixed table list and SQLite's own schema).
pub(crate) fn qi(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn table_info(conn: &Connection, name: &'static str) -> Result<TableInfo, String> {
    let mut stmt = conn
        .prepare(&format!("PRAGMA table_info({})", qi(name)))
        .map_err(|e| format!("read schema of {name}: {e}"))?;
    let mut cols = Vec::new();
    let mut pk: Vec<(i64, String)> = Vec::new();
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, i64>(5)?,
            ))
        })
        .map_err(|e| format!("read schema of {name}: {e}"))?;
    for row in rows {
        let (col, ty, notnull, dflt, pk_idx) = row.map_err(|e| e.to_string())?;
        let up = ty.to_ascii_uppercase();
        let kind = if up.contains("INT") {
            ColKind::Int
        } else if up.contains("REAL") || up.contains("FLOA") || up.contains("DOUB") {
            ColKind::Real
        } else {
            ColKind::Text
        };
        if pk_idx > 0 {
            pk.push((pk_idx, col.clone()));
        }
        cols.push(Column {
            name: col,
            kind,
            not_null: notnull != 0,
            default_sql: dflt.filter(|d| is_simple_default(d)),
        });
    }
    if cols.is_empty() {
        return Err(format!("table {name} does not exist in the local database"));
    }
    pk.sort();
    let pk: Vec<String> = pk.into_iter().map(|(_, c)| c).collect();
    if pk.is_empty() {
        return Err(format!("table {name} has no primary key"));
    }
    Ok(TableInfo { name, cols, pk })
}

/// Only literal numbers and quoted strings are copied as PostgreSQL defaults.
fn is_simple_default(d: &str) -> bool {
    let d = d.trim();
    if d.parse::<f64>().is_ok() {
        return true;
    }
    d.len() >= 2
        && d.starts_with('\'')
        && d.ends_with('\'')
        && !d[1..d.len() - 1].replace("''", "").contains('\'')
}

fn load_infos(conn: &Connection) -> Result<Vec<TableInfo>, String> {
    MIRRORED_TABLES
        .iter()
        .map(|t| table_info(conn, t))
        .collect()
}

fn pg_type(kind: ColKind, dialect: Dialect, is_key: bool) -> &'static str {
    match kind {
        ColKind::Int => "BIGINT",
        ColKind::Real => dialect.double(),
        ColKind::Text if is_key => dialect.key_text(),
        ColKind::Text => dialect.text(),
    }
}

/// The meta table: `key`/`value` text pairs (`"key"` is quoted: MySQL reserves the word).
pub(crate) fn meta_table_ddl(dialect: Dialect) -> String {
    format!(
        "CREATE TABLE IF NOT EXISTS {META_TABLE} (\"key\" {} PRIMARY KEY, value {} NOT NULL){}",
        dialect.key_text(),
        dialect.text(),
        dialect.table_options()
    )
}

/// `DEFAULT ...` for `c`, or nothing.
fn default_sql(c: &Column, dialect: Dialect) -> String {
    c.default_sql
        .as_deref()
        .map(|def| dialect.default_clause(def, c.kind == ColKind::Text))
        .unwrap_or_default()
}

fn ensure_pg_schema(pg: &mut RemoteConn, infos: &[TableInfo]) -> Result<(), DbError> {
    let dialect = pg.dialect();
    let mut ddl = vec![meta_table_ddl(dialect)];
    for t in infos {
        let mut defs: Vec<String> = t
            .cols
            .iter()
            .map(|c| {
                let mut d = format!(
                    "{} {}",
                    qi(&c.name),
                    pg_type(c.kind, dialect, t.pk.contains(&c.name))
                );
                if c.not_null {
                    d.push_str(" NOT NULL");
                }
                d.push_str(&default_sql(c, dialect));
                d
            })
            .collect();
        defs.push(format!(
            "PRIMARY KEY ({})",
            t.pk.iter().map(|c| qi(c)).collect::<Vec<_>>().join(", ")
        ));
        ddl.push(format!(
            "CREATE TABLE IF NOT EXISTS {} ({}){}",
            qi(&t.pg_name()),
            defs.join(", "),
            dialect.table_options()
        ));
    }
    for stmt in &ddl {
        pg.batch(stmt)?;
    }
    for t in infos {
        // Columns added by later SQLite migrations: NOT NULL only when a default fills old rows.
        // (MySQL has no `ADD COLUMN IF NOT EXISTS`, so the existing columns are looked up.)
        let existing = match dialect {
            Dialect::Postgres => None,
            _ => Some(pg.columns(&t.pg_name())?),
        };
        for c in &t.cols {
            if existing
                .as_ref()
                .is_some_and(|have| have.contains(&c.name.to_ascii_lowercase()))
            {
                continue;
            }
            let mut d = format!(
                "ALTER TABLE {} ADD COLUMN {}{} {}",
                qi(&t.pg_name()),
                if existing.is_none() {
                    "IF NOT EXISTS "
                } else {
                    ""
                },
                qi(&c.name),
                pg_type(c.kind, dialect, false)
            );
            if c.default_sql.is_some() {
                d.push_str(&default_sql(c, dialect));
                if c.not_null {
                    d.push_str(" NOT NULL");
                }
            }
            pg.batch(&d)?;
        }
    }
    Ok(())
}

/// `v` as text for the database. MySQL and MariaDB can't store NaN or infinity: there NaN
/// becomes 0 and infinity the largest finite value.
fn sqlite_value_text(v: ValueRef<'_>, dialect: Dialect) -> Result<Option<String>, String> {
    Ok(match v {
        ValueRef::Null => None,
        ValueRef::Integer(i) => Some(i.to_string()),
        ValueRef::Real(f) => Some(if f.is_finite() {
            format!("{f:?}")
        } else if dialect != Dialect::Postgres {
            let clamped = if f.is_nan() {
                0.0
            } else {
                f.clamp(f64::MIN, f64::MAX)
            };
            format!("{clamped:?}")
        } else if f.is_nan() {
            "NaN".to_owned()
        } else if f > 0.0 {
            "Infinity".to_owned()
        } else {
            "-Infinity".to_owned()
        }),
        ValueRef::Text(t) => Some(String::from_utf8_lossy(t).into_owned()),
        ValueRef::Blob(_) => return Err("BLOB values are not mirrored".to_owned()),
    })
}

fn read_sqlite_rows(
    conn: &Connection,
    t: &TableInfo,
    where_pk: Option<&str>,
    dialect: Dialect,
) -> Result<Vec<Vec<Option<String>>>, String> {
    let mut sql = format!("SELECT {} FROM {}", t.col_list(), qi(t.name));
    if where_pk.is_some() {
        sql.push_str(&format!(" WHERE {} = ?1", qi(&t.pk[0])));
    }
    let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
    let n = t.cols.len();
    let map = |r: &rusqlite::Row<'_>| -> rusqlite::Result<Vec<Option<String>>> {
        let mut out = Vec::with_capacity(n);
        for i in 0..n {
            out.push(sqlite_value_text(r.get_ref(i)?, dialect).map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(i, rusqlite::types::Type::Blob, e.into())
            })?);
        }
        Ok(out)
    };
    let rows = match where_pk {
        Some(k) => stmt.query_map([k], map),
        None => stmt.query_map([], map),
    }
    .map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())
}

fn push_rows(
    pg: &mut RemoteConn,
    t: &TableInfo,
    rows: &[Vec<Option<String>>],
) -> Result<(), DbError> {
    if rows.is_empty() {
        return Ok(());
    }
    let sql = t.upsert_sql(pg.dialect());
    for chunk in rows.chunks(500) {
        let sets: Vec<Vec<Option<&str>>> = chunk
            .iter()
            .map(|r| r.iter().map(|v| v.as_deref()).collect())
            .collect();
        pg.pipeline(&sql, &sets)?;
    }
    Ok(())
}

fn replace_pg_table(
    pg: &mut RemoteConn,
    t: &TableInfo,
    sqlite: &Connection,
) -> Result<usize, DbError> {
    let rows = read_sqlite_rows(sqlite, t, None, pg.dialect())
        .map_err(|e| DbError::local(format!("read local {}: {e}", t.name)))?;
    pg.batch(&format!("DELETE FROM {}", qi(&t.pg_name())))?;
    push_rows(pg, t, &rows)?;
    Ok(rows.len())
}

fn pull_pg_table(pg: &mut RemoteConn, t: &TableInfo, sqlite: &Connection) -> Result<usize, String> {
    let rows = pg
        .query(
            &format!(
                "SELECT {} FROM {} ORDER BY {}",
                t.col_list(),
                qi(&t.pg_name()),
                t.pk.iter().map(|c| qi(c)).collect::<Vec<_>>().join(", ")
            ),
            &[],
        )
        .map_err(|e| format!("read {} {}: {e}", pg.dialect().name(), t.pg_name()))?;
    sqlite
        .execute(&format!("DELETE FROM {}", qi(t.name)), [])
        .map_err(|e| format!("clear local {}: {e}", t.name))?;
    let placeholders: Vec<String> = (1..=t.cols.len()).map(|i| format!("?{i}")).collect();
    let mut stmt = sqlite
        .prepare(&format!(
            "INSERT INTO {} ({}) VALUES ({})",
            qi(t.name),
            t.col_list(),
            placeholders.join(", ")
        ))
        .map_err(|e| e.to_string())?;
    for row in &rows {
        let mut vals = Vec::with_capacity(row.len());
        for (c, v) in t.cols.iter().zip(row) {
            vals.push(match (v, c.kind) {
                (None, _) => SqlValue::Null,
                (Some(s), ColKind::Int) => SqlValue::Integer(
                    s.parse()
                        .map_err(|_| format!("bad integer {s:?} in {}.{}", t.name, c.name))?,
                ),
                (Some(s), ColKind::Real) => SqlValue::Real(
                    s.parse()
                        .map_err(|_| format!("bad number {s:?} in {}.{}", t.name, c.name))?,
                ),
                (Some(s), ColKind::Text) => SqlValue::Text(s.clone()),
            });
        }
        stmt.execute(rusqlite::params_from_iter(vals))
            .map_err(|e| format!("write local {}: {e}", t.name))?;
    }
    Ok(rows.len())
}

/// What [`startup_sync`] did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StartupSync {
    /// `true`: PostgreSQL already held AmericasM data and replaced the local copy.
    pub pulled: bool,
    /// `true`: the local copy had changes PostgreSQL never received (the last run stopped
    /// during an outage), so the local copy was uploaded instead of pulled.
    pub pushed_unsynced: bool,
    /// Rows copied (per direction).
    pub rows: usize,
}

/// How [`startup_sync`] reconciles the two copies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StartupAction {
    /// PostgreSQL is new: upload the local copy once.
    Upload,
    /// PostgreSQL is the store of record and has every local change: replace the local copy.
    Pull,
    /// PostgreSQL last synced from this same local database but missed its latest changes:
    /// upload the local copy instead of pulling older rows over it.
    PushUnsynced,
}

/// Picks the startup direction from PostgreSQL's sync record and the local change counter.
pub(crate) fn startup_action(
    seeded: bool,
    pg_synced_instance: Option<&str>,
    pg_synced_seq: Option<i64>,
    local_instance: &str,
    local_seq: i64,
) -> StartupAction {
    if !seeded {
        StartupAction::Upload
    } else if pg_synced_instance == Some(local_instance)
        && pg_synced_seq.is_none_or(|s| s < local_seq)
    {
        StartupAction::PushUnsynced
    } else {
        StartupAction::Pull
    }
}

fn read_meta(conn: &Connection, key: &str) -> Option<String> {
    conn.query_row("SELECT value FROM server_meta WHERE key = ?1", [key], |r| {
        r.get::<_, String>(0)
    })
    .ok()
}

/// The local change counter (`0` when nothing was counted yet).
pub fn read_local_seq(conn: &Connection) -> i64 {
    read_meta(conn, LOCAL_SEQ_KEY)
        .and_then(|v| v.parse().ok())
        .unwrap_or(0)
}

/// Stores the local change counter; called inside the write batch's SQLite transaction.
pub fn write_local_seq(conn: &Connection, seq: i64) -> Result<(), String> {
    conn.execute(
        "INSERT INTO server_meta (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        rusqlite::params![LOCAL_SEQ_KEY, seq.to_string()],
    )
    .map(|_| ())
    .map_err(|e| format!("store PostgreSQL change counter failed: {e}"))
}

/// Whether this local database was ever used with PostgreSQL.
pub(crate) fn was_used(conn: &Connection) -> bool {
    read_meta(conn, INSTANCE_KEY).is_some()
}

/// This local database's identity, created on first use.
pub(crate) fn local_instance_id(conn: &Connection) -> Result<String, String> {
    if let Some(id) = read_meta(conn, INSTANCE_KEY) {
        return Ok(id);
    }
    conn.execute(
        "INSERT OR IGNORE INTO server_meta (key, value) VALUES (?1, lower(hex(randomblob(16))))",
        [INSTANCE_KEY],
    )
    .map_err(|e| format!("create local database identity failed: {e}"))?;
    read_meta(conn, INSTANCE_KEY).ok_or_else(|| "local database identity is missing".to_owned())
}

pub(crate) fn pg_meta(pg: &mut RemoteConn, key: &str) -> Result<Option<String>, DbError> {
    Ok(pg
        .query(
            &format!("SELECT value FROM {META_TABLE} WHERE \"key\" = $1"),
            &[Some(key)],
        )?
        .into_iter()
        .next()
        .and_then(|row| row.into_iter().next().flatten()))
}

/// Records in PostgreSQL that it holds every change of `instance` up to `seq`.
fn set_pg_sync(pg: &mut RemoteConn, instance: &str, seq: i64) -> Result<(), DbError> {
    let sql = meta_upsert_sql(pg.dialect());
    pg.query(&sql, &[Some("synced_instance"), Some(instance)])?;
    pg.query(&sql, &[Some("synced_seq"), Some(&seq.to_string())])?;
    Ok(())
}

/// `INSERT` of a meta `key`/`value` pair (`$1`, `$2`) that replaces an existing value.
pub(crate) fn meta_upsert_sql(dialect: Dialect) -> String {
    format!(
        "INSERT INTO {META_TABLE} (\"key\", value) VALUES ($1, $2){}",
        dialect.upsert_tail(&["\"key\"".to_owned()], &["value".to_owned()])
    )
}

/// Connects, creates/extends the database schema and reconciles the local SQLite copy
/// (see module docs). `sqlite` must have the core tables migrated already.
pub fn startup_sync(sqlite: &mut Connection, cfg: &RemoteConfig) -> Result<StartupSync, String> {
    let infos = load_infos(sqlite)?;
    let instance = local_instance_id(sqlite)?;
    let local_seq = read_local_seq(sqlite);
    let mut pg = RemoteConn::connect(cfg).map_err(|e| e.to_string())?;
    let name = pg.dialect().name();
    ensure_pg_schema(&mut pg, &infos).map_err(|e| format!("create {name} tables: {e}"))?;
    let seeded = pg_meta(&mut pg, "seeded")
        .map_err(|e| e.to_string())?
        .is_some();
    let synced_instance = pg_meta(&mut pg, "synced_instance").map_err(|e| e.to_string())?;
    let synced_seq = pg_meta(&mut pg, "synced_seq")
        .map_err(|e| e.to_string())?
        .and_then(|v| v.parse::<i64>().ok());
    let action = startup_action(
        seeded,
        synced_instance.as_deref(),
        synced_seq,
        &instance,
        local_seq,
    );
    let mut report = StartupSync::default();
    if action == StartupAction::Pull {
        let tx = sqlite
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        for t in &infos {
            report.rows += pull_pg_table(&mut pg, t, &tx)?;
        }
        tx.commit().map_err(|e| e.to_string())?;
        report.pulled = true;
        // From now on PostgreSQL tracks this local database's changes (a failure here only
        // means the next start pulls again, which is safe).
        if let Err(e) = set_pg_sync(&mut pg, &instance, local_seq) {
            tracing::warn!(error = %e, database = name, "could not record the sync state");
        }
    } else {
        if action == StartupAction::PushUnsynced {
            tracing::warn!(
                local_changes = local_seq - synced_seq.unwrap_or(0),
                database = name,
                "the database missed changes from the last run (it stopped during an outage); \
                 uploading the local copy instead of pulling older data over it"
            );
        }
        pg.batch("BEGIN").map_err(|e| e.to_string())?;
        let res = (|| -> Result<usize, DbError> {
            let mut n = 0;
            for t in &infos {
                n += replace_pg_table(&mut pg, t, sqlite)?;
            }
            if action == StartupAction::Upload {
                pg.query(
                    &meta_upsert_sql(pg.dialect()),
                    &[
                        Some("seeded"),
                        Some(&format!("from local SQLite at unix {}", unix_now())),
                    ],
                )?;
            }
            set_pg_sync(&mut pg, &instance, local_seq)?;
            Ok(n)
        })();
        match res {
            Ok(n) => {
                pg.batch("COMMIT").map_err(|e| e.to_string())?;
                report.rows = n;
                report.pushed_unsynced = action == StartupAction::PushUnsynced;
            }
            Err(e) => {
                let _ = pg.batch("ROLLBACK");
                return Err(format!("upload local data to {name}: {e}"));
            }
        }
    }
    Ok(report)
}

/// Pushes every mirrored table to the database (used after a legacy JSON import at startup).
pub fn push_all(sqlite: &Connection, cfg: &RemoteConfig) -> Result<(), String> {
    let infos = load_infos(sqlite)?;
    let mut pg = RemoteConn::connect(cfg).map_err(|e| e.to_string())?;
    pg.batch("BEGIN").map_err(|e| e.to_string())?;
    for t in &infos {
        if let Err(e) = replace_pg_table(&mut pg, t, sqlite) {
            let _ = pg.batch("ROLLBACK");
            return Err(e.to_string());
        }
    }
    pg.batch("COMMIT").map_err(|e| e.to_string())
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// A change to push: a whole table, or one row by its (single-column) primary key.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Dirty {
    Table(&'static str),
    Row(&'static str, String),
}

enum MirrorMsg {
    /// Changes of the committed local write batch number `.1` (see [`read_local_seq`]).
    Dirty(Vec<Dirty>, i64),
    Shutdown(mpsc::SyncSender<Result<(), String>>),
}

/// Handle to the background push thread.
pub struct PgMirror {
    tx: mpsc::Sender<MirrorMsg>,
    join: Option<JoinHandle<()>>,
}

impl PgMirror {
    /// Starts the push thread; it reads the rows to push from its own connection to `db_path`.
    pub fn spawn(db_path: &Path, cfg: RemoteConfig) -> Result<Self, String> {
        let sqlite = Connection::open(db_path)
            .map_err(|e| format!("open {} for the database mirror: {e}", db_path.display()))?;
        let _ = sqlite.busy_timeout(Duration::from_secs(2));
        let infos = load_infos(&sqlite)?;
        let instance = local_instance_id(&sqlite)?;
        let (tx, rx) = mpsc::channel();
        let path: PathBuf = db_path.to_path_buf();
        let join = thread::Builder::new()
            .name("americasm-pg-mirror".to_owned())
            .spawn(move || mirror_loop(sqlite, path, infos, cfg, instance, rx))
            .map_err(|e| format!("spawn database mirror thread: {e}"))?;
        Ok(Self {
            tx,
            join: Some(join),
        })
    }

    /// Queues the changes of committed local write batch `seq` (never blocks).
    pub fn mark(&self, dirty: Vec<Dirty>, seq: i64) {
        if !dirty.is_empty() {
            let _ = self.tx.send(MirrorMsg::Dirty(dirty, seq));
        }
    }

    /// Pushes what is pending (bounded wait) and stops the thread.
    pub fn shutdown(&mut self) -> Result<(), String> {
        let Some(join) = self.join.take() else {
            return Ok(());
        };
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        let res = if self.tx.send(MirrorMsg::Shutdown(reply_tx)).is_ok() {
            reply_rx
                .recv_timeout(SHUTDOWN_DRAIN + Duration::from_secs(5))
                .map_err(|_| "the database mirror did not finish in time".to_owned())
                .and_then(|r| r)
        } else {
            Ok(())
        };
        let _ = join.join();
        res
    }
}

impl Drop for PgMirror {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

fn push_pending(
    pg: &mut RemoteConn,
    sqlite: &Connection,
    infos: &[TableInfo],
    pending: &BTreeSet<Dirty>,
    sync: (&str, i64),
) -> Result<(), DbError> {
    let dialect = pg.dialect();
    let whole: BTreeSet<&str> = pending
        .iter()
        .filter_map(|d| match d {
            Dirty::Table(t) => Some(*t),
            Dirty::Row(..) => None,
        })
        .collect();
    let local_err = |e: String| DbError::local(format!("read local database: {e}"));
    pg.batch("BEGIN")?;
    let res = (|| -> Result<(), DbError> {
        for t in infos {
            if whole.contains(t.name) {
                replace_pg_table(pg, t, sqlite)?;
                continue;
            }
            for d in pending {
                let Dirty::Row(table, key) = d else { continue };
                if *table != t.name {
                    continue;
                }
                let rows = read_sqlite_rows(sqlite, t, Some(key), dialect).map_err(local_err)?;
                if rows.is_empty() {
                    pg.query(
                        &format!(
                            "DELETE FROM {} WHERE {} = $1",
                            qi(&t.pg_name()),
                            qi(&t.pk[0])
                        ),
                        &[Some(key)],
                    )?;
                } else {
                    push_rows(pg, t, &rows)?;
                }
            }
        }
        // Same transaction: the database holds every local batch up to `sync.1`.
        set_pg_sync(pg, sync.0, sync.1)
    })();
    match res {
        Ok(()) => pg.batch("COMMIT"),
        Err(e) => {
            let _ = pg.batch("ROLLBACK");
            Err(e)
        }
    }
}

fn mirror_loop(
    sqlite: Connection,
    db_path: PathBuf,
    infos: Vec<TableInfo>,
    cfg: RemoteConfig,
    instance: String,
    rx: mpsc::Receiver<MirrorMsg>,
) {
    let product = cfg.product();
    let mut pending: BTreeSet<Dirty> = BTreeSet::new();
    // Newest local write batch whose changes are in `pending`.
    let mut pending_seq: i64 = 0;
    let mut pg: Option<RemoteConn> = None;
    let mut backoff = Duration::from_secs(1);
    let mut next_try = Instant::now();
    let mut outage_logged = false;
    let mut shutdown_reply: Option<mpsc::SyncSender<Result<(), String>>> = None;
    let mut shutdown_deadline = None;
    loop {
        let wait = if pending.is_empty() {
            Duration::from_secs(3600)
        } else {
            next_try
                .saturating_duration_since(Instant::now())
                .max(Duration::from_millis(50))
        };
        if shutdown_reply.is_none() {
            match rx.recv_timeout(wait) {
                Ok(MirrorMsg::Dirty(d, seq)) => {
                    pending.extend(d);
                    pending_seq = pending_seq.max(seq);
                }
                Ok(MirrorMsg::Shutdown(r)) => {
                    shutdown_reply = Some(r);
                    shutdown_deadline = Some(Instant::now() + SHUTDOWN_DRAIN);
                    next_try = Instant::now();
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
            // Coalesce everything queued right now into one push.
            while let Ok(msg) = rx.try_recv() {
                match msg {
                    MirrorMsg::Dirty(d, seq) => {
                        pending.extend(d);
                        pending_seq = pending_seq.max(seq);
                    }
                    MirrorMsg::Shutdown(r) => {
                        shutdown_reply = Some(r);
                        shutdown_deadline = Some(Instant::now() + SHUTDOWN_DRAIN);
                        next_try = Instant::now();
                    }
                }
            }
        } else if !pending.is_empty() {
            thread::sleep(
                next_try
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(500)),
            );
        }

        if !pending.is_empty() && Instant::now() >= next_try {
            if pg.as_ref().is_none_or(RemoteConn::is_broken) {
                pg = RemoteConn::connect(&cfg).ok();
            }
            let result = match pg.as_mut() {
                Some(conn) => {
                    push_pending(conn, &sqlite, &infos, &pending, (&instance, pending_seq))
                }
                None => Err(DbError {
                    message: format!("{product} unreachable"),
                    connection: true,
                }),
            };
            match result {
                Ok(()) => {
                    pending.clear();
                    backoff = Duration::from_secs(1);
                    if outage_logged {
                        tracing::info!(
                            database = product,
                            "the database is reachable again; pending changes were saved"
                        );
                        outage_logged = false;
                    }
                }
                Err(e) => {
                    if e.is_connection() {
                        pg = None;
                    }
                    if !outage_logged {
                        tracing::warn!(
                            error = %e,
                            db = %db_path.display(),
                            database = product,
                            "could not save changes to the database; they are kept locally and \
                             retried"
                        );
                        outage_logged = true;
                    }
                    next_try = Instant::now() + backoff;
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                }
            }
        }

        if let Some(reply) = shutdown_reply.as_ref() {
            let timed_out = shutdown_deadline.is_some_and(|d| Instant::now() >= d);
            if pending.is_empty() || timed_out {
                let res = if pending.is_empty() {
                    Ok(())
                } else {
                    Err(format!(
                        "{} database change(s) were not saved before shutdown (they are in \
                         the local database, which is uploaded at the next start instead of \
                         pulled)",
                        pending.len()
                    ))
                };
                let _ = reply.send(res);
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simple_defaults_only() {
        assert!(is_simple_default("0"));
        assert!(is_simple_default("1000.0"));
        assert!(is_simple_default("''"));
        assert!(is_simple_default("'abc'"));
        assert!(!is_simple_default("CURRENT_TIMESTAMP"));
        assert!(!is_simple_default("'a'); DROP TABLE x; --'"));
    }

    #[test]
    fn upsert_sql_shape() {
        let t = TableInfo {
            name: "whitelist",
            cols: vec![
                Column {
                    name: "cta_id".into(),
                    kind: ColKind::Text,
                    not_null: true,
                    default_sql: None,
                },
                Column {
                    name: "added_unix_secs".into(),
                    kind: ColKind::Int,
                    not_null: true,
                    default_sql: None,
                },
            ],
            pk: vec!["cta_id".into()],
        };
        assert_eq!(
            t.upsert_sql(Dialect::Postgres),
            "INSERT INTO \"americasm_whitelist\" (\"cta_id\", \"added_unix_secs\") VALUES ($1, $2) \
             ON CONFLICT (\"cta_id\") DO UPDATE SET \"added_unix_secs\" = EXCLUDED.\"added_unix_secs\""
        );
        assert_eq!(
            t.upsert_sql(Dialect::MariaDb),
            "INSERT INTO \"americasm_whitelist\" (\"cta_id\", \"added_unix_secs\") VALUES ($1, $2) \
             ON DUPLICATE KEY UPDATE \"added_unix_secs\" = VALUES(\"added_unix_secs\")"
        );
    }

    #[test]
    fn mysql_gets_finite_numbers_and_postgres_keeps_nan() {
        let text = |f: f64, d| sqlite_value_text(ValueRef::Real(f), d).unwrap().unwrap();
        assert_eq!(text(f64::NAN, Dialect::Postgres), "NaN");
        assert_eq!(text(f64::NEG_INFINITY, Dialect::Postgres), "-Infinity");
        assert_eq!(text(f64::NAN, Dialect::MySql), "0.0");
        assert_eq!(
            text(f64::INFINITY, Dialect::MariaDb)
                .parse::<f64>()
                .unwrap(),
            f64::MAX
        );
        assert_eq!(text(1.5, Dialect::MySql), "1.5");
    }

    #[test]
    fn mysql_keys_are_bounded_text() {
        assert_eq!(pg_type(ColKind::Text, Dialect::MySql, true), "VARCHAR(255)");
        assert_eq!(pg_type(ColKind::Text, Dialect::MySql, false), "LONGTEXT");
        assert_eq!(pg_type(ColKind::Text, Dialect::Postgres, true), "TEXT");
        assert!(meta_table_ddl(Dialect::MySql).contains("\"key\" VARCHAR(255) PRIMARY KEY"));
    }
}
