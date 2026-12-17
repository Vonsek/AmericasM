//! Integration tests for F02 (Built-In Whitelist Applications) and F08 (Interactive Server Rules).

use std::collections::HashSet;

use americasm_browser::whitelist_client::{
    ApplicationAnswer, ApplicationFormField, ApplicationStatus, FormFieldType, NONCE_BYTES,
    SignedApplicationStatusQuery, SignedApplicationSubmit, SignedApplicationWithdraw,
    SignedNotificationAck,
};
use americasm_proto::PlayerIdentity;
use americasm_server::webhook::WebhookDispatcher;
use americasm_server::whitelist_apps::{
    ApplicationListFilter, DeleteWhitelistAppTarget, MAX_REPLAY_NONCES, ReviewDecision,
    ReviewDecisionRequest, ReviewerContext, ReviewerRole, WhitelistAppConfig, WhitelistAppError,
    WhitelistAppStore, default_form_fields, dispatch_discord_webhook, encode_config_json_redacted,
    encode_error_json, encode_purge_report_json, parse_config_patch_json,
    parse_delete_request_json, parse_list_filter_query, parse_reviewer_context_json,
    redact_discord_webhook_url, validate_discord_webhook_url,
};
use rusqlite::Connection;

const TEST_SERVER_ID: &str = "cta:11111111111111111111111111111111";

fn make_nonce(seed: u8) -> [u8; NONCE_BYTES] {
    let mut n = [0u8; NONCE_BYTES];
    n[0] = seed;
    n[15] = seed.wrapping_mul(31).wrapping_add(7);
    n
}

fn default_valid_answers() -> Vec<ApplicationAnswer> {
    vec![
        ApplicationAnswer {
            field_id: "character_concept".to_owned(),
            value: "EMT paramedic stationed at Harbor General Hospital.".to_owned(),
        },
        ApplicationAnswer {
            field_id: "experience".to_owned(),
            value: "Experienced roleplayer".to_owned(),
        },
        ApplicationAnswer {
            field_id: "agree_rules".to_owned(),
            value: "true".to_owned(),
        },
    ]
}

fn enabled_store() -> WhitelistAppStore {
    let mut store = WhitelistAppStore::new(TEST_SERVER_ID, "Harbor Private RP");
    let owner = ReviewerContext::new("owner", ReviewerRole::Superadmin);
    let cfg = WhitelistAppConfig {
        enabled: true,
        ..Default::default()
    };
    store.update_config(&owner, cfg).expect("enable store");
    store
}

#[test]
fn f02_opt_in_disabled_by_default_and_configurable_form_validation() {
    let mut store = WhitelistAppStore::new(TEST_SERVER_ID, "Harbor Private RP");
    let alice = PlayerIdentity::from_secret_bytes([1u8; 32]);
    let now = 1_700_000_000;

    // Disabled by default: submissions fail closed.
    let req = SignedApplicationSubmit::sign(
        &alice,
        TEST_SERVER_ID,
        "Alice",
        default_valid_answers(),
        now,
        make_nonce(1),
    );
    assert_eq!(
        store.submit_signed(&req, false, now),
        Err(WhitelistAppError::ApplicationsDisabled)
    );

    // Enable with custom configurable fields.
    let owner = ReviewerContext::new("owner", ReviewerRole::Superadmin);
    let cfg = WhitelistAppConfig {
        enabled: true,
        fields: vec![
            ApplicationFormField {
                id: "callsign".to_owned(),
                label: "Radio Callsign".to_owned(),
                field_type: FormFieldType::ShortText,
                required: true,
                max_len: 16,
                options: Vec::new(),
                placeholder: "Unit-12".to_owned(),
                help_text: "Up to 16 chars.".to_owned(),
            },
            ApplicationFormField {
                id: "faction".to_owned(),
                label: "Preferred Faction".to_owned(),
                field_type: FormFieldType::Select,
                required: true,
                max_len: 32,
                options: vec!["EMS".to_owned(), "Civilian".to_owned()],
                placeholder: String::new(),
                help_text: String::new(),
            },
            ApplicationFormField {
                id: "rules_ok".to_owned(),
                label: "Rules Confirmed".to_owned(),
                field_type: FormFieldType::Checkbox,
                required: true,
                max_len: 8,
                options: Vec::new(),
                placeholder: String::new(),
                help_text: String::new(),
            },
        ],
        ..Default::default()
    };
    store.update_config(&owner, cfg).expect("update config");

    // Invalid option rejected.
    let bad_opt = SignedApplicationSubmit::sign(
        &alice,
        TEST_SERVER_ID,
        "Alice",
        vec![
            ApplicationAnswer {
                field_id: "callsign".to_owned(),
                value: "Medic-4".to_owned(),
            },
            ApplicationAnswer {
                field_id: "faction".to_owned(),
                value: "SecretAdmin".to_owned(),
            },
            ApplicationAnswer {
                field_id: "rules_ok".to_owned(),
                value: "true".to_owned(),
            },
        ],
        now + 1,
        make_nonce(2),
    );
    assert!(matches!(
        store.submit_signed(&bad_opt, false, now + 1),
        Err(WhitelistAppError::ValidationFailed(_))
    ));

    // Unchecked required checkbox rejected.
    let bad_check = SignedApplicationSubmit::sign(
        &alice,
        TEST_SERVER_ID,
        "Alice",
        vec![
            ApplicationAnswer {
                field_id: "callsign".to_owned(),
                value: "Medic-4".to_owned(),
            },
            ApplicationAnswer {
                field_id: "faction".to_owned(),
                value: "EMS".to_owned(),
            },
            ApplicationAnswer {
                field_id: "rules_ok".to_owned(),
                value: "false".to_owned(),
            },
        ],
        now + 2,
        make_nonce(3),
    );
    assert!(matches!(
        store.submit_signed(&bad_check, false, now + 2),
        Err(WhitelistAppError::ValidationFailed(_))
    ));

    // Valid custom answers accepted.
    let valid = SignedApplicationSubmit::sign(
        &alice,
        TEST_SERVER_ID,
        "Alice",
        vec![
            ApplicationAnswer {
                field_id: "callsign".to_owned(),
                value: "Medic-4".to_owned(),
            },
            ApplicationAnswer {
                field_id: "faction".to_owned(),
                value: "EMS".to_owned(),
            },
            ApplicationAnswer {
                field_id: "rules_ok".to_owned(),
                value: "true".to_owned(),
            },
        ],
        now + 3,
        make_nonce(4),
    );
    let outcome = store
        .submit_signed(&valid, false, now + 3)
        .expect("submit valid");
    assert_eq!(outcome.record.status, ApplicationStatus::Pending);
    assert_eq!(outcome.record.identity_id, *alice.id());
}

#[test]
fn f02_identical_player_names_isolated_by_ed25519_identity() {
    let mut store = enabled_store();
    let player_a = PlayerIdentity::from_secret_bytes([10u8; 32]);
    let player_b = PlayerIdentity::from_secret_bytes([20u8; 32]);
    assert_ne!(player_a.id(), player_b.id());

    let now = 1_700_000_000;
    let sub_a = SignedApplicationSubmit::sign(
        &player_a,
        TEST_SERVER_ID,
        "Alex",
        default_valid_answers(),
        now,
        make_nonce(10),
    );
    let sub_b = SignedApplicationSubmit::sign(
        &player_b,
        TEST_SERVER_ID,
        "Alex",
        default_valid_answers(),
        now + 1,
        make_nonce(11),
    );

    let app_a = store
        .submit_signed(&sub_a, false, now)
        .expect("submit A")
        .record;
    let app_b = store
        .submit_signed(&sub_b, false, now + 1)
        .expect("submit B with identical display_name")
        .record;
    assert_ne!(app_a.application_id, app_b.application_id);
    assert_eq!(app_a.display_name, app_b.display_name);

    // Player B cannot withdraw Player A's application despite identical display name.
    let hijack_withdraw = SignedApplicationWithdraw::sign(
        &player_b,
        TEST_SERVER_ID,
        &app_a.application_id,
        now + 2,
        make_nonce(12),
    );
    assert_eq!(
        store.withdraw_signed(&hijack_withdraw, now + 2),
        Err(WhitelistAppError::NotOwner)
    );

    // Reject Player A, Accept Player B — statuses and whitelist grants remain strictly isolated.
    let admin = ReviewerContext::new("admin_ops", ReviewerRole::Admin);
    let rej_a = store
        .review_application(
            &admin,
            ReviewDecisionRequest {
                application_id: app_a.application_id.clone(),
                decision: ReviewDecision::Reject,
                decision_note: "Needs more backstory.".to_owned(),
                expected_revision: Some(app_a.revision),
                add_to_whitelist: None,
            },
            now + 10,
        )
        .expect("reject A");
    assert_eq!(rej_a.should_add_to_whitelist, None);

    let acc_b = store
        .review_application(
            &admin,
            ReviewDecisionRequest {
                application_id: app_b.application_id.clone(),
                decision: ReviewDecision::Accept,
                decision_note: "Welcome to Harbor!".to_owned(),
                expected_revision: Some(app_b.revision),
                add_to_whitelist: None,
            },
            now + 11,
        )
        .expect("accept B");
    assert_eq!(
        acc_b.should_add_to_whitelist.as_deref(),
        Some(player_b.id().as_str())
    );

    // Player A sees cooldown + rejected notification; Player B sees accepted notification.
    let st_a = store
        .query_status_signed(
            &SignedApplicationStatusQuery::sign(
                &player_a,
                TEST_SERVER_ID,
                now + 20,
                make_nonce(13),
            ),
            false,
            now + 20,
        )
        .expect("status A");
    assert!(!st_a.can_submit);
    assert!(st_a.cooldown_remaining_secs > 0);
    assert_eq!(st_a.unread_notifications.len(), 1);
    assert_eq!(
        st_a.unread_notifications[0].status,
        ApplicationStatus::Rejected
    );

    let st_b = store
        .query_status_signed(
            &SignedApplicationStatusQuery::sign(
                &player_b,
                TEST_SERVER_ID,
                now + 21,
                make_nonce(14),
            ),
            true,
            now + 21,
        )
        .expect("status B");
    assert!(st_b.whitelisted);
    assert_eq!(st_b.unread_notifications.len(), 1);
    assert_eq!(
        st_b.unread_notifications[0].status,
        ApplicationStatus::Accepted
    );
}

#[test]
fn f02_stale_tab_approve_after_withdrawal_is_rejected_and_never_whitelists() {
    let mut store = enabled_store();
    let player = PlayerIdentity::from_secret_bytes([30u8; 32]);
    let admin = ReviewerContext::new("admin_alice", ReviewerRole::Admin);
    let now = 1_700_000_000;

    let sub = SignedApplicationSubmit::sign(
        &player,
        TEST_SERVER_ID,
        "Jordan",
        default_valid_answers(),
        now,
        make_nonce(30),
    );
    let created = store
        .submit_signed(&sub, false, now)
        .expect("submit")
        .record;
    let stale_revision = created.revision;
    assert_eq!(stale_revision, 1);

    // Player withdraws before the admin clicks Approve in an already-open tab.
    let wd = SignedApplicationWithdraw::sign(
        &player,
        TEST_SERVER_ID,
        &created.application_id,
        now + 5,
        make_nonce(31),
    );
    let withdrawn = store.withdraw_signed(&wd, now + 5).expect("withdraw");
    assert_eq!(withdrawn.status, ApplicationStatus::Withdrawn);
    assert_eq!(withdrawn.revision, 2);

    // Stale tab WITH expected_revision fails with StaleRevision (HTTP 409).
    let stale_err = store
        .review_application(
            &admin,
            ReviewDecisionRequest {
                application_id: created.application_id.clone(),
                decision: ReviewDecision::Accept,
                decision_note: "Approved from stale tab".to_owned(),
                expected_revision: Some(stale_revision),
                add_to_whitelist: Some(true),
            },
            now + 10,
        )
        .expect_err("stale revision must fail");
    assert_eq!(
        stale_err,
        WhitelistAppError::StaleRevision {
            expected: 1,
            actual: 2,
            current: ApplicationStatus::Withdrawn
        }
    );
    assert_eq!(stale_err.http_status(), 409);

    // Even WITHOUT expected_revision, approving a Withdrawn app fails with InvalidTransition (HTTP 409).
    let transition_err = store
        .review_application(
            &admin,
            ReviewDecisionRequest {
                application_id: created.application_id.clone(),
                decision: ReviewDecision::Accept,
                decision_note: "Approve without revision".to_owned(),
                expected_revision: None,
                add_to_whitelist: Some(true),
            },
            now + 11,
        )
        .expect_err("transition from withdrawn must fail");
    assert_eq!(
        transition_err,
        WhitelistAppError::InvalidTransition {
            current: ApplicationStatus::Withdrawn,
            attempted: ApplicationStatus::Accepted
        }
    );
    assert_eq!(transition_err.http_status(), 409);
    assert_eq!(
        store.get(&created.application_id).unwrap().status,
        ApplicationStatus::Withdrawn
    );
}

#[test]
fn f02_expired_application_cannot_be_approved_and_allows_reapply() {
    let mut store = enabled_store();
    let owner = ReviewerContext::new("owner", ReviewerRole::Superadmin);
    let mut cfg = store.config().clone();
    cfg.expiry_secs = 3600;
    cfg.cooldown_secs = 86_400;
    store.update_config(&owner, cfg).expect("set short expiry");

    let player = PlayerIdentity::from_secret_bytes([40u8; 32]);
    let now = 1_700_000_000;
    let sub = SignedApplicationSubmit::sign(
        &player,
        TEST_SERVER_ID,
        "Morgan",
        default_valid_answers(),
        now,
        make_nonce(40),
    );
    let created = store
        .submit_signed(&sub, false, now)
        .expect("submit")
        .record;
    assert_eq!(created.expires_at_unix, Some(now + 3600));

    // Past expiry: admin approval must fail with ApplicationExpired (409) and mark expired.
    let expired_time = now + 3601;
    let err = store
        .review_application(
            &owner,
            ReviewDecisionRequest {
                application_id: created.application_id.clone(),
                decision: ReviewDecision::Accept,
                decision_note: "Late approve".to_owned(),
                expected_revision: Some(created.revision),
                add_to_whitelist: Some(true),
            },
            expired_time,
        )
        .expect_err("expired app must not be approved");
    assert_eq!(
        err,
        WhitelistAppError::ApplicationExpired {
            application_id: created.application_id.clone()
        }
    );
    assert_eq!(err.http_status(), 409);
    let rec = store.get(&created.application_id).expect("record exists");
    assert!(rec.expired);
    assert_eq!(rec.status, ApplicationStatus::Rejected);

    // Expiry does NOT penalize applicant with rejection cooldown: player can reapply immediately.
    let reapply = SignedApplicationSubmit::sign(
        &player,
        TEST_SERVER_ID,
        "Morgan",
        default_valid_answers(),
        expired_time + 10,
        make_nonce(41),
    );
    let fresh = store
        .submit_signed(&reapply, false, expired_time + 10)
        .expect("reapply after expiry");
    assert_eq!(fresh.record.status, ApplicationStatus::Pending);
    assert_ne!(fresh.record.application_id, created.application_id);
}

#[test]
fn f02_permission_changes_enforced_live_on_review_and_config() {
    let mut store = enabled_store();
    let owner = ReviewerContext::new("owner", ReviewerRole::Superadmin);

    // Allow moderators to review initially.
    let mut cfg = store.config().clone();
    cfg.min_review_role = ReviewerRole::Moderator;
    store.update_config(&owner, cfg).expect("allow mod review");

    let player1 = PlayerIdentity::from_secret_bytes([51u8; 32]);
    let player2 = PlayerIdentity::from_secret_bytes([52u8; 32]);
    let now = 1_700_000_000;
    let app1 = store
        .submit_signed(
            &SignedApplicationSubmit::sign(
                &player1,
                TEST_SERVER_ID,
                "Sam",
                default_valid_answers(),
                now,
                make_nonce(51),
            ),
            false,
            now,
        )
        .expect("sub1")
        .record;
    let app2 = store
        .submit_signed(
            &SignedApplicationSubmit::sign(
                &player2,
                TEST_SERVER_ID,
                "Taylor",
                default_valid_answers(),
                now + 1,
                make_nonce(52),
            ),
            false,
            now + 1,
        )
        .expect("sub2")
        .record;

    // Moderator can review app1 while allowed.
    let mod_ctx = ReviewerContext::new("mod_alex", ReviewerRole::Moderator);
    store
        .review_application(
            &mod_ctx,
            ReviewDecisionRequest {
                application_id: app1.application_id.clone(),
                decision: ReviewDecision::Accept,
                decision_note: "Looks good".to_owned(),
                expected_revision: Some(app1.revision),
                add_to_whitelist: None,
            },
            now + 5,
        )
        .expect("mod review allowed");

    // Permission change 1: moderator role is downgraded to Viewer.
    let downgraded = ReviewerContext::new("mod_alex", ReviewerRole::Viewer);
    let err = store
        .review_application(
            &downgraded,
            ReviewDecisionRequest {
                application_id: app2.application_id.clone(),
                decision: ReviewDecision::Accept,
                decision_note: "After downgrade".to_owned(),
                expected_revision: Some(app2.revision),
                add_to_whitelist: None,
            },
            now + 6,
        )
        .expect_err("downgraded reviewer must be denied");
    assert_eq!(
        err,
        WhitelistAppError::PermissionDenied {
            required: ReviewerRole::Moderator,
            current: ReviewerRole::Viewer
        }
    );
    assert_eq!(err.http_status(), 403);

    // Permission change 2: owner raises min_review_role to Admin; Moderator is immediately blocked.
    let mut stricter = store.config().clone();
    stricter.min_review_role = ReviewerRole::Admin;
    store.update_config(&owner, stricter).expect("raise role");

    let err2 = store
        .review_application(
            &mod_ctx,
            ReviewDecisionRequest {
                application_id: app2.application_id.clone(),
                decision: ReviewDecision::Reject,
                decision_note: "After policy change".to_owned(),
                expected_revision: Some(app2.revision),
                add_to_whitelist: None,
            },
            now + 7,
        )
        .expect_err("mod blocked after policy raised");
    assert_eq!(err2.http_status(), 403);
    assert_eq!(
        store.get(&app2.application_id).unwrap().status,
        ApplicationStatus::Pending
    );

    // Moderator also cannot update config or delete applications.
    assert_eq!(
        store
            .delete_application(&mod_ctx, &app2.application_id)
            .expect_err("mod cannot delete")
            .http_status(),
        403
    );

    // Anti-privilege-escalation: cannot lower min_review_role to Viewer or raise above caller's role.
    let admin_ctx = ReviewerContext::new("admin_ops", ReviewerRole::Admin);
    let mut bad_viewer = store.config().clone();
    bad_viewer.min_review_role = ReviewerRole::Viewer;
    assert_eq!(
        store
            .update_config(&owner, bad_viewer)
            .expect_err("viewer cannot review")
            .http_status(),
        400
    );

    let mut self_lockout = store.config().clone();
    self_lockout.min_config_role = ReviewerRole::Superadmin;
    assert_eq!(
        store
            .update_config(&admin_ctx, self_lockout)
            .expect_err("admin cannot set role above own tier")
            .http_status(),
        403
    );
}

#[test]
fn f02_reconnect_persistence_notifications_cooldowns_retention_and_discord_webhook() {
    let mut conn = Connection::open_in_memory().expect("in-memory sqlite");
    let mut store = enabled_store();
    let owner = ReviewerContext::new("owner", ReviewerRole::Superadmin);

    // Configure Discord webhook + short cooldown & retention for testing.
    let hook_url = "https://discord.com/api/webhooks/123456789012345678/SECRET_TOKEN_XYZ_12345";
    validate_discord_webhook_url(hook_url).expect("valid discord webhook");
    validate_discord_webhook_url(&format!("{hook_url}?wait=true")).expect("valid query");
    assert!(
        validate_discord_webhook_url("http://127.0.0.1:8080/api/webhooks/1/abcdef0123456789")
            .is_err()
    );
    assert!(
        validate_discord_webhook_url("https://evil.example/api/webhooks/1/abcdef0123456789")
            .is_err()
    );
    assert!(
        validate_discord_webhook_url("https://discord.com/api/webhooks/../../v10/users/@me")
            .is_err()
    );
    assert!(validate_discord_webhook_url("https://discord.com/api/webhooks/").is_err());
    assert!(validate_discord_webhook_url("https://discord.com/api/webhooks/12345/").is_err());
    assert!(
        validate_discord_webhook_url("https://discord.com/api/webhooks/notdigits/abcdef0123456789")
            .is_err()
    );
    assert!(validate_discord_webhook_url("https://discord.com/api/webhooks/12345/short").is_err());
    assert!(
        validate_discord_webhook_url(
            "https://discord.com/api/webhooks/12345/abcdef0123456789/extra"
        )
        .is_err()
    );
    assert!(
        validate_discord_webhook_url(
            "https://discord.com/api/webhooks/12345/%2e%2e/abcdef0123456789"
        )
        .is_err()
    );
    assert_eq!(
        redact_discord_webhook_url(hook_url),
        "https://discord.com/api/webhooks/123456789012345678/[REDACTED]"
    );

    let mut cfg = store.config().clone();
    cfg.cooldown_secs = 600;
    cfg.retention_secs = 3_600;
    cfg.discord_webhook_url = Some(hook_url.to_owned());
    store.update_config(&owner, cfg).expect("save cfg");

    // Redacted config JSON must never expose secret token.
    let cfg_json = encode_config_json_redacted(TEST_SERVER_ID, "Harbor Private RP", store.config());
    assert!(!cfg_json.contains("SECRET_TOKEN_XYZ"));
    assert!(cfg_json.contains("[REDACTED]"));

    // Config patch preserving existing webhook when discord_webhook_url omitted.
    let patched = parse_config_patch_json(r#"{"cooldown_secs":600,"fields":[{"id":"bio","label":"Bio","field_type":"short_text","required":true,"max_len":120}]}"#, store.config())
        .expect("parse patch");
    assert_eq!(patched.discord_webhook_url.as_deref(), Some(hook_url));
    assert_eq!(patched.fields.len(), 1);

    let player = PlayerIdentity::from_secret_bytes([60u8; 32]);
    let now = 1_700_000_000;
    let sub1 = SignedApplicationSubmit::sign(
        &player,
        TEST_SERVER_ID,
        "Casey",
        default_valid_answers(),
        now,
        make_nonce(60),
    );
    let submit_out = store.submit_signed(&sub1, false, now).expect("submit1");
    let discord_ev = submit_out
        .discord_event
        .expect("discord webhook event generated");
    assert!(
        discord_ev
            .payload_json
            .contains(&submit_out.record.application_id)
    );

    // Off-tick webhook dispatch queues cleanly without blocking.
    let dispatcher = WebhookDispatcher::new(vec!["discord.com".to_owned()]);
    let queued_receipt = dispatch_discord_webhook(&dispatcher.handle(), hook_url, &discord_ev)
        .expect("off-tick dispatch enqueued");
    assert!(!queued_receipt.is_empty());
    assert_eq!(dispatcher.handle().enqueued_count(), 1);
    drop(dispatcher);

    // Duplicate pending & nonce replay are rejected.
    assert_eq!(
        store.submit_signed(&sub1, false, now + 1),
        Err(WhitelistAppError::ReplayDetected)
    );
    let dup = SignedApplicationSubmit::sign(
        &player,
        TEST_SERVER_ID,
        "Casey",
        default_valid_answers(),
        now + 2,
        make_nonce(61),
    );
    assert!(matches!(
        store.submit_signed(&dup, false, now + 2),
        Err(WhitelistAppError::DuplicatePending { .. })
    ));

    // Reject first attempt -> cooldown active.
    let rej = store
        .review_application(
            &owner,
            ReviewDecisionRequest {
                application_id: submit_out.record.application_id.clone(),
                decision: ReviewDecision::Reject,
                decision_note: "Please expand your backstory.".to_owned(),
                expected_revision: Some(1),
                add_to_whitelist: None,
            },
            now + 10,
        )
        .expect("reject1");
    assert!(rej.discord_event.is_some());

    // Re-apply during cooldown rejected.
    let too_soon = SignedApplicationSubmit::sign(
        &player,
        TEST_SERVER_ID,
        "Casey",
        default_valid_answers(),
        now + 100,
        make_nonce(62),
    );
    assert!(matches!(
        store.submit_signed(&too_soon, false, now + 100),
        Err(WhitelistAppError::CooldownActive { retry_after_secs }) if retry_after_secs > 0
    ));

    // Persist to SQLite and reload to simulate server restart + player reconnect.
    store.save_to_sqlite(&mut conn).expect("save sqlite");
    let mut reloaded =
        WhitelistAppStore::load_from_sqlite(&conn, TEST_SERVER_ID, "Harbor Private RP")
            .expect("load sqlite");

    // Reconnect after cooldown elapsed with a changed display name -> same Ed25519 history & notifications!
    let after_cd = now + 10 + 601;
    let status = reloaded
        .query_status_signed(
            &SignedApplicationStatusQuery::sign(&player, TEST_SERVER_ID, after_cd, make_nonce(63)),
            false,
            after_cd,
        )
        .expect("status after reconnect");
    assert!(status.can_submit);
    assert_eq!(status.history.len(), 1);
    assert_eq!(status.unread_notifications.len(), 1);
    let notif_id = status.unread_notifications[0].notification_id.clone();

    // Acknowledge notification.
    let acked = reloaded
        .ack_notifications_signed(
            &SignedNotificationAck::sign(
                &player,
                TEST_SERVER_ID,
                vec![notif_id],
                after_cd + 1,
                make_nonce(64),
            ),
            after_cd + 1,
        )
        .expect("ack");
    assert_eq!(acked, 1);

    // Re-apply and get accepted + whitelisted.
    let sub2 = SignedApplicationSubmit::sign(
        &player,
        TEST_SERVER_ID,
        "Casey_Reconnected",
        default_valid_answers(),
        after_cd + 2,
        make_nonce(65),
    );
    let rec2 = reloaded
        .submit_signed(&sub2, false, after_cd + 2)
        .expect("submit2")
        .record;

    let mut whitelist_set: HashSet<String> = HashSet::new();
    let acc = reloaded
        .review_application(
            &owner,
            ReviewDecisionRequest {
                application_id: rec2.application_id.clone(),
                decision: ReviewDecision::Accept,
                decision_note: "Great revision, welcome!".to_owned(),
                expected_revision: Some(rec2.revision),
                add_to_whitelist: Some(true),
            },
            after_cd + 10,
        )
        .expect("accept2");
    if let Some(id) = acc.should_add_to_whitelist {
        whitelist_set.insert(id);
    }
    assert!(whitelist_set.contains(player.id().as_str()));

    // Already-whitelisted player cannot submit another application.
    let sub3 = SignedApplicationSubmit::sign(
        &player,
        TEST_SERVER_ID,
        "Casey_Reconnected",
        default_valid_answers(),
        after_cd + 20,
        make_nonce(66),
    );
    assert_eq!(
        reloaded.submit_signed(&sub3, true, after_cd + 20),
        Err(WhitelistAppError::AlreadyWhitelisted)
    );

    // Retention purge deletes old terminal apps once past retention_secs.
    let page_before = reloaded
        .list_applications(&owner, &ApplicationListFilter::default(), after_cd + 30)
        .expect("list");
    assert_eq!(page_before.total, 2);

    let purge = reloaded.purge_retention(after_cd + 10 + 3_601);
    assert_eq!(purge.deleted_applications, 2);
    assert!(reloaded.is_empty());

    // Sanity check default fields helper.
    assert_eq!(default_form_fields().len(), 3);
}

#[test]
fn f02_withdrawal_cooldown_manual_identity_deletion_and_auth_tamper_guards() {
    let mut store = enabled_store();
    let owner = ReviewerContext::new("owner", ReviewerRole::Superadmin);
    let mut cfg = store.config().clone();
    cfg.withdraw_cooldown_secs = 300;
    store
        .update_config(&owner, cfg)
        .expect("set withdraw cooldown");

    let alice = PlayerIdentity::from_secret_bytes([70u8; 32]);
    let bob = PlayerIdentity::from_secret_bytes([71u8; 32]);
    let now = 1_700_000_000;

    // Cross-server signed request rejected.
    let wrong_server = SignedApplicationSubmit::sign(
        &alice,
        "cta:99999999999999999999999999999999",
        "Alice",
        default_valid_answers(),
        now,
        make_nonce(70),
    );
    assert!(matches!(
        store.submit_signed(&wrong_server, false, now),
        Err(WhitelistAppError::AuthenticationFailed(_))
    ));

    // Spoofed identity_id (claiming Bob's ID with Alice's key) rejected.
    let mut spoofed = SignedApplicationSubmit::sign(
        &alice,
        TEST_SERVER_ID,
        "Alice",
        default_valid_answers(),
        now,
        make_nonce(71),
    );
    spoofed.identity_id = bob.id().as_str().to_owned();
    assert!(matches!(
        store.submit_signed(&spoofed, false, now),
        Err(WhitelistAppError::AuthenticationFailed(_))
    ));

    // Submit and withdraw -> triggers withdraw_cooldown_secs.
    let sub = SignedApplicationSubmit::sign(
        &alice,
        TEST_SERVER_ID,
        "Alice",
        default_valid_answers(),
        now,
        make_nonce(72),
    );
    let created = store
        .submit_signed(&sub, false, now)
        .expect("submit")
        .record;
    let wd = SignedApplicationWithdraw::sign(
        &alice,
        TEST_SERVER_ID,
        &created.application_id,
        now + 5,
        make_nonce(73),
    );
    let withdrawn = store.withdraw_signed(&wd, now + 5).expect("withdraw");
    assert_eq!(withdrawn.status, ApplicationStatus::Withdrawn);

    // Re-submit before withdraw cooldown expires -> rejected with CooldownActive.
    let early = SignedApplicationSubmit::sign(
        &alice,
        TEST_SERVER_ID,
        "Alice",
        default_valid_answers(),
        now + 60,
        make_nonce(74),
    );
    assert!(matches!(
        store.submit_signed(&early, false, now + 60),
        Err(WhitelistAppError::CooldownActive { retry_after_secs }) if retry_after_secs > 200
    ));

    // Re-submit after withdraw cooldown -> succeeds.
    let after = SignedApplicationSubmit::sign(
        &alice,
        TEST_SERVER_ID,
        "Alice",
        default_valid_answers(),
        now + 310,
        make_nonce(75),
    );
    let _ = store
        .submit_signed(&after, false, now + 310)
        .expect("resubmit after withdraw cd");

    // Manual identity data wipe removes all records for Alice while leaving others untouched.
    let bob_sub = SignedApplicationSubmit::sign(
        &bob,
        TEST_SERVER_ID,
        "Bob",
        default_valid_answers(),
        now + 311,
        make_nonce(76),
    );
    let _ = store
        .submit_signed(&bob_sub, false, now + 311)
        .expect("bob submit");
    assert_eq!(store.len(), 3);

    let deleted = store
        .delete_identity_data(&owner, alice.id().as_str())
        .expect("delete alice data");
    assert_eq!(deleted, 2);
    assert_eq!(store.len(), 1);
}

#[test]
fn f02_browser_client_full_lifecycle_over_loopback_http() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::Duration;

    use americasm_browser::whitelist_client::{
        WhitelistBrowserClient, parse_signed_notification_ack_json, parse_signed_status_query_json,
        parse_signed_submit_json, parse_signed_withdraw_json,
    };
    use americasm_server::whitelist_apps::{
        encode_form_spec_response, encode_status_response, encode_submit_response,
    };

    let store = Arc::new(Mutex::new(enabled_store()));
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let now = 1_700_000_000u64;
    let store_srv = Arc::clone(&store);

    // Handle 5 sequential requests: form -> apply -> status -> withdraw -> ack.
    let srv = thread::spawn(move || {
        for _ in 0..5 {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut raw_bytes = Vec::new();
            let mut chunk = [0u8; 2048];
            let hdr_end = loop {
                let n = stream.read(&mut chunk).expect("read hdr");
                assert!(n > 0, "unexpected EOF before headers");
                raw_bytes.extend_from_slice(&chunk[..n]);
                if let Some(pos) = raw_bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos;
                }
            };
            let hdr_str = std::str::from_utf8(&raw_bytes[..hdr_end])
                .expect("utf8 hdr")
                .to_owned();
            let content_len: usize = hdr_str
                .lines()
                .skip(1)
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.trim()
                        .eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse::<usize>().ok())
                        .flatten()
                })
                .unwrap_or(0);
            let total_needed = hdr_end + 4 + content_len;
            while raw_bytes.len() < total_needed {
                let n = stream.read(&mut chunk).expect("read body");
                assert!(n > 0, "unexpected EOF before body");
                raw_bytes.extend_from_slice(&chunk[..n]);
            }
            let first = hdr_str.lines().next().unwrap_or("");
            let path = first.split_whitespace().nth(1).unwrap_or("");
            let body =
                std::str::from_utf8(&raw_bytes[hdr_end + 4..total_needed]).expect("utf8 body");

            let mut guard = store_srv.lock().unwrap();
            let (status, resp_body) = match path {
                "/v1/whitelist/form" => (200u16, encode_form_spec_response(&guard)),
                "/v1/whitelist/apply" => {
                    let req = parse_signed_submit_json(body).expect("parse submit");
                    let out = guard.submit_signed(&req, false, now).expect("submit");
                    (201, encode_submit_response(&out.record))
                }
                "/v1/whitelist/status" => {
                    let req = parse_signed_status_query_json(body).expect("parse status");
                    let st = guard
                        .query_status_signed(&req, false, now + 5)
                        .expect("status");
                    (200, encode_status_response(&st))
                }
                "/v1/whitelist/withdraw" => {
                    let req = parse_signed_withdraw_json(body).expect("parse withdraw");
                    let rec = guard.withdraw_signed(&req, now + 6).expect("withdraw");
                    (200, encode_submit_response(&rec))
                }
                "/v1/whitelist/notifications/ack" => {
                    let req = parse_signed_notification_ack_json(body).expect("parse ack");
                    let count = guard.ack_notifications_signed(&req, now + 7).expect("ack");
                    (200, format!(r#"{{"acknowledged":{count}}}"#))
                }
                _ => (404, r#"{"error":"not found"}"#.to_owned()),
            };
            let http = format!(
                "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                resp_body.len(),
                resp_body
            );
            stream.write_all(http.as_bytes()).expect("write");
        }
    });

    let client =
        WhitelistBrowserClient::new(format!("http://{addr}"), Duration::from_secs(2)).expect("cli");
    let player = PlayerIdentity::from_secret_bytes([88u8; 32]);

    let form = client.fetch_form().expect("fetch form");
    assert!(form.enabled);
    assert_eq!(form.fields.len(), 3);

    let submitted = client
        .submit_application(&SignedApplicationSubmit::sign(
            &player,
            TEST_SERVER_ID,
            "Riley",
            default_valid_answers(),
            now,
            make_nonce(88),
        ))
        .expect("submit");
    assert_eq!(submitted.status, ApplicationStatus::Pending);

    let st = client
        .fetch_status(&SignedApplicationStatusQuery::sign(
            &player,
            TEST_SERVER_ID,
            now + 5,
            make_nonce(89),
        ))
        .expect("status");
    assert!(!st.can_submit);
    assert_eq!(st.history.len(), 1);

    let wd = client
        .withdraw_application(&SignedApplicationWithdraw::sign(
            &player,
            TEST_SERVER_ID,
            &submitted.application_id,
            now + 6,
            make_nonce(90),
        ))
        .expect("withdraw");
    assert_eq!(wd.status, ApplicationStatus::Withdrawn);

    let acked = client
        .ack_notifications(&SignedNotificationAck::sign(
            &player,
            TEST_SERVER_ID,
            Vec::new(),
            now + 7,
            make_nonce(91),
        ))
        .expect("ack");
    assert_eq!(acked, 0);

    srv.join().expect("join server");
}

#[test]
fn f02_full_nonce_cache_rejects_replay_of_oldest_active_nonce_and_codex_helpers_work() {
    let mut store = enabled_store();
    let player = PlayerIdentity::from_secret_bytes([99u8; 32]);
    let now = 1_700_000_000u64;

    let make_u32_nonce = |idx: u32| -> [u8; NONCE_BYTES] {
        let mut n = [0u8; NONCE_BYTES];
        n[..4].copy_from_slice(&idx.to_le_bytes());
        n[15] = 0xAA;
        n
    };

    // Fill the entire anti-replay nonce cache with distinct active status queries within skew.
    let oldest =
        SignedApplicationStatusQuery::sign(&player, TEST_SERVER_ID, now, make_u32_nonce(0));
    store
        .query_status_signed(&oldest, false, now)
        .expect("oldest query accepted");

    for i in 1..MAX_REPLAY_NONCES as u32 {
        let ts = now + u64::from(i % 10) + 1;
        let q = SignedApplicationStatusQuery::sign(&player, TEST_SERVER_ID, ts, make_u32_nonce(i));
        store
            .query_status_signed(&q, false, now + 10)
            .expect("fill cache");
    }

    // Replaying the oldest active nonce while cache is at MAX_REPLAY_NONCES MUST fail with ReplayDetected!
    assert_eq!(
        store.query_status_signed(&oldest, false, now + 10),
        Err(WhitelistAppError::ReplayDetected)
    );

    // Verify exported helper codecs & parsers.
    let err_json = encode_error_json(r#"bad "quote" \ path"#);
    assert_eq!(err_json, r#"{"error":"bad \"quote\" \\ path"}"#);

    let filter = parse_list_filter_query(Some("status=pending&q=cta%3A0123abcd&limit=25&offset=5"));
    assert_eq!(filter.status, Some(ApplicationStatus::Pending));
    assert_eq!(filter.query.as_deref(), Some("cta:0123abcd"));
    assert_eq!(filter.limit, 25);
    assert_eq!(filter.offset, 5);

    let filter_space = parse_list_filter_query(Some("q=Alex+Rivera"));
    assert_eq!(filter_space.query.as_deref(), Some("Alex Rivera"));

    let ctx = parse_reviewer_context_json(
        r#"{"actor":"mod_jane","actor_role":"moderator","enabled":true}"#,
    )
    .expect("parse ctx");
    assert_eq!(ctx.actor, "mod_jane");
    assert_eq!(ctx.role, ReviewerRole::Moderator);
    assert!(parse_reviewer_context_json(r#"{"actor_role":"root"}"#).is_err());

    assert_eq!(
        parse_delete_request_json(r#"{"application_id":"wapp-000001","actor":"owner"}"#)
            .expect("del app"),
        DeleteWhitelistAppTarget::ApplicationId("wapp-000001".to_owned())
    );
    assert_eq!(
        parse_delete_request_json(r#"{"identity_id":"cta:0123456789abcdef0123456789abcdef"}"#)
            .expect("del id"),
        DeleteWhitelistAppTarget::IdentityId("cta:0123456789abcdef0123456789abcdef".to_owned())
    );

    let purge_json = encode_purge_report_json(americasm_server::PurgeReport {
        expired_pending: 2,
        deleted_applications: 5,
        deleted_notifications: 3,
    });
    assert!(purge_json.contains(r#""expired_pending":2"#));
    assert!(purge_json.contains(r#""deleted_applications":5"#));
}

#[test]
fn f02_admin_http_end_to_end_persistent_review_withdrawal_and_admission_hook() {
    use std::net::{IpAddr, Ipv4Addr};
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    use americasm_browser::whitelist_client::{
        encode_signed_status_query_json, encode_signed_submit_json, encode_signed_withdraw_json,
    };
    use americasm_server::AdminHttpServer;

    let tmp_dir = std::env::temp_dir().join(format!(
        "americasm_f02_e2e_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let db_path = tmp_dir.join("whitelist.sqlite");

    let admitted = Arc::new(Mutex::new(HashSet::<String>::new()));
    let admitted_check = Arc::clone(&admitted);
    let admitted_write = Arc::clone(&admitted);

    let store = Arc::new(Mutex::new(WhitelistAppStore::new(
        TEST_SERVER_ID,
        "Neon RP",
    )));
    let mut http = AdminHttpServer::bind("127.0.0.1:0", "f02-secret-token").unwrap();
    http.set_clock_override(Some(1_700_000_000));
    http.configure_whitelist_store(Arc::clone(&store), Some(db_path.clone()), "Neon RP");
    http.set_whitelist_hooks(
        Arc::new(move |cid| admitted_check.lock().unwrap().contains(cid)),
        Arc::new(move |cid| {
            admitted_write.lock().unwrap().insert(cid.to_owned());
        }),
    );

    let host = http.local_addr().to_string();
    let mut dispatch = |method: &str,
                        path: &str,
                        token: Option<&str>,
                        body: &str|
     -> (u16, String) {
        let auth_hdr = token
            .map(|t| format!("Authorization: Bearer {t}\r\n"))
            .unwrap_or_default();
        let raw = format!(
            "{method} {path} HTTP/1.1\r\nHost: {host}\r\n{auth_hdr}Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let resp = http.dispatch_in_process(
            raw.as_bytes(),
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            Instant::now(),
            &mut |_| (500, r#"{"error":"unexpected fallback"}"#.to_owned()),
        );
        let text = String::from_utf8(resp).unwrap();
        let (head, b) = text.split_once("\r\n\r\n").unwrap();
        let status = head
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse::<u16>()
            .unwrap();
        (status, b.to_owned())
    };

    // 1. Owner enables whitelist applications + configures redacted Discord webhook via real HTTP.
    let cfg_body = r#"{"actor":"owner","actor_role":"superadmin","enabled":true,"auto_whitelist_on_accept":true,"discord_webhook_url":"https://discord.com/api/webhooks/123456789012345678/super_secret_token_value_12345678"}"#;
    let (st, body) = dispatch(
        "POST",
        "/v1/whitelist/applications/config",
        Some("f02-secret-token"),
        cfg_body,
    );
    assert_eq!(st, 200, "config update failed: {body}");
    assert!(body.contains(r#""enabled":true"#));
    assert!(!body.contains("super_secret_token_value_12345678"));
    assert!(body.contains("[REDACTED]"));

    // 2. Player 1 fetches form & submits Ed25519-signed application WITHOUT admin Bearer token.
    let (st, form_body) = dispatch("GET", "/v1/whitelist/form", None, "");
    assert_eq!(st, 200);
    assert!(form_body.contains(TEST_SERVER_ID));

    let p1 = PlayerIdentity::generate().unwrap();
    let p1_id = p1.id().as_str().to_owned();
    let submit1 = SignedApplicationSubmit::sign(
        &p1,
        TEST_SERVER_ID,
        "Alex",
        default_valid_answers(),
        1_700_000_000,
        make_nonce(1),
    );
    let (st, sub1_body) = dispatch(
        "POST",
        "/v1/whitelist/apply",
        None,
        &encode_signed_submit_json(&submit1),
    );
    assert_eq!(st, 201, "submit1 failed: {sub1_body}");
    assert!(sub1_body.contains("wapp-000001"));

    // 3. Owner reviews & accepts Player 1 -> fires admission hook + persists to SQLite.
    let review1 = r#"{"actor":"owner","actor_role":"superadmin","application_id":"wapp-000001","decision":"accept","decision_note":"Welcome","expected_revision":1}"#;
    let (st, rev1_body) = dispatch(
        "POST",
        "/v1/whitelist/applications/review",
        Some("f02-secret-token"),
        review1,
    );
    assert_eq!(st, 200, "review1 failed: {rev1_body}");
    assert!(admitted.lock().unwrap().contains(&p1_id));
    assert!(store.lock().unwrap().check_server_admission(&p1_id, false));

    // 4. Player 2 submits, then withdraws -> stale owner approve MUST fail with 409 & NEVER admit!
    let p2 = PlayerIdentity::generate().unwrap();
    let p2_id = p2.id().as_str().to_owned();
    let submit2 = SignedApplicationSubmit::sign(
        &p2,
        TEST_SERVER_ID,
        "Jordan",
        default_valid_answers(),
        1_700_000_000,
        make_nonce(2),
    );
    let (st, sub2_body) = dispatch(
        "POST",
        "/v1/whitelist/apply",
        None,
        &encode_signed_submit_json(&submit2),
    );
    assert_eq!(st, 201, "submit2 failed: {sub2_body}");
    assert!(sub2_body.contains("wapp-000002"));

    let withdraw2 = SignedApplicationWithdraw::sign(
        &p2,
        TEST_SERVER_ID,
        "wapp-000002",
        1_700_000_000,
        make_nonce(3),
    );
    let (st, wd2_body) = dispatch(
        "POST",
        "/v1/whitelist/withdraw",
        None,
        &encode_signed_withdraw_json(&withdraw2),
    );
    assert_eq!(st, 200, "withdraw2 failed: {wd2_body}");

    let stale_approve = r#"{"actor":"owner","actor_role":"superadmin","application_id":"wapp-000002","decision":"accept","expected_revision":1}"#;
    let (st, stale_body) = dispatch(
        "POST",
        "/v1/whitelist/applications/review",
        Some("f02-secret-token"),
        stale_approve,
    );
    assert_eq!(st, 409, "stale approve must fail: {stale_body}");
    assert!(!admitted.lock().unwrap().contains(&p2_id));
    assert!(!store.lock().unwrap().check_server_admission(&p2_id, false));

    // 5. Player 1 queries signed status -> sees whitelisted = true.
    let status_q =
        SignedApplicationStatusQuery::sign(&p1, TEST_SERVER_ID, 1_700_000_000, make_nonce(4));
    let (st, status_body) = dispatch(
        "POST",
        "/v1/whitelist/status",
        None,
        &encode_signed_status_query_json(&status_q),
    );
    assert_eq!(st, 200, "status query failed: {status_body}");
    assert!(
        status_body.contains(r#""whitelisted":true"#),
        "{status_body}"
    );

    // 6. Simulate server restart by reloading from SQLite on disk.
    let conn = Connection::open(&db_path).unwrap();
    let reloaded = WhitelistAppStore::load_from_sqlite(&conn, TEST_SERVER_ID, "Neon RP").unwrap();
    assert!(reloaded.check_server_admission(&p1_id, false));
    assert!(!reloaded.check_server_admission(&p2_id, false));
    assert!(reloaded.config().enabled);

    drop(conn);
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn f02_public_asset_http_server_drives_live_whitelist_browser_client_off_tick() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};

    use americasm_browser::whitelist_client::WhitelistBrowserClient;
    use americasm_resources::ResourceCatalog;
    use americasm_server::{AssetHttpServer, PublicWhitelistBackend};

    let tmp_dir = std::env::temp_dir().join(format!(
        "americasm_f02_asset_http_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let db_path = tmp_dir.join("public_wl.sqlite");

    let mut store = WhitelistAppStore::new(TEST_SERVER_ID, "Public Asset RP");
    let owner = ReviewerContext::new("owner", ReviewerRole::Superadmin);
    let mut cfg = store.config().clone();
    cfg.enabled = true;
    store.update_config(&owner, cfg).unwrap();
    let shared_store = Arc::new(Mutex::new(store));

    let mut asset_http = AssetHttpServer::bind("127.0.0.1:0").expect("bind public AssetHttpServer");
    let mut backend = PublicWhitelistBackend::new(Arc::clone(&shared_store));
    backend.sqlite_path = Some(db_path.clone());
    backend.clock_override = Some(1_700_000_000);
    asset_http.configure_public_whitelist(backend);
    let addr = asset_http.local_addr();

    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let catalog_dir = tmp_dir.clone();
    let poll_thread = thread::spawn(move || {
        let catalog = ResourceCatalog::new(catalog_dir);
        while !stop_bg.load(Ordering::Relaxed) {
            asset_http.poll(&catalog, Instant::now());
            thread::sleep(Duration::from_millis(2));
        }
    });

    let client =
        WhitelistBrowserClient::new(format!("http://{addr}"), Duration::from_secs(3)).unwrap();
    let form = client
        .fetch_form()
        .expect("GET /v1/whitelist/form via AssetHttpServer");
    assert!(form.enabled);
    assert_eq!(form.server_id, TEST_SERVER_ID);

    let player = PlayerIdentity::generate().unwrap();
    let submit = SignedApplicationSubmit::sign(
        &player,
        TEST_SERVER_ID,
        "PublicApplicant",
        default_valid_answers(),
        1_700_000_000,
        make_nonce(41),
    );
    let rec = client
        .submit_application(&submit)
        .expect("POST /v1/whitelist/apply via AssetHttpServer");
    assert_eq!(rec.status, ApplicationStatus::Pending);
    assert_eq!(rec.application_id, "wapp-000001");

    let status_q =
        SignedApplicationStatusQuery::sign(&player, TEST_SERVER_ID, 1_700_000_000, make_nonce(42));
    let status = client
        .fetch_status(&status_q)
        .expect("POST /v1/whitelist/status via AssetHttpServer");
    assert!(!status.whitelisted);
    assert_eq!(
        status
            .active_application
            .as_ref()
            .map(|a| a.application_id.as_str()),
        Some("wapp-000001")
    );

    let withdraw = SignedApplicationWithdraw::sign(
        &player,
        TEST_SERVER_ID,
        "wapp-000001",
        1_700_000_000,
        make_nonce(43),
    );
    let wd_rec = client
        .withdraw_application(&withdraw)
        .expect("POST /v1/whitelist/withdraw via AssetHttpServer");
    assert_eq!(wd_rec.status, ApplicationStatus::Withdrawn);

    // Oversized > 32 KiB POST body MUST be rejected with 413 Payload Too Large!
    {
        use std::io::{Read, Write};
        use std::net::TcpStream;
        let big_body = "x".repeat(33 * 1024);
        let raw = format!(
            "POST /v1/whitelist/apply HTTP/1.1\r\nHost: {addr}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{big_body}",
            big_body.len()
        );
        let mut s = TcpStream::connect(addr).unwrap();
        let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
        let _ = s.write_all(raw.as_bytes());
        let mut resp = String::new();
        let _ = s.read_to_string(&mut resp);
        assert!(
            resp.starts_with("HTTP/1.1 413"),
            "oversized public whitelist POST must return 413, got: {}",
            resp.lines().next().unwrap_or("")
        );
    }

    stop.store(true, Ordering::Relaxed);
    let _ = poll_thread.join();

    // Verify off-tick SQLite persistence survived cleanly.
    let conn = Connection::open(&db_path).unwrap();
    let reloaded =
        WhitelistAppStore::load_from_sqlite(&conn, TEST_SERVER_ID, "Public Asset RP").unwrap();
    assert_eq!(
        reloaded.get("wapp-000001").map(|r| r.status),
        Some(ApplicationStatus::Withdrawn)
    );
    drop(conn);
    let _ = std::fs::remove_dir_all(&tmp_dir);
}
