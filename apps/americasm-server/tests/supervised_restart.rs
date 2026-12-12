//! Exercise the real supervising process and its loopback child. No game install needed.
use americasm_scripting::ScriptValue;
use americasm_server::admin_http_request;
use std::io::Write;
use std::net::TcpListener;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use std::{fs, thread};

struct Parent(Child);
impl Drop for Parent {
    fn drop(&mut self) {
        if self.0.try_wait().unwrap().is_none() {
            if let Some(mut pipe) = self.0.stdin.take() {
                let _ = writeln!(pipe, "quit");
            }
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                if self.0.try_wait().unwrap().is_some() {
                    return;
                }
                thread::sleep(Duration::from_millis(50));
            }
            self.0.kill().expect("stop test supervisor");
            self.0.wait().unwrap();
        }
    }
}

#[test]
fn scheduled_restart_replaces_the_worker_and_normal_quit_stops_the_parent() {
    let dir = std::env::temp_dir().join(format!("g7-schedule-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    fs::create_dir(dir.join("resources")).unwrap();
    fs::write(dir.join("server.toml"),"[server]\nname=\"Restart test\"\nbind=\"127.0.0.1:0\"\n[visibility]\nvisibility=\"private\"\n").unwrap();
    let token = americasm_server::generate_admin_token();
    let addr = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let mut parent = Parent(
        Command::new(env!("CARGO_BIN_EXE_americasm-server"))
            .current_dir(&dir)
            .env("AMERICASM_ADMIN_API_TOKEN", &token)
            .env_remove("AMERICASM_DATABASE_URL")
            .env_remove("LARP_DATABASE_URL")
            .env_remove("AMERICASM_RCON_PASSWORD")
            .env_remove("LARP_RCON_PASSWORD")
            .args([
                "--supervise",
                "--non-interactive",
                "--admin-api-bind",
                &addr.to_string(),
                "--web-panel-bind",
                "off",
                "--asset-http-bind",
                "off",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let wait_for_worker = |child: &mut Child, old| {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            assert!(
                child.try_wait().unwrap().is_none(),
                "supervisor exited before worker was ready"
            );
            if let Ok((200, body)) =
                admin_http_request(addr, "GET", "/v1/supervisor", Some(&token), None)
                && let Ok(ScriptValue::Map(state)) = ScriptValue::from_json(&body)
                && let Some(ScriptValue::Int(pid)) = state.get("pid")
                && *pid != old
            {
                assert_eq!(state.get("crash_count"), Some(&ScriptValue::Int(0)));
                return *pid;
            }
            assert!(Instant::now() < deadline, "no replacement worker");
            thread::sleep(Duration::from_millis(80));
        }
    };
    let first = wait_for_worker(&mut parent.0, 0);
    let schedule =
        |body| admin_http_request(addr, "POST", "/v1/schedule", Some(&token), Some(body)).unwrap();
    assert_eq!(schedule(r#"{"enabled":true,"in_secs":0}"#).0, 400);
    assert_eq!(
        schedule(r#"{"enabled":true,"in_secs":45,"countdown_secs":[30]}"#).0,
        200
    );
    assert_eq!(schedule(r#"{"cancel":true}"#).0, 200);
    let (status, result) = schedule(
        r#"{"enabled":true,"in_secs":3,"countdown_secs":[3,1],"reason":"Scheduled maintenance"}"#,
    );
    assert_eq!(status, 200, "{result}");
    let second = wait_for_worker(&mut parent.0, first);
    assert_ne!(second, first);
    let (status, body) =
        admin_http_request(addr, "GET", "/v1/schedule", Some(&token), None).unwrap();
    assert_eq!(status, 200);
    assert!(body.contains(r#""enabled":false"#), "{body}");
    writeln!(parent.0.stdin.as_mut().unwrap(), "quit").unwrap();
    let deadline = Instant::now() + Duration::from_secs(6);
    loop {
        if let Some(status) = parent.0.try_wait().unwrap() {
            assert!(status.success());
            break;
        }
        assert!(
            Instant::now() < deadline,
            "explicit quit did not stop supervisor"
        );
        thread::sleep(Duration::from_millis(50));
    }
    fs::remove_dir_all(&dir).unwrap();
}
