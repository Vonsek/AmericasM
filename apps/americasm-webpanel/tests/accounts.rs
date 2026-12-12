use americasm_webpanel::auth::{AdminRole, AuthManager};
use std::time::Instant;

#[test]
fn rotation_and_deletion_revoke_only_the_affected_sessions() {
    let now = Instant::now();
    let mut auth = AuthManager::new("owner-test-credential");
    let owner = auth.create_session(now).unwrap();
    auth.upsert_account("Alice", AdminRole::Moderator, "alice-test-credential")
        .unwrap();
    let alice = auth
        .authenticate_credentials(Some("alice"), "alice-test-credential")
        .unwrap();
    assert_eq!(alice.role, AdminRole::Moderator);
    let first = auth.create_session_for(alice, now).unwrap();
    auth.upsert_account("ALICE", AdminRole::Viewer, "alice-replacement-credential")
        .unwrap();
    assert!(auth.authenticate_request(None, Some(&first), now).is_none());
    assert!(
        auth.authenticate_request(Some("alice-test-credential"), None, now)
            .is_none()
    );
    let viewer = auth
        .authenticate_request(Some("alice-replacement-credential"), Some(&owner), now)
        .unwrap();
    assert_eq!(viewer.role, AdminRole::Viewer);
    let second = auth.create_session_for(viewer, now).unwrap();
    assert!(auth.delete_account("Alice").unwrap());
    assert!(
        auth.authenticate_request(None, Some(&second), now)
            .is_none()
    );
    assert_eq!(
        auth.authenticate_request(None, Some(&owner), now)
            .unwrap()
            .role,
        AdminRole::Superadmin
    );
}

#[test]
fn credentials_are_unique_and_reserved_identities_stay_reserved() {
    let mut auth = AuthManager::new("owner-test-credential");
    assert!(
        auth.upsert_account("alice", AdminRole::Viewer, "owner-test-credential")
            .is_err()
    );
    auth.upsert_account("alice", AdminRole::Viewer, "alice-test-credential")
        .unwrap();
    assert!(
        auth.upsert_account("bob", AdminRole::Admin, "alice-test-credential")
            .is_err()
    );
    assert!(
        auth.upsert_account("Superadmin", AdminRole::Viewer, "other-test-credential")
            .is_err()
    );
    assert!(!auth.delete_account("owner").unwrap());
    assert_eq!(auth.list_accounts().len(), 2);
}

#[test]
fn an_explicit_invalid_token_does_not_inherit_the_open_browser_session() {
    let now = Instant::now();
    let mut auth = AuthManager::new("owner-test-credential");
    let owner = auth.create_session(now).unwrap();
    assert!(!auth.is_authorized(Some("invalid"), Some(&owner), now));
}

#[test]
fn persisted_accounts_reopen_without_session_or_plaintext_and_changes_fail_closed() {
    let dir = std::env::temp_dir().join(format!("americasm-g7-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("panel.accounts");
    let mut auth = AuthManager::new("owner-test-credential");
    auth.use_accounts_file(&path).unwrap();
    auth.upsert_account("alice", AdminRole::Moderator, "alice-test-credential")
        .unwrap();
    let data = std::fs::read_to_string(&path).unwrap();
    assert!(!data.contains("credential"));
    let now = Instant::now();
    let alice = auth
        .authenticate_credentials(None, "alice-test-credential")
        .unwrap();
    let cookie = auth.create_session_for(alice, now).unwrap();
    let mut reopened = AuthManager::new("owner-test-credential");
    reopened.use_accounts_file(&path).unwrap();
    assert!(!reopened.verify_session(&cookie, now));
    assert_eq!(
        reopened
            .authenticate_credentials(None, "alice-test-credential")
            .unwrap()
            .role,
        AdminRole::Moderator
    );
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    assert!(
        auth.upsert_account("alice", AdminRole::Viewer, "alice-replacement-credential")
            .is_err()
    );
    assert!(auth.delete_account("alice").is_err());
    assert!(auth.verify_session(&cookie, now));
    assert_eq!(
        auth.authenticate_credentials(None, "alice-test-credential")
            .unwrap()
            .role,
        AdminRole::Moderator
    );
    std::fs::remove_dir(&path).unwrap();
    std::fs::write(&path, "broken row").unwrap();
    assert!(
        AuthManager::new("owner-test-credential")
            .use_accounts_file(&path)
            .is_err()
    );
    std::fs::write(&path, &data).unwrap();
    assert!(auth.delete_account("alice").unwrap());
    let mut last = AuthManager::new("owner-test-credential");
    last.use_accounts_file(&path).unwrap();
    assert!(
        last.authenticate_credentials(None, "alice-test-credential")
            .is_none()
    );
    std::fs::remove_file(path).unwrap();
    std::fs::remove_dir(dir).unwrap();
}
