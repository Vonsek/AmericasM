//! Script data in PostgreSQL: the tables resources create (`res_*`, including the shared MySQL
//! compatibility tables) and their key-value storage.
//!
//! Like the core tables (see [`crate::pg_mirror`]), scripts read and write the local SQLite file
//! and a background thread brings PostgreSQL up to date. Scripts choose their own columns and
//! SQLite lets any column hold any type, so these tables are not copied column by column:
//!
//! - `americasm_script_tables`: one row per table, with the SQL that creates it and its indexes.
//! - `americasm_script_rows`: one row per table row, as a JSON object of its columns.
//!
//! The thread compares every script table with what it last sent and sends the difference. The
//! local file is small (`LUA_SQLITE_MAX_PAGE_COUNT`), and comparing needs no knowledge of what a
//! statement touched (cascades, `REPLACE`, `ALTER TABLE`, `DROP TABLE`).
//!
//! Each script write raises a counter in its own SQLite transaction, and each push records the
//! counter it includes. A start that finds the local counter ahead uploads instead of pulling.
//!
//! One server owns the script data in a database. A server that has script data of its own never
//! replaces it with another server's: it keeps its data local and says so.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use americasm_script_cs::json::J;
use rusqlite::types::{Value, ValueRef};
use rusqlite::{Connection, OptionalExtension, params_from_iter};

use crate::pg_mirror::{META_TABLE, local_instance_id, meta_upsert_sql, pg_meta, qi};
use crate::remote_db::{DbError, Dialect, RemoteConfig, RemoteConn};

const KVP_TABLE: &str = "resource_kvp";
/// `server_meta` key: number of script writes. Present once PostgreSQL has been used, and counted
/// from then on, so changes made while `database_url` is unset are not pulled over later.
const SEQ_KEY: &str = "pg_script_seq";
const PG_OWNER: &str = "script_owner";
const PG_SEQ: &str = "script_seq";
/// Shortest time between two pushes.
const PUSH_INTERVAL: Duration = Duration::from_secs(5);
const MAX_BACKOFF: Duration = Duration::from_secs(30);
const SHUTDOWN_DRAIN: Duration = Duration::from_secs(10);
const ROWS_PER_BATCH: usize = 500;

/// The two script data tables (`"schema"` is quoted: MySQL reserves the word).
fn schema_sql(d: Dialect) -> [String; 2] {
    let (key, json, opts) = (d.key_text(), d.json(), d.table_options());
    [
        format!(
            "CREATE TABLE IF NOT EXISTS americasm_script_tables (name {key} PRIMARY KEY, \
             \"schema\" {json} NOT NULL, autoincrement BIGINT){opts}"
        ),
        format!(
            "CREATE TABLE IF NOT EXISTS americasm_script_rows (table_name {key} NOT NULL, \
             id BIGINT NOT NULL, data {json} NOT NULL, PRIMARY KEY (table_name, id)){opts}"
        ),
    ]
}

/// One script table as PostgreSQL has it.
#[derive(Debug, PartialEq, Eq)]
struct TableState {
    schema: String,
    autoincrement: Option<i64>,
    /// Hash of each row's JSON by row id.
    rows: HashMap<i64, [u8; 16]>,
}

/// What PostgreSQL holds, as far as this server knows.
type Pushed = BTreeMap<String, TableState>;

/// The difference between [`Pushed`] and the local tables.
#[derive(Debug, Default)]
struct Plan {
    seq: i64,
    /// Clear PostgreSQL's script data first (its contents are not known).
    full: bool,
    next: Pushed,
    tables: Vec<String>,
    upserts: Vec<(String, i64, String)>,
    deletes: Vec<(String, i64)>,
    dropped: Vec<String>,
}

/// Raises the script write counter; call inside the write's transaction. Does nothing until
/// PostgreSQL has been used with this database.
pub(crate) fn count_write(conn: &Connection) -> Result<(), String> {
    conn.prepare_cached(
        "UPDATE server_meta SET value = CAST(CAST(value AS INTEGER) + 1 AS TEXT) WHERE key = ?1",
    )
    .and_then(|mut s| s.execute([SEQ_KEY]))
    .map(|_| ())
    .map_err(|e| format!("count script write for PostgreSQL failed: {e}"))
}

/// Whether script writes are counted for PostgreSQL (see [`count_write`]).
pub(crate) fn counts_writes(conn: &Connection) -> bool {
    read_seq(conn).is_ok_and(|s| s.is_some())
}

fn read_seq(conn: &Connection) -> Result<Option<i64>, String> {
    conn.query_row(
        "SELECT CAST(value AS INTEGER) FROM server_meta WHERE key = ?1",
        [SEQ_KEY],
        |r| r.get(0),
    )
    .optional()
    .map_err(|e| format!("read script write counter: {e}"))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}

/// A cell as JSON. What JSON or PostgreSQL's `jsonb` would change goes in a tagged object: blobs,
/// text with a NUL or broken UTF-8, and floats that would come back as whole numbers.
fn cell_to_json(v: ValueRef<'_>) -> J {
    let tagged = |tag: &str, s: String| J::Obj(vec![(tag.to_owned(), J::Str(s))]);
    match v {
        ValueRef::Null => J::Null,
        ValueRef::Integer(i) => J::Int(i),
        ValueRef::Real(f) => {
            let text = format!("{f:?}");
            if f.is_finite() && !text.contains('e') {
                J::Float(f)
            } else {
                tagged("$real", text)
            }
        }
        ValueRef::Text(t) => match std::str::from_utf8(t) {
            Ok(s) if !s.contains('\0') => J::Str(s.to_owned()),
            _ => tagged("$text", hex(t)),
        },
        ValueRef::Blob(b) => tagged("$blob", hex(b)),
    }
}

fn json_to_cell(v: &J) -> Result<Value, String> {
    let bad = || format!("unexpected script value {}", v.write());
    Ok(match v {
        J::Null => Value::Null,
        J::Int(i) => Value::Integer(*i),
        J::Float(f) => Value::Real(*f),
        J::Str(s) => Value::Text(s.clone()),
        J::Obj(o) => match o.as_slice() {
            [(tag, J::Str(s))] => match tag.as_str() {
                "$real" => Value::Real(s.parse().map_err(|_| bad())?),
                "$blob" => Value::Blob(unhex(s).ok_or_else(bad)?),
                "$text" => {
                    Value::Text(String::from_utf8_lossy(&unhex(s).ok_or_else(bad)?).into_owned())
                }
                _ => return Err(bad()),
            },
            _ => return Err(bad()),
        },
        J::Bool(_) | J::Arr(_) => return Err(bad()),
    })
}

fn is_script_table(name: &str) -> bool {
    name == KVP_TABLE || name.to_ascii_lowercase().starts_with("res_")
}

fn script_tables(conn: &Connection) -> rusqlite::Result<Vec<String>> {
    let mut stmt =
        conn.prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")?;
    let names = stmt
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(names.into_iter().filter(|n| is_script_table(n)).collect())
}

fn columns(conn: &Connection, table: &str) -> rusqlite::Result<Vec<String>> {
    conn.prepare(&format!("PRAGMA table_info({})", qi(table)))?
        .query_map([], |r| r.get(1))?
        .collect()
}

/// The name that reads a table's row id, or `None` for a `WITHOUT ROWID` table.
fn row_id_name(conn: &Connection, table: &str, cols: &[String]) -> Option<&'static str> {
    ["rowid", "_rowid_", "oid"].into_iter().find(|alias| {
        !cols.iter().any(|c| c.eq_ignore_ascii_case(alias))
            && conn
                .prepare(&format!("SELECT {alias} FROM {}", qi(table)))
                .is_ok()
    })
}

fn autoincrement(conn: &Connection, table: &str) -> rusqlite::Result<Option<i64>> {
    let used: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE name = 'sqlite_sequence')",
        [],
        |r| r.get(0),
    )?;
    if !used {
        return Ok(None);
    }
    conn.query_row(
        "SELECT seq FROM sqlite_sequence WHERE name = ?1",
        [table],
        |r| r.get(0),
    )
    .optional()
}

/// Reads every script table in one snapshot and compares it with `pushed` (`None`: send all).
fn plan(conn: &Connection, pushed: Option<&Pushed>) -> Result<Plan, String> {
    let tx = conn
        .unchecked_transaction()
        .map_err(|e| format!("read script data: {e}"))?;
    let mut out = Plan {
        seq: read_seq(&tx)?.unwrap_or(0),
        full: pushed.is_none(),
        ..Plan::default()
    };
    let empty = Pushed::new();
    let pushed = pushed.unwrap_or(&empty);
    for name in script_tables(&tx).map_err(|e| format!("list script tables: {e}"))? {
        let state = plan_table(&tx, &name, pushed.get(&name), &mut out)
            .map_err(|e| format!("read script table {name}: {e}"))?;
        out.next.insert(name, state);
    }
    out.dropped = pushed
        .keys()
        .filter(|n| !out.next.contains_key(*n))
        .cloned()
        .collect();
    Ok(out)
}

fn plan_table(
    conn: &Connection,
    name: &str,
    old: Option<&TableState>,
    out: &mut Plan,
) -> rusqlite::Result<TableState> {
    // The table first ('table' sorts after 'index'), then its indexes.
    let sqls = conn
        .prepare(
            "SELECT sql FROM sqlite_master WHERE tbl_name = ?1 AND type IN ('table', 'index') \
             AND sql IS NOT NULL ORDER BY type DESC, name",
        )?
        .query_map([name], |r| r.get::<_, String>(0).map(J::Str))?
        .collect::<Result<Vec<_>, _>>()?;
    let mut state = TableState {
        schema: J::Arr(sqls).write(),
        autoincrement: autoincrement(conn, name)?,
        rows: HashMap::new(),
    };
    if old.is_none_or(|o| o.schema != state.schema || o.autoincrement != state.autoincrement) {
        out.tables.push(name.to_owned());
    }
    let cols = columns(conn, name)?;
    let list = cols.iter().map(|c| qi(c)).collect::<Vec<_>>().join(", ");
    // Rows of a WITHOUT ROWID table are numbered in primary key order.
    let id = row_id_name(conn, name, &cols).unwrap_or("NULL");
    let mut stmt = conn.prepare(&format!("SELECT {id}, {list} FROM {}", qi(name)))?;
    let mut rows = stmt.query([])?;
    let mut number = 0;
    while let Some(row) = rows.next()? {
        number += 1;
        let id = row.get::<_, Option<i64>>(0)?.unwrap_or(number);
        let mut data = Vec::with_capacity(cols.len());
        for (i, col) in cols.iter().enumerate() {
            data.push((col.clone(), cell_to_json(row.get_ref(i + 1)?)));
        }
        let json = J::Obj(data).write();
        let mut hash = [0u8; 16];
        hash.copy_from_slice(&blake3::hash(json.as_bytes()).as_bytes()[..16]);
        if old.and_then(|o| o.rows.get(&id)) != Some(&hash) {
            out.upserts.push((name.to_owned(), id, json));
        }
        state.rows.insert(id, hash);
    }
    if let Some(old) = old {
        let gone = old.rows.keys().filter(|id| !state.rows.contains_key(id));
        out.deletes.extend(gone.map(|id| (name.to_owned(), *id)));
    }
    Ok(state)
}

fn set_meta(pg: &mut RemoteConn, key: &str, value: &str) -> Result<(), DbError> {
    pg.query(&meta_upsert_sql(pg.dialect()), &[Some(key), Some(value)])
        .map(|_| ())
}

/// Why a push did not happen.
enum PushError {
    Pg(DbError),
    /// Another server took over the script data in this database.
    NotOwner,
}

impl From<DbError> for PushError {
    fn from(e: DbError) -> Self {
        Self::Pg(e)
    }
}

/// Sends `plan` in one transaction. `claim`: become the owner instead of checking for it.
fn push(pg: &mut RemoteConn, plan: &Plan, instance: &str, claim: bool) -> Result<(), PushError> {
    pg.batch("BEGIN")?;
    match push_in_transaction(pg, plan, instance, claim) {
        Ok(()) => Ok(pg.batch("COMMIT")?),
        Err(e) => {
            let _ = pg.batch("ROLLBACK");
            Err(e)
        }
    }
}

fn push_in_transaction(
    pg: &mut RemoteConn,
    plan: &Plan,
    instance: &str,
    claim: bool,
) -> Result<(), PushError> {
    if claim {
        set_meta(pg, PG_OWNER, instance)?;
    } else {
        // Locked until COMMIT, so a server that takes over waits for this push.
        let owner = pg.query(
            &format!("SELECT value FROM {META_TABLE} WHERE \"key\" = $1 FOR UPDATE"),
            &[Some(PG_OWNER)],
        )?;
        let owner = owner.first().and_then(|r| r.first());
        if owner.and_then(|v| v.as_deref()) != Some(instance) {
            return Err(PushError::NotOwner);
        }
    }
    if plan.full {
        pg.batch("DELETE FROM americasm_script_rows; DELETE FROM americasm_script_tables")?;
    }
    for name in &plan.dropped {
        pg.query(
            "DELETE FROM americasm_script_rows WHERE table_name = $1",
            &[Some(name)],
        )?;
        pg.query(
            "DELETE FROM americasm_script_tables WHERE name = $1",
            &[Some(name)],
        )?;
    }
    let dialect = pg.dialect();
    let table_upsert = format!(
        "INSERT INTO americasm_script_tables (name, \"schema\", autoincrement) \
         VALUES ($1, $2, $3){}",
        dialect.upsert_tail(
            &["name".to_owned()],
            &["\"schema\"".to_owned(), "autoincrement".to_owned()]
        )
    );
    for name in &plan.tables {
        let t = &plan.next[name];
        pg.query(
            &table_upsert,
            &[
                Some(name),
                Some(&t.schema),
                t.autoincrement.map(|n| n.to_string()).as_deref(),
            ],
        )?;
    }
    for chunk in plan.deletes.chunks(ROWS_PER_BATCH) {
        let ids: Vec<String> = chunk.iter().map(|(_, id)| id.to_string()).collect();
        let sets: Vec<Vec<Option<&str>>> = chunk
            .iter()
            .zip(&ids)
            .map(|((t, _), id)| vec![Some(t.as_str()), Some(id.as_str())])
            .collect();
        pg.pipeline(
            "DELETE FROM americasm_script_rows WHERE table_name = $1 AND id = $2",
            &sets,
        )?;
    }
    for chunk in plan.upserts.chunks(ROWS_PER_BATCH) {
        let ids: Vec<String> = chunk.iter().map(|(_, id, _)| id.to_string()).collect();
        let sets: Vec<Vec<Option<&str>>> = chunk
            .iter()
            .zip(&ids)
            .map(|((t, _, json), id)| {
                vec![Some(t.as_str()), Some(id.as_str()), Some(json.as_str())]
            })
            .collect();
        pg.pipeline(
            &format!(
                "INSERT INTO americasm_script_rows (table_name, id, data) VALUES ($1, $2, $3){}",
                dialect.upsert_tail(
                    &["table_name".to_owned(), "id".to_owned()],
                    &["data".to_owned()]
                )
            ),
            &sets,
        )?;
    }
    set_meta(pg, PG_SEQ, &plan.seq.to_string())?;
    Ok(())
}

/// A script table as read from the database.
struct StoredTable {
    name: String,
    schema: String,
    autoincrement: Option<i64>,
    rows: Vec<(i64, String)>,
}

fn fetch(pg: &mut RemoteConn) -> Result<Vec<StoredTable>, String> {
    let bad = |what: &str| format!("americasm_script_{what} has an unreadable row");
    let tables = pg
        .query(
            "SELECT name, \"schema\", autoincrement FROM americasm_script_tables ORDER BY name",
            &[],
        )
        .map_err(|e| format!("read script tables: {e}"))?;
    let mut out = Vec::with_capacity(tables.len());
    for t in tables {
        let [Some(name), Some(schema), seq] = t.as_slice() else {
            return Err(bad("tables"));
        };
        let rows = pg
            .query(
                "SELECT id, data FROM americasm_script_rows WHERE table_name = $1 ORDER BY id",
                &[Some(name)],
            )
            .map_err(|e| format!("read script table {name}: {e}"))?;
        out.push(StoredTable {
            name: name.clone(),
            schema: schema.clone(),
            autoincrement: match seq {
                Some(n) => Some(n.parse().map_err(|_| bad("tables"))?),
                None => None,
            },
            rows: rows
                .into_iter()
                .map(|r| match <[_; 2]>::try_from(r) {
                    Ok([Some(id), Some(data)]) => Some((id.parse().ok()?, data)),
                    _ => None,
                })
                .collect::<Option<_>>()
                .ok_or_else(|| bad("rows"))?,
        });
    }
    Ok(out)
}

/// Replaces the local script tables with `tables`; returns the number of rows.
fn restore(sqlite: &Connection, tables: &[StoredTable]) -> Result<usize, String> {
    // Tables come in name order, so a row can arrive before the one it points at. The switch has
    // no effect inside a transaction.
    let foreign_keys = |on: &str| {
        sqlite
            .execute_batch(&format!("PRAGMA foreign_keys = {on}"))
            .map_err(|e| format!("replace local script data: {e}"))
    };
    foreign_keys("OFF")?;
    let restored = restore_in_transaction(sqlite, tables);
    foreign_keys("ON")?;
    restored
}

fn restore_in_transaction(sqlite: &Connection, tables: &[StoredTable]) -> Result<usize, String> {
    let local = |e: rusqlite::Error| format!("replace local script data: {e}");
    let tx = sqlite.unchecked_transaction().map_err(local)?;
    for name in script_tables(&tx).map_err(local)? {
        // The server's own table keeps its current columns; scripts' tables come with theirs.
        let verb = if name == KVP_TABLE {
            "DELETE FROM"
        } else {
            "DROP TABLE"
        };
        tx.execute_batch(&format!("{verb} {}", qi(&name)))
            .map_err(local)?;
    }
    let mut total = 0;
    for t in tables {
        let name = &t.name;
        if !is_script_table(name) {
            return Err(format!("{name:?} is not a script table"));
        }
        if name != KVP_TABLE {
            let J::Arr(sqls) = J::parse(&t.schema)? else {
                return Err(format!("script table {name} has no schema"));
            };
            for sql in &sqls {
                if let J::Str(sql) = sql {
                    tx.execute_batch(sql)
                        .map_err(|e| format!("create script table {name}: {e}"))?;
                }
            }
        }
        restore_rows(&tx, name, &t.rows)?;
        total += t.rows.len();
        if let Some(seq) = t.autoincrement {
            tx.execute("DELETE FROM sqlite_sequence WHERE name = ?1", [name])
                .and_then(|_| {
                    tx.execute(
                        "INSERT INTO sqlite_sequence (name, seq) VALUES (?1, ?2)",
                        rusqlite::params![name, seq],
                    )
                })
                .map_err(local)?;
        }
    }
    tx.commit().map_err(local)?;
    Ok(total)
}

fn restore_rows(tx: &Connection, name: &str, rows: &[(i64, String)]) -> Result<(), String> {
    let fail = |e: rusqlite::Error| format!("restore script table {name}: {e}");
    let cols = columns(tx, name).map_err(fail)?;
    let id_name = row_id_name(tx, name, &cols);
    let mut names: Vec<String> = id_name.map(str::to_owned).into_iter().collect();
    names.extend(cols.iter().map(|c| qi(c)));
    let marks = vec!["?"; names.len()].join(", ");
    let mut stmt = tx
        .prepare(&format!(
            "INSERT INTO {} ({}) VALUES ({marks})",
            qi(name),
            names.join(", ")
        ))
        .map_err(fail)?;
    for (id, data) in rows {
        let data = J::parse(data).map_err(|e| format!("script table {name}, row {id}: {e}"))?;
        let mut values = Vec::with_capacity(names.len());
        if id_name.is_some() {
            values.push(Value::Integer(*id));
        }
        for col in &cols {
            values.push(json_to_cell(data.get(col).unwrap_or(&J::Null))?);
        }
        stmt.execute(params_from_iter(values)).map_err(fail)?;
    }
    Ok(())
}

fn has_script_data(conn: &Connection) -> Result<bool, String> {
    let fail = |e: rusqlite::Error| format!("read script data: {e}");
    let tables = script_tables(conn).map_err(fail)?;
    if tables.iter().any(|t| t != KVP_TABLE) {
        return Ok(true);
    }
    conn.query_row(
        &format!("SELECT EXISTS (SELECT 1 FROM {KVP_TABLE})"),
        [],
        |r| r.get(0),
    )
    .map_err(fail)
}

/// How a start reconciles the two copies of the script data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Start {
    /// PostgreSQL has none, or misses this server's latest changes.
    Upload,
    Pull,
    /// PostgreSQL holds another server's script data and this server has its own.
    StayLocal,
}

fn start_action(
    owner: Option<&str>,
    instance: &str,
    pg_seq: i64,
    local_seq: i64,
    has_local: bool,
) -> Start {
    match owner {
        None => Start::Upload,
        Some(o) if o == instance && pg_seq < local_seq => Start::Upload,
        Some(o) if o != instance && has_local => Start::StayLocal,
        Some(_) => Start::Pull,
    }
}

/// What the database holds after [`startup_sync`], for [`PgScriptMirror::spawn`].
pub struct SyncedScripts(Pushed);

/// Reconciles the local script data with the database (after the core tables' own sync, which
/// creates the meta table). `None`: the script data stays local.
pub fn startup_sync(
    sqlite: &Connection,
    cfg: &RemoteConfig,
) -> Result<Option<SyncedScripts>, String> {
    let instance = local_instance_id(sqlite)?;
    sqlite
        .execute(
            "INSERT OR IGNORE INTO server_meta (key, value) VALUES (?1, '0')",
            [SEQ_KEY],
        )
        .map_err(|e| format!("create script write counter: {e}"))?;
    let local_seq = read_seq(sqlite)?.unwrap_or(0);
    let mut pg = RemoteConn::connect(cfg).map_err(|e| e.to_string())?;
    let name = pg.dialect().name();
    for stmt in schema_sql(pg.dialect()) {
        pg.batch(&stmt)
            .map_err(|e| format!("create script data tables: {e}"))?;
    }
    let owner = pg_meta(&mut pg, PG_OWNER).map_err(|e| e.to_string())?;
    let pg_seq = pg_meta(&mut pg, PG_SEQ)
        .map_err(|e| e.to_string())?
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let action = start_action(
        owner.as_deref(),
        &instance,
        pg_seq,
        local_seq,
        has_script_data(sqlite)?,
    );
    match action {
        Start::StayLocal => {
            tracing::warn!(
                database = name,
                "the database holds the script data of another server, and this server has \
                 script data of its own: it stays in the local database. Give each server its \
                 own database to store script data there"
            );
            return Ok(None);
        }
        Start::Pull => {
            let rows = restore(sqlite, &fetch(&mut pg)?)?;
            tracing::info!(
                rows,
                database = name,
                "loaded script data from the database"
            );
        }
        Start::Upload => {}
    }
    let mut plan = plan(sqlite, None)?;
    if action == Start::Pull {
        // The database has these rows already; only the owner and the counter change.
        plan.full = false;
        plan.tables.clear();
        plan.upserts.clear();
    } else {
        tracing::info!(
            rows = plan.upserts.len(),
            database = name,
            "uploading script data to the database"
        );
    }
    match push(&mut pg, &plan, &instance, true) {
        Ok(()) => Ok(Some(SyncedScripts(plan.next))),
        Err(PushError::Pg(e)) => Err(format!("upload script data: {e}")),
        Err(PushError::NotOwner) => Err("upload script data: not the owner".to_owned()),
    }
}

enum Msg {
    Written,
    Stop(mpsc::SyncSender<Result<(), String>>),
}

/// Tells the push thread that a script wrote something.
pub struct ScriptWrites(mpsc::Sender<Msg>);

impl ScriptWrites {
    /// Call after the write is committed (never blocks).
    pub fn written(&self) {
        let _ = self.0.send(Msg::Written);
    }
}

/// Handle to the background push thread for script data.
pub struct PgScriptMirror {
    tx: mpsc::Sender<Msg>,
    join: Option<JoinHandle<()>>,
}

impl PgScriptMirror {
    pub fn spawn(db_path: &Path, cfg: RemoteConfig, synced: SyncedScripts) -> Result<Self, String> {
        let sqlite = Connection::open(db_path)
            .map_err(|e| format!("open {} for script data: {e}", db_path.display()))?;
        let _ = sqlite.busy_timeout(Duration::from_secs(2));
        let instance = local_instance_id(&sqlite)?;
        let (tx, rx) = mpsc::channel();
        let pusher = Pusher {
            sqlite,
            cfg,
            instance,
            pg: None,
            pushed: Some(synced.0),
        };
        let join = thread::Builder::new()
            .name("americasm-pg-script".to_owned())
            .spawn(move || pusher.run(&rx))
            .map_err(|e| format!("spawn script data thread: {e}"))?;
        Ok(Self {
            tx,
            join: Some(join),
        })
    }

    pub fn writes(&self) -> ScriptWrites {
        ScriptWrites(self.tx.clone())
    }

    /// Pushes what is pending (bounded wait) and stops the thread.
    pub fn shutdown(&mut self) -> Result<(), String> {
        let Some(join) = self.join.take() else {
            return Ok(());
        };
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        let res = if self.tx.send(Msg::Stop(reply_tx)).is_ok() {
            reply_rx
                .recv_timeout(SHUTDOWN_DRAIN + Duration::from_secs(5))
                .map_err(|_| "script data push did not finish in time".to_owned())
                .and_then(|r| r)
        } else {
            Ok(())
        };
        let _ = join.join();
        res
    }
}

impl Drop for PgScriptMirror {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

struct Pusher {
    sqlite: Connection,
    cfg: RemoteConfig,
    instance: String,
    pg: Option<RemoteConn>,
    /// `None` after a failed push: it may or may not have been applied, so the next sends all.
    pushed: Option<Pushed>,
}

impl Pusher {
    fn run(mut self, rx: &mpsc::Receiver<Msg>) {
        let mut dirty = false;
        let mut next = Instant::now();
        let mut backoff = Duration::from_secs(1);
        let mut outage_logged = false;
        loop {
            let wait = if dirty {
                next.saturating_duration_since(Instant::now())
            } else {
                Duration::from_secs(3600)
            };
            match rx.recv_timeout(wait) {
                Ok(Msg::Written) => dirty = true,
                Ok(Msg::Stop(reply)) => {
                    let _ = reply.send(if dirty { self.drain() } else { Ok(()) });
                    return;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            }
            if !dirty || Instant::now() < next {
                continue;
            }
            // Cleared before reading: a write during the push asks for another one.
            dirty = false;
            match self.push_once() {
                Ok(()) => {
                    next = Instant::now() + PUSH_INTERVAL;
                    backoff = Duration::from_secs(1);
                    if outage_logged {
                        tracing::info!(
                            database = self.cfg.product(),
                            "script data is saved to the database again"
                        );
                        outage_logged = false;
                    }
                }
                Err(Some(e)) => {
                    dirty = true;
                    next = Instant::now() + backoff;
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                    if !outage_logged {
                        tracing::warn!(
                            error = %e,
                            database = self.cfg.product(),
                            "could not save script data to the database; it is kept locally \
                             and retried"
                        );
                        outage_logged = true;
                    }
                }
                Err(None) => {
                    tracing::error!(
                        "another server took over the script data in this database; this \
                         server's script data is now only saved locally"
                    );
                    return;
                }
            }
        }
    }

    /// `Err(None)`: this server no longer owns the script data.
    fn push_once(&mut self) -> Result<(), Option<String>> {
        let plan = plan(&self.sqlite, self.pushed.as_ref()).map_err(Some)?;
        let mut pg = match self.pg.take() {
            Some(pg) if !pg.is_broken() => pg,
            _ => RemoteConn::connect(&self.cfg).map_err(|e| Some(e.to_string()))?,
        };
        self.pushed = None;
        match push(&mut pg, &plan, &self.instance, false) {
            Ok(()) => {
                self.pushed = Some(plan.next);
                self.pg = Some(pg);
                Ok(())
            }
            Err(PushError::NotOwner) => Err(None),
            // The connection is dropped; the next try opens a new one.
            Err(PushError::Pg(e)) => Err(Some(e.to_string())),
        }
    }

    fn drain(&mut self) -> Result<(), String> {
        let deadline = Instant::now() + SHUTDOWN_DRAIN;
        loop {
            match self.push_once() {
                Ok(()) => return Ok(()),
                Err(None) => {
                    return Err("another server owns the script data in PostgreSQL".to_owned());
                }
                Err(Some(e)) if Instant::now() >= deadline => {
                    return Err(format!(
                        "script data was not saved before shutdown (it is in the local database, \
                         which is uploaded at the next start): {e}"
                    ));
                }
                Err(Some(_)) => thread::sleep(Duration::from_millis(500)),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             CREATE TABLE server_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE characters (cta_id TEXT PRIMARY KEY);
             CREATE TABLE resource_kvp (resource TEXT, k TEXT, val TEXT, PRIMARY KEY (resource, k));",
        )
        .unwrap();
        conn
    }

    /// What PostgreSQL would hold after `plan` is applied to an empty database.
    fn stored(plan: &Plan) -> Vec<StoredTable> {
        plan.next
            .iter()
            .map(|(name, t)| StoredTable {
                name: name.clone(),
                schema: t.schema.clone(),
                autoincrement: t.autoincrement,
                rows: plan
                    .upserts
                    .iter()
                    .filter(|(table, ..)| table == name)
                    .map(|(_, id, json)| (*id, json.clone()))
                    .collect(),
            })
            .collect()
    }

    #[test]
    fn script_tables_come_back_as_they_were() {
        let from = db();
        from.execute_batch(
            "CREATE TABLE res_a__child (parent INTEGER REFERENCES res_a__parent(id), v);
             CREATE TABLE res_a__parent (id INTEGER PRIMARY KEY AUTOINCREMENT, n REAL CHECK (n > 0));
             CREATE UNIQUE INDEX res_a__v ON res_a__child (v);
             CREATE TABLE res_a__pair (a TEXT, b TEXT, PRIMARY KEY (a, b)) WITHOUT ROWID;
             CREATE TABLE res_a__odd (rowid TEXT, \"group\" TEXT);
             INSERT INTO res_a__parent (n) VALUES (1), (2.5), (3);
             DELETE FROM res_a__parent WHERE id = 3;
             INSERT INTO res_a__child VALUES (1, 9223372036854775807), (1, 1e16), (2, 2.0),
                 (2, '5'), (2, 'a' || char(0) || 'b'), (2, x'00ff07'), (2, NULL), (2, 9e999),
                 (2, 1e-9), (2, 'Zoë \"q\"' || char(10));
             INSERT INTO res_a__pair VALUES ('x', 'y'), ('x', 'z');
             INSERT INTO res_a__odd VALUES ('text', 'g');
             INSERT INTO resource_kvp VALUES ('a', 'k', 'v');
             INSERT INTO characters VALUES ('cta:1');",
        )
        .unwrap();
        let sent = plan(&from, None).unwrap();
        assert!(sent.full);
        assert!(
            !sent.next.contains_key("characters"),
            "core tables are not script data"
        );

        let to = db();
        to.execute_batch("CREATE TABLE res_old__t (x); INSERT INTO characters VALUES ('cta:2');")
            .unwrap();
        assert_eq!(restore(&to, &stored(&sent)).unwrap(), sent.upserts.len());
        let back = plan(&to, None).unwrap();
        assert_eq!(back.next, sent.next);
        assert_eq!(back.upserts, sent.upserts);
        let core: String = to
            .query_row("SELECT cta_id FROM characters", [], |r| r.get(0))
            .unwrap();
        assert_eq!(core, "cta:2");

        for refused in [
            "INSERT INTO res_a__child VALUES (1, '5')",
            "INSERT INTO res_a__child VALUES (77, 0)",
            "INSERT INTO res_a__parent (n) VALUES (-1)",
        ] {
            assert!(to.execute(refused, []).is_err(), "{refused}");
        }
        to.execute("INSERT INTO res_a__parent (n) VALUES (1)", [])
            .unwrap();
        assert_eq!(
            to.last_insert_rowid(),
            4,
            "the id of a deleted row is not reused"
        );
    }

    #[test]
    fn a_push_holds_only_what_changed() {
        let conn = db();
        conn.execute_batch(
            "CREATE TABLE res_a__p (id INTEGER PRIMARY KEY, u TEXT UNIQUE);
             CREATE TABLE res_a__c (p INTEGER REFERENCES res_a__p(id) ON DELETE CASCADE);
             CREATE TABLE res_a__gone (x);
             INSERT INTO res_a__p VALUES (1, 'a'), (2, 'b'), (3, 'c');
             INSERT INTO res_a__c VALUES (1), (3);",
        )
        .unwrap();
        let pushed = plan(&conn, None).unwrap().next;
        let same = plan(&conn, Some(&pushed)).unwrap();
        assert!(!same.full && same.tables.is_empty());
        assert!(same.upserts.is_empty() && same.deletes.is_empty() && same.dropped.is_empty());

        // REPLACE removes row 2 for its unique value; deleting 1 takes its child along.
        conn.execute_batch(
            "REPLACE INTO res_a__p VALUES (9, 'b');
             DELETE FROM res_a__p WHERE id = 1;
             DROP TABLE res_a__gone;",
        )
        .unwrap();
        let mut p = plan(&conn, Some(&pushed)).unwrap();
        p.deletes.sort();
        let t = |name: &str, id| (name.to_owned(), id);
        assert_eq!(
            p.deletes,
            [t("res_a__c", 1), t("res_a__p", 1), t("res_a__p", 2)]
        );
        assert_eq!(p.upserts.len(), 1);
        assert_eq!(p.upserts[0].1, 9);
        assert_eq!(p.dropped, ["res_a__gone"]);
        assert!(p.tables.is_empty());

        // A new column changes the schema and every row.
        let pushed = p.next;
        conn.execute_batch("ALTER TABLE res_a__p ADD COLUMN note TEXT DEFAULT 'n'")
            .unwrap();
        let p = plan(&conn, Some(&pushed)).unwrap();
        assert_eq!(p.tables, ["res_a__p"]);
        assert_eq!(p.upserts.len(), 2);
    }

    #[test]
    fn a_start_never_replaces_script_data_postgres_does_not_have() {
        let start = |owner, pg_seq, local_seq, has_local| {
            start_action(owner, "me", pg_seq, local_seq, has_local)
        };
        assert_eq!(start(None, 0, 0, true), Start::Upload);
        assert_eq!(start(Some("me"), 4, 5, true), Start::Upload);
        assert_eq!(start(Some("me"), 5, 5, true), Start::Pull);
        // A backup was restored: PostgreSQL is newer.
        assert_eq!(start(Some("me"), 6, 5, true), Start::Pull);
        assert_eq!(start(Some("other"), 9, 5, true), Start::StayLocal);
        assert_eq!(start(Some("other"), 9, 0, false), Start::Pull);
    }

    #[test]
    fn writes_are_counted_once_postgres_was_used() {
        let conn = db();
        count_write(&conn).unwrap();
        assert!(!counts_writes(&conn));
        conn.execute("INSERT INTO server_meta VALUES (?1, '0')", [SEQ_KEY])
            .unwrap();
        count_write(&conn).unwrap();
        assert!(counts_writes(&conn));
        assert_eq!(read_seq(&conn).unwrap(), Some(1));
    }
}
