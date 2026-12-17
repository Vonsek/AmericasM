//! Core tables, script tables and key-value data in a real MySQL or MariaDB server.
//!
//! Set `AMERICASM_TEST_MYSQL_URL` to a `mysql://` or `mariadb://` URL whose user may create
//! databases (the database in the URL is only used to log in, `information_schema` works); each
//! test makes its own `americasm_test_*` database. Without it the tests are skipped.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use americasm_scripting::{DbBridge, DbValue, KvpBridge, KvpValue};
use americasm_server::economy::PlayerAccount;
use americasm_server::remote_db::{RemoteConfig, RemoteConn};
use americasm_server::storage_pg::StorageDsn;
use americasm_server::{PersistedWorldVehicle, ServerDb};

const BANK: &str = "bank";

/// A fresh database for `test`, or `None` when no test server is configured.
fn database(test: &str) -> Option<RemoteConfig> {
    let Ok(url) = std::env::var("AMERICASM_TEST_MYSQL_URL") else {
        eprintln!("skipped: AMERICASM_TEST_MYSQL_URL is not set");
        return None;
    };
    let dsn = StorageDsn::parse(&url).expect("AMERICASM_TEST_MYSQL_URL is not a valid URL");
    let Some(RemoteConfig::MySql(mut cfg)) = RemoteConfig::from_dsn(&dsn).unwrap() else {
        panic!("AMERICASM_TEST_MYSQL_URL must be a mysql:// or mariadb:// URL");
    };
    let mut admin = RemoteConn::connect(&RemoteConfig::MySql(cfg.clone())).unwrap();
    let name = format!("americasm_test_{test}");
    admin
        .batch(&format!("DROP DATABASE IF EXISTS {name}"))
        .unwrap();
    admin
        .batch(&format!("CREATE DATABASE {name}"))
        .unwrap_or_else(|e| panic!("the test user may not create databases: {e}"));
    cfg.database = name;
    Some(RemoteConfig::MySql(cfg))
}

fn drop_database(cfg: &RemoteConfig) {
    let RemoteConfig::MySql(c) = cfg else { return };
    let name = c.database.clone();
    let _ = RemoteConn::connect(cfg).and_then(|mut db| db.batch(&format!("DROP DATABASE {name}")));
}

fn dir(test: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("americasm_my_{test}_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn open(path: &Path, cfg: Option<&RemoteConfig>) -> ServerDb {
    ServerDb::open_with_remote(path, None, None, None, cfg.cloned())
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

fn remote_text(cfg: &RemoteConfig, sql: &str) -> String {
    let mut db = RemoteConn::connect(cfg).unwrap();
    let rows = db.query(sql, &[]).unwrap_or_else(|e| panic!("{sql}: {e}"));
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

/// Waits for the push threads.
fn wait_for(cfg: &RemoteConfig, sql: &str, want: &str) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let got = remote_text(cfg, sql);
        if got == want {
            return;
        }
        assert!(Instant::now() < deadline, "{sql}\nwant: {want}\ngot: {got}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn vehicle(net_id: u32, x: f32) -> PersistedWorldVehicle {
    PersistedWorldVehicle {
        net_id,
        model: 0xDEAD_BEEF,
        pos: [x, -2.25, 30.0],
        rot_quat: [0.0, 0.0, 0.0, 1.0],
        routing_bucket: 0,
        plate: "AM 01".to_owned(),
        color_primary: 3,
        color_secondary: 0x171A21,
        body_health: 1000.0,
        engine_health: 950.5,
        locked: true,
        owner_identity: "cta:Ana".to_owned(),
    }
}

#[test]
fn core_data_moves_to_mysql_and_to_a_new_machine() {
    let Some(cfg) = database("core") else { return };
    let dir = dir("core");
    let old = dir.join("old.db");

    // Data from before the database was set up.
    let mut db = open(&old, None);
    let mut ana = PlayerAccount::new("cta:Ana".to_owned());
    ana.cash = 1234;
    ana.custom_accounts.insert("crypto".to_owned(), 7);
    db.enqueue_upsert_economy(ana.clone());
    // Keys that differ only in case or a trailing space stay apart.
    db.enqueue_replace_whitelist(vec![
        "cta:Ana".to_owned(),
        "cta:ana".to_owned(),
        "cta:ana ".to_owned(),
    ]);
    db.enqueue_replace_world_vehicles(vec![vehicle(1, 10.5), vehicle(2, f32::INFINITY)]);
    db.flush().unwrap();
    db.shutdown().unwrap();
    drop(db);

    // The first start with the database uploads it.
    let mut db = open(&old, Some(&cfg));
    assert_eq!(
        remote_text(
            &cfg,
            "SELECT cta_id, cash FROM americasm_economy_accounts ORDER BY cta_id"
        ),
        "cta:Ana|1234"
    );
    assert_eq!(
        remote_text(&cfg, "SELECT count(*) FROM americasm_whitelist"),
        "3"
    );
    // Infinity can't be stored in MySQL: it arrives as the largest finite number.
    let pos = remote_text(
        &cfg,
        "SELECT pos_x FROM americasm_world_vehicles ORDER BY net_id",
    );
    let pos: Vec<f64> = pos.lines().map(|v| v.parse().unwrap()).collect();
    assert_eq!(pos, [10.5, f64::MAX]);

    // Later changes follow.
    ana.bank = 99;
    db.enqueue_upsert_economy(ana.clone());
    db.enqueue_replace_whitelist(vec!["cta:Bo".to_owned()]);
    wait_for(
        &cfg,
        "SELECT cta_id FROM americasm_whitelist ORDER BY cta_id",
        "cta:Bo",
    );
    wait_for(
        &cfg,
        "SELECT bank FROM americasm_economy_accounts WHERE cta_id = 'cta:Ana'",
        "99",
    );
    db.shutdown().unwrap();
    drop(db);

    // A new machine with an empty local database gets everything back.
    let (db, snap) =
        ServerDb::open_with_remote(&dir.join("new.db"), None, None, None, Some(cfg.clone()))
            .unwrap();
    assert_eq!(snap.whitelist_ids, ["cta:Bo"]);
    let got = snap
        .economy_accounts
        .iter()
        .find(|a| a.cta_id == "cta:Ana")
        .expect("account came back");
    assert_eq!((got.cash, got.bank), (1234, 99));
    assert_eq!(got.custom_accounts.get("crypto"), Some(&7));
    let mut vehicles = snap.world_vehicles.clone();
    vehicles.sort_by_key(|v| v.net_id);
    // A vehicle without a finite position is skipped when loading, as with SQLite alone.
    assert_eq!(vehicles, [vehicle(1, 10.5)]);
    let mut db = db;
    db.shutdown().unwrap();
    drop(db);
    drop_database(&cfg);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn script_data_moves_to_mysql_and_to_a_new_machine() {
    let Some(cfg) = database("scripts") else {
        return;
    };
    let dir = dir("scripts");
    let old = dir.join("old.db");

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
        DbValue::Float(0.1),
        DbValue::Text("5".to_owned()),
        DbValue::Text("a\0b\n\\'".to_owned()),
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

    let mut db = open(&old, Some(&cfg));
    let count = "SELECT table_name, count(*) FROM americasm_script_rows GROUP BY table_name \
                 ORDER BY table_name";
    assert_eq!(
        remote_text(&cfg, count),
        "res_bank__accounts|8\nres_bank__owners|2\nresource_kvp|1"
    );

    // Later changes follow: a cascade, a replaced row and a new column.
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
    // The documented way to read script data in MySQL and MariaDB.
    wait_for(
        &cfg,
        "SELECT JSON_VALUE(data, '$.balance'), JSON_VALUE(data, '$.note') \
         FROM americasm_script_rows \
         WHERE table_name = 'res_bank__accounts' AND JSON_VALUE(data, '$.iban') = 'IB0'",
        "99.0|none",
    );
    db.handle()
        .set_kvp(BANK, "motd", KvpValue::String("bye".to_owned()))
        .unwrap();
    let accounts = "SELECT iban, balance, anything, note FROM res_bank__accounts ORDER BY iban";
    let before = rows(&db, accounts);
    db.shutdown().unwrap();
    drop(db);

    // A new machine gets everything back, values and types alike.
    let mut db = open(&dir.join("new.db"), Some(&cfg));
    assert_eq!(rows(&db, accounts), before);
    assert_eq!(
        db.handle().get_kvp(BANK, "motd").unwrap(),
        Some(KvpValue::String("bye".to_owned()))
    );
    let orphan = "INSERT INTO res_bank__accounts (owner, iban) VALUES (77, 'O')";
    assert!(
        db.handle().execute(BANK, orphan, &[]).is_err(),
        "foreign key is back"
    );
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
    drop_database(&cfg);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn changes_made_while_mysql_was_away_are_uploaded_not_replaced() {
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
    db.enqueue_replace_whitelist(vec!["cta:offline".to_owned()]);
    db.flush().unwrap();
    db.shutdown().unwrap();
    drop(db);

    let mut db = open(&path, Some(&cfg));
    assert_eq!(rows(&db, "SELECT v FROM res_bank__t"), [[DbValue::Int(2)]]);
    let value = "SELECT JSON_VALUE(data, '$.v') FROM americasm_script_rows \
                 WHERE table_name = 'res_bank__t'";
    assert_eq!(remote_text(&cfg, value), "2");
    assert_eq!(
        remote_text(&cfg, "SELECT cta_id FROM americasm_whitelist"),
        "cta:offline"
    );

    // The connections drop while the server runs: the next writes still arrive.
    let RemoteConfig::MySql(c) = &cfg else {
        unreachable!()
    };
    let mut admin = RemoteConn::connect(&cfg).unwrap();
    let ids = admin
        .query(
            "SELECT id FROM information_schema.processlist WHERE db = $1 AND id <> CONNECTION_ID()",
            &[Some(c.database.as_str())],
        )
        .unwrap();
    for id in ids
        .into_iter()
        .filter_map(|r| r.into_iter().next().flatten())
    {
        let _ = admin.batch(&format!("KILL {id}"));
    }
    exec(&db, "UPDATE res_bank__t SET v = 3", &[]);
    db.enqueue_replace_whitelist(vec!["cta:back".to_owned()]);
    wait_for(&cfg, value, "3");
    wait_for(&cfg, "SELECT cta_id FROM americasm_whitelist", "cta:back");
    db.shutdown().unwrap();
    drop(db);
    drop_database(&cfg);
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
    let who = "SELECT JSON_VALUE(data, '$.who') FROM americasm_script_rows \
               WHERE table_name = 'res_bank__t'";
    wait_for(&cfg, who, "a");

    let mut b = open(&b_path, Some(&cfg));
    let own = "SELECT who FROM res_bank__t";
    assert_eq!(rows(&b, own), [[DbValue::Text("b".to_owned())]]);
    exec(&b, "UPDATE res_bank__t SET who = 'b2'", &[]);
    b.shutdown().unwrap();
    drop(b);
    assert_eq!(remote_text(&cfg, who), "a");

    // A server with no script data takes it over; the first one stops sending.
    let mut c = open(&dir.join("c.db"), Some(&cfg));
    assert_eq!(rows(&c, own), [[DbValue::Text("a".to_owned())]]);
    exec(&a, "UPDATE res_bank__t SET who = 'a2'", &[]);
    a.shutdown().unwrap();
    drop(a);
    assert_eq!(remote_text(&cfg, who), "a");
    c.shutdown().unwrap();
    drop(c);

    let mut a = open(&a_path, Some(&cfg));
    assert_eq!(rows(&a, own), [[DbValue::Text("a2".to_owned())]]);
    a.shutdown().unwrap();
    drop(a);
    drop_database(&cfg);
    let _ = fs::remove_dir_all(&dir);
}
