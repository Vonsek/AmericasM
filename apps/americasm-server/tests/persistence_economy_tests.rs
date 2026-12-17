use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use americasm_proto::{BagTarget, BagValue, PlayerId, ShopKind, ShopZone};
use americasm_resources::ResourceCatalog;
use americasm_script_lua::LuaScriptRuntime;
use americasm_script_lua::sandbox::LuaSandboxConfig;
use americasm_scripting::{
    DbBridge, DbRow, DbValue, EconomyBridge, InMemoryHostApi, KvpBridge, KvpValue, ScriptEvent,
    ScriptHostApi, ScriptRuntime, ScriptSide, ScriptValue,
};
use americasm_server::db::{LuaTxStep, ServerDb, ServerDbHandle};

fn roomy_config() -> LuaSandboxConfig {
    LuaSandboxConfig {
        hard_budget_us: 300_000,
        ..LuaSandboxConfig::default()
    }
}

fn repo_resources_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("resources")
}

fn temp_db_path(label: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    std::env::temp_dir().join(format!(
        "americasm_{label}_{}_{nanos}.sqlite",
        std::process::id()
    ))
}

fn cleanup_db(path: &std::path::Path) {
    let _ = std::fs::remove_file(path);
    let _ = std::fs::remove_file(path.with_extension("sqlite-wal"));
    let _ = std::fs::remove_file(path.with_extension("sqlite-shm"));
}

fn start_resources(rt: &mut LuaScriptRuntime, host: &InMemoryHostApi, names: &[&str]) {
    let mut catalog = ResourceCatalog::new(repo_resources_dir());
    let (_count, errors) = catalog.refresh();
    assert!(errors.is_empty(), "resource catalog errors: {errors:?}");
    let mut loaded = HashSet::new();
    for &name in names {
        let bundles = catalog.start_with_deps(name).expect("start_with_deps");
        for b in bundles {
            if loaded.insert(b.name().to_owned()) {
                rt.load_resource(&b, host).expect("load_resource");
                rt.dispatch_event(
                    &ScriptEvent {
                        name: "onResourceStart".to_owned(),
                        source: None,
                        args: vec![ScriptValue::Str(b.name().to_owned())],
                    },
                    host,
                )
                .expect("onResourceStart");
            }
        }
    }
}

/// Fault-injectable wrapper over the real SQLite WAL `ServerDbHandle`.
struct FaultDbBridge {
    inner: ServerDbHandle,
    fail_queries: AtomicBool,
    fail_transactions: AtomicBool,
    fail_garage_inserts: AtomicBool,
    fail_garage_updates: AtomicBool,
    tx_calls: Mutex<usize>,
}

impl FaultDbBridge {
    fn new(inner: ServerDbHandle) -> Self {
        Self {
            inner,
            fail_queries: AtomicBool::new(false),
            fail_transactions: AtomicBool::new(false),
            fail_garage_inserts: AtomicBool::new(false),
            fail_garage_updates: AtomicBool::new(false),
            tx_calls: Mutex::new(0),
        }
    }
}

impl DbBridge for FaultDbBridge {
    fn query(&self, resource: &str, sql: &str, params: &[DbValue]) -> Result<Vec<DbRow>, String> {
        if self.fail_queries.load(Ordering::SeqCst) {
            return Err("simulated sqlite query timeout".to_owned());
        }
        self.inner.query(resource, sql, params)
    }

    fn execute(&self, resource: &str, sql: &str, params: &[DbValue]) -> Result<u64, String> {
        let upper = sql.trim().to_ascii_uppercase();
        if resource == "americasm-garage"
            && upper.starts_with("INSERT")
            && self.fail_garage_inserts.load(Ordering::SeqCst)
        {
            return Err("simulated garage insert crash".to_owned());
        }
        if resource == "americasm-garage"
            && upper.starts_with("UPDATE")
            && self.fail_garage_updates.load(Ordering::SeqCst)
        {
            return Err("simulated garage update failure".to_owned());
        }
        self.inner.execute(resource, sql, params)
    }

    fn execute_transaction(
        &self,
        resource: &str,
        steps: Vec<(String, Vec<DbValue>, bool)>,
    ) -> Result<Vec<(u64, i64)>, String> {
        *self.tx_calls.lock().unwrap() += 1;
        if self.fail_transactions.load(Ordering::SeqCst) {
            return Err("simulated sqlite transaction abort".to_owned());
        }
        self.inner.execute_transaction(resource, steps)
    }
}

/// Fault-injectable economy bridge to prove D01/D05 compensation when refunds fail and later recover.
struct FaultEconomy {
    balances: Mutex<HashMap<(u16, String), i64>>,
    fail_credits: AtomicBool,
}

impl FaultEconomy {
    fn new() -> Self {
        Self {
            balances: Mutex::new(HashMap::new()),
            fail_credits: AtomicBool::new(false),
        }
    }

    fn set(&self, pid: u16, account: &str, amount: i64) {
        self.balances
            .lock()
            .unwrap()
            .insert((pid, account.to_owned()), amount);
    }

    fn get(&self, pid: u16, account: &str) -> i64 {
        *self
            .balances
            .lock()
            .unwrap()
            .get(&(pid, account.to_owned()))
            .unwrap_or(&0)
    }
}

impl EconomyBridge for FaultEconomy {
    fn get_money(&self, player_id: PlayerId, account: &str) -> Result<i64, String> {
        Ok(self.get(player_id.0, account))
    }

    fn add_money(&self, player_id: PlayerId, account: &str, amount: i64) -> Result<i64, String> {
        if self.fail_credits.load(Ordering::SeqCst) {
            return Err("simulated economy credit outage".to_owned());
        }
        let mut guard = self.balances.lock().unwrap();
        let entry = guard.entry((player_id.0, account.to_owned())).or_insert(0);
        *entry += amount;
        Ok(*entry)
    }

    fn remove_money(&self, player_id: PlayerId, account: &str, amount: i64) -> Result<i64, String> {
        let mut guard = self.balances.lock().unwrap();
        let entry = guard.entry((player_id.0, account.to_owned())).or_insert(0);
        if *entry < amount {
            return Err("insufficient funds".to_owned());
        }
        *entry -= amount;
        Ok(*entry)
    }

    fn set_money(&self, player_id: PlayerId, account: &str, amount: i64) -> Result<i64, String> {
        self.balances
            .lock()
            .unwrap()
            .insert((player_id.0, account.to_owned()), amount);
        Ok(amount)
    }

    fn transfer_money(
        &self,
        from_id: PlayerId,
        to_id: PlayerId,
        account: &str,
        amount: i64,
    ) -> Result<(i64, i64), String> {
        let from_bal = self.remove_money(from_id, account, amount)?;
        match self.add_money(to_id, account, amount) {
            Ok(to_bal) => Ok((from_bal, to_bal)),
            Err(e) => {
                let _ = self.add_money(from_id, account, amount);
                Err(e)
            }
        }
    }
}

fn table_bool(val: &ScriptValue, key: &str) -> bool {
    match val {
        ScriptValue::Map(m) => matches!(m.get(key), Some(ScriptValue::Bool(true))),
        _ => false,
    }
}

fn table_str(val: &ScriptValue, key: &str) -> String {
    match val {
        ScriptValue::Map(m) => match m.get(key) {
            Some(ScriptValue::Str(s)) => s.clone(),
            _ => String::new(),
        },
        _ => String::new(),
    }
}

fn table_int(val: &ScriptValue, key: &str) -> i64 {
    match val {
        ScriptValue::Map(m) => match m.get(key) {
            Some(ScriptValue::Int(i)) => *i,
            _ => 0,
        },
        _ => 0,
    }
}

#[test]
fn d02_sqlite_lua_transaction_commits_atomically_and_rolls_back_on_error() {
    let path = temp_db_path("d02_lua_tx");
    cleanup_db(&path);
    let (mut db, _) = ServerDb::open(&path, None, None, None).expect("open db");
    let handle = db.handle();

    handle
        .execute(
            "americasm-inventory",
            "CREATE TABLE IF NOT EXISTS res_americasm_inventory_items (owner_cta_id TEXT NOT NULL, item_id TEXT NOT NULL, qty INTEGER NOT NULL, PRIMARY KEY (owner_cta_id, item_id))",
            &[],
        )
        .expect("create table");
    handle
        .execute(
            "americasm-inventory",
            "INSERT INTO res_americasm_inventory_items (owner_cta_id, item_id, qty) VALUES (?, ?, ?)",
            &[
                DbValue::Text("cta:alice".to_owned()),
                DbValue::Text("medkit".to_owned()),
                DbValue::Int(5),
            ],
        )
        .expect("seed alice");

    // Second statement violates PRIMARY KEY -> rolls back step 1 completely.
    let err = handle
        .lua_transaction(
            "americasm-inventory",
            vec![
                LuaTxStep {
                    sql: "UPDATE res_americasm_inventory_items SET qty = ? WHERE owner_cta_id = ? AND item_id = ?".to_owned(),
                    params: vec![
                        DbValue::Int(2),
                        DbValue::Text("cta:alice".to_owned()),
                        DbValue::Text("medkit".to_owned()),
                    ],
                    query: false,
                },
                LuaTxStep {
                    sql: "INSERT INTO res_americasm_inventory_items (owner_cta_id, item_id, qty) VALUES (?, ?, ?)".to_owned(),
                    params: vec![
                        DbValue::Text("cta:alice".to_owned()),
                        DbValue::Text("medkit".to_owned()),
                        DbValue::Int(99),
                    ],
                    query: false,
                },
            ],
        )
        .expect_err("second statement must fail and roll back first");
    assert!(err.contains("nothing was applied"), "unexpected err: {err}");

    let rows = handle
        .query(
            "americasm-inventory",
            "SELECT qty FROM res_americasm_inventory_items WHERE owner_cta_id = ? AND item_id = ?",
            &[
                DbValue::Text("cta:alice".to_owned()),
                DbValue::Text("medkit".to_owned()),
            ],
        )
        .expect("query alice");
    assert_eq!(
        rows[0][0].1,
        DbValue::Int(5),
        "rollback must preserve qty=5"
    );

    // Step limit > 64 must be rejected before running.
    let too_many: Vec<LuaTxStep> = (0..65)
        .map(|i| LuaTxStep {
            sql: "INSERT OR REPLACE INTO res_americasm_inventory_items (owner_cta_id, item_id, qty) VALUES (?, ?, ?)".to_owned(),
            params: vec![
                DbValue::Text(format!("cta:u{i}")),
                DbValue::Text("medkit".to_owned()),
                DbValue::Int(1),
            ],
            query: false,
        })
        .collect();
    assert!(
        handle
            .lua_transaction("americasm-inventory", too_many)
            .is_err()
    );

    db.shutdown().expect("shutdown");
    cleanup_db(&path);
}

#[test]
fn d02_inventory_transfer_and_pickup_are_atomic_and_conserve_items_across_restarts() {
    let path = temp_db_path("d02_inv_atomic");
    cleanup_db(&path);
    let (mut db, _) = ServerDb::open(&path, None, None, None).expect("open db");
    let fault_db = Arc::new(FaultDbBridge::new(db.handle()));

    {
        let host = InMemoryHostApi::new();
        host.set_player_identifier(PlayerId(1), "cta:alice".to_owned());
        host.set_player_identifier(PlayerId(2), "cta:bob".to_owned());

        let mut rt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
        rt.set_db_bridge(Some(fault_db.clone()));
        let mut coords = HashMap::new();
        coords.insert(PlayerId(1), [10.0, 20.0, 30.0]);
        coords.insert(PlayerId(2), [11.0, 20.0, 30.0]);
        rt.sync_host_cache(coords, Vec::new());
        start_resources(&mut rt, &host, &["americasm-lib", "americasm-inventory"]);

        // Grant 5 medkits to Alice
        let add = rt
            .call_export(
                "americasm-inventory",
                "AddItem",
                vec![
                    ScriptValue::Int(1),
                    ScriptValue::Str("medkit".to_owned()),
                    ScriptValue::Int(5),
                ],
                &host,
            )
            .expect("AddItem");
        assert!(table_bool(&add, "ok"));

        // Abort transaction during TransferItem -> neither Alice nor Bob changes!
        fault_db.fail_transactions.store(true, Ordering::SeqCst);
        let failed_tx = rt
            .call_export(
                "americasm-inventory",
                "TransferItem",
                vec![
                    ScriptValue::Int(1),
                    ScriptValue::Int(2),
                    ScriptValue::Str("medkit".to_owned()),
                    ScriptValue::Int(2),
                ],
                &host,
            )
            .expect("TransferItem fail");
        assert!(!table_bool(&failed_tx, "ok"));
        assert!(*fault_db.tx_calls.lock().unwrap() >= 1);

        // Allow transactions -> transfer 2 medkits atomically (Alice=3, Bob=2)
        fault_db.fail_transactions.store(false, Ordering::SeqCst);
        let ok_tx = rt
            .call_export(
                "americasm-inventory",
                "TransferItem",
                vec![
                    ScriptValue::Int(1),
                    ScriptValue::Int(2),
                    ScriptValue::Str("medkit".to_owned()),
                    ScriptValue::Int(2),
                ],
                &host,
            )
            .expect("TransferItem ok");
        assert!(table_bool(&ok_tx, "ok"));

        // Alice drops 1 medkit to world (Alice inv=2, escrow=1, persisted=3)
        let drop_res = rt
            .call_export(
                "americasm-inventory",
                "DropItem",
                vec![
                    ScriptValue::Int(1),
                    ScriptValue::Str("medkit".to_owned()),
                    ScriptValue::Int(1),
                ],
                &host,
            )
            .expect("DropItem");
        assert!(table_bool(&drop_res, "ok"));
        let drop_id = table_int(&drop_res, "dropId");
        assert!(drop_id > 0);

        // Failed DB transaction during Bob's pickup leaves drop intact and totals conserved!
        fault_db.fail_transactions.store(true, Ordering::SeqCst);
        let failed_pickup = rt
            .call_export(
                "americasm-inventory",
                "PickupDrop",
                vec![ScriptValue::Int(2), ScriptValue::Int(drop_id)],
                &host,
            )
            .expect("PickupDrop fail");
        assert!(!table_bool(&failed_pickup, "ok"));

        // Now allow transaction -> Bob picks up atomically (Alice persisted=2, Bob persisted=3)
        fault_db.fail_transactions.store(false, Ordering::SeqCst);
        let ok_pickup = rt
            .call_export(
                "americasm-inventory",
                "PickupDrop",
                vec![ScriptValue::Int(2), ScriptValue::Int(drop_id)],
                &host,
            )
            .expect("PickupDrop ok");
        assert!(table_bool(&ok_pickup, "ok"));

        // Retry of completed pickup is idempotent (no duplicate credit)
        let retry_pickup = rt
            .call_export(
                "americasm-inventory",
                "PickupDrop",
                vec![ScriptValue::Int(2), ScriptValue::Int(drop_id)],
                &host,
            )
            .expect("PickupDrop retry");
        assert!(!table_bool(&retry_pickup, "ok"));
    }

    // Reload a fresh runtime against the same SQLite DB and confirm conservation: Alice=2, Bob=3!
    {
        let host = InMemoryHostApi::new();
        host.set_player_identifier(PlayerId(1), "cta:alice".to_owned());
        host.set_player_identifier(PlayerId(2), "cta:bob".to_owned());
        let mut rt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
        rt.set_db_bridge(Some(Arc::new(db.handle())));
        start_resources(&mut rt, &host, &["americasm-lib", "americasm-inventory"]);

        let alice_inv = rt
            .call_export(
                "americasm-inventory",
                "GetInventory",
                vec![ScriptValue::Int(1)],
                &host,
            )
            .expect("GetInventory alice");
        let bob_inv = rt
            .call_export(
                "americasm-inventory",
                "GetInventory",
                vec![ScriptValue::Int(2)],
                &host,
            )
            .expect("GetInventory bob");

        let extract_medkits = |inv: &ScriptValue| -> i64 {
            if let ScriptValue::Map(m) = inv
                && let Some(ScriptValue::Map(items)) = m.get("items")
                && let Some(ScriptValue::Int(q)) = items.get("medkit")
            {
                return *q;
            }
            0
        };
        assert_eq!(extract_medkits(&alice_inv), 2);
        assert_eq!(extract_medkits(&bob_inv), 3);
    }

    db.shutdown().expect("shutdown");
    cleanup_db(&path);
}

#[test]
fn d01_d05_d06_d07_garage_pending_compensation_row_check_and_bucket_isolation() {
    let path = temp_db_path("d01_d07_garage");
    cleanup_db(&path);
    let (mut db, _) = ServerDb::open(&path, None, None, None).expect("open db");
    let handle = db.handle();
    let fault_db = Arc::new(FaultDbBridge::new(handle.clone()));
    let econ = Arc::new(FaultEconomy::new());
    econ.set(1, "bank", 100_000);

    let host = InMemoryHostApi::new();
    host.set_player_identifier(PlayerId(1), "cta:driver".to_owned());
    host.set_player_routing_bucket("test", PlayerId(1), 7)
        .expect("set bucket");
    host.set_kvp_bridge(Some(Arc::new(handle.clone())));

    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
    rt.set_db_bridge(Some(fault_db.clone()));
    rt.set_kvp_bridge(Some(Arc::new(handle.clone())));
    rt.set_economy_bridge(Some(econ.clone()));
    let mut coords = HashMap::new();
    coords.insert(PlayerId(1), [-5365.0, 3468.0, 66.8]);
    rt.sync_host_cache(coords, Vec::new());
    start_resources(
        &mut rt,
        &host,
        &["americasm-lib", "americasm-economy", "americasm-garage"],
    );

    // D01 + D05: Fail BOTH garage insert AND bank refund -> must persist refund_pending in KVP,
    // never claim refunded, and credit ONCE when economy recovers!
    fault_db.fail_garage_inserts.store(true, Ordering::SeqCst);
    econ.fail_credits.store(true, Ordering::SeqCst);

    let handled = rt
        .dispatch_command(
            PlayerId(1),
            "garage",
            &[
                "buy".to_owned(),
                "sultan".to_owned(),
                "harbor_central".to_owned(),
            ],
            "/garage buy sultan harbor_central",
            &host,
        )
        .expect("garage buy command");
    assert!(handled);

    let pending = rt
        .call_export(
            "americasm-garage",
            "GetPendingCompensations",
            vec![ScriptValue::Int(1)],
            &host,
        )
        .expect("GetPendingCompensations");
    assert_eq!(table_str(&pending, "status"), "refund_pending");
    let spent = 100_000 - econ.get(1, "bank");
    assert!(
        spent > 0,
        "bank should have been debited before insert failed"
    );

    // Confirm KVP persisted in real SQLite WAL
    let kvp_val = handle
        .get_kvp("americasm-garage", "garage_tx:cta:driver")
        .expect("get_kvp");
    assert!(
        matches!(kvp_val, Some(KvpValue::String(ref s)) if s.starts_with("refund_pending|")),
        "unexpected kvp_val: {kvp_val:?}"
    );

    // Restore economy & DB -> reconcile ONCE, verify exact balance restored & zero double refund!
    fault_db.fail_garage_inserts.store(false, Ordering::SeqCst);
    econ.fail_credits.store(false, Ordering::SeqCst);

    let recon1 = rt
        .call_export(
            "americasm-garage",
            "ReconcilePendingRefunds",
            vec![ScriptValue::Int(1)],
            &host,
        )
        .expect("ReconcilePendingRefunds 1");
    assert!(table_bool(&recon1, "ok"));
    assert_eq!(table_str(&recon1, "status"), "refunded");
    assert_eq!(econ.get(1, "bank"), 100_000);

    let recon2 = rt
        .call_export(
            "americasm-garage",
            "ReconcilePendingRefunds",
            vec![ScriptValue::Int(1)],
            &host,
        )
        .expect("ReconcilePendingRefunds 2");
    assert_eq!(table_str(&recon2, "status"), "none");
    assert_eq!(
        econ.get(1, "bank"),
        100_000,
        "reconcile must never double-credit"
    );

    // Register a car cleanly, spawn in bucket 7, then verify D06: ToggleLock & StoreVehicle reject
    // when DB UPDATE fails (never mutating memory or deleting vehicle).
    let reg = rt
        .call_export(
            "americasm-garage",
            "RegisterVehicle",
            vec![
                ScriptValue::Int(1),
                ScriptValue::Str("sultan".to_owned()),
                ScriptValue::Str("TEST01".to_owned()),
                ScriptValue::Str("harbor_central".to_owned()),
            ],
            &host,
        )
        .expect("RegisterVehicle");
    assert!(table_bool(&reg, "ok"));

    rt.sync_routing_buckets(HashMap::from([(PlayerId(1), 7)]));
    let sp = rt
        .call_export(
            "americasm-garage",
            "SpawnVehicle",
            vec![
                ScriptValue::Int(1),
                ScriptValue::Str("TEST01".to_owned()),
                ScriptValue::Str("harbor_central".to_owned()),
            ],
            &host,
        )
        .expect("SpawnVehicle");
    assert!(table_bool(&sp, "ok"));
    // Mirror the live spawned vehicle into the Lua runtime's tracked vehicle table (just as
    // `Server` does when accepting `WorldOp::SpawnVehicle`) so `GetSpawnedVehicleState(netId)`
    // returns the real `{ pos, bucket: 7, seats }` snapshot (`SEC-MED-04`).
    let spawned_net_id = host
        .drain_world_ops()
        .into_iter()
        .find_map(|op| match op {
            americasm_scripting::ServerWorldOp::SpawnServerVehicle {
                net_id, pos, opts, ..
            } => Some((net_id, pos, opts.routing_bucket)),
            _ => None,
        })
        .expect("expected SpawnServerVehicle world op");
    assert_eq!(spawned_net_id.2, 7, "vehicle should spawn in bucket 7");
    rt.track_spawned_vehicle(
        "americasm-garage",
        spawned_net_id.0,
        spawned_net_id.1,
        spawned_net_id.2,
    );

    // Fail UPDATE -> ToggleLock & StoreVehicle must both return ok=false!
    fault_db.fail_garage_updates.store(true, Ordering::SeqCst);
    let lock_fail = rt
        .call_export(
            "americasm-garage",
            "ToggleLock",
            vec![ScriptValue::Int(1), ScriptValue::Str("TEST01".to_owned())],
            &host,
        )
        .expect("ToggleLock fail");
    assert!(!table_bool(&lock_fail, "ok"));

    let store_fail = rt
        .call_export(
            "americasm-garage",
            "StoreVehicle",
            vec![
                ScriptValue::Int(1),
                ScriptValue::Str("TEST01".to_owned()),
                ScriptValue::Str("harbor_central".to_owned()),
            ],
            &host,
        )
        .expect("StoreVehicle fail");
    assert!(!table_bool(&store_fail, "ok"));

    // Recover UPDATE: first verify SEC-MED-04 cross-bucket store is DENIED when player moves to
    // bucket 42 while the live vehicle remains in bucket 7 (`GetSpawnedVehicleState().bucket`).
    fault_db.fail_garage_updates.store(false, Ordering::SeqCst);
    host.set_player_routing_bucket("test", PlayerId(1), 42)
        .expect("set cross bucket");
    rt.sync_routing_buckets(HashMap::from([(PlayerId(1), 42)]));
    let store_cross_bucket = rt
        .call_export(
            "americasm-garage",
            "StoreVehicle",
            vec![
                ScriptValue::Int(1),
                ScriptValue::Str("TEST01".to_owned()),
                ScriptValue::Str("harbor_central".to_owned()),
            ],
            &host,
        )
        .expect("StoreVehicle cross-bucket");
    assert!(
        !table_bool(&store_cross_bucket, "ok"),
        "SEC-MED-04: player in bucket 42 must NOT store live vehicle in bucket 7: {store_cross_bucket:?}"
    );
    host.set_player_routing_bucket("test", PlayerId(1), 7)
        .expect("restore bucket 7");
    rt.sync_routing_buckets(HashMap::from([(PlayerId(1), 7)]));
    let store_ok = rt
        .call_export(
            "americasm-garage",
            "StoreVehicle",
            vec![
                ScriptValue::Int(1),
                ScriptValue::Str("TEST01".to_owned()),
                ScriptValue::Str("harbor_central".to_owned()),
            ],
            &host,
        )
        .expect("StoreVehicle ok");
    assert!(table_bool(&store_ok, "ok"));

    db.shutdown().expect("shutdown");
    cleanup_db(&path);
}

#[test]
fn d04_d05_shops_styling_order_correlation_and_durable_pending_refunds() {
    let path = temp_db_path("d04_d05_shops");
    cleanup_db(&path);
    let (mut db, _) = ServerDb::open(&path, None, None, None).expect("open db");
    let handle = db.handle();
    let fault_db = Arc::new(FaultDbBridge::new(handle.clone()));
    let econ = Arc::new(FaultEconomy::new());
    econ.set(1, "cash", 5_000);

    let host = InMemoryHostApi::new();
    host.set_player_identifier(PlayerId(1), "cta:shopper".to_owned());
    host.set_kvp_bridge(Some(Arc::new(handle.clone())));
    host.set_shop_zones(vec![ShopZone {
        id: "downtown_clothing_1".to_owned(),
        name: "Downtown Boutique".to_owned(),
        kind: ShopKind::Clothing,
        pos: [-5333.0, 3481.0, 66.8],
        radius: 12.0,
    }]);

    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
    rt.set_db_bridge(Some(fault_db.clone()));
    rt.set_kvp_bridge(Some(Arc::new(handle.clone())));
    rt.set_economy_bridge(Some(econ.clone()));
    let mut coords = HashMap::new();
    coords.insert(PlayerId(1), [-5333.0, 3481.0, 66.8]);
    rt.sync_host_cache(
        coords,
        vec![(
            BagTarget::Player(PlayerId(1)),
            "character:appearance".to_owned(),
            BagValue::Str(r#"{"first":"Alex","last":"Doe","locked":true}"#.to_owned()),
        )],
    );
    start_resources(
        &mut rt,
        &host,
        &[
            "americasm-lib",
            "americasm-economy",
            "americasm-inventory",
            "americasm-shops",
        ],
    );

    // D04: Place a styling order, reject mismatched orderId, confirm once with exact orderId,
    // verify second confirmation cannot double-charge!
    let order_res = rt
        .call_export(
            "americasm-shops",
            "purchaseItem",
            vec![
                ScriptValue::Int(1),
                ScriptValue::Str("outfit_street".to_owned()),
                ScriptValue::Int(1),
            ],
            &host,
        )
        .expect("purchaseItem styling");
    assert!(table_bool(&order_res, "ok"));
    assert_eq!(
        econ.get(1, "cash"),
        5_000,
        "styling must not charge before confirmation"
    );

    let wrong = rt
        .call_export(
            "americasm-shops",
            "ConfirmStylingOrder",
            vec![
                ScriptValue::Int(1),
                ScriptValue::Str("style:1:999".to_owned()),
            ],
            &host,
        )
        .expect("ConfirmStylingOrder wrong");
    assert!(!table_bool(&wrong, "ok"));
    assert_eq!(econ.get(1, "cash"), 5_000);

    let confirm1 = rt
        .call_export(
            "americasm-shops",
            "ConfirmStylingOrder",
            vec![
                ScriptValue::Int(1),
                ScriptValue::Str("style:1:1".to_owned()),
            ],
            &host,
        )
        .expect("ConfirmStylingOrder exact");
    assert!(table_bool(&confirm1, "ok"));
    let after_styling = econ.get(1, "cash");
    assert!(after_styling < 5_000);

    // Duplicate confirmation cannot double-debit!
    let confirm2 = rt
        .call_export(
            "americasm-shops",
            "ConfirmStylingOrder",
            vec![
                ScriptValue::Int(1),
                ScriptValue::Str("style:1:1".to_owned()),
            ],
            &host,
        )
        .expect("ConfirmStylingOrder duplicate");
    assert!(!table_bool(&confirm2, "ok"));
    assert_eq!(econ.get(1, "cash"), after_styling);

    // D05: Move to convenience shop, fail inventory query AND economy refund -> pending refund
    // persisted in KVP, response does NOT claim refunded, and reconciles ONCE on recovery!
    let mut conv_coords = HashMap::new();
    conv_coords.insert(PlayerId(1), [-5348.0, 3505.0, 66.8]);
    rt.sync_host_cache(conv_coords, Vec::new());
    fault_db.fail_queries.store(true, Ordering::SeqCst);
    econ.fail_credits.store(true, Ordering::SeqCst);

    let buy_fail = rt
        .call_export(
            "americasm-shops",
            "purchaseItem",
            vec![
                ScriptValue::Int(1),
                ScriptValue::Str("item_water".to_owned()),
                ScriptValue::Int(1),
            ],
            &host,
        )
        .expect("purchaseItem fail grant + fail refund");
    assert!(!table_bool(&buy_fail, "ok"));
    let msg = table_str(&buy_fail, "message");
    assert!(
        msg.contains("refund pending"),
        "must report refund pending instead of claiming refunded: {msg}"
    );
    assert!(
        !msg.contains("payment refunded"),
        "must never falsely claim refunded: {msg}"
    );

    let pending_refund = rt
        .call_export(
            "americasm-shops",
            "GetPendingRefunds",
            vec![ScriptValue::Int(1)],
            &host,
        )
        .expect("GetPendingRefunds");
    assert!(table_int(&pending_refund, "amount") > 0);
    assert!(econ.get(1, "cash") < after_styling);

    // Economy recovers -> reconcile credits ONCE and clears pending refund!
    fault_db.fail_queries.store(false, Ordering::SeqCst);
    econ.fail_credits.store(false, Ordering::SeqCst);
    let recon1 = rt
        .call_export(
            "americasm-shops",
            "ReconcilePendingRefunds",
            vec![ScriptValue::Int(1)],
            &host,
        )
        .expect("ReconcilePendingRefunds 1");
    assert!(table_bool(&recon1, "ok"));
    assert_eq!(table_str(&recon1, "status"), "refunded");
    assert_eq!(econ.get(1, "cash"), after_styling);

    let recon2 = rt
        .call_export(
            "americasm-shops",
            "ReconcilePendingRefunds",
            vec![ScriptValue::Int(1)],
            &host,
        )
        .expect("ReconcilePendingRefunds 2");
    assert_eq!(table_str(&recon2, "status"), "none");
    assert_eq!(econ.get(1, "cash"), after_styling);

    db.shutdown().expect("shutdown");
    cleanup_db(&path);
}

#[test]
fn d03_garage_failed_read_never_caches_empty_over_persisted_vehicles() {
    let path = temp_db_path("d03_garage_read_fail");
    cleanup_db(&path);
    let (mut db, _) = ServerDb::open(&path, None, None, None).expect("open db");
    let handle = db.handle();

    // Seed one vehicle in SQLite.
    {
        let host = InMemoryHostApi::new();
        host.set_player_identifier(PlayerId(1), "cta:owner".to_owned());
        let mut rt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
        rt.set_db_bridge(Some(Arc::new(handle.clone())));
        start_resources(&mut rt, &host, &["americasm-lib", "americasm-garage"]);
        let reg = rt
            .call_export(
                "americasm-garage",
                "RegisterVehicle",
                vec![
                    ScriptValue::Int(1),
                    ScriptValue::Str("sultan".to_owned()),
                    ScriptValue::Str("KEEP01".to_owned()),
                    ScriptValue::Str("harbor_central".to_owned()),
                ],
                &host,
            )
            .expect("RegisterVehicle");
        assert!(table_bool(&reg, "ok"));
    }

    // Boot fresh runtime where initial garage DB read fails: mutations must be refused and
    // an empty table must NOT be cached; once DB recovers, KEEP01 is visible again!
    {
        let fault_db = Arc::new(FaultDbBridge::new(handle.clone()));
        let host = InMemoryHostApi::new();
        host.set_player_identifier(PlayerId(1), "cta:owner".to_owned());
        let mut rt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
        rt.set_db_bridge(Some(fault_db.clone()));
        start_resources(&mut rt, &host, &["americasm-lib", "americasm-garage"]);

        fault_db.fail_queries.store(true, Ordering::SeqCst);
        let reg_during_outage = rt
            .call_export(
                "americasm-garage",
                "RegisterVehicle",
                vec![
                    ScriptValue::Int(1),
                    ScriptValue::Str("comet".to_owned()),
                    ScriptValue::Str("NEW02".to_owned()),
                    ScriptValue::Str("harbor_central".to_owned()),
                ],
                &host,
            )
            .expect("RegisterVehicle during outage");
        assert!(!table_bool(&reg_during_outage, "ok"));

        // DB recovers -> KEEP01 must be loaded cleanly (not hidden by a cached `{}`)!
        fault_db.fail_queries.store(false, Ordering::SeqCst);
        let owned = rt
            .call_export(
                "americasm-garage",
                "GetOwnedVehicles",
                vec![ScriptValue::Int(1)],
                &host,
            )
            .expect("GetOwnedVehicles after recovery");
        match owned {
            ScriptValue::Map(m) => {
                assert!(
                    m.contains_key("KEEP01"),
                    "persisted vehicle KEEP01 must appear after DB recovery, got: {m:?}"
                );
            }
            other => panic!("expected map of owned vehicles, got {other:?}"),
        }
    }

    db.shutdown().expect("shutdown");
    cleanup_db(&path);
}

/// `ALTER TABLE ... MODIFY / CHANGE` from MySQL-style scripts on the server's Lua connection: the
/// table is rebuilt in one transaction, keeps its rows, keys and indexes (and the rows other tables
/// point at), and a failing change leaves it as it was.
#[test]
fn mysql_modify_and_change_column_rebuild_the_table_or_change_nothing() {
    use americasm_scripting::mysql_compat::{
        MYSQL_SHARED_RESOURCE, MySqlParams, translate_mysql, translate_mysql_column_change,
    };
    let path = temp_db_path("mysql_modify");
    cleanup_db(&path);
    let (mut db, _) = ServerDb::open(&path, None, None, None).expect("open db");
    let handle = db.handle();
    let run = |sql: &str| {
        let t = translate_mysql(sql, &MySqlParams::None).unwrap_or_else(|e| panic!("{sql}: {e}"));
        if t.verb.is_query() {
            handle.query(MYSQL_SHARED_RESOURCE, &t.sql, &[]).map(|_| 0)
        } else {
            handle.execute(MYSQL_SHARED_RESOURCE, &t.sql, &[])
        }
    };
    let change = |sql: &str| {
        let c = translate_mysql_column_change(sql)
            .expect("a column change")
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
        handle.change_column(MYSQL_SHARED_RESOURCE, &c)
    };
    let scalar = |sql: &str| {
        let t = translate_mysql(sql, &MySqlParams::None).expect(sql);
        let rows = handle.query(MYSQL_SHARED_RESOURCE, &t.sql, &[]).expect(sql);
        rows[0][0].1.clone()
    };

    for sql in [
        "CREATE TABLE users (id int(11) NOT NULL AUTO_INCREMENT, identifier varchar(60) NOT NULL, money int(11) DEFAULT 0, note varchar(10), PRIMARY KEY (id), UNIQUE KEY identifier (identifier))",
        "CREATE INDEX idx_money ON users (money)",
        "CREATE TABLE vehicles (plate varchar(8) NOT NULL, owner int(11) NOT NULL, FOREIGN KEY (owner) REFERENCES users (id))",
        "INSERT INTO users (identifier, money, note) VALUES ('a', 100, 'hi')",
        "INSERT INTO users (identifier, money) VALUES ('b', NULL)",
        "INSERT INTO vehicles (plate, owner) VALUES ('AB123', 1)",
    ] {
        run(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }

    // 'b' has no money, so NOT NULL fails: nothing changes.
    let err = change("ALTER TABLE users MODIFY money BIGINT NOT NULL DEFAULT 5").unwrap_err();
    assert!(err.contains("nothing changed"), "{err}");
    run("INSERT INTO users (identifier) VALUES ('c')").expect("old default still applies");
    assert_eq!(
        scalar("SELECT money FROM users WHERE identifier = 'c'"),
        DbValue::Int(0)
    );

    run("UPDATE users SET money = 0 WHERE money IS NULL").expect("fill");
    change("ALTER TABLE users MODIFY money BIGINT NOT NULL DEFAULT 5").expect("modify");
    run("INSERT INTO users (identifier) VALUES ('d')").expect("insert after modify");
    assert_eq!(
        scalar("SELECT money FROM users WHERE identifier = 'd'"),
        DbValue::Int(5)
    );
    assert_eq!(
        scalar("SELECT id FROM users WHERE identifier = 'd'"),
        DbValue::Int(4)
    );
    assert!(run("INSERT INTO users (identifier, money) VALUES ('e', NULL)").is_err());
    assert!(
        run("INSERT INTO users (identifier) VALUES ('a')").is_err(),
        "UNIQUE kept"
    );

    change("ALTER TABLE users CHANGE note memo TEXT NOT NULL DEFAULT ''").unwrap_err();
    run("UPDATE users SET note = '' WHERE note IS NULL").expect("fill notes");
    change("ALTER TABLE users CHANGE `note` `memo` TEXT NOT NULL DEFAULT '' AFTER id")
        .expect("change");
    assert_eq!(
        scalar("SELECT memo FROM users WHERE identifier = 'a'"),
        DbValue::Text("hi".to_owned())
    );
    assert!(run("SELECT note FROM users").is_err());
    change("ALTER TABLE users MODIFY id INT(11) NOT NULL AUTO_INCREMENT").expect("modify id");
    run("INSERT INTO users (identifier) VALUES ('f')").expect("insert numbered");
    assert_eq!(
        scalar("SELECT id FROM users WHERE identifier = 'f'"),
        DbValue::Int(5)
    );
    assert_eq!(
        scalar("SELECT COUNT(*) FROM vehicles WHERE owner = 1"),
        DbValue::Int(1)
    );
    assert!(
        run("INSERT INTO vehicles (plate, owner) VALUES ('ZZ999', 999)").is_err(),
        "foreign keys are enforced again after a change"
    );

    assert!(change("ALTER TABLE users MODIFY nope INT").is_err());
    assert!(change("ALTER TABLE missing MODIFY a INT").is_err());

    // The index and the vehicle's reference survive the rebuilds.
    let conn = rusqlite::Connection::open(&path).expect("read db");
    let index: String = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'index' AND name = 'res_mysql__idx_money'",
            [],
            |row| row.get(0),
        )
        .expect("index kept");
    assert!(index.contains("res_mysql__users"), "{index}");
    let leftover: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE name LIKE '%amrebuild%'",
            [],
            |row| row.get(0),
        )
        .expect("count");
    assert_eq!(leftover, 0);
    let broken: i64 = conn
        .query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |row| {
            row.get(0)
        })
        .expect("fk check");
    assert_eq!(broken, 0);
    drop(conn);

    db.shutdown().expect("shutdown");
    cleanup_db(&path);
}
