use super::{MockUpstream, PanelHarness, WebPanelConfig, raw_http_request};
use americasm_webpanel::AdminRole;

fn extract_cookie(headers: &str) -> String {
    let set_cookie = headers
        .lines()
        .find(|l| l.to_ascii_lowercase().starts_with("set-cookie:"))
        .expect("Set-Cookie present");
    set_cookie
        .split_once(':')
        .unwrap()
        .1
        .trim()
        .split(';')
        .next()
        .unwrap()
        .to_owned()
}

#[test]
fn rbac_roles_enforce_least_privilege_and_return_403_on_denial() {
    let mock = MockUpstream::start(|method, path, _, body| match (method, path) {
        ("GET", "/v1/status") => (
            200,
            r#"{"name":"Test","players":1,"max_players":64}"#.to_owned(),
        ),
        ("GET", p) if p.starts_with("/v1/players/history") => {
            (200, r#"[{"event_type":"join"}]"#.to_owned())
        }
        ("GET", "/v1/schedule") => (200, r#"{"enabled":false,"interval_mins":360}"#.to_owned()),
        ("POST", "/v1/schedule") => (200, format!(r#"{{"ok":true,"echo":{body}}}"#)),
        ("GET", "/v1/supervisor") => (
            200,
            r#"{"auto_restart_on_crash":true,"status":"healthy"}"#.to_owned(),
        ),
        ("POST", "/v1/supervisor") => (
            200,
            r#"{"auto_restart_on_crash":true,"backoff_secs":15}"#.to_owned(),
        ),
        ("POST", "/v1/warn") => (200, r#"{"ok":true,"warned":1}"#.to_owned()),
        ("POST", "/v1/ban") => (200, format!(r#"{{"ok":true,"banned":1,"body":{body}}}"#)),
        ("POST", "/v1/kick") => (200, r#"{"ok":true,"kicked":1}"#.to_owned()),
        ("POST", "/v1/resource/restart") => {
            (200, r#"{"ok":true,"resource":"americasm-chat"}"#.to_owned())
        }
        ("POST", "/v1/admins") | ("POST", "/v1/admins/delete") => {
            (200, r#"{"ok":true}"#.to_owned())
        }
        _ => (200, r#"{"ok":true}"#.to_owned()),
    });

    let cfg = WebPanelConfig::new(format!("http://{}", mock.addr), "owner-super-token-1234")
        .with_admin_account("alice_viewer", AdminRole::Viewer, "viewer-secret-token-1")
        .with_admin_account("bob_mod", AdminRole::Moderator, "mod-secret-token-2")
        .with_admin_account("carol_admin", AdminRole::Admin, "admin-secret-token-3");
    let panel = PanelHarness::start(cfg);

    // 1. Viewer: allowed on read-only GETs, denied (403) on moderation, admin ops, and /api/admins.
    let (st, hdrs, body) = raw_http_request(
        panel.addr,
        "POST",
        "/api/login",
        &[],
        Some(r#"{"username":"alice_viewer","token":"viewer-secret-token-1"}"#),
    )
    .unwrap();
    assert_eq!(st, 200);
    assert!(body.contains(r#""role":"viewer""#));
    let viewer_cookie = extract_cookie(&hdrs);

    let (st_ok, _, _) = raw_http_request(
        panel.addr,
        "GET",
        "/api/players/history?limit=10",
        &[("Cookie", &viewer_cookie)],
        None,
    )
    .unwrap();
    assert_eq!(st_ok, 200);

    for (method, path, payload) in [
        (
            "POST",
            "/api/warn",
            Some(r#"{"player_id":1,"reason":"stop"}"#),
        ),
        (
            "POST",
            "/api/kick",
            Some(r#"{"player_id":1,"reason":"stop"}"#),
        ),
        (
            "POST",
            "/api/ban",
            Some(r#"{"player_id":1,"reason":"stop","duration_secs":3600}"#),
        ),
        (
            "POST",
            "/api/resource/restart",
            Some(r#"{"resource":"americasm-chat"}"#),
        ),
        ("POST", "/api/schedule", Some(r#"{"enabled":true}"#)),
        ("GET", "/api/admins", None),
    ] {
        let (st_deny, _, deny_body) = raw_http_request(
            panel.addr,
            method,
            path,
            &[("Cookie", &viewer_cookie)],
            payload,
        )
        .unwrap();
        assert_eq!(
            st_deny, 403,
            "viewer must be denied 403 on {method} {path}: {deny_body}"
        );
        assert!(deny_body.contains("insufficient role"));
    }

    // 2. Moderator: allowed on warn/kick/timed-ban, denied (403) on resource/schedule/admins.
    let (st, _, body) = raw_http_request(
        panel.addr,
        "POST",
        "/api/warn",
        &[("Authorization", "Bearer mod-secret-token-2")],
        Some(r#"{"player_id":1,"reason":"watch speed"}"#),
    )
    .unwrap();
    assert_eq!(st, 200, "moderator warn must succeed: {body}");

    let (st_ban, _, ban_body) = raw_http_request(
        panel.addr,
        "POST",
        "/api/ban",
        &[("Authorization", "Bearer mod-secret-token-2")],
        Some(r#"{"player_id":1,"reason":"rdm","duration_secs":3600}"#),
    )
    .unwrap();
    assert_eq!(st_ban, 200);
    assert!(
        ban_body.contains(r#""minutes":60"#),
        "timed ban duration must be forwarded: {ban_body}"
    );

    for (method, path, payload) in [
        (
            "POST",
            "/api/resource/restart",
            Some(r#"{"resource":"americasm-chat"}"#),
        ),
        ("POST", "/api/schedule", Some(r#"{"enabled":true}"#)),
        ("POST", "/api/supervisor", Some(r#"{"backoff_secs":15}"#)),
        ("GET", "/api/admins", None),
    ] {
        let (st_deny, _, _) = raw_http_request(
            panel.addr,
            method,
            path,
            &[("Authorization", "Bearer mod-secret-token-2")],
            payload,
        )
        .unwrap();
        assert_eq!(
            st_deny, 403,
            "moderator must be denied 403 on {method} {path}"
        );
    }

    // 3. Admin: allowed on resource/schedule/supervisor, denied (403) on /api/admins.
    let (st_res, _, _) = raw_http_request(
        panel.addr,
        "POST",
        "/api/resource/restart",
        &[("Authorization", "Bearer admin-secret-token-3")],
        Some(r#"{"resource":"americasm-chat"}"#),
    )
    .unwrap();
    assert_eq!(st_res, 200);

    let (st_sched, _, _) = raw_http_request(
        panel.addr,
        "POST",
        "/api/schedule",
        &[("Authorization", "Bearer admin-secret-token-3")],
        Some(r#"{"enabled":true,"interval_mins":120}"#),
    )
    .unwrap();
    assert_eq!(st_sched, 200);

    let (st_adm_deny, _, _) = raw_http_request(
        panel.addr,
        "GET",
        "/api/admins",
        &[("Authorization", "Bearer admin-secret-token-3")],
        None,
    )
    .unwrap();
    assert_eq!(
        st_adm_deny, 403,
        "admin must be denied 403 on GET /api/admins"
    );

    // 4. Superadmin: full CRUD on /api/admins, zero secrets in listing, deletion revokes access.
    let (st_create, _, _) = raw_http_request(
        panel.addr,
        "POST",
        "/api/admins",
        &[("Authorization", "Bearer owner-super-token-1234")],
        Some(r#"{"username":"dave_temp","role":"moderator","token":"dave-temp-secret-999"}"#),
    )
    .unwrap();
    assert_eq!(st_create, 200);

    let (st_list, _, list_body) = raw_http_request(
        panel.addr,
        "GET",
        "/api/admins",
        &[("Authorization", "Bearer owner-super-token-1234")],
        None,
    )
    .unwrap();
    assert_eq!(st_list, 200);
    assert!(list_body.contains("dave_temp"));
    assert!(
        !list_body.contains("dave-temp-secret-999") && !list_body.contains("token_hash"),
        "GET /api/admins must never leak secrets or hashes: {list_body}"
    );

    let (st_dave_ok, _, _) = raw_http_request(
        panel.addr,
        "POST",
        "/api/warn",
        &[("Authorization", "Bearer dave-temp-secret-999")],
        Some(r#"{"player_id":1,"reason":"hello"}"#),
    )
    .unwrap();
    assert_eq!(st_dave_ok, 200);

    let (st_del, _, _) = raw_http_request(
        panel.addr,
        "POST",
        "/api/admins/delete",
        &[("Authorization", "Bearer owner-super-token-1234")],
        Some(r#"{"username":"dave_temp"}"#),
    )
    .unwrap();
    assert_eq!(st_del, 200);

    let (st_dave_gone, _, _) = raw_http_request(
        panel.addr,
        "GET",
        "/api/status",
        &[("Authorization", "Bearer dave-temp-secret-999")],
        None,
    )
    .unwrap();
    assert_eq!(
        st_dave_gone, 401,
        "deleted admin token must immediately return 401"
    );
}

#[test]
fn logs_and_audit_strictly_redact_tokens_and_secrets() {
    let mock = MockUpstream::start(|method, path, _, _| {
        if method == "GET" && path.starts_with("/v1/logs") {
            return (
                200,
                r#"{"latest_seq":1,"entries":[{"seq":1,"unix_secs":1700000001,"level":"INFO","target":"auth","message":"Authorization: Bearer supersecret99 token=mySecretTok password=hunter2 cta_session=abcdef123456"}]}"#.to_owned(),
            );
        }
        (404, r#"{"error":"not found"}"#.to_owned())
    });

    let cfg = WebPanelConfig::new(format!("http://{}", mock.addr), "redact-owner-token-42");
    let panel = PanelHarness::start(cfg);

    let (st, _, body) = raw_http_request(
        panel.addr,
        "GET",
        "/api/logs?since=0&limit=50",
        &[("Authorization", "Bearer redact-owner-token-42")],
        None,
    )
    .unwrap();
    assert_eq!(st, 200);
    for leaked in ["supersecret99", "mySecretTok", "hunter2", "abcdef123456"] {
        assert!(
            !body.contains(leaked),
            "log stream must redact '{leaked}', got: {body}"
        );
    }
    assert!(body.contains("[REDACTED]"));
}

#[test]
fn qa_full_rbac_matrix_blocks_viewer_on_every_mutating_route_and_prevents_escalation() {
    let mock = MockUpstream::start(|method, path, _, body| match (method, path) {
        ("POST", "/v1/kick") => (200, r#"{"ok":true,"kicked":1}"#.to_owned()),
        ("POST", "/v1/ban") => (200, r#"{"ok":true,"banned":1}"#.to_owned()),
        ("POST", "/v1/unban") => (200, r#"{"ok":true,"removed":1}"#.to_owned()),
        ("POST", "/v1/warn") => (200, r#"{"ok":true,"warned":1}"#.to_owned()),
        ("POST", "/v1/announce") => (200, r#"{"ok":true}"#.to_owned()),
        ("POST", "/v1/console") => (200, r#"{"ok":true,"output":"ok"}"#.to_owned()),
        ("POST", "/v1/resource/start")
        | ("POST", "/v1/resource/stop")
        | ("POST", "/v1/resource/restart") => (200, r#"{"ok":true}"#.to_owned()),
        ("POST", "/v1/schedule") => (200, format!(r#"{{"ok":true,"echo":{body}}}"#)),
        ("POST", "/v1/supervisor") => (200, r#"{"ok":true}"#.to_owned()),
        ("POST", "/v1/backup") => (200, r#"{"ok":true,"path":"backups/test.db"}"#.to_owned()),
        ("POST", "/v1/switches") => (200, r#"{"ok":true}"#.to_owned()),
        ("POST", "/v1/whitelist") => (200, r#"{"ok":true}"#.to_owned()),
        ("POST", "/v1/loading-screen") => (200, r#"{"ok":true}"#.to_owned()),
        ("POST", "/v1/admins") | ("POST", "/v1/admins/delete") => {
            (200, r#"{"ok":true}"#.to_owned())
        }
        _ => (404, r#"{"error":"not found"}"#.to_owned()),
    });

    let cfg = WebPanelConfig::new(format!("http://{}", mock.addr), "qa-owner-super-token-99")
        .with_admin_account("qa_viewer", AdminRole::Viewer, "qa-viewer-token-111")
        .with_admin_account("qa_mod", AdminRole::Moderator, "qa-mod-token-222222")
        .with_admin_account("qa_admin", AdminRole::Admin, "qa-admin-token-3333");
    let panel = PanelHarness::start(cfg);

    let all_mutating_routes: &[(&str, &str, Option<&str>)] = &[
        (
            "POST",
            "/api/kick",
            Some(r#"{"player_id":1,"reason":"afk"}"#),
        ),
        (
            "POST",
            "/api/ban",
            Some(r#"{"player_id":1,"reason":"cheat","duration_secs":600}"#),
        ),
        (
            "POST",
            "/api/unban",
            Some(r#"{"target":"cta:0123456789abcdef0123456789abcdef"}"#),
        ),
        (
            "POST",
            "/api/warn",
            Some(r#"{"player_id":1,"reason":"be nice"}"#),
        ),
        ("POST", "/api/announce", Some(r#"{"message":"hi"}"#)),
        ("POST", "/api/console", Some(r#"{"command":"status"}"#)),
        (
            "POST",
            "/api/resource/start",
            Some(r#"{"resource":"americasm-chat"}"#),
        ),
        (
            "POST",
            "/api/resource/stop",
            Some(r#"{"resource":"americasm-chat"}"#),
        ),
        (
            "POST",
            "/api/resource/restart",
            Some(r#"{"resource":"americasm-chat"}"#),
        ),
        (
            "POST",
            "/api/schedule",
            Some(r#"{"enabled":true,"interval_mins":120}"#),
        ),
        ("POST", "/api/supervisor", Some(r#"{"backoff_secs":15}"#)),
        ("POST", "/api/backup", Some("{}")),
        ("POST", "/api/switches", Some(r#"{"disable_wanted":true}"#)),
        ("POST", "/api/whitelist", Some(r#"{"whitelist_only":true}"#)),
        ("POST", "/api/world", Some(r#"{"traffic_density":50}"#)),
        ("POST", "/api/preset", Some(r#"{"preset":"freeroam"}"#)),
        (
            "POST",
            "/api/loading-screen",
            Some(r#"{"enabled":true,"title":"QA"}"#),
        ),
        (
            "POST",
            "/api/admins",
            Some(r#"{"username":"pwned","role":"superadmin","token":"pwned-secret-123"}"#),
        ),
        (
            "POST",
            "/api/admins/delete",
            Some(r#"{"username":"qa_admin"}"#),
        ),
    ];

    // 1. Missing and empty Bearer tokens MUST always return 401 across ALL mutating routes & GET /api/admins.
    for &(method, path, payload) in all_mutating_routes {
        let (st_none, _, _) = raw_http_request(panel.addr, method, path, &[], payload).unwrap();
        assert_eq!(st_none, 401, "missing token must 401 on {method} {path}");
    }
    let (st_empty_bearer, _, _) = raw_http_request(
        panel.addr,
        "GET",
        "/api/status",
        &[("Authorization", "Bearer ")],
        None,
    )
    .unwrap();
    assert_eq!(st_empty_bearer, 401, "empty Bearer token must return 401");

    // 2. Viewer MUST receive 403 on EVERY single mutating route + GET /api/admins!
    let viewer_auth = [("Authorization", "Bearer qa-viewer-token-111")];
    for &(method, path, payload) in all_mutating_routes {
        let (st, _, _) = raw_http_request(panel.addr, method, path, &viewer_auth, payload).unwrap();
        assert_eq!(st, 403, "viewer MUST be blocked 403 on {method} {path}");
    }
    let (st_v_admins, _, _) =
        raw_http_request(panel.addr, "GET", "/api/admins", &viewer_auth, None).unwrap();
    assert_eq!(
        st_v_admins, 403,
        "viewer MUST be blocked 403 on GET /api/admins"
    );

    // 3. Moderator MUST receive 403 on all admin-tier & superadmin-tier mutating routes.
    let mod_auth = [("Authorization", "Bearer qa-mod-token-222222")];
    for &(method, path, payload) in &all_mutating_routes[5..] {
        let (st, _, _) = raw_http_request(panel.addr, method, path, &mod_auth, payload).unwrap();
        assert_eq!(st, 403, "moderator MUST be blocked 403 on {method} {path}");
    }

    // 4. Admin MUST receive 403 on all superadmin /api/admins routes (cannot self-elevate!).
    let admin_auth = [("Authorization", "Bearer qa-admin-token-3333")];
    for (method, path, payload) in [
        ("GET", "/api/admins", None),
        (
            "POST",
            "/api/admins",
            Some(r#"{"username":"qa_admin","role":"superadmin","token":"qa-admin-token-3333"}"#),
        ),
        (
            "POST",
            "/api/admins/delete",
            Some(r#"{"username":"qa_mod"}"#),
        ),
    ] {
        let (st, _, _) = raw_http_request(panel.addr, method, path, &admin_auth, payload).unwrap();
        assert_eq!(st, 403, "admin MUST be blocked 403 on {method} {path}");
    }

    // 5. Superadmin cannot overwrite or delete reserved 'owner' account.
    let owner_auth = [("Authorization", "Bearer qa-owner-super-token-99")];
    let (st_ow_up, _, _) = raw_http_request(
        panel.addr,
        "POST",
        "/api/admins",
        &owner_auth,
        Some(r#"{"username":"owner","role":"viewer","token":"hijack-owner-123"}"#),
    )
    .unwrap();
    assert_eq!(st_ow_up, 400);
    let (st_ow_del, _, _) = raw_http_request(
        panel.addr,
        "POST",
        "/api/admins/delete",
        &owner_auth,
        Some(r#"{"username":"owner"}"#),
    )
    .unwrap();
    assert_eq!(st_ow_del, 400);

    // 6. Moderator/Admin actions record TRUE actor & role in audit receipts (never hardcoded superadmin).
    let (st_unban, _, _) = raw_http_request(
        panel.addr,
        "POST",
        "/api/unban",
        &mod_auth,
        Some(r#"{"target":"cta:0123456789abcdef0123456789abcdef"}"#),
    )
    .unwrap();
    assert_eq!(st_unban, 200);
    let (st_ls, _, _) = raw_http_request(
        panel.addr,
        "POST",
        "/api/loading-screen",
        &admin_auth,
        Some(r#"{"enabled":true,"title":"QA"}"#),
    )
    .unwrap();
    assert_eq!(st_ls, 200);
    let (st_aud, _, aud_body) =
        raw_http_request(panel.addr, "GET", "/api/audit?limit=50", &owner_auth, None).unwrap();
    assert_eq!(st_aud, 200);
    assert!(
        aud_body.contains(r#""actor":"qa_mod","role":"moderator","action":"unban""#),
        "moderator unban must record true actor/role in audit: {aud_body}"
    );
    assert!(
        aud_body.contains(r#""actor":"qa_admin","role":"admin","action":"loading_screen""#),
        "admin loading_screen must record true actor/role in audit: {aud_body}"
    );
}

#[test]
fn qa_log_and_audit_redaction_handles_json_quoted_admin_token_and_escaped_quotes_without_corruption()
 {
    let mock = MockUpstream::start(|method, path, _, _| {
        if method == "GET" && path.starts_with("/v1/logs") {
            return (
                200,
                r#"{"latest_seq":2,"entries":[{"seq":1,"unix_secs":1700000010,"level":"INFO","target":"http","message":"{\"admin_token\":\"leakAdmTok1\",\"admin_api_token\":\"leakApiTok2\"} token=\"leakEscTok3\" Authorization: Basic leakBasic4 rcon_password=leakRcon5"}]}"#.to_owned(),
            );
        }
        if method == "GET" && path.starts_with("/v1/audit") {
            return (
                200,
                r#"[{"unix_secs":1700000011,"actor":"admin","role":"admin","action":"console","target":"server","detail":"set admin_token = leakAudit6 bearer leakBearer7"}]"#.to_owned(),
            );
        }
        (404, r#"{"error":"not found"}"#.to_owned())
    });

    let cfg = WebPanelConfig::new(format!("http://{}", mock.addr), "qa-redact-owner-token");
    let panel = PanelHarness::start(cfg);
    let auth = [("Authorization", "Bearer qa-redact-owner-token")];

    let (st_logs, _, logs_body) =
        raw_http_request(panel.addr, "GET", "/api/logs?since=0&limit=50", &auth, None).unwrap();
    assert_eq!(st_logs, 200);
    for secret in [
        "leakAdmTok1",
        "leakApiTok2",
        "leakEscTok3",
        "leakBasic4",
        "leakRcon5",
    ] {
        assert!(
            !logs_body.contains(secret),
            "logs response leaked '{secret}': {logs_body}"
        );
    }
    // Verify JSON structure was NOT corrupted when redacting `token=\"leakEscTok3\"`.
    assert!(
        logs_body.contains(r#"token=\"[REDACTED]\""#),
        "escaped JSON quotes around redacted token must remain intact: {logs_body}"
    );

    let (st_aud, _, aud_body) =
        raw_http_request(panel.addr, "GET", "/api/audit?limit=20", &auth, None).unwrap();
    assert_eq!(st_aud, 200);
    for secret in ["leakAudit6", "leakBearer7"] {
        assert!(
            !aud_body.contains(secret),
            "audit response leaked '{secret}': {aud_body}"
        );
    }
}

#[test]
fn live_audit_combines_panel_identity_and_upstream_outcome_without_exposing_console_input() {
    let mock = MockUpstream::start(|method, path, _, _| {
        if method == "GET" && path.starts_with("/v1/audit") {
            (200,r#"[{"unix_secs":42,"actor":"admin_http","action":"start_resource","target":"test","detail":"started=1 with } in message"}]"#.to_owned())
        } else {
            (409, r#"{"error":"rejected"}"#.to_owned())
        }
    });
    let panel = PanelHarness::start(WebPanelConfig::new(
        format!("http://{}", mock.addr),
        "panel-test",
    ));
    let auth = [("Authorization", "Bearer panel-test")];
    let (status, _, _) = raw_http_request(
        panel.addr,
        "POST",
        "/api/console",
        &auth,
        Some(r#"{"command":"private console input"}"#),
    )
    .unwrap();
    assert_eq!(status, 409);
    let (_, _, audit) = raw_http_request(panel.addr, "GET", "/api/audit", &auth, None).unwrap();
    assert!(audit.contains("started=1 with } in message"), "{audit}");
    assert!(
        audit.contains(r#""actor":"owner""#) && audit.contains("HTTP 409"),
        "{audit}"
    );
    assert!(!audit.contains("private console input"));
    let (_, _, filtered) =
        raw_http_request(panel.addr, "GET", "/api/audit?actor=owner", &auth, None).unwrap();
    assert!(!filtered.contains("admin_http"));
    assert!(filtered.contains("HTTP 409"));
}

#[test]
fn panel_markup_has_mobile_navigation_and_avoids_inline_script_sinks() {
    use americasm_webpanel::{APP_JS, INDEX_HTML, STYLE_CSS};
    assert!(
        !STYLE_CSS.to_ascii_lowercase().contains("gradient("),
        "style.css must have ZERO CSS gradient( calls (Flat Industrial Design #2)"
    );
    assert!(
        STYLE_CSS.contains("@media (max-width: 820px)"),
        "style.css must contain responsive phone/tablet media query"
    );
    assert!(
        INDEX_HTML.contains("mobile-nav-toggle")
            && INDEX_HTML.contains("view-schedule")
            && INDEX_HTML.contains("view-admins"),
        "index.html must include responsive mobile nav and txAdmin views"
    );
    for sink in [
        "innerHTML",
        "outerHTML",
        "insertAdjacentHTML",
        "document.write",
        "eval(",
        "new Function",
        "onclick=",
        "onerror=",
        "onload=",
    ] {
        assert!(!APP_JS.contains(sink), "app.js must not contain '{sink}'");
        assert!(
            !INDEX_HTML.contains(sink),
            "index.html must not contain '{sink}'"
        );
    }
}

#[test]
fn panel_does_not_claim_a_healthy_supervisor_or_active_policy_before_loading() {
    use americasm_webpanel::{APP_JS, INDEX_HTML};
    for id in ["schedule-status-badge", "supervisor-status-badge"] {
        let start = INDEX_HTML.split_once(&format!("id=\"{id}\"")).unwrap().1;
        assert!(start.split_once("</span>").unwrap().0.contains("Unknown"));
    }
    assert!(APP_JS.contains("Player history unavailable"));
    assert!(APP_JS.contains("control.disabled = !available"));
}

#[test]
fn paged_resource_logs_keep_target_and_level_filters_and_redact_the_response() {
    let mock = MockUpstream::start(|method, path, _, _| {
        if method == "GET"
            && path == "/v1/logs?since=0&limit=20&before=88&level=WARN&target=example-job"
        {
            return (
                200,
                r#"{"entries":[{"seq":84,"message":"token=examplePrivate123"}]}"#.to_owned(),
            );
        }
        (404, "{}".to_owned())
    });
    let panel = PanelHarness::start(WebPanelConfig::new(
        format!("http://{}", mock.addr),
        "test-log-owner",
    ));
    let (status, _, body) = raw_http_request(
        panel.addr,
        "GET",
        "/api/logs?before=88&target=example-job&level=WARN&limit=20",
        &[("Authorization", "Bearer test-log-owner")],
        None,
    )
    .unwrap();
    assert_eq!(status, 200, "{body}");
    assert!(body.contains(r#""seq":84"#));
    assert!(!body.contains("examplePrivate123"));
}
