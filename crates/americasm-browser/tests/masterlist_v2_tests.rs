use americasm_browser::{
    FederatedIdentity, HEARTBEAT_REPLAY_WINDOW_SECS, HeartbeatAntiSpoofGuard,
    MAX_HEARTBEAT_PLAYERS, MAX_HEARTBEAT_TAGS, MasterlistV2Error, ServerHeartbeatPayload,
    SignedServerHeartbeat, sanitize_tag, sanitize_tags,
};
use ed25519_dalek::SigningKey;

fn sample_key(seed: u8) -> SigningKey {
    SigningKey::from_bytes(&[seed; 32])
}

fn sample_payload(timestamp_s: u64, seq: u64, players: u16) -> ServerHeartbeatPayload {
    ServerHeartbeatPayload {
        name: "AmericasM Frontier RP".to_owned(),
        endpoint: "203.0.113.42:30120".to_owned(),
        players,
        max_players: 128,
        tags: vec!["rp".to_owned(), "serious".to_owned(), "voice-v2".to_owned()],
        region: "us-east".to_owned(),
        language: "en-US".to_owned(),
        timestamp_s,
        seq,
    }
}

#[test]
fn signed_heartbeat_verifies_and_rejects_tampering() {
    let key = sample_key(0x11);
    let now = 1_750_000_000;
    let hb = SignedServerHeartbeat::sign(sample_payload(now, 1, 42), &key).expect("sign");
    assert_eq!(hb.verify(now), Ok(()));

    // Tamper player count
    let mut bad_players = hb.clone();
    bad_players.payload.players = 99;
    assert_eq!(
        bad_players.verify(now),
        Err(MasterlistV2Error::InvalidSignature)
    );

    // Tamper server name
    let mut bad_name = hb.clone();
    bad_name.payload.name = "Spoofed Server".to_owned();
    assert_eq!(
        bad_name.verify(now),
        Err(MasterlistV2Error::InvalidSignature)
    );

    // Tamper tags
    let mut bad_tags = hb.clone();
    bad_tags.payload.tags.push("injected".to_owned());
    assert_eq!(
        bad_tags.verify(now),
        Err(MasterlistV2Error::InvalidSignature)
    );

    // Flip signature bit
    let mut bad_sig = hb.clone();
    bad_sig.signature[0] ^= 0x01;
    assert_eq!(
        bad_sig.verify(now),
        Err(MasterlistV2Error::InvalidSignature)
    );

    // Swap public key
    let mut wrong_pk = hb.clone();
    wrong_pk.public_key = sample_key(0x22).verifying_key().to_bytes();
    assert_eq!(
        wrong_pk.verify(now),
        Err(MasterlistV2Error::InvalidSignature)
    );
}

#[test]
fn heartbeat_enforces_replay_window_boundaries() {
    let key = sample_key(0x23);
    let now = 1_750_000_500;

    let exact_past = SignedServerHeartbeat::sign(
        sample_payload(now - HEARTBEAT_REPLAY_WINDOW_SECS, 1, 10),
        &key,
    )
    .expect("sign");
    assert_eq!(exact_past.verify(now), Ok(()));

    let exact_future = SignedServerHeartbeat::sign(
        sample_payload(now + HEARTBEAT_REPLAY_WINDOW_SECS, 2, 10),
        &key,
    )
    .expect("sign");
    assert_eq!(exact_future.verify(now), Ok(()));

    let stale = SignedServerHeartbeat::sign(
        sample_payload(now - HEARTBEAT_REPLAY_WINDOW_SECS - 1, 3, 10),
        &key,
    )
    .expect("sign");
    assert!(matches!(
        stale.verify(now),
        Err(MasterlistV2Error::ReplayWindowExceeded { .. })
    ));

    let too_far_future = SignedServerHeartbeat::sign(
        sample_payload(now + HEARTBEAT_REPLAY_WINDOW_SECS + 1, 4, 10),
        &key,
    )
    .expect("sign");
    assert!(matches!(
        too_far_future.verify(now),
        Err(MasterlistV2Error::ReplayWindowExceeded { .. })
    ));
}

#[test]
fn heartbeat_enforces_player_limits() {
    let key = sample_key(0x34);
    let now = 1_750_001_000;

    let mut max_ok = sample_payload(now, 1, MAX_HEARTBEAT_PLAYERS);
    max_ok.max_players = MAX_HEARTBEAT_PLAYERS;
    let hb_ok = SignedServerHeartbeat::sign(max_ok, &key).expect("sign");
    assert_eq!(hb_ok.verify(now), Ok(()));

    let mut over_cap = sample_payload(now, 2, 100);
    over_cap.max_players = MAX_HEARTBEAT_PLAYERS + 1;
    let hb_over_cap = SignedServerHeartbeat::sign_unchecked(over_cap, &key);
    assert!(matches!(
        hb_over_cap.verify(now),
        Err(MasterlistV2Error::InvalidPlayerCount { .. })
    ));

    let mut players_gt_max = sample_payload(now, 3, 129);
    players_gt_max.max_players = 128;
    let hb_gt = SignedServerHeartbeat::sign_unchecked(players_gt_max, &key);
    assert!(matches!(
        hb_gt.verify(now),
        Err(MasterlistV2Error::InvalidPlayerCount { .. })
    ));

    let mut zero_max = sample_payload(now, 4, 0);
    zero_max.max_players = 0;
    let hb_zero = SignedServerHeartbeat::sign_unchecked(zero_max, &key);
    assert!(matches!(
        hb_zero.verify(now),
        Err(MasterlistV2Error::InvalidPlayerCount { .. })
    ));
}

#[test]
fn anti_spoof_guard_rejects_replay_non_monotonic_and_player_spikes() {
    let key_a = sample_key(0x41);
    let key_b = sample_key(0x42);
    let mut guard = HeartbeatAntiSpoofGuard::new(120, 20);
    let now = 1_750_002_000;

    let hb1 = SignedServerHeartbeat::sign(sample_payload(now, 10, 30), &key_a).expect("sign");
    assert_eq!(guard.verify_and_record(&hb1, now), Ok(()));

    // Normal progression (+15 players <= 20)
    let hb2 = SignedServerHeartbeat::sign(sample_payload(now + 10, 11, 45), &key_a).expect("sign");
    assert_eq!(guard.verify_and_record(&hb2, now + 10), Ok(()));

    // Duplicate seq rejected
    let dup_seq =
        SignedServerHeartbeat::sign(sample_payload(now + 15, 11, 46), &key_a).expect("sign");
    assert!(matches!(
        guard.verify_and_record(&dup_seq, now + 15),
        Err(MasterlistV2Error::NonMonotonicSequence { .. })
    ));

    // Backwards timestamp rejected
    let back_ts =
        SignedServerHeartbeat::sign(sample_payload(now + 5, 12, 46), &key_a).expect("sign");
    assert!(matches!(
        guard.verify_and_record(&back_ts, now + 15),
        Err(MasterlistV2Error::NonMonotonicTimestamp { .. })
    ));

    // Sudden player count spike (+50 > 20) rejected
    let spike =
        SignedServerHeartbeat::sign(sample_payload(now + 20, 13, 95), &key_a).expect("sign");
    assert!(matches!(
        guard.verify_and_record(&spike, now + 20),
        Err(MasterlistV2Error::PlayerCountSpike {
            previous: 45,
            current: 95,
            max_delta: 20
        })
    ));

    // Separate server key tracks independently
    let hb_b = SignedServerHeartbeat::sign(sample_payload(now + 20, 1, 100), &key_b).expect("sign");
    assert_eq!(guard.verify_and_record(&hb_b, now + 20), Ok(()));
    assert_eq!(
        guard
            .last_state(&key_a.verifying_key().to_bytes())
            .unwrap()
            .last_seq,
        11
    );
    assert_eq!(
        guard
            .last_state(&key_b.verifying_key().to_bytes())
            .unwrap()
            .last_players,
        100
    );
}

#[test]
fn tag_and_metadata_sanitization_enforces_limits_and_blocks_crlf() {
    let raw_tags = [
        "  rp ",
        "serious-rp",
        "voip",
        "pve",
        "eu",
        "custom",
        "v3",
        "café",
    ];
    let cleaned = sanitize_tags(&raw_tags).expect("8 clean tags");
    assert_eq!(cleaned.len(), MAX_HEARTBEAT_TAGS);
    assert_eq!(cleaned[0], "rp");
    assert_eq!(cleaned[7], "café");

    // 9 tags rejected
    let nine_tags = ["1", "2", "3", "4", "5", "6", "7", "8", "9"];
    assert!(matches!(
        sanitize_tags(&nine_tags),
        Err(MasterlistV2Error::TooManyTags { count: 9, max: 8 })
    ));

    // 24 chars OK, 25 chars rejected
    assert!(sanitize_tag(&"a".repeat(24)).is_ok());
    assert!(sanitize_tag(&"a".repeat(25)).is_err());

    // Control / CRLF / markup rejected
    assert!(sanitize_tag("rp\r\nX-Injected: 1").is_err());
    assert!(sanitize_tag("rp\0null").is_err());
    assert!(sanitize_tag("<script>").is_err());
    assert!(sanitize_tag("   ").is_err());

    // Region / language / name CRLF rejected in heartbeat verification
    let key = sample_key(0x55);
    let now = 1_750_003_000;
    let mut bad_region = sample_payload(now, 1, 5);
    bad_region.region = "us\r\neast".to_owned();
    let hb = SignedServerHeartbeat::sign_unchecked(bad_region, &key);
    assert!(matches!(
        hb.verify(now),
        Err(MasterlistV2Error::InvalidField {
            field: "region",
            ..
        })
    ));
}

#[test]
fn federated_identity_parses_valid_and_rejects_malicious_tokens() {
    let cases = [
        (
            "discord:123456789012345678",
            FederatedIdentity::Discord("123456789012345678".to_owned()),
            "discord:123456789012345678",
            "discord",
        ),
        (
            "steam:11000010ABCDEF01",
            FederatedIdentity::Steam("11000010abcdef01".to_owned()),
            "steam:11000010abcdef01",
            "steam",
        ),
        (
            "github:45567075",
            FederatedIdentity::GitHub("45567075".to_owned()),
            "github:45567075",
            "github",
        ),
        (
            "sso:okta-eu_1:user.name-42_a",
            FederatedIdentity::CustomSso {
                provider: "okta-eu_1".to_owned(),
                subject: "user.name-42_a".to_owned(),
            },
            "sso:okta-eu_1:user.name-42_a",
            "okta-eu_1",
        ),
    ];

    for (raw, expected, canonical, provider) in cases {
        let parsed: FederatedIdentity = raw.parse().expect("valid federated id");
        assert_eq!(parsed, expected);
        assert_eq!(parsed.to_string(), canonical);
        assert_eq!(parsed.provider(), provider);
    }

    let invalid = [
        "",
        "discord:",
        "discord:123abc",
        "discord: 12345",
        "discord:12345\r\n",
        "discord:12345;DROP TABLE users",
        "steam:",
        "steam:nothex!",
        "github:",
        "github:999999999999999999999",
        "sso:onlyprovider",
        "sso:UpperCase:subject1",
        "sso:okta:bad:colon",
        "sso:okta:../etc/passwd",
        "sso:okta:user with space",
        "unknown:12345",
    ];
    for raw in invalid {
        assert!(
            FederatedIdentity::parse(raw).is_err(),
            "expected '{raw}' to be rejected"
        );
    }

    let oversized = format!("sso:okta:{}", "a".repeat(125));
    assert!(FederatedIdentity::parse(&oversized).is_err());
}

#[test]
fn guard_replay_state_expires_so_restarted_server_is_not_locked_out() {
    let key = sample_key(0x61);
    let mut guard = HeartbeatAntiSpoofGuard::new(120, 20);
    let now = 1_750_005_000;
    let old = SignedServerHeartbeat::sign(sample_payload(now, 1000, 10), &key).expect("sign");
    assert_eq!(guard.verify_and_record(&old, now), Ok(()));

    // Restart: seq counter back at 1. Inside the window it is still a replay-looking beat...
    let restarted =
        SignedServerHeartbeat::sign(sample_payload(now + 30, 1, 10), &key).expect("sign");
    assert!(matches!(
        guard.verify_and_record(&restarted, now + 30),
        Err(MasterlistV2Error::NonMonotonicSequence { .. })
    ));
    // ...but once the stored state is older than the replay window it must be forgotten.
    let later = now + 121 + 5;
    let restarted = SignedServerHeartbeat::sign(sample_payload(later, 1, 10), &key).expect("sign");
    assert_eq!(guard.verify_and_record(&restarted, later), Ok(()));
    assert_eq!(
        guard
            .last_state(&key.verifying_key().to_bytes())
            .unwrap()
            .last_seq,
        1
    );
}

#[test]
fn guard_fresh_key_flood_does_not_evict_established_replay_state() {
    let victim = sample_key(0x71);
    let mut guard = HeartbeatAntiSpoofGuard::new(120, 20);
    let now = 1_750_006_000;
    let hb = SignedServerHeartbeat::sign(sample_payload(now, 5, 10), &victim).expect("sign");
    assert_eq!(guard.verify_and_record(&hb, now), Ok(()));

    // Flood with fresh keys carrying later timestamps; the table fills and then refuses new keys.
    for i in 0u64..(americasm_browser::masterlist_v2::MAX_SEEN_SERVERS as u64 + 64) {
        let mut seed = [0u8; 32];
        seed[0..8].copy_from_slice(&(i + 1).to_le_bytes());
        seed[31] = 0xEE;
        let hb = SignedServerHeartbeat::sign(
            sample_payload(now + 100, 1, 1),
            &SigningKey::from_bytes(&seed),
        )
        .expect("sign");
        let _ = guard.verify_and_record(&hb, now + 100);
    }
    // The captured heartbeat of the established server must still be rejected as a replay.
    assert!(matches!(
        guard.verify_and_record(&hb, now + 100),
        Err(MasterlistV2Error::NonMonotonicSequence { .. })
    ));
}

#[test]
fn endpoint_proof_binds_key_endpoint_name_and_nonce() {
    use americasm_browser::masterlist_v2::{sign_endpoint_proof, verify_endpoint_proof};
    let owner = sample_key(0x81);
    let impostor = sample_key(0x82);
    let now = 1_750_007_000;
    let nonce = [0x5Au8; 32];
    let owner_hb = SignedServerHeartbeat::sign(sample_payload(now, 1, 10), &owner).expect("sign");
    // A fresh key advertising the same endpoint and name produces a valid heartbeat...
    let impostor_hb =
        SignedServerHeartbeat::sign(sample_payload(now, 1, 10), &impostor).expect("sign");
    assert_eq!(impostor_hb.verify(now), Ok(()));
    // ...but only the real server answers the challenge sent to the endpoint.
    let answer = sign_endpoint_proof(
        &owner,
        &owner_hb.payload.endpoint,
        &owner_hb.payload.name,
        &nonce,
    );
    assert_eq!(verify_endpoint_proof(&owner_hb, &nonce, &answer), Ok(()));
    assert_eq!(
        verify_endpoint_proof(&impostor_hb, &nonce, &answer),
        Err(MasterlistV2Error::InvalidSignature)
    );
    // Bound to the nonce, the endpoint and the name.
    assert_eq!(
        verify_endpoint_proof(&owner_hb, &[0u8; 32], &answer),
        Err(MasterlistV2Error::InvalidSignature)
    );
    let mut moved = owner_hb.clone();
    moved.payload.endpoint = "198.51.100.9:30120".to_owned();
    assert_eq!(
        verify_endpoint_proof(&moved, &nonce, &answer),
        Err(MasterlistV2Error::InvalidSignature)
    );
    let mut renamed = owner_hb.clone();
    renamed.payload.name = "Other Server".to_owned();
    assert_eq!(
        verify_endpoint_proof(&renamed, &nonce, &answer),
        Err(MasterlistV2Error::InvalidSignature)
    );
}
