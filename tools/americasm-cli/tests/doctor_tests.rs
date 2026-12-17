use std::fs;
use std::path::PathBuf;

use americasm_cli::{has_errors, run_doctor};

fn tmp(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("am_doctor_{tag}_{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

fn res(root: &std::path::Path, dir: &str, name: &str, deps: &[&str]) {
    let d = root.join(dir);
    fs::create_dir_all(&d).unwrap();
    let deps: Vec<String> = deps.iter().map(|x| format!("\"{x}\"")).collect();
    fs::write(
        d.join("resource.toml"),
        format!(
            "[resource]\nname = \"{name}\"\nversion = \"1.0.0\"\ndependencies = [{}]\n",
            deps.join(",")
        ),
    )
    .unwrap();
}

#[test]
fn clean_dir_has_no_errors() {
    let r = tmp("clean");
    res(&r, "a", "a", &[]);
    res(&r, "b", "b", &["a"]);
    assert!(!has_errors(&run_doctor(&r)), "{:?}", run_doctor(&r));
}

#[test]
fn reports_duplicates_cycles_globs_and_oversize() {
    let r = tmp("bad");
    res(&r, "a", "a", &["b"]);
    res(&r, "b", "b", &["a"]);
    res(&r, "dup1", "same", &[]);
    res(&r, "dup2", "same", &[]);
    fs::create_dir_all(r.join("fx")).unwrap();
    fs::write(
        r.join("fx/fxmanifest.lua"),
        "fx_version 'cerulean'\nfiles { 'a/**/b/**/c/**/d/**/e/**/f/**' }\n",
    )
    .unwrap();
    fs::create_dir_all(r.join("big")).unwrap();
    fs::write(r.join("big/resource.toml"), vec![b'#'; 1024 * 1024 + 1]).unwrap();
    fs::create_dir_all(r.join(" sp ")).unwrap();
    let out: Vec<String> = run_doctor(&r).iter().map(|f| f.to_string()).collect();
    let all = out.join("\n");
    for needle in [
        "duplicate resource name",
        "dependency problem",
        "pathological glob",
        "manifest larger",
        "invalid resource folder name",
    ] {
        assert!(all.contains(needle), "missing {needle} in:\n{all}");
    }
}

#[cfg(unix)]
#[test]
fn reports_symlinks() {
    let r = tmp("sym");
    res(&r, "a", "a", &[]);
    std::os::unix::fs::symlink("/etc", r.join("a/link")).unwrap();
    assert!(run_doctor(&r).iter().any(|f| f.message.contains("symlink")));
}

#[test]
fn cli_doctor_reports_one_line_per_check_for_port_resources_db_and_firewall() {
    use std::net::UdpSocket;
    use std::process::Command;

    let dir = tmp("cli_doctor_ok");
    let res_dir = dir.join("resources");
    fs::create_dir_all(&res_dir).unwrap();
    res(&res_dir, "demo", "demo", &[]);
    let probe = UdpSocket::bind("127.0.0.1:0").unwrap();
    let free_port = probe.local_addr().unwrap().port();
    drop(probe);

    fs::write(
        dir.join("server.toml"),
        format!(
            "[server]\nname = \"Doctor Test\"\nbind = \"127.0.0.1:{free_port}\"\n[resources]\nresources_dir = \"resources\"\nenabled_resources = [\"demo\"]\n"
        ),
    )
    .unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_americasm-cli"))
        .args(["doctor", &dir.display().to_string()])
        .env_remove("AMERICASM_DATABASE_URL")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "doctor should succeed on healthy server dir:\n{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    for needle in [
        "udp-port",
        "resources-dir",
        "resources",
        "database",
        "firewall",
    ] {
        assert!(
            stdout.contains(needle),
            "doctor output missing '{needle}' check:\n{stdout}"
        );
    }

    // Now occupy the UDP port and list a missing resource + unreachable DB -> FAIL lines + non-zero exit.
    let busy = UdpSocket::bind(format!("127.0.0.1:{free_port}")).unwrap();
    fs::write(
        dir.join("server.toml"),
        format!(
            "[server]\nname = \"Doctor Fail\"\nbind = \"127.0.0.1:{free_port}\"\ndatabase_url = \"postgres://u:pw@127.0.0.1:1/db\"\n[resources]\nresources_dir = \"resources\"\nenabled_resources = [\"missing-res\"]\n"
        ),
    )
    .unwrap();
    let fail_out = Command::new(env!("CARGO_BIN_EXE_americasm-cli"))
        .args(["doctor", &dir.display().to_string()])
        .env_remove("AMERICASM_DATABASE_URL")
        .output()
        .unwrap();
    drop(busy);

    let fail_stdout = String::from_utf8_lossy(&fail_out.stdout);
    assert!(
        !fail_out.status.success(),
        "doctor must exit non-zero when checks FAIL:\n{fail_stdout}"
    );
    assert!(
        fail_stdout.contains("FAIL")
            && fail_stdout.contains(&free_port.to_string())
            && fail_stdout.contains("missing-res")
            && fail_stdout.contains("database")
            && !fail_stdout.contains("pw@"),
        "doctor failure output must report busy port, missing resource, and redacted DB failure:\n{fail_stdout}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn cli_init_supports_freeroam_and_roleplay_templates() {
    use std::process::Command;

    let freeroam_dir = tmp("init_freeroam");
    let out = Command::new(env!("CARGO_BIN_EXE_americasm-cli"))
        .args([
            "init",
            "--template",
            "freeroam",
            &freeroam_dir.display().to_string(),
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "init --template freeroam failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let freeroam_toml = fs::read_to_string(freeroam_dir.join("server.toml")).unwrap();
    assert!(
        freeroam_toml.contains("AmericasM 3.0 Official Server")
            && freeroam_toml.contains("preset = \"freeroam\"")
            && freeroam_toml.contains("americasm-map-markers"),
        "freeroam template missing expected defaults:\n{freeroam_toml}"
    );

    let rp_dir = tmp("init_roleplay");
    let rp_out = Command::new(env!("CARGO_BIN_EXE_americasm-cli"))
        .args([
            "init",
            "--template",
            "roleplay",
            &rp_dir.display().to_string(),
        ])
        .output()
        .unwrap();
    assert!(
        rp_out.status.success(),
        "init --template roleplay failed:\n{}\n{}",
        String::from_utf8_lossy(&rp_out.stdout),
        String::from_utf8_lossy(&rp_out.stderr)
    );

    // Must copy templates/asx-rp-starter/ byte-for-byte without editing it.
    let starter = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../templates/asx-rp-starter");
    for file in ["server.toml", "README.md"] {
        assert_eq!(
            fs::read(rp_dir.join(file)).unwrap(),
            fs::read(starter.join(file)).unwrap(),
            "roleplay init must copy templates/asx-rp-starter/{file} as-is"
        );
    }

    let _ = fs::remove_dir_all(&freeroam_dir);
    let _ = fs::remove_dir_all(&rp_dir);
}

#[test]
fn checks_to_json_reports_failure_and_escapes() {
    use americasm_cli::doctor::{checks_to_json, run_server_doctor};
    let checks = run_server_doctor(std::path::Path::new("definitely/missing\"dir"));
    let js = checks_to_json(&checks);
    assert!(js.starts_with("{\"ok\":false,"), "{js}");
    assert!(
        js.contains("\"status\":\"fail\",\"name\":\"server-dir\""),
        "{js}"
    );
    assert!(js.contains("missing\\\"dir"), "{js}");
}

#[test]
fn reports_data_file_entries_and_that_they_are_not_applied() {
    let r = tmp("datafile");
    let d = r.join("cars");
    fs::create_dir_all(d.join("data")).unwrap();
    fs::write(
        d.join("fxmanifest.lua"),
        "fx_version 'cerulean'\nfiles { 'data/*.meta' }\ndata_file 'HANDLING_FILE' 'data/handling.meta'\n",
    )
    .unwrap();
    fs::write(
        d.join("data/handling.meta"),
        "<CHandlingDataMgr><HandlingData><Item type=\"CHandlingData\"><handlingName>MYCAR</handlingName></Item></HandlingData></CHandlingDataMgr>",
    )
    .unwrap();
    let all: Vec<String> = run_doctor(&r).iter().map(|f| f.to_string()).collect();
    let all = all.join("\n");
    assert!(
        all.contains(
            "1 handling entries parsed (MYCAR); applied: no, handling data is not loaded yet"
        ),
        "{all}"
    );
}
