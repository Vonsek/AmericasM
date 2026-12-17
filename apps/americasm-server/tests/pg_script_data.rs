//! Script tables and key-value data in a real PostgreSQL (see `pg_script_mirror`).
//!
//! Set `AMERICASM_TEST_DATABASE_URL` to a `postgres://` URL whose role may create databases; each
//! test makes its own. Without it the tests are skipped.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use americasm_scripting::{DbBridge, DbValue, KvpBridge, KvpValue};
use americasm_server::ServerDb;
use americasm_server::pg_wire::{PgConfig, PgConn};
use americasm_server::storage_pg::StorageDsn;

const BANK: &str = "bank";

/// A fresh database for `test`, or `None` when no test server is configured.
fn database(test: &str) -> Option<PgConfig> {
    let Ok(url) = std::env::var("AMERICASM_TEST_DATABASE_URL") else {
        eprintln!("skipped: AMERICASM_TEST_DATABASE_URL is not set");
        return None;
    };
    let mut cfg = PgConfig::from_dsn(&StorageDsn::parse(&url).unwrap()).unwrap();
    let mut admin = PgConn::connect(&cfg).unwrap();
    let name = format!("americasm_test_{test}");
    admin
        .batch(&format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)"))
        .unwrap();
    admin.batch(&format!("CREATE DATABASE {name}")).unwrap();
    cfg.database = name;
    Some(cfg)
}

fn dir(test: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("americasm_pg_{test}_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn open(path: &Path, cfg: Option<&PgConfig>) -> ServerDb {
    ServerDb::open_with_postgres(path, None, None, None, cfg.cloned())
        .unwrap()
        .0
}

fn exec(db: &ServerDb, sql: &str, params: &[DbValue]) {
    db.handle()
        .execute(BANK, sql, params)
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
}

fn rows(db: &ServerDb, sql: &str) -> Vec<Vec<DbValue>> {
    db.handle()
        .query(BANK, sql, &[])
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
        .into_iter()
        .map(|r| r.into_iter().map(|(_, v)| v).collect())
        .collect()
}

fn pg_text(cfg: &PgConfig, sql: &str) -> String {
    let mut pg = PgConn::connect(cfg).unwrap();
    let rows = pg.query(sql, &[]).unwrap();
    rows.into_iter()
        .map(|r| {
            r.into_iter()
                .map(|v| v.unwrap_or_else(|| "NULL".to_owned()))
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Waits for the push thread.
fn wait_for(cfg: &PgConfig, sql: &str, want: &str) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let got = pg_text(cfg, sql);
        if got == want {
            return;
        }
        assert!(Instant::now() < deadline, "{sql}\nwant: {want}\ngot: {got}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn script_data_moves_to_postgres_and_to_a_new_machine() {
    let Some(cfg) = database("move") else { return };
    let dir = dir("move");
    let old = dir.join("old.db");

    // Data from before PostgreSQL was set up.
    let mut db = open(&old, None);
    exec(
        &db,
        "CREATE TABLE res_bank__owners (id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL UNIQUE)",
        &[],
    );
    exec(
        &db,
        "CREATE TABLE res_bank__accounts (owner INTEGER REFERENCES res_bank__owners(id) ON DELETE CASCADE, \
         iban TEXT, balance REAL, anything, CHECK (balance >= 0))",
        &[],
    );
    exec(
        &db,
        "CREATE UNIQUE INDEX res_bank__iban ON res_bank__accounts (iban)",
        &[],
    );
    for name in ["Ana", "Zoë \"Z\" O'Neil", "gone"] {
        exec(
            &db,
            "INSERT INTO res_bank__owners (name) VALUES (?)",
            &[DbValue::Text(name.to_owned())],
        );
    }
    let values = [
        DbValue::Int(i64::MAX),
        DbValue::Float(1e16),
        DbValue::Float(2.0),
        DbValue::Text("5".to_owned()),
        DbValue::Text("a\0b\n".to_owned()),
        DbValue::Blob(vec![0, 255, 7]),
        DbValue::Null,
    ];
    for (i, v) in values.iter().enumerate() {
        exec(
            &db,
            "INSERT INTO res_bank__accounts (owner, iban, balance, anything) VALUES (?, ?, ?, ?)",
            &[
                DbValue::Int(i as i64 % 2 + 1),
                DbValue::Text(format!("IB{i}")),
                DbValue::Float(i as f64 + 0.5),
                v.clone(),
            ],
        );
    }
    exec(&db, "DELETE FROM res_bank__owners WHERE name = 'gone'", &[]);
    db.handle()
        .set_kvp(BANK, "motd", KvpValue::String("hi".to_owned()))
        .unwrap();
    db.shutdown().unwrap();
    drop(db);

    // The first start with PostgreSQL uploads it.
    let mut db = open(&old, Some(&cfg));
    let count = "SELECT table_name, count(*) FROM americasm_script_rows GROUP BY 1 ORDER BY 1";
    assert_eq!(
        pg_text(&cfg, count),
        "res_bank__accounts|7\nres_bank__owners|2\nresource_kvp|1"
    );

    // Later changes follow: a cascade, a replaced row, a new column and a dropped table.
    exec(&db, "DELETE FROM res_bank__owners WHERE id = 2", &[]);
    wait_for(
        &cfg,
        count,
        "res_bank__accounts|4\nres_bank__owners|1\nresource_kvp|1",
    );
    exec(
        &db,
        "INSERT OR REPLACE INTO res_bank__accounts (owner, iban, balance) VALUES (1, 'IB0', 99)",
        &[],
    );
    exec(
        &db,
        "ALTER TABLE res_bank__accounts ADD COLUMN note TEXT DEFAULT 'none'",
        &[],
    );
    exec(&db, "CREATE TABLE res_bank__tmp (x INTEGER)", &[]);
    wait_for(
        &cfg,
        "SELECT data->>'balance', data->>'note' FROM americasm_script_rows \
         WHERE table_name = 'res_bank__accounts' AND data->>'iban' = 'IB0'",
        "99.0|none",
    );
    exec(&db, "DROP TABLE res_bank__tmp", &[]);
    db.handle()
        .set_kvp(BANK, "motd", KvpValue::String("bye".to_owned()))
        .unwrap();
    let accounts = "SELECT iban, balance, anything, note FROM res_bank__accounts ORDER BY iban";
    let before = rows(&db, accounts);
    // Stopping right away still saves the last writes.
    db.shutdown().unwrap();
    drop(db);
    assert_eq!(
        pg_text(&cfg, "SELECT name FROM americasm_script_tables ORDER BY 1"),
        "res_bank__accounts\nres_bank__owners\nresource_kvp"
    );

    // A new machine with an empty local database gets everything back, values and types alike.
    let new = dir.join("new.db");
    let mut db = open(&new, Some(&cfg));
    assert_eq!(rows(&db, accounts), before);
    assert_eq!(
        db.handle().get_kvp(BANK, "motd").unwrap(),
        Some(KvpValue::String("bye".to_owned()))
    );
    let h = db.handle();
    let dup = "INSERT INTO res_bank__accounts (owner, iban) VALUES (1, 'IB0')";
    assert!(h.execute(BANK, dup, &[]).is_err(), "unique index is back");
    let negative = "INSERT INTO res_bank__accounts (owner, iban, balance) VALUES (1, 'N', -1)";
    assert!(h.execute(BANK, negative, &[]).is_err(), "CHECK is back");
    let orphan = "INSERT INTO res_bank__accounts (owner, iban) VALUES (77, 'O')";
    assert!(h.execute(BANK, orphan, &[]).is_err(), "foreign key is back");
    // Ids of deleted rows are not handed out again.
    exec(
        &db,
        "INSERT INTO res_bank__owners (name) VALUES ('Bo')",
        &[],
    );
    assert_eq!(
        rows(&db, "SELECT id FROM res_bank__owners WHERE name = 'Bo'"),
        [[DbValue::Int(4)]]
    );
    db.shutdown().unwrap();
    drop(db);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn local_changes_made_without_postgres_are_uploaded_not_replaced() {
    let Some(cfg) = database("offline") else {
        return;
    };
    let dir = dir("offline");
    let path = dir.join("s.db");
    let mut db = open(&path, Some(&cfg));
    exec(&db, "CREATE TABLE res_bank__t (v INTEGER)", &[]);
    exec(&db, "INSERT INTO res_bank__t (v) VALUES (1)", &[]);
    db.shutdown().unwrap();
    drop(db);

    // `database_url` taken out for one run.
    let mut db = open(&path, None);
    exec(&db, "UPDATE res_bank__t SET v = 2", &[]);
    db.shutdown().unwrap();
    drop(db);

    let mut db = open(&path, Some(&cfg));
    assert_eq!(rows(&db, "SELECT v FROM res_bank__t"), [[DbValue::Int(2)]]);
    let value = "SELECT data->>'v' FROM americasm_script_rows WHERE table_name = 'res_bank__t'";
    assert_eq!(pg_text(&cfg, value), "2");

    // The connection drops while the server runs: the next write still arrives.
    PgConn::connect(&cfg)
        .unwrap()
        .query(
            "SELECT pg_terminate_backend(pid) FROM pg_stat_activity \
             WHERE datname = current_database() AND pid <> pg_backend_pid()",
            &[],
        )
        .unwrap();
    exec(&db, "UPDATE res_bank__t SET v = 3", &[]);
    wait_for(&cfg, value, "3");
    db.shutdown().unwrap();
    drop(db);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_second_server_never_loses_its_own_script_data() {
    let Some(cfg) = database("shared") else {
        return;
    };
    let dir = dir("shared");
    let (a_path, b_path) = (dir.join("a.db"), dir.join("b.db"));
    let mut b = open(&b_path, None);
    exec(&b, "CREATE TABLE res_bank__t (who TEXT)", &[]);
    exec(&b, "INSERT INTO res_bank__t (who) VALUES ('b')", &[]);
    b.shutdown().unwrap();
    drop(b);

    let mut a = open(&a_path, Some(&cfg));
    exec(&a, "CREATE TABLE res_bank__t (who TEXT)", &[]);
    exec(&a, "INSERT INTO res_bank__t (who) VALUES ('a')", &[]);
    let who = "SELECT data->>'who' FROM americasm_script_rows WHERE table_name = 'res_bank__t'";
    wait_for(&cfg, who, "a");

    let mut b = open(&b_path, Some(&cfg));
    let own = "SELECT who FROM res_bank__t";
    assert_eq!(rows(&b, own), [[DbValue::Text("b".to_owned())]]);
    exec(&b, "UPDATE res_bank__t SET who = 'b2'", &[]);
    b.shutdown().unwrap();
    drop(b);
    assert_eq!(pg_text(&cfg, who), "a");

    // A server with no script data takes it over; the first one stops sending.
    let mut c = open(&dir.join("c.db"), Some(&cfg));
    assert_eq!(rows(&c, own), [[DbValue::Text("a".to_owned())]]);
    exec(&a, "UPDATE res_bank__t SET who = 'a2'", &[]);
    a.shutdown().unwrap();
    drop(a);
    assert_eq!(pg_text(&cfg, who), "a");
    c.shutdown().unwrap();
    drop(c);

    // Back on the first machine, its own later change is kept.
    let mut a = open(&a_path, Some(&cfg));
    assert_eq!(rows(&a, own), [[DbValue::Text("a2".to_owned())]]);
    a.shutdown().unwrap();
    drop(a);
    let _ = fs::remove_dir_all(&dir);
}
