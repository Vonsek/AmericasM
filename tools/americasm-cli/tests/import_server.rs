use std::{fs, path::PathBuf, process::Command};

#[test]
fn import_is_isolated_ordered_and_does_not_publish_credentials() {
    let source = std::env::temp_dir().join(format!("fivem-fixture-{}", std::process::id()));
    let output = source.with_extension("imported");
    let script = source.join("resources/[local]/bank");
    fs::create_dir_all(&script).unwrap();
    fs::write(
        script.join("fxmanifest.lua"),
        "fx_version 'cerulean'\ngame 'gta5'\nserver_script 'main.lua'\n",
    )
    .unwrap();
    fs::write(script.join("main.lua"), "MissingBankNative()\n").unwrap();
    let cfg = source.join("server.cfg");
    fs::write(&cfg, "setr lang \"sv SE\"\nensure oxmysql\nexec \"sub file.cfg\"\nensure [local]\nsv_licenseKey HIDE\n").unwrap();
    let nested = source.join("sub file.cfg");
    fs::write(
        &nested,
        "set mysql_connection_string \"HIDE\"\nsets title \"hello # world\"\n",
    )
    .unwrap();
    let adapters = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../resources");
    let sql = source.join("export.sql");
    fs::write(
        &sql,
        "CREATE TABLE users (id INT PRIMARY KEY); INSERT INTO users VALUES (7);",
    )
    .unwrap();
    let inspect = || {
        Command::new(env!("CARGO_BIN_EXE_americasm-cli"))
            .arg("inspect-fivem-config")
            .arg(&source)
            .output()
            .unwrap()
    };
    let plan = inspect();
    assert!(plan.status.success(), "{plan:?}");
    assert_eq!(String::from_utf8(plan.stdout).unwrap().trim(), "mysql");
    assert!(plan.stderr.is_empty());
    assert!(!output.exists());
    let run = || {
        Command::new(env!("CARGO_BIN_EXE_americasm-cli"))
            .arg("import-server")
            .arg(&source)
            .arg("--output")
            .arg(&output)
            .arg("--adapters")
            .arg(&adapters)
            .arg("--sql")
            .arg(&sql)
            .output()
            .unwrap()
    };
    let result = run();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(!script.join("resource.toml").exists());
    assert!(
        output
            .join("resources/[local]/bank/resource.toml")
            .is_file()
    );
    assert!(
        output
            .join("resources/americasm-mysql/resource.toml")
            .is_file()
    );
    let imported = fs::read_to_string(output.join("server.cfg")).unwrap();
    assert!(imported.contains("setr lang \"sv SE\""));
    assert!(
        imported.find("ensure americasm-mysql").unwrap()
            < imported.find("sets title \"hello # world\"").unwrap()
    );
    assert!(imported.find("sets title").unwrap() < imported.find("ensure [local]").unwrap());
    let json = fs::read_to_string(output.join("compat-report.json")).unwrap();
    assert!(!format!("{json}{imported}").contains("HIDE"));
    let report: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(report["version"], 1);
    assert_eq!(report["database_imported"], true);
    let db = rusqlite::Connection::open(output.join("americasm.db")).unwrap();
    assert_eq!(
        db.query_row("SELECT id FROM res_mysql__users", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        7
    );
    drop(db);
    assert!(imported.contains("visibility private"));
    assert!(imported.contains("bind 127.0.0.1:30120"));
    assert!(imported.contains("web_panel_bind 127.0.0.1:40120"));
    assert_eq!(report["resources"][0]["status"], "missing");
    assert_eq!(report["resources"][0]["missing"][0], "MissingBankNative");
    assert!(!run().status.success());
    assert_eq!(
        fs::read_to_string(output.join("server.cfg")).unwrap(),
        imported
    );
    fs::remove_dir_all(&output).unwrap();
    assert!(!imported.contains("builtin_character_creator false"));
    let result = Command::new(env!("CARGO_BIN_EXE_americasm-cli"))
        .arg("import-server")
        .arg(&source)
        .arg("--output")
        .arg(&output)
        .arg("--adapters")
        .arg(&adapters)
        .arg("--sql")
        .arg(&sql)
        .arg("--script-characters")
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    let cfg = fs::read_to_string(output.join("server.cfg")).unwrap();
    assert!(cfg.lines().any(|line| line == "builtin_character_creator false"));
    fs::remove_dir_all(&output).unwrap();
    for invalid in ["exec ../server.cfg", "exec server.cfg"] {
        fs::write(&nested, invalid).unwrap();
        assert!(!inspect().status.success());
        assert!(!run().status.success());
        assert!(!output.exists());
    }
    fs::remove_dir_all(source).unwrap();
}

#[test]
fn category_directives_keep_replaced_adapters_in_their_original_startup_slot() {
    let source = std::env::temp_dir().join(format!("fivem-group-{}", std::process::id()));
    let output = source.with_extension("imported");
    for name in [
        "[standalone]/[helpers]/spawnmanager",
        "[standalone]/normal",
        "[database]/oxmysql",
        "[database]/mysql-async",
    ] {
        let dir = source.join("resources").join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("fxmanifest.lua"),
            "fx_version 'cerulean'\ngame 'gta5'\n",
        )
        .unwrap();
    }
    fs::write(
        source.join("server.cfg"),
        "ensure pre\nexec groups.cfg\nensure post\nstop [helpers]\n",
    )
    .unwrap();
    fs::write(
        source.join("groups.cfg"),
        "ensure [database]\nsetr locale sv\nensure [standalone]\n",
    )
    .unwrap();
    let adapters = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../resources");
    let result = Command::new(env!("CARGO_BIN_EXE_americasm-cli"))
        .arg("import-server")
        .arg(&source)
        .arg("--output")
        .arg(&output)
        .arg("--adapters")
        .arg(adapters)
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    let cfg = fs::read_to_string(output.join("server.cfg")).unwrap();
    let commands: Vec<_> = cfg
        .lines()
        .filter(|line| !line.ends_with(']'))
        .take(6)
        .collect();
    assert_eq!(
        commands,
        [
            "ensure pre",
            "ensure americasm-mysql",
            "setr locale \"sv\"",
            "ensure americasm-spawnmanager",
            "ensure post",
            "stop americasm-spawnmanager",
        ]
    );
    assert!(cfg.contains("ensure americasm-spawnmanager\nensure [standalone]\nensure post"));
    assert!(
        output
            .join("resources/[standalone]/normal/resource.toml")
            .is_file()
    );
    assert!(
        output
            .join("resources/americasm-spawnmanager/resource.toml")
            .is_file()
    );
    assert!(
        output
            .join("replaced/spawnmanager/fxmanifest.lua")
            .is_file()
    );
    assert!(
        source
            .join("resources/[standalone]/[helpers]/spawnmanager/fxmanifest.lua")
            .is_file()
    );
    fs::remove_dir_all(output).unwrap();
    fs::remove_dir_all(source).unwrap();
}
