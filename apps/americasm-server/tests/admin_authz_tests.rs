//! Integration and adversarial security tests for F18 (Two-Person Admin Approval)
//! and F20 (Temporary Staff Permissions).

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Duration;

use americasm_server::admin_approval::{
    ActionApprovalRule, ActorContext, AdminInterface, ApprovalError, ApprovalManager,
    ApprovalPolicyConfig, ApprovalProposalSpec, ApprovalState, GateOutcome, SensitiveAction,
    SharedApprovalManager,
};

fn actor(
    username: &str,
    role_level: u8,
    interface: AdminInterface,
    session_fp: Option<&str>,
    cred_secret: Option<&str>,
) -> ActorContext {
    ActorContext::new(
        username,
        role_level,
        interface,
        session_fp.map(str::to_owned),
        cred_secret.map(|s| *blake3::hash(s.as_bytes()).as_bytes()),
    )
    .expect("valid actor context")
}

fn ban_spec(player_id: &str, reason: &str) -> ApprovalProposalSpec {
    let mut params = BTreeMap::new();
    params.insert("player_id".to_owned(), player_id.to_owned());
    params.insert("permanent".to_owned(), "true".to_owned());
    ApprovalProposalSpec::new(
        SensitiveAction::PermanentBan,
        format!("#{player_id}"),
        params,
        reason,
    )
    .expect("valid proposal spec")
}

#[test]
fn f18_disabled_by_default_preserves_single_owner_workflow_unchanged() {
    let mut mgr = ApprovalManager::new(ApprovalPolicyConfig::default());
    assert!(!mgr.policy().enabled);

    let owner = actor(
        "owner",
        4,
        AdminInterface::WebPanel,
        Some("sess-1"),
        Some("owner-tok"),
    );
    let rcon_actor = actor("owner", 4, AdminInterface::Rcon, None, Some("rcon-pw"));
    let http_actor = actor("owner", 4, AdminInterface::AdminHttp, None, Some("api-tok"));
    let ingame_actor = actor(
        "cta:0123456789abcdef",
        4,
        AdminInterface::InGameAdmin,
        None,
        None,
    );

    for act in [&owner, &rcon_actor, &http_actor, &ingame_actor] {
        let decision = mgr
            .gate_action(act, ban_spec("7", "cheating"), None, 1_700_000_000)
            .expect("disabled policy must allow direct execution");
        assert!(matches!(decision, GateOutcome::ExecuteDirectly));
    }

    assert!(mgr.list_proposals(1_700_000_000).is_empty());
    assert!(mgr.audit_history().is_empty());
}

#[test]
fn f18_full_two_person_approval_lifecycle_and_audit_trail() {
    let mut policy = ApprovalPolicyConfig::default_enabled();
    policy.default_ttl_secs = 600;
    let mut mgr = ApprovalManager::new(policy);

    let alice = actor(
        "alice",
        3,
        AdminInterface::WebPanel,
        Some("sess-a1"),
        Some("tok-alice"),
    );
    let bob = actor(
        "bob",
        3,
        AdminInterface::WebPanel,
        Some("sess-b1"),
        Some("tok-bob"),
    );
    let spec = ban_spec("42", "confirmed aimbot");

    // 1. Alice requests sensitive action -> queued for approval, not executed.
    let gate = mgr
        .gate_action(&alice, spec.clone(), None, 1_700_000_000)
        .expect("proposal queued");
    let proposal = match gate {
        GateOutcome::ApprovalRequired(p) => p,
        other => panic!("expected ApprovalRequired, got {other:?}"),
    };
    assert_eq!(proposal.state, ApprovalState::Pending);
    assert_eq!(proposal.requester_canonical_id, "alice");
    assert_eq!(proposal.expires_unix_secs, 1_700_000_600);

    // 2. Bob (distinct admin) approves with exact hash.
    let approved = mgr
        .approve_proposal(
            &proposal.id,
            &bob,
            Some(&proposal.proposal_hash_hex),
            "verified replay",
            1_700_000_050,
        )
        .expect("distinct admin approval must succeed");
    assert_eq!(approved.state, ApprovalState::Approved);
    assert_eq!(approved.approvals.len(), 1);
    assert_eq!(approved.approvals[0].approver_canonical_id, "bob");

    // 3. Execute once with matching spec.
    let shared = SharedApprovalManager::new(mgr);
    let runs = Arc::new(AtomicUsize::new(0));
    let runs_c = Arc::clone(&runs);
    let summary = shared
        .execute_approved(&proposal.id, &alice, &spec, 1_700_000_060, move || {
            runs_c.fetch_add(1, Ordering::SeqCst);
            Ok("banned #42".to_owned())
        })
        .expect("approved execution must succeed");
    assert_eq!(summary.execution_output, "banned #42");
    assert_eq!(runs.load(Ordering::SeqCst), 1);

    // 4. Verify terminal state and complete audit trail.
    let guard = shared.lock();
    let final_rec = guard.get_proposal(&proposal.id, 1_700_000_061).unwrap();
    assert!(matches!(final_rec.state, ApprovalState::Executed { .. }));
    let actions: Vec<&str> = guard
        .audit_history()
        .iter()
        .map(|e| e.action.as_str())
        .collect();
    assert!(actions.contains(&"approval_requested"));
    assert!(actions.contains(&"approval_approved"));
    assert!(actions.contains(&"approval_execution_started"));
    assert!(actions.contains(&"approval_executed"));
}

#[test]
fn f18_blocks_self_approval_across_second_session_case_alias_and_shared_token() {
    let mut mgr = ApprovalManager::new(ApprovalPolicyConfig::default_enabled());
    mgr.register_identity_alias("cta:alice_ed25519_001", "alice")
        .expect("register alias");

    let alice_sess1 = actor(
        "alice",
        3,
        AdminInterface::WebPanel,
        Some("session-tab-1"),
        Some("secret-token-alice"),
    );
    let spec = ban_spec("9", "griefing");
    let prop = mgr
        .create_proposal(&alice_sess1, spec, 1_700_000_000)
        .expect("proposal created");

    // Attack 1: Exact same actor & session.
    assert_eq!(
        mgr.approve_proposal(&prop.id, &alice_sess1, None, "self", 1_700_000_010),
        Err(ApprovalError::SelfApprovalForbidden)
    );

    // Attack 2: Second browser tab / different session cookie & mixed case username.
    let alice_sess2 = actor(
        "  ALICE ",
        3,
        AdminInterface::WebPanel,
        Some("session-tab-2"),
        Some("secret-token-alice-different-session"),
    );
    assert_eq!(
        mgr.approve_proposal(&prop.id, &alice_sess2, None, "second tab", 1_700_000_011),
        Err(ApprovalError::SelfApprovalForbidden)
    );

    // Attack 3: Different username, SAME underlying Bearer token / credential fingerprint!
    let alice_alt_bearer = actor(
        "alice_alt",
        3,
        AdminInterface::AdminHttp,
        None,
        Some("secret-token-alice"),
    );
    assert_eq!(
        mgr.approve_proposal(
            &prop.id,
            &alice_alt_bearer,
            None,
            "same token",
            1_700_000_012
        ),
        Err(ApprovalError::SelfApprovalForbidden)
    );

    // Attack 4: Linked in-game Ed25519 identity belonging to same physical operator.
    let alice_ingame = actor(
        "cta:alice_ed25519_001",
        3,
        AdminInterface::InGameAdmin,
        Some("ingame-conn-7"),
        Some("ed25519-key-alice"),
    );
    assert_eq!(
        mgr.approve_proposal(&prop.id, &alice_ingame, None, "ingame self", 1_700_000_013),
        Err(ApprovalError::SelfApprovalForbidden)
    );

    // Attack 5: Built-in "owner" vs "superadmin" canonical alias.
    let owner_a = actor(
        "owner",
        4,
        AdminInterface::WebPanel,
        Some("s-o1"),
        Some("owner-secret"),
    );
    let superadmin_b = actor(
        "superadmin",
        4,
        AdminInterface::WebPanel,
        Some("s-o2"),
        Some("owner-secret-other"),
    );
    let owner_prop = mgr
        .create_proposal(&owner_a, ban_spec("10", "spam"), 1_700_000_020)
        .expect("owner proposal");
    assert_eq!(
        mgr.approve_proposal(
            &owner_prop.id,
            &superadmin_b,
            None,
            "alias self",
            1_700_000_021
        ),
        Err(ApprovalError::SelfApprovalForbidden)
    );

    // Attack 6: Generic/unattributed actors cannot approve.
    let generic = ActorContext::new("admin_http", 4, AdminInterface::AdminHttp, None, None);
    assert_eq!(generic, Err(ApprovalError::InvalidActor));

    // Verify self-approval attempts are logged in audit trail.
    let blocked_count = mgr
        .audit_history()
        .iter()
        .filter(|e| e.action == "approval_self_approval_blocked")
        .count();
    assert_eq!(blocked_count, 5);
}

#[test]
fn f18_cryptographic_hash_binding_rejects_any_proposal_mutation() {
    let mut mgr = ApprovalManager::new(ApprovalPolicyConfig::default_enabled());
    let alice = actor(
        "alice",
        3,
        AdminInterface::WebPanel,
        Some("s-a"),
        Some("tok-a"),
    );
    let bob = actor(
        "bob",
        3,
        AdminInterface::WebPanel,
        Some("s-b"),
        Some("tok-b"),
    );

    // Verify hash determinism independent of BTreeMap insertion order and length-prefix collision resistance.
    let mut p1 = BTreeMap::new();
    p1.insert("b".to_owned(), "2".to_owned());
    p1.insert("a".to_owned(), "1".to_owned());
    let mut p2 = BTreeMap::new();
    p2.insert("a".to_owned(), "1".to_owned());
    p2.insert("b".to_owned(), "2".to_owned());
    let s1 = ApprovalProposalSpec::new(SensitiveAction::Unban, "ab", p1, "c").unwrap();
    let s2 = ApprovalProposalSpec::new(SensitiveAction::Unban, "ab", p2, "c").unwrap();
    let s_shift =
        ApprovalProposalSpec::new(SensitiveAction::Unban, "a", BTreeMap::new(), "bc").unwrap();
    let s_shift2 =
        ApprovalProposalSpec::new(SensitiveAction::Unban, "ab", BTreeMap::new(), "c").unwrap();
    assert_eq!(s1.proposal_hash(), s2.proposal_hash());
    assert_ne!(s_shift.proposal_hash(), s_shift2.proposal_hash());

    let orig_spec = ban_spec("12", "cheating");
    let prop = mgr
        .create_proposal(&alice, orig_spec.clone(), 1_700_000_000)
        .unwrap();

    // Approving with wrong expected hash must fail.
    assert_eq!(
        mgr.approve_proposal(
            &prop.id,
            &bob,
            Some("0000000000000000000000000000000000000000000000000000000000000000"),
            "wrong hash",
            1_700_000_005,
        ),
        Err(ApprovalError::ProposalHashMismatch)
    );

    // Approve with correct hash.
    mgr.approve_proposal(
        &prop.id,
        &bob,
        Some(&prop.proposal_hash_hex),
        "ok",
        1_700_000_010,
    )
    .unwrap();

    // Attempting to execute with a mutated target, param, or reason must fail and never run closure.
    let shared = SharedApprovalManager::new(mgr);
    let ran = Arc::new(AtomicUsize::new(0));

    let mutated_target = ban_spec("99", "cheating");
    let mutated_reason = ban_spec("12", "different reason");
    let mut mutated_params_map = orig_spec.params.clone();
    mutated_params_map.insert("extra".to_owned(), "injected".to_owned());
    let mutated_params = ApprovalProposalSpec::new(
        SensitiveAction::PermanentBan,
        "#12",
        mutated_params_map,
        "cheating",
    )
    .unwrap();

    for mutated in [mutated_target, mutated_reason, mutated_params] {
        let ran_c = Arc::clone(&ran);
        let res = shared.execute_approved(&prop.id, &alice, &mutated, 1_700_000_020, move || {
            ran_c.fetch_add(1, Ordering::SeqCst);
            Ok("should never execute".to_owned())
        });
        assert_eq!(res, Err(ApprovalError::ProposalHashMismatch));
    }
    assert_eq!(ran.load(Ordering::SeqCst), 0);

    // Amending an already-approved proposal MUST invalidate existing approvals!
    {
        let mut guard = shared.lock();
        let amended = guard
            .amend_proposal(
                &prop.id,
                &alice,
                ban_spec("12", "updated evidence"),
                1_700_000_025,
            )
            .expect("requester can amend");
        assert_eq!(amended.state, ApprovalState::Pending);
        assert!(amended.approvals.is_empty());
        assert_ne!(amended.proposal_hash_hex, prop.proposal_hash_hex);
    }

    // Cannot execute after amendment without fresh approval!
    let res = shared.execute_approved(
        &prop.id,
        &alice,
        &ban_spec("12", "updated evidence"),
        1_700_000_030,
        || Ok("nope".to_owned()),
    );
    assert_eq!(res, Err(ApprovalError::NotApproved));
}

#[test]
fn f18_atomic_single_execution_lock_prevents_concurrent_and_replay_execution() {
    let mut mgr = ApprovalManager::new(ApprovalPolicyConfig::default_enabled());
    let alice = actor(
        "alice",
        3,
        AdminInterface::WebPanel,
        Some("s-a"),
        Some("tok-a"),
    );
    let bob = actor(
        "bob",
        3,
        AdminInterface::WebPanel,
        Some("s-b"),
        Some("tok-b"),
    );
    let spec = ban_spec("77", "exploit");

    let prop = mgr
        .create_proposal(&alice, spec.clone(), 1_700_000_000)
        .unwrap();
    mgr.approve_proposal(
        &prop.id,
        &bob,
        Some(&prop.proposal_hash_hex),
        "approved",
        1_700_000_005,
    )
    .unwrap();

    let shared = Arc::new(SharedApprovalManager::new(mgr));
    let threads = 16usize;
    let barrier = Arc::new(Barrier::new(threads));
    let exec_count = Arc::new(AtomicUsize::new(0));
    let success_count = Arc::new(AtomicUsize::new(0));
    let conflict_count = Arc::new(AtomicUsize::new(0));

    let mut handles = Vec::with_capacity(threads);
    for idx in 0..threads {
        let shared = Arc::clone(&shared);
        let barrier = Arc::clone(&barrier);
        let exec_count = Arc::clone(&exec_count);
        let success_count = Arc::clone(&success_count);
        let conflict_count = Arc::clone(&conflict_count);
        let prop_id = prop.id.clone();
        let spec_c = spec.clone();
        let runner = actor(
            if idx % 2 == 0 { "alice" } else { "bob" },
            3,
            AdminInterface::WebPanel,
            Some(&format!("s-{idx}")),
            Some(&format!("tok-{idx}")),
        );
        handles.push(thread::spawn(move || {
            barrier.wait();
            let res = shared.execute_approved(&prop_id, &runner, &spec_c, 1_700_000_010, || {
                exec_count.fetch_add(1, Ordering::SeqCst);
                // Hold the execution window open briefly so concurrent threads collide on Executing.
                thread::sleep(Duration::from_millis(25));
                Ok("executed".to_owned())
            });
            match res {
                Ok(_) => {
                    success_count.fetch_add(1, Ordering::SeqCst);
                }
                Err(ApprovalError::ExecutionInProgress | ApprovalError::AlreadyExecuted) => {
                    conflict_count.fetch_add(1, Ordering::SeqCst);
                }
                Err(other) => panic!("unexpected concurrent execution error: {other:?}"),
            }
        }));
    }

    for h in handles {
        h.join().expect("thread finished");
    }

    assert_eq!(
        exec_count.load(Ordering::SeqCst),
        1,
        "side effect must run strictly once"
    );
    assert_eq!(success_count.load(Ordering::SeqCst), 1);
    assert_eq!(conflict_count.load(Ordering::SeqCst), threads - 1);

    // Sequential replay after completion must also fail.
    let replay = shared.execute_approved(&prop.id, &alice, &spec, 1_700_000_020, || {
        exec_count.fetch_add(1, Ordering::SeqCst);
        Ok("replayed".to_owned())
    });
    assert_eq!(replay, Err(ApprovalError::AlreadyExecuted));
    assert_eq!(exec_count.load(Ordering::SeqCst), 1);
}

#[test]
fn f18_panic_during_execution_transitions_to_terminal_failed_without_replay() {
    let mut mgr = ApprovalManager::new(ApprovalPolicyConfig::default_enabled());
    let alice = actor(
        "alice",
        3,
        AdminInterface::WebPanel,
        Some("s-a"),
        Some("tok-a"),
    );
    let bob = actor(
        "bob",
        3,
        AdminInterface::WebPanel,
        Some("s-b"),
        Some("tok-b"),
    );
    let spec = ban_spec("55", "panic test");

    let prop = mgr
        .create_proposal(&alice, spec.clone(), 1_700_000_000)
        .unwrap();
    mgr.approve_proposal(&prop.id, &bob, None, "ok", 1_700_000_005)
        .unwrap();

    let shared = Arc::new(SharedApprovalManager::new(mgr));
    let shared_c = Arc::clone(&shared);
    let prop_id = prop.id.clone();
    let spec_c = spec.clone();
    let alice_c = alice.clone();
    let panicked = thread::spawn(move || {
        let _ = shared_c.execute_approved(
            &prop_id,
            &alice_c,
            &spec_c,
            1_700_000_010,
            || -> Result<String, String> {
                panic!("simulated crash mid-execution");
            },
        );
    })
    .join();
    assert!(panicked.is_err());

    // Proposal must NOT remain stuck in Executing and must NOT be re-runnable.
    let guard = shared.lock();
    let rec = guard.get_proposal(&prop.id, 1_700_000_011).unwrap();
    assert!(matches!(rec.state, ApprovalState::ExecutionFailed { .. }));
    drop(guard);

    assert_eq!(
        shared.execute_approved(&prop.id, &alice, &spec, 1_700_000_012, || Ok(
            "nope".to_owned()
        )),
        Err(ApprovalError::AlreadyFailed)
    );
}

#[test]
fn f18_expiration_cancellation_denial_and_rbac_enforcement() {
    let mut policy = ApprovalPolicyConfig::default_enabled();
    policy.default_ttl_secs = 120;
    policy.per_action_rules.insert(
        SensitiveAction::StopResource,
        ActionApprovalRule {
            ttl_secs: Some(60),
            required_approver_role: 3, // Admin+
            min_approvals: 2,
            require_distinct_interfaces: false,
        },
    );
    let mut mgr = ApprovalManager::new(policy);

    let alice = actor(
        "alice",
        3,
        AdminInterface::WebPanel,
        Some("s-a"),
        Some("tok-a"),
    );
    let mod_user = actor(
        "mod_joe",
        2,
        AdminInterface::WebPanel,
        Some("s-m"),
        Some("tok-m"),
    );
    let bob = actor(
        "bob",
        3,
        AdminInterface::WebPanel,
        Some("s-b"),
        Some("tok-b"),
    );
    let carol = actor("carol", 4, AdminInterface::AdminHttp, None, Some("tok-c"));

    // 1. Expiration on Pending proposal (eager check without sweep).
    let p_exp = mgr
        .create_proposal(&alice, ban_spec("1", "exp"), 1_700_000_000)
        .unwrap();
    assert_eq!(
        mgr.approve_proposal(&p_exp.id, &bob, None, "late", 1_700_000_120),
        Err(ApprovalError::Expired)
    );

    // 2. Expiration on Approved proposal prevents execution.
    let p_exp_exec = mgr
        .create_proposal(&alice, ban_spec("2", "exp-exec"), 1_700_000_000)
        .unwrap();
    mgr.approve_proposal(&p_exp_exec.id, &bob, None, "ok", 1_700_000_030)
        .unwrap();
    assert_eq!(
        mgr.claim_for_execution(
            &p_exp_exec.id,
            &alice,
            &ban_spec("2", "exp-exec"),
            1_700_000_125
        ),
        Err(ApprovalError::Expired)
    );

    // 3. Cancellation: unrelated non-superadmin forbidden; requester or superadmin allowed.
    let p_cancel = mgr
        .create_proposal(&alice, ban_spec("3", "cancel"), 1_700_000_200)
        .unwrap();
    assert_eq!(
        mgr.cancel_proposal(&p_cancel.id, &mod_user, "not mine", 1_700_000_205),
        Err(ApprovalError::Forbidden)
    );
    let cancelled = mgr
        .cancel_proposal(&p_cancel.id, &alice, "mistake", 1_700_000_206)
        .unwrap();
    assert!(matches!(cancelled.state, ApprovalState::Cancelled { .. }));
    assert_eq!(
        mgr.approve_proposal(&p_cancel.id, &bob, None, "too late", 1_700_000_207),
        Err(ApprovalError::NotPending)
    );

    // 4. Denial by distinct eligible approver.
    let p_deny = mgr
        .create_proposal(&alice, ban_spec("4", "deny"), 1_700_000_210)
        .unwrap();
    assert_eq!(
        mgr.deny_proposal(&p_deny.id, &alice, "self deny", 1_700_000_211),
        Err(ApprovalError::SelfApprovalForbidden)
    );
    let denied = mgr
        .deny_proposal(&p_deny.id, &bob, "insufficient evidence", 1_700_000_212)
        .unwrap();
    assert!(matches!(denied.state, ApprovalState::Denied { .. }));

    // 5. Role-tier enforcement & min_approvals=2 & duplicate approver block.
    let stop_spec = ApprovalProposalSpec::new(
        SensitiveAction::StopResource,
        "americasm-economy",
        BTreeMap::new(),
        "maintenance",
    )
    .unwrap();
    let p_multi = mgr
        .create_proposal(&alice, stop_spec, 1_700_000_300)
        .unwrap();
    // Moderator (role 2) lacks Admin (role 3) required tier.
    assert_eq!(
        mgr.approve_proposal(&p_multi.id, &mod_user, None, "try", 1_700_000_305),
        Err(ApprovalError::InsufficientRole {
            required: 3,
            actual: 2
        })
    );
    // First approval (Bob) -> still Pending (1/2).
    let after_1 = mgr
        .approve_proposal(&p_multi.id, &bob, None, "ok 1", 1_700_000_310)
        .unwrap();
    assert_eq!(after_1.state, ApprovalState::Pending);
    assert_eq!(after_1.approvals.len(), 1);
    // Bob cannot approve twice.
    assert_eq!(
        mgr.approve_proposal(&p_multi.id, &bob, None, "ok again", 1_700_000_311),
        Err(ApprovalError::DuplicateApprover)
    );
    // Second distinct approver (Carol) -> Approved (2/2)!
    let after_2 = mgr
        .approve_proposal(&p_multi.id, &carol, None, "ok 2", 1_700_000_315)
        .unwrap();
    assert_eq!(after_2.state, ApprovalState::Approved);
    assert_eq!(after_2.approvals.len(), 2);
}

#[test]
fn f18_consistent_enforcement_across_all_interfaces_and_policy_self_protection() {
    let mut mgr = ApprovalManager::new(ApprovalPolicyConfig::default_enabled());

    let web_alice = actor("alice", 4, AdminInterface::WebPanel, Some("s1"), Some("t1"));
    let http_alice = actor("alice", 4, AdminInterface::AdminHttp, None, Some("t2"));
    let rcon_alice = actor("alice", 4, AdminInterface::Rcon, None, Some("t3"));
    let ingame_alice = actor(
        "cta:alice999",
        4,
        AdminInterface::InGameAdmin,
        None,
        Some("t4"),
    );
    let bob = actor("bob", 4, AdminInterface::WebPanel, Some("s2"), Some("t5"));

    let cmd_spec = ApprovalProposalSpec::new(
        SensitiveAction::ConsoleCommand,
        "server",
        BTreeMap::from([("command".to_owned(), "ban 5 cheat".to_owned())]),
        "console ban",
    )
    .unwrap();

    // Every enabled admin interface must gate protected operations identically.
    for act in [&web_alice, &http_alice, &rcon_alice, &ingame_alice] {
        let gate = mgr
            .gate_action(act, cmd_spec.clone(), None, 1_700_000_000)
            .unwrap();
        assert!(matches!(gate, GateOutcome::ApprovalRequired(_)));
    }

    // Trying to weaken or disable policy while enabled must require two-person approval.
    let mut weakened = mgr.policy().clone();
    weakened.enabled = false;
    let res = mgr.request_policy_update(&web_alice, weakened.clone(), "disable it", 1_700_000_010);
    let policy_prop = match res.unwrap() {
        GateOutcome::ApprovalRequired(p) => p,
        other => panic!("disabling active dual-control must require approval, got {other:?}"),
    };
    assert!(
        mgr.policy().enabled,
        "policy must stay enabled until second admin approves"
    );

    // Once Bob approves, applying the policy update succeeds.
    mgr.approve_proposal(
        &policy_prop.id,
        &bob,
        Some(&policy_prop.proposal_hash_hex),
        "approved disable",
        1_700_000_020,
    )
    .unwrap();
    mgr.apply_approved_policy_update(
        &policy_prop.id,
        &web_alice,
        weakened,
        "disable it",
        1_700_000_025,
    )
    .expect("approved policy update must succeed");
    assert!(!mgr.policy().enabled);
}

#[test]
fn f18_persistence_roundtrip_and_crash_recovery_of_executing_state() {
    let dir = std::env::temp_dir().join(format!("americasm_f18_persist_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let store_path = dir.join("approvals_state.tsv");

    let mut mgr = ApprovalManager::new(ApprovalPolicyConfig::default_enabled());
    let alice = actor(
        "alice",
        3,
        AdminInterface::WebPanel,
        Some("s-a"),
        Some("tok-a"),
    );
    let bob = actor(
        "bob",
        3,
        AdminInterface::WebPanel,
        Some("s-b"),
        Some("tok-b"),
    );

    let p1 = mgr
        .create_proposal(
            &alice,
            ban_spec("101", "pending across restart"),
            1_700_000_000,
        )
        .unwrap();
    let p2 = mgr
        .create_proposal(&alice, ban_spec("102", "crashed mid-exec"), 1_700_000_001)
        .unwrap();
    mgr.approve_proposal(&p2.id, &bob, None, "approved", 1_700_000_002)
        .unwrap();
    let _claim = mgr
        .claim_for_execution(
            &p2.id,
            &alice,
            &ban_spec("102", "crashed mid-exec"),
            1_700_000_003,
        )
        .unwrap();

    mgr.save_to_file(&store_path)
        .expect("atomic save must succeed");

    // Reload into a brand-new manager simulating server restart.
    let reloaded =
        ApprovalManager::load_from_file(&store_path, 1_700_000_010).expect("reload must succeed");
    assert!(reloaded.policy().enabled);

    let r1 = reloaded.get_proposal(&p1.id, 1_700_000_010).unwrap();
    assert_eq!(r1.state, ApprovalState::Pending);
    assert_eq!(r1.proposal_hash_hex, p1.proposal_hash_hex);

    // p2 was Executing when saved -> MUST recover as terminal ExecutionFailed (never replayable!).
    let r2 = reloaded.get_proposal(&p2.id, 1_700_000_010).unwrap();
    assert!(
        matches!(r2.state, ApprovalState::ExecutionFailed { .. }),
        "in-flight Executing proposal must recover as ExecutionFailed, got {:?}",
        r2.state
    );

    let _ = std::fs::remove_dir_all(&dir);
}

// ============================================================================
// F20: Temporary Staff Permissions Integration & Adversarial Security Tests
// ============================================================================

use americasm_scripting::AceEngine;
use americasm_server::temp_permissions::{
    GranterAuthority, MAX_TEMP_GRANT_DURATION_SECS, RecurringShiftUtc, TempGrantKind,
    TempGrantRequest, TempGrantStatus, TempPermError, TempPermissionManager, TempStaffRole,
};

fn superadmin_granter(name: &str) -> GranterAuthority {
    GranterAuthority::permanent(name, 4, std::collections::BTreeSet::new()).unwrap()
}

fn admin_granter(name: &str, perms: &[&str]) -> GranterAuthority {
    let set = perms.iter().map(|s| (*s).to_owned()).collect();
    GranterAuthority::permanent(name, 3, set).unwrap()
}

#[test]
fn f20_temp_role_and_individual_permission_grants_with_mid_session_utc_expiration() {
    let mut mgr = TempPermissionManager::new();
    let owner = superadmin_granter("owner");

    // 1. Grant temporary Moderator role for [1_700_000_100, 1_700_000_700) UTC.
    let role_grant = mgr
        .grant(
            &owner,
            TempGrantRequest {
                grantee: "staff_alex".to_owned(),
                kind: TempGrantKind::Role(TempStaffRole::Moderator),
                starts_at_unix_secs: 1_700_000_100,
                ends_at_unix_secs: 1_700_000_700,
                recurring_shift: None,
                reason: "weekend event coverage".to_owned(),
            },
            1_700_000_000,
        )
        .expect("valid temp role grant");
    assert_eq!(
        role_grant.status_at(1_700_000_050),
        TempGrantStatus::Scheduled
    );

    // 2. Grant individual permission `command.kick` for [1_700_000_100, 1_700_000_400) UTC.
    let perm_grant = mgr
        .grant(
            &owner,
            TempGrantRequest {
                grantee: "staff_alex".to_owned(),
                kind: TempGrantKind::Permission("command.kick".to_owned()),
                starts_at_unix_secs: 1_700_000_100,
                ends_at_unix_secs: 1_700_000_400,
                recurring_shift: None,
                reason: "kick duty".to_owned(),
            },
            1_700_000_000,
        )
        .expect("valid temp permission grant");

    // Staff member stays connected/logged in continuously with base role = Viewer (1).
    let base_role = 1u8;

    // Before start: still base Viewer, no command.kick.
    assert_eq!(
        mgr.effective_role_at("staff_alex", base_role, 1_700_000_099),
        1
    );
    assert!(!mgr.check_permission_at("staff_alex", base_role, None, "command.kick", 1_700_000_099));

    // At exact start: elevated to Moderator (2) and has command.kick!
    assert_eq!(
        mgr.effective_role_at("staff_alex", base_role, 1_700_000_100),
        2
    );
    assert!(mgr.check_permission_at("staff_alex", base_role, None, "command.kick", 1_700_000_100));
    assert!(mgr.check_role_at("staff_alex", base_role, 2, 1_700_000_399));

    // At T=400 (mid-session, NO logout!): individual permission expires automatically while role remains active!
    assert!(!mgr.check_permission_at("staff_alex", base_role, None, "command.kick", 1_700_000_400));
    assert_eq!(
        mgr.effective_role_at("staff_alex", base_role, 1_700_000_400),
        2
    );
    assert_eq!(
        mgr.get_grant(&perm_grant.id)
            .unwrap()
            .status_at(1_700_000_400),
        TempGrantStatus::Expired
    );

    // At T=700 (mid-session, NO logout!): temporary Moderator role expires automatically; drops back to base Viewer!
    assert_eq!(
        mgr.effective_role_at("staff_alex", base_role, 1_700_000_700),
        1
    );
    assert!(!mgr.check_role_at("staff_alex", base_role, 2, 1_700_000_700));
    assert!(mgr.check_role_at("staff_alex", base_role, 1, 1_700_000_700));
}

#[test]
fn f20_recurring_staff_shifts_daytime_and_overnight_utc() {
    let mut mgr = TempPermissionManager::new();
    let owner = superadmin_granter("owner");

    // 2023-11-13 00:00:00 UTC is Monday (1_699_833_600).
    let mon_0000: u64 = 1_699_833_600;
    let day = 86_400u64;
    let hour = 3_600u64;

    // Daytime shift: Monday & Wednesday 14:00..18:00 UTC within 14-day outer window.
    let daytime = RecurringShiftUtc::new(
        (1 << 0) | (1 << 2), // Mon (bit 0) + Wed (bit 2)
        14 * 60,
        18 * 60,
    )
    .expect("valid daytime shift");

    mgr.grant(
        &owner,
        TempGrantRequest {
            grantee: "day_mod".to_owned(),
            kind: TempGrantKind::Role(TempStaffRole::Moderator),
            starts_at_unix_secs: mon_0000,
            ends_at_unix_secs: mon_0000 + 14 * day,
            recurring_shift: Some(daytime),
            reason: "Mon/Wed daytime shift".to_owned(),
        },
        mon_0000,
    )
    .unwrap();

    // Mon 13:59 -> off shift; Mon 14:00 -> on shift; Mon 18:00 -> off shift; Tue 15:00 -> off shift; Wed 15:00 -> on shift.
    assert_eq!(
        mgr.effective_role_at("day_mod", 1, mon_0000 + 14 * hour - 60),
        1
    );
    assert_eq!(mgr.effective_role_at("day_mod", 1, mon_0000 + 14 * hour), 2);
    assert_eq!(mgr.effective_role_at("day_mod", 1, mon_0000 + 18 * hour), 1);
    assert_eq!(
        mgr.effective_role_at("day_mod", 1, mon_0000 + day + 15 * hour),
        1
    );
    assert_eq!(
        mgr.effective_role_at("day_mod", 1, mon_0000 + 2 * day + 15 * hour),
        2
    );
    // Past outer window (day 14 Monday 15:00) -> expired permanently!
    assert_eq!(
        mgr.effective_role_at("day_mod", 1, mon_0000 + 14 * day + 15 * hour),
        1
    );

    // Overnight shift: Friday (bit 4) 22:00..06:00 UTC (crosses midnight into Saturday morning!).
    let overnight = RecurringShiftUtc::new(1 << 4, 22 * 60, 6 * 60).expect("valid overnight shift");
    mgr.grant(
        &owner,
        TempGrantRequest {
            grantee: "night_mod".to_owned(),
            kind: TempGrantKind::Permission("command.warn".to_owned()),
            starts_at_unix_secs: mon_0000,
            ends_at_unix_secs: mon_0000 + 14 * day,
            recurring_shift: Some(overnight),
            reason: "Friday overnight shift".to_owned(),
        },
        mon_0000,
    )
    .unwrap();

    let fri_0000 = mon_0000 + 4 * day;
    let sat_0000 = mon_0000 + 5 * day;
    assert!(!mgr.check_permission_at(
        "night_mod",
        1,
        None,
        "command.warn",
        fri_0000 + 21 * hour + 30 * 60
    ));
    assert!(mgr.check_permission_at("night_mod", 1, None, "command.warn", fri_0000 + 22 * hour));
    assert!(mgr.check_permission_at("night_mod", 1, None, "command.warn", sat_0000 + 3 * hour));
    assert!(!mgr.check_permission_at("night_mod", 1, None, "command.warn", sat_0000 + 6 * hour));
}

#[test]
fn f20_immediate_revocation_takes_effect_on_next_action_without_logout() {
    let mut mgr = TempPermissionManager::new();
    let owner = superadmin_granter("owner");

    let g = mgr
        .grant(
            &owner,
            TempGrantRequest {
                grantee: "temp_admin".to_owned(),
                kind: TempGrantKind::Role(TempStaffRole::Admin),
                starts_at_unix_secs: 1_700_000_000,
                ends_at_unix_secs: 1_700_003_600,
                recurring_shift: None,
                reason: "incident response".to_owned(),
            },
            1_700_000_000,
        )
        .unwrap();

    assert!(mgr.check_role_at("temp_admin", 1, 3, 1_700_000_050));

    // Owner revokes immediately while staff member remains connected.
    let revoked = mgr
        .revoke(&owner, &g.id, "incident resolved early", 1_700_000_060)
        .expect("revocation must succeed");
    assert_eq!(revoked.status_at(1_700_000_061), TempGrantStatus::Revoked);

    // Very next execution-time recheck at T+61 MUST fail immediately!
    assert!(!mgr.check_role_at("temp_admin", 1, 3, 1_700_000_061));
    assert_eq!(mgr.effective_role_at("temp_admin", 1, 1_700_000_061), 1);

    let actions: Vec<&str> = mgr
        .audit_history()
        .iter()
        .map(|e| e.action.as_str())
        .collect();
    assert!(actions.contains(&"temp_grant_created"));
    assert!(actions.contains(&"temp_grant_revoked"));
}

#[test]
fn f20_strict_anti_privilege_escalation_blocks_owner_permanent_lacked_self_and_laundering() {
    let mut mgr = TempPermissionManager::new();
    mgr.register_identity_alias("cta:alice_ingame", "alice")
        .unwrap();

    let owner = superadmin_granter("owner");
    let admin_limited = admin_granter("alice", &["command.kick", "command.warn"]);
    let mod_actor =
        GranterAuthority::permanent("mod_sam", 2, std::collections::BTreeSet::new()).unwrap();
    let temp_admin_granter = GranterAuthority::from_temporary_session("bob", 1, 3);

    // 1. Cannot parse or grant Superadmin/Owner as a temporary role.
    assert!(TempStaffRole::parse("superadmin").is_err());
    assert!(TempStaffRole::parse("owner").is_err());

    // 2. Cannot grant root wildcard "*" or owner/superadmin namespaces.
    for forbidden in ["*", "owner.*", "superadmin.panel", "SUPERADMIN.*"] {
        let res = mgr.grant(
            &owner,
            TempGrantRequest {
                grantee: "bob".to_owned(),
                kind: TempGrantKind::Permission(forbidden.to_owned()),
                starts_at_unix_secs: 1_700_000_000,
                ends_at_unix_secs: 1_700_003_600,
                recurring_shift: None,
                reason: "try owner".to_owned(),
            },
            1_700_000_000,
        );
        assert_eq!(
            res,
            Err(TempPermError::OwnerElevationForbidden),
            "must reject {forbidden}"
        );
    }

    // 3. Cannot create permanent / zero-end / inverted / >30-day grant.
    assert_eq!(
        mgr.grant(
            &owner,
            TempGrantRequest {
                grantee: "bob".to_owned(),
                kind: TempGrantKind::Role(TempStaffRole::Moderator),
                starts_at_unix_secs: 1_700_000_000,
                ends_at_unix_secs: 1_700_000_000 + MAX_TEMP_GRANT_DURATION_SECS + 1,
                recurring_shift: None,
                reason: "too long".to_owned(),
            },
            1_700_000_000,
        ),
        Err(TempPermError::PermanentGrantForbidden)
    );
    assert_eq!(
        mgr.grant(
            &owner,
            TempGrantRequest {
                grantee: "bob".to_owned(),
                kind: TempGrantKind::Role(TempStaffRole::Moderator),
                starts_at_unix_secs: 1_700_001_000,
                ends_at_unix_secs: 1_700_001_000,
                recurring_shift: None,
                reason: "zero window".to_owned(),
            },
            1_700_000_000,
        ),
        Err(TempPermError::InvalidTimeWindow)
    );

    // 4. Granter cannot grant permissions they lack (or widen `command.kick` to `command.*`).
    assert_eq!(
        mgr.grant(
            &admin_limited,
            TempGrantRequest {
                grantee: "bob".to_owned(),
                kind: TempGrantKind::Permission("command.ban".to_owned()),
                starts_at_unix_secs: 1_700_000_000,
                ends_at_unix_secs: 1_700_003_600,
                recurring_shift: None,
                reason: "missing perm".to_owned(),
            },
            1_700_000_000,
        ),
        Err(TempPermError::PrivilegeEscalationForbidden)
    );
    assert_eq!(
        mgr.grant(
            &admin_limited,
            TempGrantRequest {
                grantee: "bob".to_owned(),
                kind: TempGrantKind::Permission("command.*".to_owned()),
                starts_at_unix_secs: 1_700_000_000,
                ends_at_unix_secs: 1_700_003_600,
                recurring_shift: None,
                reason: "wildcard escalation".to_owned(),
            },
            1_700_000_000,
        ),
        Err(TempPermError::PrivilegeEscalationForbidden)
    );
    // Admin CAN grant a permission they genuinely hold (`command.kick`).
    assert!(
        mgr.grant(
            &admin_limited,
            TempGrantRequest {
                grantee: "bob".to_owned(),
                kind: TempGrantKind::Permission("command.kick".to_owned()),
                starts_at_unix_secs: 1_700_000_000,
                ends_at_unix_secs: 1_700_003_600,
                recurring_shift: None,
                reason: "delegated kick".to_owned(),
            },
            1_700_000_000,
        )
        .is_ok()
    );

    // 5. Moderator cannot grant Admin (or mint staff grants).
    assert_eq!(
        mgr.grant(
            &mod_actor,
            TempGrantRequest {
                grantee: "bob".to_owned(),
                kind: TempGrantKind::Role(TempStaffRole::Admin),
                starts_at_unix_secs: 1_700_000_000,
                ends_at_unix_secs: 1_700_003_600,
                recurring_shift: None,
                reason: "mod escalate".to_owned(),
            },
            1_700_000_000,
        ),
        Err(TempPermError::PrivilegeEscalationForbidden)
    );

    // 6. Self-granting blocked (including via linked alias `cta:alice_ingame`).
    assert_eq!(
        mgr.grant(
            &admin_limited,
            TempGrantRequest {
                grantee: "cta:alice_ingame".to_owned(),
                kind: TempGrantKind::Permission("command.kick".to_owned()),
                starts_at_unix_secs: 1_700_000_000,
                ends_at_unix_secs: 1_700_003_600,
                recurring_shift: None,
                reason: "self grant".to_owned(),
            },
            1_700_000_000,
        ),
        Err(TempPermError::SelfGrantForbidden)
    );

    // 7. Temporary-to-temporary laundering blocked!
    assert_eq!(
        mgr.grant(
            &temp_admin_granter,
            TempGrantRequest {
                grantee: "charlie".to_owned(),
                kind: TempGrantKind::Role(TempStaffRole::Moderator),
                starts_at_unix_secs: 1_700_000_000,
                ends_at_unix_secs: 1_700_003_600,
                recurring_shift: None,
                reason: "launder temp admin".to_owned(),
            },
            1_700_000_000,
        ),
        Err(TempPermError::TemporaryGranterForbidden)
    );
}

#[test]
fn f20_execution_time_recheck_integrates_with_ace_and_respects_explicit_deny() {
    let mut ace = AceEngine::new();
    // Explicit ACE deny on `command.ban` for player `cta:staff01`.
    ace.add_ace("identifier.cta:staff01", "command.ban", false, None)
        .unwrap();

    let mut mgr = TempPermissionManager::new();
    let owner = superadmin_granter("owner");

    // Grant temporary `command.*` to `cta:staff01`.
    mgr.grant(
        &owner,
        TempGrantRequest {
            grantee: "cta:staff01".to_owned(),
            kind: TempGrantKind::Permission("command.*".to_owned()),
            starts_at_unix_secs: 1_700_000_000,
            ends_at_unix_secs: 1_700_001_000,
            recurring_shift: None,
            reason: "event helper".to_owned(),
        },
        1_700_000_000,
    )
    .unwrap();

    // During window: `command.kick` allowed via temp grant, BUT `command.ban` MUST STILL BE DENIED
    // because explicit ACE deny always takes precedence!
    assert!(mgr.check_permission_at("cta:staff01", 0, Some(&ace), "command.kick", 1_700_000_500));
    assert!(
        !mgr.check_permission_at("cta:staff01", 0, Some(&ace), "command.ban", 1_700_000_500),
        "explicit ACE deny must override temporary allow grant"
    );

    // After expiration: `command.kick` is automatically denied without disconnect.
    assert!(!mgr.check_permission_at("cta:staff01", 0, Some(&ace), "command.kick", 1_700_001_000));
}

#[test]
fn f20_persistence_across_server_restart_and_tamper_rejection() {
    let dir = std::env::temp_dir().join(format!("americasm_f20_persist_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("temp_permissions.tsv");

    let mut mgr = TempPermissionManager::new();
    let owner = superadmin_granter("owner");
    let shift = RecurringShiftUtc::new(0b0011111, 9 * 60, 17 * 60).unwrap();

    let g1 = mgr
        .grant(
            &owner,
            TempGrantRequest {
                grantee: "alice".to_owned(),
                kind: TempGrantKind::Role(TempStaffRole::Moderator),
                starts_at_unix_secs: 1_700_000_000,
                ends_at_unix_secs: 1_700_086_400,
                recurring_shift: Some(shift),
                reason: "weekday mod".to_owned(),
            },
            1_700_000_000,
        )
        .unwrap();
    let g2 = mgr
        .grant(
            &owner,
            TempGrantRequest {
                grantee: "bob".to_owned(),
                kind: TempGrantKind::Permission("command.kick".to_owned()),
                starts_at_unix_secs: 1_700_000_000,
                ends_at_unix_secs: 1_700_003_600,
                recurring_shift: None,
                reason: "revoked before restart".to_owned(),
            },
            1_700_000_000,
        )
        .unwrap();
    mgr.revoke(&owner, &g2.id, "done", 1_700_000_100).unwrap();

    mgr.save_to_file(&path).expect("save temp perms");

    // Simulate server restart: reload into fresh manager.
    let reloaded =
        TempPermissionManager::load_from_file(&path, 1_700_000_200).expect("reload temp perms");
    assert_eq!(
        reloaded.get_grant(&g1.id).unwrap().recurring_shift,
        Some(shift)
    );
    assert_eq!(
        reloaded.get_grant(&g2.id).unwrap().status_at(1_700_000_200),
        TempGrantStatus::Revoked
    );
    assert!(!reloaded.check_permission_at("bob", 1, None, "command.kick", 1_700_000_200));

    // Tampering with persisted file to smuggle wildcard "*" or owner role MUST fail closed!
    let tampered = path.with_file_name("tampered.tsv");
    std::fs::write(
        &tampered,
        "americasm-temp-perms-v1\nGRANT\ttmp_01\tbob\tperm\t*\t1700000000\t1700003600\t-\towner\thack\t1700000000\tactive\t0\t\t\n",
    )
    .unwrap();
    assert!(TempPermissionManager::load_from_file(&tampered, 1_700_000_100).is_err());

    let _ = std::fs::remove_dir_all(&dir);
}

// ============================================================================
// F18 Verifier Regression Tests (#52 Security Hardening)
// ============================================================================

#[test]
fn f18_regression_default_action_rule_weakening_requires_approval() {
    let mut mgr = ApprovalManager::new(ApprovalPolicyConfig::default_enabled());
    let owner = actor(
        "owner",
        4,
        AdminInterface::WebPanel,
        Some("s-o"),
        Some("tok-o"),
    );

    // StopResource is in required_actions using implicit default rule (required_approver_role = 3).
    // Adding an explicit per_action_rules entry lowering it to role 2 (Moderator) MUST be treated as weakening!
    let mut lowered = mgr.policy().clone();
    lowered.per_action_rules.insert(
        SensitiveAction::StopResource,
        ActionApprovalRule {
            ttl_secs: None,
            required_approver_role: 2,
            min_approvals: 1,
            require_distinct_interfaces: false,
        },
    );
    assert!(mgr.policy().is_weakening_change(&lowered));

    let gate = mgr
        .request_policy_update(
            &owner,
            lowered,
            "try lowering stop_resource approver tier",
            1_700_000_000,
        )
        .expect("should queue proposal");
    assert!(
        matches!(gate, GateOutcome::ApprovalRequired(_)),
        "lowering an implicit default action rule must require second-person approval"
    );
    assert!(
        !mgr.policy()
            .per_action_rules
            .contains_key(&SensitiveAction::StopResource),
        "policy must remain unchanged until approved"
    );
}

#[test]
fn f18_regression_late_registered_alias_and_tampered_reload_invariants() {
    let mut mgr = ApprovalManager::new(ApprovalPolicyConfig::default_enabled());
    let alice = actor(
        "alice",
        3,
        AdminInterface::WebPanel,
        Some("s-1"),
        Some("tok-1"),
    );
    let person_alice = actor(
        "person_alice",
        3,
        AdminInterface::AdminHttp,
        None,
        Some("tok-2"),
    );

    // Proposal created BEFORE alias is registered.
    let prop = mgr
        .create_proposal(&alice, ban_spec("88", "late alias test"), 1_700_000_000)
        .unwrap();

    // Alias registered AFTER proposal creation.
    mgr.register_identity_alias("alice", "person_alice")
        .expect("register late alias");

    // person_alice MUST be blocked from approving alice's earlier proposal!
    assert_eq!(
        mgr.approve_proposal(
            &prop.id,
            &person_alice,
            None,
            "late alias self-approve",
            1_700_000_010
        ),
        Err(ApprovalError::SelfApprovalForbidden)
    );

    // Tampered persistence reload checks.
    let dir = std::env::temp_dir().join(format!("americasm_f18_tamper_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // Save a valid proposal then forge variants on disk.
    let base_path = dir.join("base.tsv");
    mgr.save_to_file(&base_path).unwrap();
    let valid_text = std::fs::read_to_string(&base_path).unwrap();

    // Variant A: Forged "approved" state with 0 signatures MUST fail closed on load!
    let forged_zero_sig = valid_text.replace("\tpending\t0\t\t", "\tapproved\t0\t\t");
    let path_a = dir.join("forged_zero_sig.tsv");
    std::fs::write(&path_a, forged_zero_sig).unwrap();
    assert!(
        ApprovalManager::load_from_file(&path_a, 1_700_000_020).is_err(),
        "approved proposal with 0 signatures must fail reload"
    );

    // Variant B: Forged duplicate approver signatures on a 2-approver proposal MUST fail closed!
    let mut policy2 = ApprovalPolicyConfig::default_enabled();
    policy2.per_action_rules.insert(
        SensitiveAction::StopResource,
        ActionApprovalRule {
            ttl_secs: None,
            required_approver_role: 3,
            min_approvals: 2,
            require_distinct_interfaces: false,
        },
    );
    let mut mgr2 = ApprovalManager::new(policy2);
    let bob = actor(
        "bob",
        3,
        AdminInterface::WebPanel,
        Some("s-b"),
        Some("tok-b"),
    );
    let stop_spec = ApprovalProposalSpec::new(
        SensitiveAction::StopResource,
        "americasm-economy",
        BTreeMap::new(),
        "multi-sig test",
    )
    .unwrap();
    let p2 = mgr2
        .create_proposal(&alice, stop_spec, 1_700_000_000)
        .unwrap();
    mgr2.approve_proposal(&p2.id, &bob, None, "sig1", 1_700_000_005)
        .unwrap();
    let path_b_src = dir.join("multi_src.tsv");
    mgr2.save_to_file(&path_b_src).unwrap();
    let src_text = std::fs::read_to_string(&path_b_src).unwrap();
    let sig_line = src_text
        .lines()
        .find(|l| l.starts_with("SIG\t"))
        .expect("sig line")
        .to_owned();
    let dup_sig_text = format!(
        "{}\n{sig_line}\n",
        src_text
            .replace("\tpending\t0\t\t", "\tapproved\t0\t\t")
            .trim_end()
    );
    let path_b = dir.join("forged_dup_sig.tsv");
    std::fs::write(&path_b, dup_sig_text).unwrap();
    assert!(
        ApprovalManager::load_from_file(&path_b, 1_700_000_020).is_err(),
        "duplicate approver signatures on approved record must fail reload"
    );

    // Variant C: Forged PARAM with whitespace in key MUST fail reload!
    let bad_param_text = format!(
        "{}\nPARAM\t{}\tbad key\tval\n",
        valid_text.trim_end(),
        prop.id
    );
    let path_c = dir.join("forged_param.tsv");
    std::fs::write(&path_c, bad_param_text).unwrap();
    assert!(
        ApprovalManager::load_from_file(&path_c, 1_700_000_020).is_err(),
        "invalid PARAM key must fail reload"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn f18_regression_moderator_cannot_propose_or_execute_admin_or_superadmin_actions() {
    let mut mgr = ApprovalManager::new(ApprovalPolicyConfig::default_enabled());
    let mod_user = actor(
        "mod_joe",
        2,
        AdminInterface::WebPanel,
        Some("s-m"),
        Some("tok-m"),
    );
    let admin_a = actor(
        "alice",
        3,
        AdminInterface::WebPanel,
        Some("s-a"),
        Some("tok-a"),
    );
    let admin_b = actor(
        "bob",
        3,
        AdminInterface::WebPanel,
        Some("s-b"),
        Some("tok-b"),
    );

    let stop_spec = ApprovalProposalSpec::new(
        SensitiveAction::StopResource,
        "americasm-economy",
        BTreeMap::new(),
        "stop resource",
    )
    .unwrap();
    let acct_spec = ApprovalProposalSpec::new(
        SensitiveAction::ModifyAdminAccount,
        "charlie",
        BTreeMap::new(),
        "create admin",
    )
    .unwrap();

    // Moderator (role 2) cannot propose Admin-tier (3) or Superadmin-tier (4) actions!
    assert_eq!(
        mgr.create_proposal(&mod_user, stop_spec.clone(), 1_700_000_000),
        Err(ApprovalError::InsufficientRole {
            required: 3,
            actual: 2
        })
    );
    assert_eq!(
        mgr.create_proposal(&mod_user, acct_spec, 1_700_000_000),
        Err(ApprovalError::InsufficientRole {
            required: 4,
            actual: 2
        })
    );

    // Even once two Admins propose & approve StopResource, a Moderator cannot execute it!
    let prop = mgr
        .create_proposal(&admin_a, stop_spec.clone(), 1_700_000_005)
        .unwrap();
    mgr.approve_proposal(&prop.id, &admin_b, None, "ok", 1_700_000_010)
        .unwrap();
    assert_eq!(
        mgr.claim_for_execution(&prop.id, &mod_user, &stop_spec, 1_700_000_015),
        Err(ApprovalError::InsufficientRole {
            required: 3,
            actual: 2
        })
    );
}

// ============================================================================
// F20 Verifier Regression Tests (#79 Security Hardening)
// ============================================================================

#[test]
fn f20_regression_trailing_wildcard_prefix_cannot_bypass_owner_or_superadmin_guards() {
    let mut mgr = TempPermissionManager::new();
    let owner = superadmin_granter("owner");
    let admin_broad = admin_granter("admin_sue", &["admin.*", "ace.*", "command.*"]);

    // 1. Trailing-wildcard owner/superadmin/root prefixes MUST fail on grant.
    for pat in [
        "o*", "ow*", "own*", "s*", "su*", "super*", "r*", "ro*", "root*",
    ] {
        let res = mgr.grant(
            &owner,
            TempGrantRequest {
                grantee: "bob".to_owned(),
                kind: TempGrantKind::Permission(pat.to_owned()),
                starts_at_unix_secs: 1_700_000_000,
                ends_at_unix_secs: 1_700_003_600,
                recurring_shift: None,
                reason: "wildcard bypass attempt".to_owned(),
            },
            1_700_000_000,
        );
        assert_eq!(
            res,
            Err(TempPermError::OwnerElevationForbidden),
            "pattern '{pat}' must be blocked as OwnerElevationForbidden"
        );
    }

    // 2. Trailing-wildcard superadmin-only prefixes MUST fail for non-superadmin Admin.
    for pat in ["admin.*", "admin*", "admin.a*", "a*", "ace*", "ac*"] {
        let res = mgr.grant(
            &admin_broad,
            TempGrantRequest {
                grantee: "bob".to_owned(),
                kind: TempGrantKind::Permission(pat.to_owned()),
                starts_at_unix_secs: 1_700_000_000,
                ends_at_unix_secs: 1_700_003_600,
                recurring_shift: None,
                reason: "superadmin-only wildcard bypass attempt".to_owned(),
            },
            1_700_000_000,
        );
        assert_eq!(
            res,
            Err(TempPermError::PrivilegeEscalationForbidden),
            "pattern '{pat}' must be blocked for non-superadmin Admin"
        );
    }

    // 3. Tampered persistence file smuggling "o*" or "su*" or "root*" MUST fail reload.
    let dir = std::env::temp_dir().join(format!("americasm_f20_wc_tamper_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    for (idx, pat) in ["o*", "su*", "root*"].iter().enumerate() {
        let p = dir.join(format!("tamper_{idx}.tsv"));
        std::fs::write(
            &p,
            format!(
                "americasm-temp-perms-v1\nGRANT\ttmp_wc_{idx}\tbob\tperm\t{pat}\t1700000000\t1700003600\t-\towner\thack\t1700000000\tactive\t0\t\t\n"
            ),
        )
        .unwrap();
        assert!(
            TempPermissionManager::load_from_file(&p, 1_700_000_100).is_err(),
            "persisted wildcard '{pat}' must fail reload"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn f20_regression_cross_alias_explicit_ace_deny_overrides_temp_grant_both_directions() {
    let mut mgr = TempPermissionManager::new();
    mgr.register_identity_alias("cta:staff01", "alice").unwrap();
    let owner = superadmin_granter("owner");

    // Grant temporary `command.*` to canonical "alice".
    mgr.grant(
        &owner,
        TempGrantRequest {
            grantee: "alice".to_owned(),
            kind: TempGrantKind::Permission("command.*".to_owned()),
            starts_at_unix_secs: 1_700_000_000,
            ends_at_unix_secs: 1_700_003_600,
            recurring_shift: None,
            reason: "event helper".to_owned(),
        },
        1_700_000_000,
    )
    .unwrap();

    // Direction 1: Explicit ACE deny on linked alias `identifier.cta:staff01` for `command.ban`
    // MUST override temporary grant even when checking canonical `"alice"`!
    let mut ace1 = AceEngine::new();
    ace1.add_ace("identifier.cta:staff01", "command.ban", false, None)
        .unwrap();
    assert!(mgr.check_permission_at("alice", 1, Some(&ace1), "command.kick", 1_700_000_500));
    assert!(
        !mgr.check_permission_at("alice", 1, Some(&ace1), "command.ban", 1_700_000_500),
        "explicit ACE deny on linked alias cta:staff01 must override temp grant on alice"
    );

    // Direction 2: Explicit ACE deny on canonical `"alice"` for `command.kick`
    // MUST override temporary grant even when checking linked alias `"cta:staff01"`!
    let mut ace2 = AceEngine::new();
    ace2.add_ace("alice", "command.kick", false, None).unwrap();
    assert!(mgr.check_permission_at("cta:staff01", 1, Some(&ace2), "command.warn", 1_700_000_500));
    assert!(
        !mgr.check_permission_at("cta:staff01", 1, Some(&ace2), "command.kick", 1_700_000_500),
        "explicit ACE deny on canonical alice must override temp grant on cta:staff01"
    );
}

#[test]
fn f18_and_f20_admin_http_server_enforces_dual_approval_and_temp_shift_window() {
    use std::net::{IpAddr, Ipv4Addr};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    use americasm_server::{AdminApiRequest, AdminHttpServer};

    let mut policy = ApprovalPolicyConfig::default_enabled();
    policy
        .required_actions
        .insert(SensitiveAction::PermanentBan);
    let approvals = Arc::new(SharedApprovalManager::new(ApprovalManager::new(policy)));
    let temp_perms = Arc::new(Mutex::new(TempPermissionManager::new()));

    // Grant temporary Moderator shift to viewer "dana" for [1_700_000_100, 1_700_000_700).
    let owner_granter = superadmin_granter("owner");
    temp_perms
        .lock()
        .unwrap()
        .grant(
            &owner_granter,
            TempGrantRequest {
                grantee: "dana".to_owned(),
                kind: TempGrantKind::Role(TempStaffRole::Moderator),
                starts_at_unix_secs: 1_700_000_100,
                ends_at_unix_secs: 1_700_000_700,
                recurring_shift: None,
                reason: "evening shift".to_owned(),
            },
            1_700_000_000,
        )
        .unwrap();

    let mut http = AdminHttpServer::bind("127.0.0.1:0", "f18-f20-token").unwrap();
    http.configure_approvals(Arc::clone(&approvals));
    http.configure_temp_permissions(Arc::clone(&temp_perms));
    http.set_clock_override(Some(1_700_000_200));

    let host = http.local_addr().to_string();
    let ban_executions = Arc::new(AtomicUsize::new(0));

    let send = |http: &mut AdminHttpServer,
                path: &str,
                extra_headers: &str,
                body: &str,
                counter: &Arc<AtomicUsize>|
     -> (u16, String) {
        let raw = format!(
            "POST {path} HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer f18-f20-token\r\n{extra_headers}Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let resp = http.dispatch_in_process(
            raw.as_bytes(),
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            Instant::now(),
            &mut |req| {
                if matches!(req, AdminApiRequest::Ban { .. }) {
                    counter.fetch_add(1, Ordering::SeqCst);
                }
                (200, r#"{"ok":true}"#.to_owned())
            },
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

    // F18: Unapproved permanent ban on AdminHttpServer MUST be blocked with 409!
    let ban_body = r#"{"player_id":7,"actor":"alice","reason":"cheating"}"#;
    let (st, resp) = send(&mut http, "/v1/ban", "", ban_body, &ban_executions);
    assert_eq!(st, 409, "unapproved ban must be blocked: {resp}");
    assert_eq!(ban_executions.load(Ordering::SeqCst), 0);

    // Propose & get second-admin approval from Bob; then execute ONCE via AdminHttpServer!
    let alice = ActorContext::new(
        "alice",
        3,
        AdminInterface::AdminHttp,
        Some("s1".into()),
        None,
    )
    .unwrap();
    let bob =
        ActorContext::new("bob", 3, AdminInterface::AdminHttp, Some("s2".into()), None).unwrap();
    let mut params = BTreeMap::new();
    params.insert("player_id".to_owned(), "7".to_owned());
    let spec = ApprovalProposalSpec::new(
        SensitiveAction::PermanentBan,
        "player:7",
        params,
        "cheating",
    )
    .unwrap();
    let prop = approvals
        .lock()
        .create_proposal(&alice, spec, 1_700_000_200)
        .unwrap();
    let hash = prop.proposal_hash_hex.clone();
    approvals
        .lock()
        .approve_proposal(&prop.id, &bob, Some(&hash), "verified", 1_700_000_205)
        .unwrap();

    let hdrs = format!(
        "X-AmericasM-Proposal-Id: {}\r\nX-AmericasM-Actor: alice\r\nX-AmericasM-Actor-Role: admin\r\n",
        prop.id
    );
    let (st, resp) = send(&mut http, "/v1/ban", &hdrs, ban_body, &ban_executions);
    assert_eq!(st, 200, "approved ban must execute: {resp}");
    assert_eq!(ban_executions.load(Ordering::SeqCst), 1);

    // Replay same approved proposal -> 409 Conflict, ZERO double execution!
    let (st, resp) = send(&mut http, "/v1/ban", &hdrs, ban_body, &ban_executions);
    assert_eq!(st, 409, "replayed ban must be blocked: {resp}");
    assert_eq!(ban_executions.load(Ordering::SeqCst), 1);

    // F20: Temp shift headers allowed during UTC window [100, 700), denied after 700!
    let shift_hdrs = "X-AmericasM-Actor: dana\r\nX-AmericasM-Permanent-Role: viewer\r\nX-AmericasM-Required-Role: moderator\r\n";
    let kick_body = r#"{"player_id":7,"actor":"dana","reason":"rule check"}"#;
    let (st, _) = send(
        &mut http,
        "/v1/kick",
        shift_hdrs,
        kick_body,
        &ban_executions,
    );
    assert_eq!(st, 200);

    // Advance UTC clock past shift end -> immediate 403!
    http.set_clock_override(Some(1_700_000_700));
    let (st, resp) = send(
        &mut http,
        "/v1/kick",
        shift_hdrs,
        kick_body,
        &ban_executions,
    );
    assert_eq!(st, 403, "expired shift must fail immediately: {resp}");
}

#[test]
fn f18_and_f20_admin_http_authoritative_endpoints_and_feature_route_gating() {
    use std::net::{IpAddr, Ipv4Addr};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;

    use americasm_server::{AdminApiRequest, AdminHttpServer};

    let mut http = AdminHttpServer::bind("127.0.0.1:0", "authz-srv-token").unwrap();
    http.configure_webpanel_delegation("webpanel-delegation-secret-42");
    http.set_clock_override(Some(1_700_000_000));
    let host = http.local_addr().to_string();
    let ban_count = Arc::new(AtomicUsize::new(0));

    let call = |http: &mut AdminHttpServer,
                method: &str,
                path: &str,
                extra_hdrs: &str,
                body: &str,
                bans: &Arc<AtomicUsize>|
     -> (u16, String) {
        let raw = format!(
            "{method} {path} HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer authz-srv-token\r\nX-AmericasM-Delegation-Token: webpanel-delegation-secret-42\r\n{extra_hdrs}Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let resp = http.dispatch_in_process(
            raw.as_bytes(),
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            Instant::now(),
            &mut |req| {
                if matches!(req, AdminApiRequest::Ban { .. }) {
                    bans.fetch_add(1, Ordering::SeqCst);
                }
                (200, r#"{"ok":true}"#.to_owned())
            },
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

    let owner_hdrs = "X-AmericasM-Actor: owner\r\nX-AmericasM-Permanent-Role: superadmin\r\nX-AmericasM-Actor-Role: superadmin\r\nX-AmericasM-Interface: webpanel\r\nX-AmericasM-Cred-Fp: 0000000000000000000000000000000000000000000000000000000000000001\r\n";
    let alice_s1 = "X-AmericasM-Actor: alice\r\nX-AmericasM-Permanent-Role: admin\r\nX-AmericasM-Actor-Role: admin\r\nX-AmericasM-Interface: webpanel\r\nX-AmericasM-Session: sess-a1\r\nX-AmericasM-Cred-Fp: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\r\n";
    let alice_s2 = "X-AmericasM-Actor: alice\r\nX-AmericasM-Permanent-Role: admin\r\nX-AmericasM-Actor-Role: admin\r\nX-AmericasM-Interface: webpanel\r\nX-AmericasM-Session: sess-a2\r\nX-AmericasM-Cred-Fp: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\r\n";
    let bob_hdrs = "X-AmericasM-Actor: bob\r\nX-AmericasM-Permanent-Role: admin\r\nX-AmericasM-Actor-Role: admin\r\nX-AmericasM-Interface: webpanel\r\nX-AmericasM-Session: sess-b1\r\nX-AmericasM-Cred-Fp: bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\r\n";

    // 1. Enable F18 via authoritative POST /v1/approvals/policy.
    let (st, body) = call(
        &mut http,
        "POST",
        "/v1/approvals/policy",
        owner_hdrs,
        r#"{"enabled":true,"reason":"dual control active"}"#,
        &ban_count,
    );
    assert_eq!(st, 200, "enable policy failed: {body}");

    // 2. Mutating feature routes MUST be blocked with 409 Conflict (no bypass of approval gate!).
    let (st, r_err) = call(
        &mut http,
        "POST",
        "/v1/rules/publish",
        alice_s1,
        r#"{"title":"Rules","summary":"bypass","rules":[{"id":"r1","title":"T","body":"B","category":"general","required":true}]}"#,
        &ban_count,
    );
    assert_eq!(st, 409, "/v1/rules/publish must be gated: {r_err}");

    let (st, w_err) = call(
        &mut http,
        "POST",
        "/v1/whitelist/applications/config",
        alice_s1,
        r#"{"actor":"alice","actor_role":"admin","enabled":true}"#,
        &ban_count,
    );
    assert_eq!(
        st, 409,
        "/v1/whitelist/applications/config must be gated: {w_err}"
    );

    let (st, c_err) = call(
        &mut http,
        "POST",
        "/v1/ops/resource-config/apply",
        alice_s1,
        r#"{"resource":"americasm-economy","actor":"alice","actor_role":"admin","values":{"starting_cash":500}}"#,
        &ban_count,
    );
    assert_eq!(
        st, 409,
        "/v1/ops/resource-config/apply must be gated: {c_err}"
    );

    // 3. Full authoritative F18 lifecycle via /v1/approvals/{propose,approve,amend,execute}.
    let (st, prop_body) = call(
        &mut http,
        "POST",
        "/v1/approvals/propose",
        alice_s1,
        r#"{"action":"ban_permanent","target":"player:7","reason":"cheat","params":{"player_id":"7","reason":"cheat"}}"#,
        &ban_count,
    );
    assert_eq!(st, 202, "propose failed: {prop_body}");
    let extract = |json: &str, key: &str| -> String {
        let pat = format!(r#""{key}":"#);
        let idx = json.find(&pat).unwrap() + pat.len();
        let rest = &json[idx..];
        let rest = rest.strip_prefix('"').unwrap();
        let end = rest.find('"').unwrap();
        rest[..end].to_owned()
    };
    let prop_id = extract(&prop_body, "proposal_id");
    let hash_v1 = extract(&prop_body, "proposal_hash");

    // Same operator second session rejected (403).
    let (st, _) = call(
        &mut http,
        "POST",
        "/v1/approvals/approve",
        alice_s2,
        &format!(r#"{{"proposal_id":"{prop_id}","proposal_hash":"{hash_v1}"}}"#),
        &ban_count,
    );
    assert_eq!(st, 403);

    // Bob approves v1 -> Alice amends -> clears Bob's approval!
    let (st, _) = call(
        &mut http,
        "POST",
        "/v1/approvals/approve",
        bob_hdrs,
        &format!(r#"{{"proposal_id":"{prop_id}","proposal_hash":"{hash_v1}","note":"ok"}}"#),
        &ban_count,
    );
    assert_eq!(st, 200);

    let (st, amend_body) = call(
        &mut http,
        "POST",
        "/v1/approvals/amend",
        alice_s1,
        &format!(
            r#"{{"proposal_id":"{prop_id}","target":"player:9","reason":"updated","params":{{"player_id":"9","reason":"updated"}}}}"#
        ),
        &ban_count,
    );
    assert_eq!(st, 200, "amend failed: {amend_body}");
    assert!(amend_body.contains(r#""cleared_approvals":1"#));
    let hash_v2 = extract(&amend_body, "proposal_hash");
    assert_ne!(hash_v1, hash_v2);

    // Execute before re-approval -> 409!
    let (st, _) = call(
        &mut http,
        "POST",
        "/v1/approvals/execute",
        alice_s1,
        &format!(r#"{{"proposal_id":"{prop_id}","proposal_hash":"{hash_v2}"}}"#),
        &ban_count,
    );
    assert_eq!(st, 409);
    assert_eq!(ban_count.load(Ordering::SeqCst), 0);

    // Bob re-approves v2 -> execute runs real AdminApiRequest::Ban ONCE; replay returns 409!
    let (st, _) = call(
        &mut http,
        "POST",
        "/v1/approvals/approve",
        bob_hdrs,
        &format!(r#"{{"proposal_id":"{prop_id}","proposal_hash":"{hash_v2}","note":"re-ok"}}"#),
        &ban_count,
    );
    assert_eq!(st, 200);

    let (st, exec_body) = call(
        &mut http,
        "POST",
        "/v1/approvals/execute",
        alice_s1,
        &format!(r#"{{"proposal_id":"{prop_id}","proposal_hash":"{hash_v2}"}}"#),
        &ban_count,
    );
    assert_eq!(st, 200, "execute failed: {exec_body}");
    assert_eq!(ban_count.load(Ordering::SeqCst), 1);

    let (st, _) = call(
        &mut http,
        "POST",
        "/v1/approvals/execute",
        alice_s1,
        &format!(r#"{{"proposal_id":"{prop_id}","proposal_hash":"{hash_v2}"}}"#),
        &ban_count,
    );
    assert_eq!(st, 409);
    assert_eq!(ban_count.load(Ordering::SeqCst), 1);

    // 4. Authoritative F20 /v1/temp-permissions/{grant,check,revoke} reflected immediately in server store!
    let (st, grant_body) = call(
        &mut http,
        "POST",
        "/v1/temp-permissions/grant",
        owner_hdrs,
        r#"{"grantee":"dana","kind":"role","value":"moderator","starts_at_unix_secs":1700000100,"ends_at_unix_secs":1700000700,"reason":"night shift"}"#,
        &ban_count,
    );
    assert_eq!(st, 200, "temp grant failed: {grant_body}");
    let grant_id = extract(&grant_body, "grant_id");

    http.set_clock_override(Some(1_700_000_200));
    let (st, chk_body) = call(
        &mut http,
        "POST",
        "/v1/temp-permissions/check",
        owner_hdrs,
        r#"{"subject":"dana","permanent_role":"viewer","required_role":"moderator"}"#,
        &ban_count,
    );
    assert_eq!(st, 200);
    assert!(
        chk_body.contains(r#""effective_role_name":"moderator""#),
        "{chk_body}"
    );
    assert!(chk_body.contains(r#""allowed":true"#), "{chk_body}");

    // Revoke -> immediate denial on next check & inside shared TempPermissionManager!
    let (st, _) = call(
        &mut http,
        "POST",
        "/v1/temp-permissions/revoke",
        owner_hdrs,
        &format!(r#"{{"grant_id":"{grant_id}","reason":"ended"}}"#),
        &ban_count,
    );
    assert_eq!(st, 200);

    let (st, chk_after) = call(
        &mut http,
        "POST",
        "/v1/temp-permissions/check",
        owner_hdrs,
        r#"{"subject":"dana","permanent_role":"viewer","required_role":"moderator"}"#,
        &ban_count,
    );
    assert_eq!(st, 200);
    assert!(chk_after.contains(r#""allowed":false"#), "{chk_after}");
    assert!(
        !http
            .temp_permissions()
            .lock()
            .unwrap()
            .check_role_at("dana", 1, 2, 1_700_000_200)
    );
}

// ============================================================================
// xhigh-qa-security TDD Red-Team Regression Tests (SEC-CRIT-04/05, SEC-HIGH-05..08)
// ============================================================================

#[test]
fn sec_crit_04_f18_payload_swap_blocked_for_switches_world_upload_and_feature_routes() {
    use std::net::{IpAddr, Ipv4Addr};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;

    use americasm_server::{AdminApiRequest, AdminHttpServer};

    let mut policy = ApprovalPolicyConfig::default_enabled();
    policy
        .required_actions
        .insert(SensitiveAction::ModifyServerPolicy);
    policy
        .required_actions
        .insert(SensitiveAction::UploadResource);
    let approvals = Arc::new(SharedApprovalManager::new(ApprovalManager::new(policy)));

    let mut http = AdminHttpServer::bind("127.0.0.1:0", "crit04-token").unwrap();
    http.configure_approvals(Arc::clone(&approvals));
    http.set_clock_override(Some(1_700_000_000));
    let host = http.local_addr().to_string();
    let executed = Arc::new(AtomicUsize::new(0));

    let alice = actor(
        "alice",
        3,
        AdminInterface::AdminHttp,
        Some("s-a"),
        Some("t-a"),
    );
    let bob = actor(
        "bob",
        3,
        AdminInterface::AdminHttp,
        Some("s-b"),
        Some("t-b"),
    );

    // 1. Approve benign SetWorldPolicy (empty params in unpatched code!) -> attempt payload swap to POST /v1/switches!
    let mut benign_world = BTreeMap::new();
    benign_world.insert("operation".to_owned(), "set_world_policy".to_owned());
    benign_world.insert("weather".to_owned(), "CLEAR".to_owned());
    let prop_world = approvals
        .lock()
        .create_proposal(
            &alice,
            ApprovalProposalSpec::new(
                SensitiveAction::ModifyServerPolicy,
                "server",
                benign_world,
                "clear weather",
            )
            .unwrap(),
            1_700_000_000,
        )
        .unwrap();
    approvals
        .lock()
        .approve_proposal(
            &prop_world.id,
            &bob,
            Some(&prop_world.proposal_hash_hex),
            "ok",
            1_700_000_001,
        )
        .unwrap();

    // Also create a legacy empty-params proposal (the exact exploit from SEC-CRIT-04!).
    let prop_empty = approvals
        .lock()
        .create_proposal(
            &alice,
            ApprovalProposalSpec::new(
                SensitiveAction::ModifyServerPolicy,
                "server",
                BTreeMap::new(),
                "benign",
            )
            .unwrap(),
            1_700_000_000,
        )
        .unwrap();
    approvals
        .lock()
        .approve_proposal(
            &prop_empty.id,
            &bob,
            Some(&prop_empty.proposal_hash_hex),
            "ok",
            1_700_000_001,
        )
        .unwrap();

    let send_raw = |http: &mut AdminHttpServer,
                    path: &str,
                    prop_id: &str,
                    body: &[u8],
                    ct: &str,
                    exec: &Arc<AtomicUsize>|
     -> (u16, String) {
        let mut raw = format!(
            "POST {path} HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer crit04-token\r\nX-AmericasM-Actor: alice\r\nX-AmericasM-Actor-Role: admin\r\nX-AmericasM-Permanent-Role: admin\r\nX-AmericasM-Proposal-Id: {prop_id}\r\nContent-Type: {ct}\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )
        .into_bytes();
        raw.extend_from_slice(body);
        let resp = http.dispatch_in_process(
            &raw,
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            Instant::now(),
            &mut |req| {
                if !matches!(req, AdminApiRequest::Status) {
                    exec.fetch_add(1, Ordering::SeqCst);
                }
                (200, r#"{"ok":true}"#.to_owned())
            },
        );
        let text = String::from_utf8(resp).unwrap();
        let (head, b) = text.split_once("\r\n\r\n").unwrap();
        let st = head
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse::<u16>()
            .unwrap();
        (st, b.to_owned())
    };

    // Swapping benign empty/world proposal onto POST /v1/switches MUST return 409!
    let (st, resp) = send_raw(
        &mut http,
        "/v1/switches",
        &prop_empty.id,
        br#"{"disable_wanted":true,"reason":"benign"}"#,
        "application/json",
        &executed,
    );
    assert_eq!(
        st, 409,
        "SEC-CRIT-04: empty-params proposal must NOT execute /v1/switches: {resp}"
    );
    assert_eq!(executed.load(Ordering::SeqCst), 0);

    // 2. UploadResource: approving `{"resource":"demo"}` (without pack content digest) MUST NOT upload arbitrary files!
    let mut upload_only_name = BTreeMap::new();
    upload_only_name.insert("resource".to_owned(), "demo".to_owned());
    let prop_upload = approvals
        .lock()
        .create_proposal(
            &alice,
            ApprovalProposalSpec::new(
                SensitiveAction::UploadResource,
                "demo",
                upload_only_name,
                "Admin HTTP upload_resource",
            )
            .unwrap(),
            1_700_000_000,
        )
        .unwrap();
    approvals
        .lock()
        .approve_proposal(
            &prop_upload.id,
            &bob,
            Some(&prop_upload.proposal_hash_hex),
            "ok",
            1_700_000_001,
        )
        .unwrap();

    // Build a valid AMPACK1 pack for resource "demo" with resource.toml + malicious server.lua
    let ampack = b"AMPACK1\nname demo\noverwrite 1\nstart 1\nfile 12 resource.toml\nname=\"demo\"\nfile 15 server.lua\nprint('pwned')\nend\n".to_vec();

    let (st, resp) = send_raw(
        &mut http,
        "/v1/resources/upload",
        &prop_upload.id,
        &ampack,
        "application/octet-stream",
        &executed,
    );
    assert_eq!(
        st, 409,
        "SEC-CRIT-04: name-only upload proposal must NOT accept arbitrary pack bytes: {resp}"
    );
    assert_eq!(executed.load(Ordering::SeqCst), 0);

    // 3. Feature POST route: approving `{"route":"/v1/rules/config"}` without body digest MUST NOT accept swapped body!
    let mut feat_only_route = BTreeMap::new();
    feat_only_route.insert("route".to_owned(), "/v1/rules/config".to_owned());
    let prop_feat = approvals
        .lock()
        .create_proposal(
            &alice,
            ApprovalProposalSpec::new(
                SensitiveAction::ModifyServerPolicy,
                "/v1/rules/config",
                feat_only_route,
                "Admin HTTP modify_server_policy",
            )
            .unwrap(),
            1_700_000_000,
        )
        .unwrap();
    approvals
        .lock()
        .approve_proposal(
            &prop_feat.id,
            &bob,
            Some(&prop_feat.proposal_hash_hex),
            "ok",
            1_700_000_001,
        )
        .unwrap();

    let (st, resp) = send_raw(
        &mut http,
        "/v1/rules/config",
        &prop_feat.id,
        br#"{"enabled":false,"require_acceptance_before_spawn":false}"#,
        "application/json",
        &executed,
    );
    assert_eq!(
        st, 409,
        "SEC-CRIT-04: route-only feature proposal must NOT accept swapped body: {resp}"
    );
}

#[test]
fn sec_crit_05_direct_admin_http_single_token_self_approval_and_default_superadmin_blocked() {
    use std::net::{IpAddr, Ipv4Addr};
    use std::time::Instant;

    use americasm_server::AdminHttpServer;

    let mut http = AdminHttpServer::bind("127.0.0.1:0", "single-shared-secret").unwrap();
    http.set_clock_override(Some(1_700_000_000));
    let host = http.local_addr().to_string();

    // Pre-enable F18 directly in store.
    http.approvals()
        .lock()
        .bootstrap_policy(ApprovalPolicyConfig::default_enabled());

    let call = |http: &mut AdminHttpServer,
                method: &str,
                path: &str,
                extra: &str,
                body: &str|
     -> (u16, String) {
        let raw = format!(
            "{method} {path} HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer single-shared-secret\r\n{extra}Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let resp = http.dispatch_in_process(
            raw.as_bytes(),
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            Instant::now(),
            &mut |_| (200, r#"{"ok":true}"#.to_owned()),
        );
        let text = String::from_utf8(resp).unwrap();
        let (head, b) = text.split_once("\r\n\r\n").unwrap();
        let st = head
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse::<u16>()
            .unwrap();
        (st, b.to_owned())
    };

    // 1. Missing role headers MUST NOT default to Superadmin (4) on policy update!
    let (st, body) = call(
        &mut http,
        "POST",
        "/v1/approvals/policy",
        "",
        r#"{"actor":"attacker","enabled":false,"reason":"disable"}"#,
    );
    assert_eq!(
        st, 403,
        "SEC-CRIT-05: missing role headers must NOT default to Superadmin: {body}"
    );

    // 2. Single-token holder proposing as "alice" and approving as "bob" (even with forged X-AmericasM-Interface: webpanel + fake Cred-Fp!) MUST be rejected!
    let (st, prop_body) = call(
        &mut http,
        "POST",
        "/v1/approvals/propose",
        "X-AmericasM-Actor: alice\r\nX-AmericasM-Actor-Role: admin\r\nX-AmericasM-Permanent-Role: admin\r\nX-AmericasM-Interface: webpanel\r\nX-AmericasM-Cred-Fp: 1111111111111111111111111111111111111111111111111111111111111111\r\n",
        r#"{"action":"ban_permanent","target":"player:7","reason":"cheat","params":{"player_id":"7"}}"#,
    );
    assert_eq!(st, 202, "direct propose failed: {prop_body}");
    let pid_start = prop_body.find(r#""proposal_id":""#).unwrap() + 15;
    let prop_id = prop_body[pid_start..].split('"').next().unwrap().to_owned();

    let (st, app_body) = call(
        &mut http,
        "POST",
        "/v1/approvals/approve",
        "X-AmericasM-Actor: bob\r\nX-AmericasM-Actor-Role: admin\r\nX-AmericasM-Permanent-Role: admin\r\nX-AmericasM-Interface: webpanel\r\nX-AmericasM-Cred-Fp: 2222222222222222222222222222222222222222222222222222222222222222\r\n",
        &format!(r#"{{"proposal_id":"{prop_id}"}}"#),
    );
    assert_eq!(
        st, 403,
        "SEC-CRIT-05: single bearer token must NEVER self-approve even with forged actor/cred-fp headers: {app_body}"
    );
}

#[test]
fn sec_high_05_console_command_requires_superadmin_not_admin() {
    assert_eq!(
        SensitiveAction::ConsoleCommand.min_actor_role(),
        4,
        "SEC-HIGH-05: ConsoleCommand must require Superadmin (4)"
    );
    let mut mgr = ApprovalManager::new(ApprovalPolicyConfig::default_enabled());
    let admin_alice = actor("alice", 3, AdminInterface::WebPanel, Some("s1"), Some("t1"));
    let admin_bob = actor("bob", 3, AdminInterface::WebPanel, Some("s2"), Some("t2"));
    let owner_a = actor("owner", 4, AdminInterface::WebPanel, Some("s3"), Some("t3"));

    let spec = ApprovalProposalSpec::new(
        SensitiveAction::ConsoleCommand,
        "server",
        BTreeMap::from([(
            "command".to_owned(),
            "add_ace identifier.x command.ban allow".to_owned(),
        )]),
        "escalate",
    )
    .unwrap();

    // Tier-3 Admin MUST NOT be able to propose ConsoleCommand!
    assert!(matches!(
        mgr.create_proposal(&admin_alice, spec.clone(), 1_700_000_000),
        Err(ApprovalError::InsufficientRole {
            required: 4,
            actual: 3
        })
    ));

    // Even if a Superadmin proposes ConsoleCommand, a tier-3 Admin MUST NOT be able to approve it!
    let prop = mgr.create_proposal(&owner_a, spec, 1_700_000_000).unwrap();
    assert!(matches!(
        mgr.approve_proposal(
            &prop.id,
            &admin_bob,
            Some(&prop.proposal_hash_hex),
            "lgtm",
            1_700_000_005
        ),
        Err(ApprovalError::InsufficientRole {
            required: 4,
            actual: 3
        })
    ));
}

#[test]
fn sec_high_06_ungated_whitelist_review_supervisor_stage_starter_and_long_ban_blocked() {
    use std::net::{IpAddr, Ipv4Addr};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;

    use americasm_server::AdminHttpServer;

    let mut http = AdminHttpServer::bind("127.0.0.1:0", "high06-token").unwrap();
    http.set_clock_override(Some(1_700_000_000));
    http.approvals()
        .lock()
        .bootstrap_policy(ApprovalPolicyConfig::default_enabled());
    let host = http.local_addr().to_string();
    let calls = Arc::new(AtomicUsize::new(0));

    let post = |http: &mut AdminHttpServer,
                path: &str,
                body: &str,
                c: &Arc<AtomicUsize>|
     -> (u16, String) {
        let raw = format!(
            "POST {path} HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer high06-token\r\nX-AmericasM-Actor: alice\r\nX-AmericasM-Actor-Role: superadmin\r\nX-AmericasM-Permanent-Role: superadmin\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let resp = http.dispatch_in_process(
            raw.as_bytes(),
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            Instant::now(),
            &mut |_| {
                c.fetch_add(1, Ordering::SeqCst);
                (200, r#"{"ok":true}"#.to_owned())
            },
        );
        let text = String::from_utf8(resp).unwrap();
        let (head, b) = text.split_once("\r\n\r\n").unwrap();
        let st = head
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse::<u16>()
            .unwrap();
        (st, b.to_owned())
    };

    // 1. Whitelist review accept MUST be gated with 409!
    let (st, body) = post(
        &mut http,
        "/v1/whitelist/applications/review",
        r#"{"application_id":"app_1","decision":"accept","note":"welcome"}"#,
        &calls,
    );
    assert_eq!(
        st, 409,
        "SEC-HIGH-06: whitelist review accept must be gated: {body}"
    );

    // 2. POST /v1/supervisor MUST be gated with 409!
    let (st, body) = post(&mut http, "/v1/supervisor", r#"{"enabled":false}"#, &calls);
    assert_eq!(st, 409, "SEC-HIGH-06: /v1/supervisor must be gated: {body}");

    // 3. POST /v1/setup with starter (StageStarter) MUST be gated with 409!
    let (st, body) = post(&mut http, "/v1/setup", r#"{"starter":"freeroam"}"#, &calls);
    assert_eq!(st, 409, "SEC-HIGH-06: StageStarter must be gated: {body}");

    // 4. Effectively-permanent ban (minutes=525600 = 1 year) MUST be gated with 409!
    let (st, body) = post(
        &mut http,
        "/v1/ban",
        r#"{"player_id":7,"reason":"bypass","minutes":525600}"#,
        &calls,
    );
    assert_eq!(
        st, 409,
        "SEC-HIGH-06: 1-year ban must be gated as PermanentBan: {body}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[test]
fn sec_high_08_approval_record_to_json_unconditionally_redacts_sensitive_param_keys() {
    let mut mgr = ApprovalManager::new(ApprovalPolicyConfig::default_enabled());
    let owner = actor("owner", 4, AdminInterface::WebPanel, Some("s1"), Some("t1"));
    let mut params = BTreeMap::new();
    params.insert("username".to_owned(), "new_admin".to_owned());
    params.insert("role".to_owned(), "admin".to_owned());
    params.insert(
        "token".to_owned(),
        "raw-plaintext-secret-xyz-999".to_owned(),
    );
    params.insert(
        "webhook_url".to_owned(),
        "https://discord.com/api/webhooks/123/secret".to_owned(),
    );
    params.insert(
        "token_blake3".to_owned(),
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned(),
    );
    let spec = ApprovalProposalSpec::new(
        SensitiveAction::ModifyAdminAccount,
        "new_admin",
        params,
        "create admin",
    )
    .unwrap();
    let rec = mgr.create_proposal(&owner, spec, 1_700_000_000).unwrap();
    let json = rec.to_json();
    assert!(
        !json.contains("raw-plaintext-secret-xyz-999"),
        "SEC-HIGH-08: plaintext token leaked in to_json(): {json}"
    );
    assert!(
        !json.contains("discord.com/api/webhooks/123/secret"),
        "SEC-HIGH-08: webhook_url leaked in to_json(): {json}"
    );
    assert!(
        json.contains(r#""token":"[REDACTED]""#),
        "SEC-HIGH-08: token param must serialize as [REDACTED]: {json}"
    );
    assert!(
        json.contains("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
        "safe hash metadata (token_blake3) should remain visible: {json}"
    );
}

#[test]
fn sec_high_07_f20_ace_explicit_deny_and_granular_permission_enforcement_on_admin_http() {
    use std::net::{IpAddr, Ipv4Addr};
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    use americasm_server::AdminHttpServer;

    let mut ace = AceEngine::new();
    // Explicit ACE deny on `command.kick` for `dana`!
    ace.add_ace("dana", "command.kick", false, None).unwrap();
    // Permanent Admin `alice` holds `command.kick` in ACE (but NOT `command.ban`).
    ace.add_ace("alice", "command.kick", true, None).unwrap();

    let mut http = AdminHttpServer::bind("127.0.0.1:0", "high07-token").unwrap();
    http.configure_ace(Arc::new(Mutex::new(ace)));
    http.set_clock_override(Some(1_700_000_200));
    let host = http.local_addr().to_string();

    let call = |http: &mut AdminHttpServer,
                method: &str,
                path: &str,
                extra: &str,
                body: &str|
     -> (u16, String) {
        let raw = format!(
            "{method} {path} HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer high07-token\r\n{extra}Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let resp = http.dispatch_in_process(
            raw.as_bytes(),
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            Instant::now(),
            &mut |_| (200, r#"{"ok":true}"#.to_owned()),
        );
        let text = String::from_utf8(resp).unwrap();
        let (head, b) = text.split_once("\r\n\r\n").unwrap();
        let st = head
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse::<u16>()
            .unwrap();
        (st, b.to_owned())
    };

    let owner_hdrs = "X-AmericasM-Actor: owner\r\nX-AmericasM-Permanent-Role: superadmin\r\nX-AmericasM-Actor-Role: superadmin\r\n";
    let alice_hdrs = "X-AmericasM-Actor: alice\r\nX-AmericasM-Permanent-Role: admin\r\nX-AmericasM-Actor-Role: admin\r\n";

    // 1. Grant temporary `Moderator` role AND temporary `command.kick` to `dana` (who has explicit ACE deny on `command.kick`).
    let (st, b) = call(
        &mut http,
        "POST",
        "/v1/temp-permissions/grant",
        owner_hdrs,
        r#"{"grantee":"dana","kind":"role","value":"moderator","starts_at_unix_secs":1700000100,"ends_at_unix_secs":1700000700,"reason":"shift"}"#,
    );
    assert_eq!(st, 200, "grant role to dana failed: {b}");

    // 2. Permanent Admin `alice` (who holds `command.kick` in ACE) CAN grant `command.kick` to `erin`,
    //    but MUST be rejected (403) when trying to grant `command.ban` (which `alice` does NOT hold!).
    let (st, b) = call(
        &mut http,
        "POST",
        "/v1/temp-permissions/grant",
        alice_hdrs,
        r#"{"grantee":"erin","kind":"permission","value":"command.kick","starts_at_unix_secs":1700000100,"ends_at_unix_secs":1700000700,"reason":"event"}"#,
    );
    assert_eq!(
        st, 200,
        "SEC-HIGH-07: permanent Admin holding ACE perm must be able to grant it: {b}"
    );

    let (st, b) = call(
        &mut http,
        "POST",
        "/v1/temp-permissions/grant",
        alice_hdrs,
        r#"{"grantee":"erin","kind":"permission","value":"command.ban","starts_at_unix_secs":1700000100,"ends_at_unix_secs":1700000700,"reason":"escalate"}"#,
    );
    assert_eq!(
        st, 403,
        "SEC-HIGH-07: permanent Admin without ACE perm must NOT grant it: {b}"
    );

    // 3. `/v1/temp-permissions/check` for `dana` on `command.kick` MUST enforce explicit ACE `deny` (`allowed:false`, `explicitly_denied:true`)!
    let (st, chk) = call(
        &mut http,
        "POST",
        "/v1/temp-permissions/check",
        owner_hdrs,
        r#"{"subject":"dana","permanent_role":"viewer","required_role":"moderator","permission":"command.kick"}"#,
    );
    assert_eq!(st, 200);
    assert!(
        chk.contains(r#""explicitly_denied":true"#),
        "SEC-HIGH-07: explicit ACE deny not surfaced: {chk}"
    );
    assert!(
        chk.contains(r#""allowed":false"#),
        "SEC-HIGH-07: explicit ACE deny must override temp role: {chk}"
    );

    // 4. `POST /v1/kick` with `X-AmericasM-Required-Perm: command.kick`:
    //    - `dana` (explicitly ACE denied) -> 403!
    //    - `erin` (Viewer with valid granular temp `command.kick` grant, no ACE deny) -> 200!
    let (st, resp) = call(
        &mut http,
        "POST",
        "/v1/kick",
        "X-AmericasM-Actor: dana\r\nX-AmericasM-Permanent-Role: viewer\r\nX-AmericasM-Required-Role: moderator\r\nX-AmericasM-Required-Perm: command.kick\r\n",
        r#"{"player_id":5,"reason":"test"}"#,
    );
    assert_eq!(
        st, 403,
        "SEC-HIGH-07: explicit ACE deny must block /v1/kick: {resp}"
    );

    let (st, resp) = call(
        &mut http,
        "POST",
        "/v1/kick",
        "X-AmericasM-Actor: erin\r\nX-AmericasM-Permanent-Role: viewer\r\nX-AmericasM-Required-Role: moderator\r\nX-AmericasM-Required-Perm: command.kick\r\n",
        r#"{"player_id":5,"reason":"test"}"#,
    );
    assert_eq!(
        st, 200,
        "SEC-HIGH-07: granular temp permission grant must authorize /v1/kick: {resp}"
    );
}

#[test]
fn sec_authz_r2_02_temp_permission_blocks_command_console_and_console_sentinels() {
    let mut mgr = TempPermissionManager::new();
    let admin = admin_granter(
        "alice",
        &["command.console", "command.*", "console", "console.exec"],
    );
    for forbidden_perm in [
        "command.console",
        "command.console.run",
        "console",
        "console.exec",
        "command.*",
    ] {
        let res = mgr.grant(
            &admin,
            TempGrantRequest {
                grantee: "viewer_dave".to_owned(),
                kind: TempGrantKind::Permission(forbidden_perm.to_owned()),
                starts_at_unix_secs: 1_700_000_100,
                ends_at_unix_secs: 1_700_000_700,
                recurring_shift: None,
                reason: "console delegation attempt".to_owned(),
            },
            1_700_000_000,
        );
        assert_eq!(
            res,
            Err(TempPermError::PrivilegeEscalationForbidden),
            "SEC-AUTHZ-R2-02: permanent Admin must NEVER grant temporary '{forbidden_perm}'"
        );
    }
}

#[test]
fn sec_authz_r2_01_server_config_parses_webpanel_delegation_token_and_enables_multi_admin_f18() {
    use std::net::{IpAddr, Ipv4Addr};
    use std::time::Instant;

    use americasm_server::{AdminHttpServer, ServerConfig};

    // 1. Parse from server.toml & server.cfg and confirm Debug redaction.
    let toml_cfg = ServerConfig::parse_toml(
        "[admin]\nadmin_api_token = \"api-tok-123\"\nwebpanel_delegation_token = \"del-secret-toml-999\"\n",
    );
    assert_eq!(
        toml_cfg.webpanel_delegation_token.as_deref(),
        Some("del-secret-toml-999")
    );
    let dbg_str = format!("{toml_cfg:?}");
    assert!(
        !dbg_str.contains("del-secret-toml-999"),
        "Debug must redact webpanel_delegation_token: {dbg_str}"
    );

    let cfg_cfg = ServerConfig::parse_cfg(
        "admin_api_token api-tok-123\nwebpanel_delegation_token del-secret-cfg-888\n",
    );
    assert_eq!(
        cfg_cfg.webpanel_delegation_token.as_deref(),
        Some("del-secret-cfg-888")
    );

    // 2. Enabling F18 without delegation token emits explicit operational warning.
    let mut http = AdminHttpServer::bind("127.0.0.1:0", "api-tok-123").unwrap();
    assert!(!http.has_webpanel_delegation());
    http.set_clock_override(Some(1_700_000_000));
    let host = http.local_addr().to_string();
    let raw_enable = format!(
        "POST /v1/approvals/policy HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer api-tok-123\r\nX-AmericasM-Actor: owner\r\nX-AmericasM-Permanent-Role: superadmin\r\nX-AmericasM-Actor-Role: superadmin\r\nContent-Type: application/json\r\nContent-Length: 38\r\n\r\n{{\"enabled\":true,\"reason\":\"enable f18\"}}"
    );
    let resp = String::from_utf8(http.dispatch_in_process(
        raw_enable.as_bytes(),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        Instant::now(),
        &mut |_| (200, r#"{"ok":true}"#.to_owned()),
    ))
    .unwrap();
    assert!(
        resp.contains("webpanel_delegation_token not configured"),
        "expected operational warning when F18 enabled without delegation token: {resp}"
    );

    // 3. Configure delegation token from parsed ServerConfig -> Alice proposes, Bob approves cleanly!
    http.configure_webpanel_delegation(toml_cfg.webpanel_delegation_token.as_deref().unwrap());
    assert!(http.has_webpanel_delegation());
    let propose_body = r#"{"action":"ban_permanent","target":"player:7","reason":"cheat","params":{"player_id":"7"}}"#;
    let raw_prop = format!(
        "POST /v1/approvals/propose HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer api-tok-123\r\nX-AmericasM-Delegation-Token: del-secret-toml-999\r\nX-AmericasM-Interface: webpanel\r\nX-AmericasM-Actor: alice\r\nX-AmericasM-Permanent-Role: admin\r\nX-AmericasM-Actor-Role: admin\r\nX-AmericasM-Cred-Fp: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{propose_body}",
        propose_body.len()
    );
    let prop_resp = String::from_utf8(http.dispatch_in_process(
        raw_prop.as_bytes(),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        Instant::now(),
        &mut |_| (200, r#"{"ok":true}"#.to_owned()),
    ))
    .unwrap();
    assert!(prop_resp.starts_with("HTTP/1.1 202 "), "{prop_resp}");
    let pid = prop_resp
        .split(r#""proposal_id":""#)
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();

    let approve_body = format!(r#"{{"proposal_id":"{pid}","note":"lgtm"}}"#);
    let raw_app = format!(
        "POST /v1/approvals/approve HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer api-tok-123\r\nX-AmericasM-Delegation-Token: del-secret-toml-999\r\nX-AmericasM-Interface: webpanel\r\nX-AmericasM-Actor: bob\r\nX-AmericasM-Permanent-Role: admin\r\nX-AmericasM-Actor-Role: admin\r\nX-AmericasM-Cred-Fp: bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{approve_body}",
        approve_body.len()
    );
    let app_resp = String::from_utf8(http.dispatch_in_process(
        raw_app.as_bytes(),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        Instant::now(),
        &mut |_| (200, r#"{"ok":true}"#.to_owned()),
    ))
    .unwrap();
    assert!(
        app_resp.starts_with("HTTP/1.1 200 "),
        "SEC-AUTHZ-R2-01: configured delegation token must permit distinct WebPanel admin approval: {app_resp}"
    );
}
