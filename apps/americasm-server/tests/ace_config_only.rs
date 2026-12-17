use americasm_scripting::ace::{AceEngine, AceOrigin};
use americasm_server::db::ServerDb;

fn temp_db_path(label: &str) -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    std::env::temp_dir().join(format!(
        "americasm_{label}_{}_{nanos}.sqlite",
        std::process::id()
    ))
}

#[test]
fn o01_sqlite_restart_removes_config_admin_and_preserves_independent_and_legacy_grants() {
    let path = temp_db_path("o01_ace_config_only");
    let _ = std::fs::remove_file(&path);

    // Seed an independently persisted grant before Boot 1 (simulates a pre-existing stored role).
    {
        let (mut db, _snap) = ServerDb::open(&path, None, None, None).expect("open seed db");
        db.enqueue_replace_ace(
            vec![(
                "identifier.cta:stored_mod".to_owned(),
                "group.mod".to_owned(),
            )],
            vec![("group.mod".to_owned(), "command.kick".to_owned(), true)],
        );
        db.flush().expect("flush seed");
        db.shutdown().expect("shutdown seed");
    }

    // Boot 1:
    // operation (adding group.vip), and persist ACE state.
    {
        let (mut db, snap) = ServerDb::open(&path, None, None, None).expect("open boot 1");
        let mut ace = AceEngine::new();
        ace.load_builtin_defaults();
        ace.load_persistent(&snap.ace_principals, &snap.ace_rules);
        ace.load_config(
            &[(
                "identifier.cta:cfg_admin".to_owned(),
                "group.admin".to_owned(),
            )],
            &[],
        );
        ace.load_config_admin_identities(&["cta:temp_owner".to_owned()]);

        assert!(ace.is_identity_allowed("cta:temp_owner", "admin.shutdown"));
        assert!(ace.is_identity_allowed("cta:cfg_admin", "command.ban"));
        assert!(ace.is_identity_allowed("cta:stored_mod", "command.kick"));

        // Unrelated persistent admin operation
        ace.add_principal("identifier.cta:vip_player", "group.vip", None)
            .expect("add vip principal");
        ace.add_ace("group.vip", "vip.queue", true, None)
            .expect("add vip ace");

        db.enqueue_replace_ace(ace.persistent_principals(), ace.persistent_rules());
        db.flush().expect("flush boot 1");
        db.shutdown().expect("shutdown boot 1");
    }

    // Boot 2 and Boot 3:
    for restart_idx in 1..=2 {
        let (mut db, snap) = ServerDb::open(&path, None, None, None)
            .unwrap_or_else(|e| panic!("open restart {restart_idx}: {e}"));
        let mut ace = AceEngine::new();
        ace.load_builtin_defaults();
        ace.load_persistent(&snap.ace_principals, &snap.ace_rules);
        ace.load_config(&[], &[]);
        ace.load_config_admin_identities(&[]);

        assert!(
            !ace.is_identity_allowed("cta:temp_owner", "admin.shutdown"),
            "restart {restart_idx}: removed config owner must lose all authority"
        );
        assert!(
            !ace.is_identity_allowed("cta:cfg_admin", "command.ban"),
            "restart {restart_idx}: removed config admin must lose all authority"
        );
        assert!(
            ace.is_identity_allowed("cta:stored_mod", "command.kick"),
            "restart {restart_idx}: independently stored mod role must remain"
        );
        assert!(
            ace.is_identity_allowed("cta:vip_player", "vip.queue"),
            "restart {restart_idx}: persisted runtime VIP grant must remain"
        );

        let view = ace.effective_permissions_for_identity("cta:stored_mod", "command.kick");
        assert!(view.allowed);
        assert!(
            view.principal_grants
                .iter()
                .any(|g| g.parent == "group.mod" && g.origin == AceOrigin::Persistent)
        );

        // Persist again to verify stability across consecutive restarts.
        db.enqueue_replace_ace(ace.persistent_principals(), ace.persistent_rules());
        db.flush().expect("flush restart");
        db.shutdown().expect("shutdown restart");
    }

    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(path.with_extension("sqlite-shm"));
}
