//! Track V3.7 — Ultra-Lightweight `americasm://connect/` Deep Link & HKCU Protocol tests.

use std::fs;
use std::path::Path;

use americasm_installer::{
    AMERICASM_SERVER_ENV, ConnectTarget, DEFAULT_AMERICASM_PORT, HKCU_PROTOCOL_KEY,
    build_game_launch_spec_with_server, build_hkcu_protocol_spec, hash_directory_tree_blake3,
    parse_americasm_deep_link,
};

#[test]
fn parses_valid_ipv4_ipv6_and_hostname_deep_links() {
    // IPv4 with explicit port
    assert_eq!(
        parse_americasm_deep_link("americasm://connect/203.0.113.42:30125").unwrap(),
        ConnectTarget {
            host: "203.0.113.42".to_owned(),
            port: 30125,
        }
    );

    // IPv4 portless -> defaults to 30120
    let t = parse_americasm_deep_link("americasm://connect/127.0.0.1").unwrap();
    assert_eq!(t.host, "127.0.0.1");
    assert_eq!(t.port, DEFAULT_AMERICASM_PORT);
    assert_eq!(t.to_server_addr(), "127.0.0.1:30120");

    // Hostname with port + uppercase normalization + optional trailing slash
    let h = parse_americasm_deep_link("AMERICASM://CONNECT/Play.Leonida-RP.gg:40120/").unwrap();
    assert_eq!(h.host, "play.leonida-rp.gg");
    assert_eq!(h.port, 40120);
    assert_eq!(h.to_server_addr(), "play.leonida-rp.gg:40120");

    // Hostname portless
    let h2 = parse_americasm_deep_link("americasm://connect/eu1.americasm.net").unwrap();
    assert_eq!(h2.host, "eu1.americasm.net");
    assert_eq!(h2.port, 30120);

    // IPv6 with port
    let v6 = parse_americasm_deep_link("americasm://connect/[2001:db8::1]:30199").unwrap();
    assert_eq!(v6.host, "2001:db8::1");
    assert_eq!(v6.port, 30199);
    assert_eq!(v6.to_server_addr(), "[2001:db8::1]:30199");

    // IPv6 portless
    let v6_def = parse_americasm_deep_link("americasm://connect/[::1]").unwrap();
    assert_eq!(v6_def.host, "::1");
    assert_eq!(v6_def.port, 30120);
    assert_eq!(v6_def.to_server_addr(), "[::1]:30120");
}

#[test]
fn rejects_command_injection_crlf_traversal_and_malformed_uris() {
    let malicious = [
        "",
        "http://connect/127.0.0.1:30120",
        "americasm://exec/calc.exe",
        "americasm://connect/",
        "americasm://connect/127.0.0.1:0",
        "americasm://connect/127.0.0.1:70000",
        "americasm://connect/127.0.0.1:abc",
        "americasm://connect/127.0.0.1:30120&calc.exe",
        "americasm://connect/127.0.0.1:30120|whoami",
        "americasm://connect/127.0.0.1:30120;rm",
        "americasm://connect/127.0.0.1:30120$(calc)",
        "americasm://connect/127.0.0.1:30120`id`",
        "americasm://connect/127.0.0.1:30120\" --evil",
        "americasm://connect/127.0.0.1:30120' --evil",
        "americasm://connect/127.0.0.1:30120 --flag",
        "americasm://connect/127.0.0.1:30120\r\nX-Injected: 1",
        "americasm://connect/127.0.0.1:30120\n",
        "americasm://connect/127.0.0.1:30120\0",
        "americasm://connect/..%2f..%2fetc",
        "americasm://connect/../127.0.0.1:30120",
        "americasm://connect/127.0.0.1:30120/extra/path",
        "americasm://connect/127.0.0.1:30120?token=abc",
        "americasm://connect/127.0.0.1:30120#frag",
        "americasm://connect/user@127.0.0.1:30120",
        "americasm://connect/2001:db8::1:30120", // unbracketed IPv6
        "americasm://connect/[::1",              // unclosed bracket
        "americasm://connect/999.999.999.999:30120",
        "americasm://connect/-badhost.com:30120",
        "americasm://connect/badhost-.com:30120",
    ];

    for bad in malicious {
        assert!(
            parse_americasm_deep_link(bad).is_err(),
            "expected deep link rejection for '{bad:?}'"
        );
    }
}

#[test]
fn hkcu_protocol_spec_and_isolated_launch_env_forwarding() {
    let spec = build_hkcu_protocol_spec(Path::new(r"K:\Larp Game\AmericasM-Setup.exe")).unwrap();
    assert_eq!(spec.root_key, HKCU_PROTOCOL_KEY);
    assert!(spec.root_key.starts_with("HKCU\\Software\\Classes\\"));
    assert_eq!(
        spec.command_value,
        r#""K:\Larp Game\AmericasM-Setup.exe" --connect-uri "%1""#
    );
    assert!(build_hkcu_protocol_spec(Path::new("bad\"quote\\setup.exe")).is_err());

    // Build an isolated temp runtime dir with SP `data/` and verify `AMERICASM_SERVER` forwarding
    // never touches SP `data/`.
    let root = std::env::temp_dir().join(format!(
        "americasm_deeplink_test_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let bin_dir = root.join("bin");
    let game_dir = root.join("game_files");
    let sp_data = root.join("data");
    fs::create_dir_all(&bin_dir).unwrap();
    fs::create_dir_all(&game_dir).unwrap();
    fs::create_dir_all(&sp_data).unwrap();
    fs::write(bin_dir.join("larp.exe"), b"MZ-stub").unwrap();
    fs::write(game_dir.join("game_scarlett_master.exe"), b"MZ-game").unwrap();
    fs::write(
        root.join("game-dir.txt"),
        game_dir.to_string_lossy().as_bytes(),
    )
    .unwrap();
    fs::write(sp_data.join("sp_save.bin"), b"SP-UNTOUCHED").unwrap();

    let sp_hash_before = hash_directory_tree_blake3(&sp_data).unwrap();

    let target = parse_americasm_deep_link("americasm://connect/play.americasm.gg:30120").unwrap();
    let launch = build_game_launch_spec_with_server(&root, Some(&target)).unwrap();
    assert_eq!(
        launch.env.get(AMERICASM_SERVER_ENV).map(String::as_str),
        Some("play.americasm.gg:30120")
    );
    assert_eq!(launch.env.get("LARP_MP").map(String::as_str), Some("0"));
    assert_eq!(
        launch.env.get("AMERICASM_MP").map(String::as_str),
        Some("1")
    );
    assert_eq!(launch.env.get("CTA_MP").map(String::as_str), Some("1"));

    let sp_hash_after = hash_directory_tree_blake3(&sp_data).unwrap();
    assert_eq!(sp_hash_before, sp_hash_after);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn protocol_handler_accepts_exactly_one_connect_uri_argument() {
    use americasm_installer::deeplink::protocol_handler_args_are_exact as exact;
    let v = |a: &[&str]| a.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
    assert!(exact(&v(&["--connect-uri", "americasm://connect/1.2.3.4"])).is_ok());
    assert!(exact(&v(&["--connect-uri=americasm://connect/1.2.3.4"])).is_ok());
    // What Windows produces when `%1` carries a raw quote: extra flags ride along.
    assert!(
        exact(&v(&[
            "--connect-uri",
            "americasm://connect/1.2.3.4",
            "--target",
            r"\\evil\share\g",
            "--pubkey",
            "aa",
        ]))
        .is_err()
    );
    assert!(
        exact(&v(&[
            "--target",
            "x",
            "--connect-uri",
            "americasm://connect/1.2.3.4"
        ]))
        .is_err()
    );
    assert!(exact(&v(&["--connect-uri"])).is_err());
    assert!(exact(&v(&[])).is_err());
    // The URI itself may not carry quotes, whitespace, controls or percent escapes.
    for bad in [
        "americasm://connect/1.2.3.4\" --target",
        "americasm://connect/1.2.3.4 --target",
        "americasm://connect/1.2.3.4\t",
        "americasm://connect/1.2.3.4%22",
        "americasm://connect/1.2.3.4\u{0}",
    ] {
        assert!(parse_americasm_deep_link(bad).is_err(), "{bad:?}");
    }
}
