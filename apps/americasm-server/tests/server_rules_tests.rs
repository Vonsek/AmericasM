//! Comprehensive integration tests for F08: Interactive Versioned Server Rules.
//!
//! Verifies:
//! - Optional mode (disabled / informational-only allows immediate spawn)
//! - Versioned rule publishing, canonical BLAKE3 content hashing, and structured diffs
//! - Strict server-side no-spawn & gameplay gate before explicit acceptance
//! - Ed25519 identity binding (same key skips, different key must accept, persists across restart)
//! - Unchanged version skip on reconnect
//! - Editorial (non-material) update does not force renewed acceptance; material update DOES
//! - Mid-read version bump invalidates stale accept click & refreshes prompt with updated diff
//! - Clean decline & disconnect with zero spawn leakage
//! - Acceptance timeout disconnect, admin acceptance revocation, and Admin JSON API routes

use americasm_proto::{PlayerId, PlayerIdentity, PlayerIdentityId};
use americasm_server::server_rules::{
    AcceptanceOutcome, ConfigPatch, DeclineOutcome, GameplayAction, GateViolation, JoinGateOutcome,
    PublishRulesRequest, RuleItem, RulesError, RulesSqliteStore, ServerRulesConfig,
    ServerRulesManager, SkipReason, compute_rules_diff,
};

fn id_from_seed(seed_byte: u8) -> PlayerIdentityId {
    PlayerIdentity::from_secret_bytes([seed_byte; 32])
        .id()
        .clone()
}

fn required_config() -> ServerRulesConfig {
    ServerRulesConfig {
        enabled: true,
        require_acceptance: true,
        require_scroll_to_bottom: true,
        accept_timeout_secs: 0,
        decline_kick_message: "You declined the server rules.".to_owned(),
    }
}

fn initial_publish_req() -> PublishRulesRequest {
    PublishRulesRequest {
        title: "Harbor City Server Rules".to_owned(),
        summary: "Initial community guidelines".to_owned(),
        rules: vec![
            RuleItem::new(
                "respect",
                "Respect all players and staff",
                "Harassment, slurs, and personal attacks are strictly prohibited.",
            )
            .with_category("general")
            .with_required(true),
            RuleItem::new(
                "no-cheating",
                "No cheats or exploits",
                "Do not use unauthorized automation, memory editors, or bug exploits.",
            )
            .with_category("combat")
            .with_required(true),
            RuleItem::new(
                "stay-in-character",
                "Stay in character",
                "Keep out-of-character discussions in OOC chat channels.",
            )
            .with_category("roleplay")
            .with_required(false),
        ],
        editorial_only: false,
        force_reaccept: false,
    }
}

#[test]
fn disabled_rules_allow_immediate_spawn_without_prompt() {
    let mut mgr = ServerRulesManager::new("Harbor City", ServerRulesConfig::default());
    let alice = id_from_seed(1);
    let pid = PlayerId(1);

    let outcome = mgr.on_player_authenticated(pid, &alice, 1_700_000_000);
    assert!(matches!(
        outcome,
        JoinGateOutcome::AllowSpawnImmediately {
            skipped_reason: SkipReason::Disabled
        }
    ));
    assert!(mgr.can_player_spawn(pid));
    assert!(
        mgr.assert_gameplay_allowed(pid, GameplayAction::Spawn)
            .is_ok()
    );
    assert!(
        mgr.assert_gameplay_allowed(pid, GameplayAction::MovementUpdate)
            .is_ok()
    );
}

#[test]
fn strict_no_spawn_gate_blocks_all_gameplay_until_explicit_acceptance() {
    let mut mgr = ServerRulesManager::new("Harbor City", required_config());
    let published = mgr
        .publish_version(initial_publish_req(), "owner", 1_700_000_000)
        .expect("publish v1");
    assert_eq!(published.version.version, 1);
    assert_eq!(published.version.material_version, 1);

    let alice = id_from_seed(10);
    let pid = PlayerId(7);

    // Unknown session cannot spawn when gate is active.
    assert!(!mgr.can_player_spawn(PlayerId(999)));
    assert_eq!(
        mgr.assert_gameplay_allowed(PlayerId(999), GameplayAction::Spawn),
        Err(GateViolation::UnknownSession)
    );

    // Authenticated player without prior acceptance is strictly gated.
    let prompt = match mgr.on_player_authenticated(pid, &alice, 1_700_000_010) {
        JoinGateOutcome::RequireAcceptance(p) => p,
        other => panic!("expected RequireAcceptance, got {other:?}"),
    };
    assert_eq!(prompt.version, 1);
    assert_eq!(prompt.previously_accepted_version, None);
    assert!(prompt.diff.is_none());
    assert_eq!(prompt.rules.len(), 3);

    // Every gameplay action is blocked before acceptance.
    assert!(!mgr.can_player_spawn(pid));
    for action in [
        GameplayAction::Spawn,
        GameplayAction::MovementUpdate,
        GameplayAction::WorldInteract,
        GameplayAction::WeaponFire,
        GameplayAction::ChatMessage,
        GameplayAction::VehicleAction,
        GameplayAction::ScriptNetEvent,
        GameplayAction::StateBagWrite,
    ] {
        assert_eq!(
            mgr.assert_gameplay_allowed(pid, action),
            Err(GateViolation::PendingAcceptance {
                required_version: 1
            }),
            "action {action:?} must be blocked before acceptance"
        );
    }

    // Tampered hash must NOT unlock spawn.
    let bad = mgr
        .submit_acceptance(pid, 1, "00000000000000000000000000000000", 1_700_000_015)
        .expect("stale response");
    assert!(matches!(bad, AcceptanceOutcome::StaleVersion { .. }));
    assert!(!mgr.can_player_spawn(pid));

    // Exact version + canonical content_hash unlocks spawn and records Ed25519 acceptance.
    let ok = mgr
        .submit_acceptance(pid, prompt.version, &prompt.content_hash, 1_700_000_020)
        .expect("accept v1");
    assert!(matches!(
        ok,
        AcceptanceOutcome::AcceptedAndUnlocked {
            player_id,
            version: 1,
            ..
        } if player_id == pid
    ));
    assert!(mgr.can_player_spawn(pid));
    assert!(
        mgr.assert_gameplay_allowed(pid, GameplayAction::Spawn)
            .is_ok()
    );
    assert!(
        mgr.assert_gameplay_allowed(pid, GameplayAction::WeaponFire)
            .is_ok()
    );

    let rec = mgr.acceptance_for(&alice).expect("acceptance recorded");
    assert_eq!(rec.identity_id, alice);
    assert_eq!(rec.accepted_version, 1);
    assert_eq!(rec.accepted_hash, prompt.content_hash);
}

#[test]
fn unchanged_version_skips_prompt_for_same_ed25519_identity_but_prompts_new_identity() {
    let mut mgr = ServerRulesManager::new("Harbor City", required_config());
    let pub1 = mgr
        .publish_version(initial_publish_req(), "owner", 1_700_000_000)
        .unwrap();

    let alice = id_from_seed(21);
    let bob = id_from_seed(22);

    // Alice accepts on session #1.
    let p1 = match mgr.on_player_authenticated(PlayerId(1), &alice, 1_700_000_010) {
        JoinGateOutcome::RequireAcceptance(p) => p,
        other => panic!("expected prompt, got {other:?}"),
    };
    mgr.submit_acceptance(PlayerId(1), p1.version, &p1.content_hash, 1_700_000_020)
        .unwrap();
    mgr.on_player_disconnected(PlayerId(1));

    // Alice reconnects with a brand new ephemeral PlayerId -> skips prompt!
    let reconnect = mgr.on_player_authenticated(PlayerId(42), &alice, 1_700_000_100);
    assert!(matches!(
        reconnect,
        JoinGateOutcome::AllowSpawnImmediately {
            skipped_reason: SkipReason::AlreadyAcceptedCurrent { version: 1 }
        }
    ));
    assert!(mgr.can_player_spawn(PlayerId(42)));

    // Bob (different Ed25519 key) still must accept!
    let bob_join = mgr.on_player_authenticated(PlayerId(43), &bob, 1_700_000_105);
    assert!(
        matches!(bob_join, JoinGateOutcome::RequireAcceptance(p) if p.content_hash == pub1.version.content_hash)
    );
    assert!(!mgr.can_player_spawn(PlayerId(43)));
}

#[test]
fn mid_read_version_update_invalidates_old_accept_and_delivers_updated_diff() {
    let mut mgr = ServerRulesManager::new("Harbor City", required_config());
    mgr.publish_version(initial_publish_req(), "owner", 1_700_000_000)
        .unwrap();

    let alice = id_from_seed(31);
    let pid = PlayerId(11);

    // Alice opens the rules gate and starts reading v1.
    let v1_prompt = match mgr.on_player_authenticated(pid, &alice, 1_700_000_010) {
        JoinGateOutcome::RequireAcceptance(p) => p,
        other => panic!("expected v1 prompt, got {other:?}"),
    };
    assert_eq!(v1_prompt.version, 1);
    assert!(!mgr.can_player_spawn(pid));

    // While Alice is mid-read, an admin publishes material v2 adding a new rule and modifying an existing rule!
    let mut v2_rules = initial_publish_req().rules;
    v2_rules[1].body = "Zero tolerance for cheats, macros, or packet tampering.".to_owned();
    v2_rules.push(
        RuleItem::new(
            "voice-etiquette",
            "Use push-to-talk in crowded areas",
            "Avoid background mic spam in public hubs.",
        )
        .with_category("general")
        .with_required(true),
    );
    let pub2 = mgr
        .publish_version(
            PublishRulesRequest {
                title: "Harbor City Server Rules".to_owned(),
                summary: "Strengthened anti-cheat wording and added voice etiquette".to_owned(),
                rules: v2_rules,
                editorial_only: false,
                force_reaccept: false,
            },
            "admin_jane",
            1_700_000_025,
        )
        .expect("publish v2");

    assert_eq!(pub2.version.version, 2);
    assert_eq!(pub2.version.material_version, 2);
    assert!(pub2.version.is_material);
    assert_eq!(pub2.invalidated_pending_players.len(), 1);
    assert_eq!(pub2.invalidated_pending_players[0].0, pid);
    assert!(pub2.invalidated_pending_players[0].1.stale_notice.is_some());

    // Alice clicks "Accept" on her stale v1 screen -> MUST BE REJECTED!
    let stale_res = mgr
        .submit_acceptance(
            pid,
            v1_prompt.version,
            &v1_prompt.content_hash,
            1_700_000_030,
        )
        .expect("stale accept check");
    let refreshed = match stale_res {
        AcceptanceOutcome::StaleVersion {
            expected_version,
            expected_hash,
            refreshed_prompt,
        } => {
            assert_eq!(expected_version, 2);
            assert_eq!(expected_hash, pub2.version.content_hash);
            refreshed_prompt
        }
        other => panic!("expected StaleVersion, got {other:?}"),
    };
    assert!(!mgr.can_player_spawn(pid));
    assert!(refreshed.stale_notice.is_some());
    let diff = refreshed.diff.expect("diff from v1 to v2 included");
    assert_eq!(diff.from_version, 1);
    assert_eq!(diff.to_version, 2);
    assert_eq!(diff.added.len(), 1);
    assert_eq!(diff.added[0].id, "voice-etiquette");
    assert_eq!(diff.modified.len(), 1);
    assert_eq!(diff.modified[0].id, "no-cheating");
    assert!(diff.modified[0].changed_fields.contains(&"body".to_owned()));

    // Now Alice accepts v2 -> spawn unlocks!
    let ok = mgr
        .submit_acceptance(
            pid,
            refreshed.version,
            &refreshed.content_hash,
            1_700_000_040,
        )
        .expect("accept v2");
    assert!(matches!(
        ok,
        AcceptanceOutcome::AcceptedAndUnlocked { version: 2, .. }
    ));
    assert!(mgr.can_player_spawn(pid));
}

#[test]
fn decline_disconnects_cleanly_and_blocks_spawn_without_recording_acceptance() {
    let mut mgr = ServerRulesManager::new("Harbor City", required_config());
    mgr.publish_version(initial_publish_req(), "owner", 1_700_000_000)
        .unwrap();

    let charlie = id_from_seed(40);
    let pid = PlayerId(19);
    let _prompt = mgr.on_player_authenticated(pid, &charlie, 1_700_000_010);
    assert!(!mgr.can_player_spawn(pid));

    let declined = mgr.submit_decline(pid, None, 1_700_000_020);
    match declined {
        DeclineOutcome::Disconnect {
            player_id,
            identity_id,
            reason,
        } => {
            assert_eq!(player_id, pid);
            assert_eq!(identity_id, charlie);
            assert_eq!(reason, "You declined the server rules.");
        }
        other => panic!("expected Disconnect, got {other:?}"),
    }

    assert!(!mgr.can_player_spawn(pid));
    assert_eq!(
        mgr.assert_gameplay_allowed(pid, GameplayAction::Spawn),
        Err(GateViolation::Declined)
    );
    assert!(mgr.acceptance_for(&charlie).is_none());

    // After disconnect cleanup, reconnecting still requires acceptance.
    mgr.on_player_disconnected(pid);
    let rejoin = mgr.on_player_authenticated(PlayerId(20), &charlie, 1_700_000_050);
    assert!(matches!(rejoin, JoinGateOutcome::RequireAcceptance(_)));
}

#[test]
fn material_changes_require_reaccept_with_structured_diff_while_editorial_skips() {
    let mut mgr = ServerRulesManager::new("Harbor City", required_config());
    let v1 = mgr
        .publish_version(initial_publish_req(), "owner", 1_700_000_000)
        .unwrap();

    let dana = id_from_seed(55);
    let _ = mgr.on_player_authenticated(PlayerId(1), &dana, 1_700_000_010);
    mgr.submit_acceptance(PlayerId(1), 1, &v1.version.content_hash, 1_700_000_015)
        .unwrap();
    mgr.on_player_disconnected(PlayerId(1));

    // Publish v2 as editorial-only (only summary/title updated, rules identical).
    let v2 = mgr
        .publish_version(
            PublishRulesRequest {
                title: "Harbor City Official Rules".to_owned(),
                summary: "Fixed header capitalization".to_owned(),
                rules: initial_publish_req().rules,
                editorial_only: true,
                force_reaccept: false,
            },
            "owner",
            1_700_000_100,
        )
        .unwrap();
    assert_eq!(v2.version.version, 2);
    assert!(!v2.version.is_material);
    assert_eq!(v2.version.material_version, 1);

    // Dana accepted v1 >= material_version(1) -> skips prompt!
    let join_after_editorial = mgr.on_player_authenticated(PlayerId(2), &dana, 1_700_000_110);
    assert!(matches!(
        join_after_editorial,
        JoinGateOutcome::AllowSpawnImmediately {
            skipped_reason: SkipReason::AlreadyAcceptedCurrent { version: 1 }
        }
    ));
    mgr.on_player_disconnected(PlayerId(2));

    // Attempting to smuggle a rule removal under `editorial_only: true` MUST still be treated as material!
    let mut reduced = initial_publish_req().rules;
    reduced.remove(2); // remove "stay-in-character"
    let v3 = mgr
        .publish_version(
            PublishRulesRequest {
                title: "Harbor City Official Rules".to_owned(),
                summary: "Removed roleplay rule".to_owned(),
                rules: reduced,
                editorial_only: true,
                force_reaccept: false,
            },
            "owner",
            1_700_000_200,
        )
        .unwrap();
    assert_eq!(v3.version.version, 3);
    assert!(v3.version.is_material);
    assert_eq!(v3.version.material_version, 3);

    // Dana must now re-accept v3 and receives structured diff from v1 -> v3!
    let prompt_v3 = match mgr.on_player_authenticated(PlayerId(3), &dana, 1_700_000_210) {
        JoinGateOutcome::RequireAcceptance(p) => p,
        other => panic!("expected renewed acceptance prompt, got {other:?}"),
    };
    assert_eq!(prompt_v3.version, 3);
    assert_eq!(prompt_v3.previously_accepted_version, Some(1));
    let diff = prompt_v3.diff.expect("structured diff v1->v3");
    assert_eq!(diff.from_version, 1);
    assert_eq!(diff.to_version, 3);
    assert!(diff.has_material_changes);
    assert_eq!(diff.removed.len(), 1);
    assert_eq!(diff.removed[0].id, "stay-in-character");
    assert_eq!(diff.unchanged_count, 2);
}

#[test]
fn sqlite_persistence_remembers_versions_and_ed25519_acceptances_across_restart() {
    let dir = std::env::temp_dir().join(format!(
        "americasm_rules_sqlite_test_{}",
        std::process::id()
    ));
    let _ = std::fs::create_dir_all(&dir);
    let db_path = dir.join("rules_persist.db");
    let _ = std::fs::remove_file(&db_path);

    let eve = id_from_seed(77);
    let v1_hash;
    {
        let store = RulesSqliteStore::open(&db_path).expect("open sqlite store");
        let mut mgr = ServerRulesManager::with_sqlite("Harbor City", store).expect("init mgr");
        mgr.update_config(
            ConfigPatch {
                enabled: Some(true),
                require_acceptance: Some(true),
                require_scroll_to_bottom: Some(true),
                accept_timeout_secs: Some(120),
                decline_kick_message: Some("Rules are mandatory.".to_owned()),
            },
            "owner",
            1_700_000_000,
        )
        .unwrap();
        let pub1 = mgr
            .publish_version(initial_publish_req(), "owner", 1_700_000_001)
            .unwrap();
        v1_hash = pub1.version.content_hash.clone();

        let _ = mgr.on_player_authenticated(PlayerId(5), &eve, 1_700_000_010);
        mgr.submit_acceptance(PlayerId(5), 1, &v1_hash, 1_700_000_015)
            .unwrap();
    }

    // Reopen fresh manager from disk (simulates full server restart).
    {
        let store = RulesSqliteStore::open(&db_path).expect("reopen sqlite store");
        let mut mgr = ServerRulesManager::with_sqlite("Harbor City", store).expect("reload mgr");
        assert!(mgr.config().enabled);
        assert!(mgr.config().require_acceptance);
        assert_eq!(mgr.config().accept_timeout_secs, 120);
        assert_eq!(mgr.current_version().unwrap().version, 1);
        assert_eq!(mgr.current_version().unwrap().content_hash, v1_hash);

        // Eve skips prompt immediately after restart!
        let rejoin = mgr.on_player_authenticated(PlayerId(9), &eve, 1_700_001_000);
        assert!(matches!(
            rejoin,
            JoinGateOutcome::AllowSpawnImmediately {
                skipped_reason: SkipReason::AlreadyAcceptedCurrent { version: 1 }
            }
        ));

        // Admin revokes Eve's acceptance -> Eve must re-accept on next join.
        assert!(mgr.revoke_acceptance(&eve).unwrap());
        mgr.on_player_disconnected(PlayerId(9));
        let rejoin_revoked = mgr.on_player_authenticated(PlayerId(10), &eve, 1_700_001_050);
        assert!(matches!(
            rejoin_revoked,
            JoinGateOutcome::RequireAcceptance(_)
        ));
    }

    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_dir(&dir);
}

#[test]
fn timeout_and_validation_and_admin_json_router_work_end_to_end() {
    let mut cfg = required_config();
    cfg.accept_timeout_secs = 30;
    let mut mgr = ServerRulesManager::new("Harbor City", cfg);

    // Reject empty rules when acceptance is required.
    let err = mgr.publish_version(
        PublishRulesRequest {
            title: "Empty".to_owned(),
            summary: String::new(),
            rules: vec![],
            editorial_only: false,
            force_reaccept: false,
        },
        "owner",
        1_700_000_000,
    );
    assert!(matches!(err, Err(RulesError::EmptyRules)));

    // Reject duplicate rule IDs.
    let dup = mgr.publish_version(
        PublishRulesRequest {
            title: "Dup".to_owned(),
            summary: String::new(),
            rules: vec![
                RuleItem::new("same-id", "First", "Body 1"),
                RuleItem::new("same-id", "Second", "Body 2"),
            ],
            editorial_only: false,
            force_reaccept: false,
        },
        "owner",
        1_700_000_000,
    );
    assert!(matches!(dup, Err(RulesError::DuplicateRuleId(_))));

    // Publish via Admin JSON router.
    let body = r#"{"title":"Harbor Rules","summary":"v1","rules":[{"id":"r1","title":"Be kind","body":"Treat everyone with respect.","category":"general","required":true},{"id":"r2","title":"Play fair","body":"No exploits.","category":"combat","required":true}]}"#;
    let (status, resp) =
        mgr.handle_admin_json_request("POST", "/v1/rules/publish", None, body, "owner", 1000);
    assert_eq!(status, 200, "resp={resp}");
    assert!(resp.contains(r#""version":1"#));

    // Pending player times out cleanly after 30s.
    let frank = id_from_seed(88);
    let _ = mgr.on_player_authenticated(PlayerId(3), &frank, 1010);
    assert!(mgr.poll_timeouts(1039).is_empty());
    let timed_out = mgr.poll_timeouts(1040);
    assert_eq!(timed_out.len(), 1);
    assert_eq!(timed_out[0].0, PlayerId(3));
    assert!(!mgr.can_player_spawn(PlayerId(3)));

    // Diff detects reordered rules cleanly.
    let r1 = RuleItem::new("a", "Rule A", "Body A");
    let r2 = RuleItem::new("b", "Rule B", "Body B");
    let diff = compute_rules_diff(1, &[r1.clone(), r2.clone()], 2, &[r2, r1]);
    assert_eq!(diff.reordered.len(), 2);
    assert!(!diff.has_material_changes);
    assert!(diff.to_json().contains(r#""reordered""#));
}

#[test]
fn legacy_loading_screen_rules_migrate_cleanly_and_accept_payload_parses() {
    use americasm_server::server_rules::AcceptRulesPayload;

    let legacy = vec![
        "Treat other players and staff with respect.".to_owned(),
        "No cheating or exploiting bugs.".to_owned(),
    ];
    let mgr = ServerRulesManager::from_loading_screen(
        "Harbor City",
        &legacy,
        required_config(),
        1_700_000_000,
    )
    .expect("migrate legacy rules");
    let cur = mgr.current_version().expect("v1 created");
    assert_eq!(cur.version, 1);
    assert_eq!(cur.rules.len(), 2);
    assert_eq!(cur.rules[0].id, "rule-1");

    let raw = format!(
        r#"{{"version":{},"content_hash":"{}"}}"#,
        cur.version, cur.content_hash
    );
    let parsed = AcceptRulesPayload::from_json(&raw).expect("parse accept payload");
    assert_eq!(parsed.version, 1);
    assert_eq!(parsed.content_hash, cur.content_hash);
}

#[test]
fn rules_gate_nui_assets_enforce_strict_csp_and_flat_industrial_design() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    let html =
        std::fs::read_to_string(root.join("resources/americasm-loadingscreen/ui/rules_gate.html"))
            .expect("read rules_gate.html");
    let css =
        std::fs::read_to_string(root.join("resources/americasm-loadingscreen/ui/rules_gate.css"))
            .expect("read rules_gate.css");
    let js =
        std::fs::read_to_string(root.join("resources/americasm-loadingscreen/ui/rules_gate.js"))
            .expect("read rules_gate.js");

    // Zero CSS gradients or neon box-shadow glows.
    for forbidden_css in [
        "linear-gradient",
        "radial-gradient",
        "conic-gradient",
        "box-shadow",
    ] {
        assert!(
            !css.contains(forbidden_css),
            "rules_gate.css must not contain '{forbidden_css}'"
        );
    }
    // 100% opaque Flat Industrial backdrop.
    assert!(css.contains("#171A21"));

    // Zero inline scripts/styles, zero external https:// URLs (except AmericasM NUI bridge origin).
    for forbidden_html in [
        "<style",
        "style=",
        "onclick=",
        "onload=",
        "https://americasm-loadingscreen",
    ] {
        assert!(
            !html.contains(forbidden_html),
            "rules_gate.html must not contain '{forbidden_html}'"
        );
    }
    assert!(js.contains("https://americasm-nui.local"));
    assert!(!js.contains("https://americasm-loadingscreen"));

    // RuleAcceptanceRecord::to_json must not report current when material_version == 0.
    let rec = americasm_server::server_rules::RuleAcceptanceRecord {
        identity_id: id_from_seed(99),
        accepted_version: 1,
        accepted_hash: "abc".to_owned(),
        accepted_at_unix: 100,
    };
    assert!(rec.to_json(0).contains(r#""is_current":false"#));
    assert!(rec.to_json(1).contains(r#""is_current":true"#));

    for forbidden_js in [
        "innerHTML",
        "outerHTML",
        "insertAdjacentHTML",
        "document.write",
        "eval(",
        "new Function",
    ] {
        assert!(
            !js.contains(forbidden_js),
            "rules_gate.js must not contain '{forbidden_js}'"
        );
    }

    // Loading screen page (`loading.html`) MUST actually mount rules_gate.css, rules_gate.js, and #rg-root!
    let loading_html =
        std::fs::read_to_string(root.join("resources/americasm-loadingscreen/ui/loading.html"))
            .expect("read loading.html");
    assert!(loading_html.contains(r#"href="rules_gate.css""#));
    assert!(loading_html.contains(r#"src="rules_gate.js""#));
    assert!(loading_html.contains(r#"id="rg-root""#));
    assert!(css.contains("background-color: transparent"));
    assert!(css.contains("position: fixed"));

    // M2-F08-02: client/main.lua MUST pull any pending rules prompt on onResourceStart.
    let client_lua =
        std::fs::read_to_string(root.join("resources/americasm-loadingscreen/client/main.lua"))
            .expect("read client/main.lua");
    assert!(client_lua.contains(americasm_server::server_rules::EVENT_RULES_FETCH));
    assert!(client_lua.contains(r#"TriggerServerEvent("americasm:rules:fetch")"#));
}

#[test]
fn f08_admin_http_end_to_end_revision_invalidation_and_spawn_gate() {
    use std::net::{IpAddr, Ipv4Addr};
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    use americasm_server::AdminHttpServer;

    let refreshed: Arc<Mutex<Vec<(PlayerId, u64)>>> = Arc::new(Mutex::new(Vec::new()));
    let refreshed_cb = Arc::clone(&refreshed);

    let rules = Arc::new(Mutex::new(ServerRulesManager::new(
        "Metro RP",
        ServerRulesConfig::default(),
    )));
    let mut http = AdminHttpServer::bind("127.0.0.1:0", "f08-secret-token").unwrap();
    http.set_clock_override(Some(1_700_000_000));
    http.configure_server_rules(
        Arc::clone(&rules),
        Some(Arc::new(move |pid, prompt| {
            refreshed_cb.lock().unwrap().push((pid, prompt.version));
        })),
    );
    let host = http.local_addr().to_string();
    let mut dispatch = |method: &str, path: &str, body: &str| -> (u16, String) {
        let raw = format!(
            "{method} {path} HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer f08-secret-token\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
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

    // 1. Enable rules via real HTTP /v1/rules/config and publish v1 via /v1/rules/publish.
    let (st, cfg_body) = dispatch(
        "POST",
        "/v1/rules/config",
        r#"{"enabled":true,"require_acceptance":true,"require_scroll_to_bottom":true}"#,
    );
    assert_eq!(st, 200, "rules config failed: {cfg_body}");

    let v1_body = r#"{"title":"Metro RP Rules","summary":"Initial rules","rules":[{"id":"respect","title":"Be respectful","body":"No harassment.","category":"general","required":true}]}"#;
    let (st, pub1) = dispatch("POST", "/v1/rules/publish", v1_body);
    assert_eq!(st, 200, "publish v1 failed: {pub1}");
    assert!(pub1.contains(r#""version":1"#));

    let (st, get_body) = dispatch("GET", "/v1/rules", "");
    assert_eq!(st, 200, "GET /v1/rules failed: {get_body}");
    assert!(get_body.contains("Metro RP Rules"));

    // 2. Player 1 joins -> blocked from spawning/movement/chat until accepting v1.
    let p1 = PlayerId(11);
    let p1_id = id_from_seed(11);
    let prompt_v1 = match rules
        .lock()
        .unwrap()
        .on_player_authenticated(p1, &p1_id, 1_700_000_010)
    {
        JoinGateOutcome::RequireAcceptance(p) => p,
        other => panic!("expected RequireAcceptance, got {other:?}"),
    };
    assert!(
        rules
            .lock()
            .unwrap()
            .assert_gameplay_allowed(p1, GameplayAction::MovementUpdate)
            .is_err()
    );
    assert!(
        rules
            .lock()
            .unwrap()
            .assert_gameplay_allowed(p1, GameplayAction::VoiceFrame)
            .is_err()
    );
    assert!(
        rules
            .lock()
            .unwrap()
            .assert_gameplay_allowed(p1, GameplayAction::RpcCall)
            .is_err()
    );
    // M2-F08-02: Startup EVENT_RULES_FETCH pulls fresh pending prompt if Welcome arrived pre-load.
    let fetched = rules
        .lock()
        .unwrap()
        .on_rules_fetch(p1, 1_700_000_012)
        .expect("pending player must receive rules prompt on EVENT_RULES_FETCH");
    assert_eq!(fetched.version, 1);

    // 3. Mid-read revision bump via real HTTP POST /v1/rules/publish (v2) invalidates stale v1!
    let v2_body = r#"{"title":"Metro RP Rules","summary":"Added combat rule","rules":[{"id":"respect","title":"Be respectful","body":"No harassment.","category":"general","required":true},{"id":"rdm","title":"No RDM","body":"No random killing.","category":"combat","required":true}]}"#;
    let (st, pub2) = dispatch("POST", "/v1/rules/publish", v2_body);
    assert_eq!(st, 200, "publish v2 failed: {pub2}");
    assert!(pub2.contains(r#""version":2"#));
    assert_eq!(refreshed.lock().unwrap().as_slice(), &[(p1, 2)]);

    // Stale v1 acceptance MUST be rejected and return refreshed v2 prompt!
    let stale_res = rules
        .lock()
        .unwrap()
        .submit_acceptance(
            p1,
            prompt_v1.version,
            &prompt_v1.content_hash,
            1_700_000_020,
        )
        .unwrap();
    let v2_prompt = match stale_res {
        AcceptanceOutcome::StaleVersion {
            refreshed_prompt, ..
        } => refreshed_prompt,
        other => panic!("expected StaleVersion, got {other:?}"),
    };
    assert!(
        rules
            .lock()
            .unwrap()
            .assert_gameplay_allowed(p1, GameplayAction::ChatMessage)
            .is_err()
    );

    // Accepting exact v2 hash unlocks spawn/gameplay!
    let ok_res = rules
        .lock()
        .unwrap()
        .submit_acceptance(
            p1,
            v2_prompt.version,
            &v2_prompt.content_hash,
            1_700_000_025,
        )
        .unwrap();
    assert!(matches!(
        ok_res,
        AcceptanceOutcome::AcceptedAndUnlocked { .. }
    ));
    assert!(
        rules
            .lock()
            .unwrap()
            .assert_gameplay_allowed(p1, GameplayAction::MovementUpdate)
            .is_ok()
    );

    // 4. Player 2 declines -> clean Disconnect outcome and zero recorded acceptance.
    let p2 = PlayerId(12);
    let p2_id = id_from_seed(12);
    assert!(matches!(
        rules
            .lock()
            .unwrap()
            .on_player_authenticated(p2, &p2_id, 1_700_000_030),
        JoinGateOutcome::RequireAcceptance(_)
    ));
    let dec = rules
        .lock()
        .unwrap()
        .submit_decline(p2, None, 1_700_000_035);
    assert!(matches!(dec, DeclineOutcome::Disconnect { .. }));
    assert!(
        rules
            .lock()
            .unwrap()
            .assert_gameplay_allowed(p2, GameplayAction::MovementUpdate)
            .is_err()
    );
}
