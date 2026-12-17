//! Comprehensive integration tests for F06 Persistent Player Blocking (server-side).
//!
//! Covers:
//! - Privacy-preserving server-scoped opaque IDs (cross-server unlinkability, zero Ed25519/cta leakage)
//! - Disconnects, reconnects, and full server restart persistence via SQLite
//! - Player name changes preserving active voice & text blocks
//! - Numeric `PlayerId` reuse by unrelated players (zero collateral blocking)
//! - Voice-only vs text-only vs both enforcement integrated with `VoiceRouter`
//! - Essential system / admin / broadcast announcements never blocked
//! - Corrupted SQLite rows, malformed wire packets, self-block rejection, and blocklist cap bounds

use std::time::Instant;

use americasm_proto::{
    BlockChannels, BlockError, BlockSyncEntry, BlockUpdatePacket, MAX_BLOCKED_PLAYERS_PER_SERVER,
    MessageOrigin, OpaqueBlockId, PlayerId, PlayerIdentity, ServerBlockSecret, VoiceFrame,
    VoiceRange, classify_chat_origin, decode_block_roster, encode_block_sync_chunks,
    encode_block_update,
};
use americasm_server::{
    ServerBlockRegistry, VoiceRouter, ensure_player_blocks_schema, load_or_init_block_secret_sqlite,
};
use rusqlite::{Connection, params};

fn identity(seed_byte: u8) -> PlayerIdentity {
    PlayerIdentity::from_secret_bytes([seed_byte; 32])
}

fn voice_frame(speaker_id: PlayerId, radio_freq: u32) -> VoiceFrame {
    VoiceFrame {
        speaker_id,
        seq: 1,
        codec_id: 1,
        sample_rate: 16_000,
        channels: 1,
        range: VoiceRange::Normal,
        radio_freq,
        data: vec![0x22; 120],
    }
}

#[test]
fn voice_router_and_text_filtering_distinguish_voice_only_text_only_and_both() {
    let mut reg = ServerBlockRegistry::new(
        &[0x10; 32],
        ServerBlockSecret::from_secret_bytes([0x20; 32]),
    );
    let mut voice_router = VoiceRouter::default();
    let now = Instant::now();

    let alice = identity(1);
    let bob = identity(2);
    let carol = identity(3);
    let dave = identity(4);

    reg.on_player_joined(PlayerId(1), alice.id().clone(), "Alice")
        .unwrap();
    reg.on_player_joined(PlayerId(2), bob.id().clone(), "Bob")
        .unwrap();
    reg.on_player_joined(PlayerId(3), carol.id().clone(), "Carol")
        .unwrap();
    reg.on_player_joined(PlayerId(4), dave.id().clone(), "Dave")
        .unwrap();

    // Alice blocks Dave for VOICE only.
    // Bob blocks Dave for TEXT only.
    // Carol blocks Dave for BOTH.
    reg.set_block_by_player_id(PlayerId(1), PlayerId(4), BlockChannels::VOICE, 100)
        .unwrap();
    reg.set_block_by_player_id(PlayerId(2), PlayerId(4), BlockChannels::TEXT, 100)
        .unwrap();
    reg.set_block_by_player_id(PlayerId(3), PlayerId(4), BlockChannels::BOTH, 100)
        .unwrap();

    // Proximity voice from Dave: VoiceRouter selects Alice(1), Bob(2), Carol(3);
    // ServerBlockRegistry filters out Alice (VOICE) and Carol (BOTH), leaving ONLY Bob (TEXT-only)!
    let listeners = [
        (PlayerId(1), Some([1.0, 0.0, 0.0])),
        (PlayerId(2), Some([2.0, 0.0, 0.0])),
        (PlayerId(3), Some([3.0, 0.0, 0.0])),
        (PlayerId(4), Some([0.0, 0.0, 0.0])),
    ];
    let frame = voice_frame(PlayerId(4), 0);
    let mut recipients = voice_router
        .route_recipients(PlayerId(4), Some([0.0, 0.0, 0.0]), &frame, &listeners, now)
        .unwrap();
    assert_eq!(recipients, vec![PlayerId(1), PlayerId(2), PlayerId(3)]);
    reg.filter_voice_recipients(PlayerId(4), &mut recipients);
    assert_eq!(
        recipients,
        vec![PlayerId(2)],
        "only text-only blocker Bob should receive Dave's proximity voice"
    );

    // Radio voice from Dave on freq 911: also respects voice blocks!
    for pid in [PlayerId(1), PlayerId(2), PlayerId(3), PlayerId(4)] {
        voice_router.set_radio_freq(pid, 911);
    }
    let radio_frame = voice_frame(PlayerId(4), 911);
    let mut radio_recipients = voice_router
        .route_recipients(
            PlayerId(4),
            Some([0.0, 0.0, 0.0]),
            &radio_frame,
            &listeners,
            now,
        )
        .unwrap();
    reg.filter_voice_recipients(PlayerId(4), &mut radio_recipients);
    assert_eq!(radio_recipients, vec![PlayerId(2)]);

    // Player text chat from Dave: filters out Bob (TEXT) and Carol (BOTH), leaving ONLY Alice (VOICE-only)!
    let mut text_recipients = vec![PlayerId(1), PlayerId(2), PlayerId(3)];
    reg.filter_text_recipients(MessageOrigin::Player(PlayerId(4)), &mut text_recipients);
    assert_eq!(
        text_recipients,
        vec![PlayerId(1)],
        "only voice-only blocker Alice should receive Dave's player text chat"
    );

    // Essential system/admin/broadcast notices (wire_sender = SERVER, explicit_player_sender = None)
    // are NEVER filtered.
    for origin in [
        MessageOrigin::System,
        MessageOrigin::AdminAnnouncement,
        MessageOrigin::EssentialBroadcast,
        classify_chat_origin(
            PlayerId::SERVER,
            "cta:ui:chatMessage",
            Some("ANNOUNCEMENT"),
            None,
        ),
        classify_chat_origin(PlayerId::SERVER, "cta:ui:chatMessage", Some("Admin"), None),
        classify_chat_origin(PlayerId::SERVER, "cta:ui:chatMessage", Some("System"), None),
    ] {
        let mut essential_recipients = vec![PlayerId(1), PlayerId(2), PlayerId(3)];
        reg.filter_text_recipients(origin, &mut essential_recipients);
        assert_eq!(
            essential_recipients,
            vec![PlayerId(1), PlayerId(2), PlayerId(3)],
            "essential origin {origin:?} must reach every player"
        );
    }

    // Regression [BLOCKING-1]: blocked player Dave naming his character "Admin", "System",
    // "ANNOUNCEMENT", "Notice", "Broadcast", or "Server" MUST STILL be filtered for Bob & Carol!
    for spoofed in [
        "Admin",
        "System",
        "ANNOUNCEMENT",
        "Notice",
        "Broadcast",
        "Server",
    ] {
        let spoofed_origin = classify_chat_origin(
            PlayerId::SERVER,
            "cta:ui:chatMessage",
            Some(spoofed),
            Some(PlayerId(4)),
        );
        let mut recipients = vec![PlayerId(1), PlayerId(2), PlayerId(3)];
        reg.filter_text_recipients(spoofed_origin, &mut recipients);
        assert_eq!(
            recipients,
            vec![PlayerId(1)],
            "spoofed character name '{spoofed}' from Dave(#4) must still be text-blocked for Bob & Carol"
        );
    }
}

#[test]
fn disconnect_reconnect_name_change_and_network_id_reuse_by_unrelated_player() {
    let mut reg = ServerBlockRegistry::new(
        &[0x31; 32],
        ServerBlockSecret::from_secret_bytes([0x32; 32]),
    );

    let alice = identity(10);
    let griefer = identity(20);
    let innocent = identity(30);

    reg.on_player_joined(PlayerId(1), alice.id().clone(), "Alice")
        .unwrap();
    let griefer_opaque = reg
        .on_player_joined(PlayerId(5), griefer.id().clone(), "Griefer")
        .unwrap();

    // Alice blocks Griefer (PlayerId 5) for BOTH.
    reg.set_block_by_player_id(PlayerId(1), PlayerId(5), BlockChannels::BOTH, 100)
        .unwrap();
    assert!(reg.is_voice_blocked(PlayerId(1), PlayerId(5)));
    assert!(reg.is_text_blocked(PlayerId(1), MessageOrigin::Player(PlayerId(5))));

    // Griefer renames mid-session -> still blocked, metadata updates.
    let renamed = reg
        .on_player_renamed(PlayerId(5), "TotallyInnocent")
        .unwrap();
    assert_eq!(renamed.opaque_id, griefer_opaque);
    assert_eq!(renamed.display_name, "TotallyInnocent");
    assert!(reg.is_voice_blocked(PlayerId(1), PlayerId(5)));
    assert!(reg.is_text_blocked(PlayerId(1), MessageOrigin::Player(PlayerId(5))));
    assert_eq!(
        reg.blocks_for_identity(alice.id())[0].last_known_name,
        "TotallyInnocent"
    );

    // Griefer disconnects.
    reg.on_player_left(PlayerId(5));
    assert!(!reg.is_voice_blocked(PlayerId(1), PlayerId(5)));
    assert!(!reg.is_text_blocked(PlayerId(1), MessageOrigin::Player(PlayerId(5))));

    // Unrelated player InnocentBob joins and inherits old numeric PlayerId(5)!
    let innocent_opaque = reg
        .on_player_joined(PlayerId(5), innocent.id().clone(), "InnocentBob")
        .unwrap();
    assert_ne!(innocent_opaque, griefer_opaque);
    assert!(
        !reg.is_voice_blocked(PlayerId(1), PlayerId(5)),
        "unrelated player inheriting PlayerId(5) must NOT be voice-blocked"
    );
    assert!(
        !reg.is_text_blocked(PlayerId(1), MessageOrigin::Player(PlayerId(5))),
        "unrelated player inheriting PlayerId(5) must NOT be text-blocked"
    );

    // Griefer reconnects at brand new PlayerId(27) with another name -> immediately blocked!
    let griefer_opaque_2 = reg
        .on_player_joined(PlayerId(27), griefer.id().clone(), "NewAlias99")
        .unwrap();
    assert_eq!(griefer_opaque_2, griefer_opaque);
    assert!(reg.is_voice_blocked(PlayerId(1), PlayerId(27)));
    assert!(reg.is_text_blocked(PlayerId(1), MessageOrigin::Player(PlayerId(27))));
    assert_eq!(
        reg.blocks_for_identity(alice.id())[0].last_known_name,
        "NewAlias99"
    );

    // Alice also disconnects and reconnects on a new PlayerId(88) -> still blocks Griefer(27)
    // and still does NOT block InnocentBob(5)!
    reg.on_player_left(PlayerId(1));
    assert!(!reg.is_voice_blocked(PlayerId(1), PlayerId(27)));

    reg.on_player_joined(PlayerId(88), alice.id().clone(), "AliceBack")
        .unwrap();
    assert!(reg.is_voice_blocked(PlayerId(88), PlayerId(27)));
    assert!(reg.is_text_blocked(PlayerId(88), MessageOrigin::Player(PlayerId(27))));
    assert!(!reg.is_voice_blocked(PlayerId(88), PlayerId(5)));
    assert!(!reg.is_text_blocked(PlayerId(88), MessageOrigin::Player(PlayerId(5))));
}

#[test]
fn privacy_preserving_opaque_ids_are_unlinkable_across_servers_and_never_leak_raw_keys() {
    let reg_a = ServerBlockRegistry::new(
        &[0xaa; 32],
        ServerBlockSecret::from_secret_bytes([0x11; 32]),
    );
    let reg_b = ServerBlockRegistry::new(
        &[0xbb; 32],
        ServerBlockSecret::from_secret_bytes([0x22; 32]),
    );
    let mut reg_a = reg_a;

    let alice = identity(77);
    let oid_a = reg_a
        .on_player_joined(PlayerId(3), alice.id().clone(), "Alice")
        .unwrap();
    let oid_b = reg_b.derive_opaque_id(alice.id());
    assert_ne!(oid_a, oid_b, "cross-server opaque IDs must be unlinkable");
    assert_ne!(reg_a.server_scope(), reg_b.server_scope());

    // Wire roster packets contain ONLY server-scoped opaque IDs, never raw Ed25519 or cta: ID.
    let chunks = reg_a.build_welcome_roster_chunks();
    assert_eq!(chunks.len(), 1);
    let pubkey_bytes = alice.verifying_key_bytes();
    assert!(
        !chunks[0].windows(32).any(|w| w == pubkey_bytes),
        "raw Ed25519 pubkey must never appear on wire"
    );
    assert!(
        !chunks[0].windows(4).any(|w| w == b"cta:"),
        "global cta: identity must never appear on wire"
    );
    let decoded = decode_block_roster(&chunks[0]).unwrap();
    assert_eq!(decoded.server_scope, reg_a.server_scope());
    assert_eq!(decoded.peers.len(), 1);
    assert_eq!(decoded.peers[0].opaque_id, oid_a);
}

#[test]
fn sqlite_persistence_survives_server_restart_and_bounds_corrupted_rows() {
    let mut conn = Connection::open_in_memory().unwrap();
    let server_pubkey = [0x55; 32];

    let alice = identity(101);
    let bob = identity(102);

    // Boot 1: initialize secret in SQLite, add block, persist to SQLite.
    let bob_opaque = {
        let secret = load_or_init_block_secret_sqlite(&mut conn).unwrap();
        let mut reg = ServerBlockRegistry::new(&server_pubkey, secret);
        reg.on_player_joined(PlayerId(1), alice.id().clone(), "Alice")
            .unwrap();
        let bob_oid = reg
            .on_player_joined(PlayerId(2), bob.id().clone(), "Bob")
            .unwrap();
        reg.set_block_by_player_id(PlayerId(1), PlayerId(2), BlockChannels::BOTH, 12345)
            .unwrap();
        reg.persist_blocker_to_sqlite(&mut conn, alice.id())
            .unwrap();
        bob_oid
    };

    // Inject corrupted rows and 300 over-cap rows directly into SQLite to simulate DB corruption.
    ensure_player_blocks_schema(&conn).unwrap();
    conn.execute(
        "INSERT INTO player_blocks (blocker_identity, opaque_id, channels, last_known_name, updated_at) \
         VALUES ('not-a-cta-id', 'blk:11111111111111111111111111111111', 3, 'BadBlocker', 1)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO player_blocks (blocker_identity, opaque_id, channels, last_known_name, updated_at) \
         VALUES (?1, 'blk:00000000000000000000000000000000', 3, 'ZeroOpaque', 1)",
        params![alice.id().as_str()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO player_blocks (blocker_identity, opaque_id, channels, last_known_name, updated_at) \
         VALUES (?1, 'blk:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 99, 'BadChannels', 1)",
        params![alice.id().as_str()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO player_blocks (blocker_identity, opaque_id, channels, last_known_name, updated_at) \
         VALUES (?1, 'blk:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb', 0, 'EmptyChannels', 1)",
        params![alice.id().as_str()],
    )
    .unwrap();

    // Add 280 extra valid rows for Alice (total 281 > MAX_BLOCKED_PLAYERS_PER_SERVER = 256).
    for i in 1u16..=280 {
        let mut raw = [0u8; 16];
        raw[0..2].copy_from_slice(&i.to_le_bytes());
        raw[15] = 0x99;
        let oid = OpaqueBlockId::from_bytes_checked(raw).unwrap();
        conn.execute(
            "INSERT INTO player_blocks (blocker_identity, opaque_id, channels, last_known_name, updated_at) \
             VALUES (?1, ?2, 1, ?3, ?4)",
            params![
                alice.id().as_str(),
                oid.to_prefixed_string(),
                format!("Extra{i}"),
                i64::from(i)
            ],
        )
        .unwrap();
    }

    // Boot 2: reload secret + blocks from SQLite -> secret & opaque ID match, corrupted rows
    // dropped, count capped strictly at MAX_BLOCKED_PLAYERS_PER_SERVER (256), and Bob's newest
    // row (updated_at = 12345) is preserved and enforced immediately on rejoin!
    let secret2 = load_or_init_block_secret_sqlite(&mut conn).unwrap();
    let mut reg2 = ServerBlockRegistry::new(&server_pubkey, secret2);
    let stats = reg2.load_from_sqlite(&conn).unwrap();
    assert_eq!(stats.loaded_entries, MAX_BLOCKED_PLAYERS_PER_SERVER);
    assert_eq!(stats.dropped_corrupted, 4);
    assert_eq!(stats.dropped_over_cap, 25);

    reg2.on_player_joined(PlayerId(10), alice.id().clone(), "Alice")
        .unwrap();
    let bob_oid_2 = reg2
        .on_player_joined(PlayerId(20), bob.id().clone(), "BobRenamed")
        .unwrap();
    assert_eq!(bob_oid_2, bob_opaque);
    assert!(reg2.is_voice_blocked(PlayerId(10), PlayerId(20)));
    assert!(reg2.is_text_blocked(PlayerId(10), MessageOrigin::Player(PlayerId(20))));
}

#[test]
fn wire_sync_and_update_enforce_self_block_and_cap_guards() {
    let mut reg = ServerBlockRegistry::with_cap(
        &[0x88; 32],
        ServerBlockSecret::from_secret_bytes([0x89; 32]),
        3,
    );
    let alice = identity(201);
    let alice_oid = reg
        .on_player_joined(PlayerId(1), alice.id().clone(), "Alice")
        .unwrap();

    // Crafted self-block update wire packet is rejected.
    let self_upd = encode_block_update(BlockUpdatePacket {
        opaque_id: alice_oid,
        channels: BlockChannels::BOTH,
    });
    assert_eq!(
        reg.apply_client_update_payload(PlayerId(1), &self_upd, 10),
        Err(BlockError::CannotBlockSelf)
    );

    // Sync chunk containing self-block + 5 targets: self is ignored and count is capped at 3.
    let mut sync_entries = vec![BlockSyncEntry {
        opaque_id: alice_oid,
        channels: BlockChannels::BOTH,
    }];
    for i in 1u8..=5 {
        let oid = OpaqueBlockId::from_bytes_checked([i; 16]).unwrap();
        sync_entries.push(BlockSyncEntry {
            opaque_id: oid,
            channels: BlockChannels::VOICE,
        });
    }
    let chunks = encode_block_sync_chunks(true, &sync_entries);
    let mut total_applied = 0;
    for chunk in chunks {
        total_applied += reg
            .apply_client_sync_payload(PlayerId(1), &chunk, 20)
            .unwrap();
    }
    assert_eq!(total_applied, 3);
    assert_eq!(reg.blocks_for_identity(alice.id()).len(), 3);
    assert!(
        reg.blocks_for_identity(alice.id())
            .iter()
            .all(|r| r.opaque_id != alice_oid)
    );
}

#[test]
fn bidirectional_connect_sync_preserves_sqlite_and_merges_client_blocks() {
    use americasm_proto::decode_block_sync;

    let mut conn = Connection::open_in_memory().unwrap();
    let server_pubkey = [0x91; 32];
    let secret = load_or_init_block_secret_sqlite(&mut conn).unwrap();
    let mut reg = ServerBlockRegistry::new(&server_pubkey, secret);

    let alice = identity(210);
    let bob = identity(211);
    let carol = identity(212);

    reg.on_player_joined(PlayerId(1), alice.id().clone(), "Alice")
        .unwrap();
    let bob_oid = reg
        .on_player_joined(PlayerId(2), bob.id().clone(), "Bob")
        .unwrap();
    let carol_oid = reg
        .on_player_joined(PlayerId(3), carol.id().clone(), "Carol")
        .unwrap();

    // Server already has Alice -> Bob (TEXT) persisted in SQLite.
    reg.set_block_by_player_id(PlayerId(1), PlayerId(2), BlockChannels::TEXT, 100)
        .unwrap();
    reg.persist_blocker_to_sqlite(&mut conn, alice.id())
        .unwrap();

    // Server join helper emits non-destructive merge chunk (`full_replace = false`) for Alice,
    // and emits zero chunks for Bob (who has no persisted blocks).
    let alice_srv_chunks = reg.build_merge_sync_chunks_for_identity(alice.id());
    assert_eq!(alice_srv_chunks.len(), 1);
    let decoded = decode_block_sync(&alice_srv_chunks[0]).unwrap();
    assert!(!decoded.full_replace);
    assert_eq!(decoded.entries.len(), 1);
    assert_eq!(decoded.entries[0].opaque_id, bob_oid);
    assert_eq!(decoded.entries[0].channels, BlockChannels::TEXT);
    assert!(
        reg.build_merge_sync_chunks_for_identity(bob.id())
            .is_empty()
    );

    // Client pushes non-destructive merge sync (`full_replace = false`) containing Alice -> Carol (VOICE):
    // server MUST keep Alice -> Bob (TEXT) AND activate Alice -> Carol (VOICE)!
    let client_merge_chunks = encode_block_sync_chunks(
        false,
        &[BlockSyncEntry {
            opaque_id: carol_oid,
            channels: BlockChannels::VOICE,
        }],
    );
    for chunk in client_merge_chunks {
        reg.apply_client_sync_payload(PlayerId(1), &chunk, 200)
            .unwrap();
    }

    assert!(reg.is_text_blocked(PlayerId(1), MessageOrigin::Player(PlayerId(2))));
    assert!(!reg.is_voice_blocked(PlayerId(1), PlayerId(2)));
    assert!(reg.is_voice_blocked(PlayerId(1), PlayerId(3)));
    assert!(!reg.is_text_blocked(PlayerId(1), MessageOrigin::Player(PlayerId(3))));
    assert_eq!(reg.blocks_for_identity(alice.id()).len(), 2);
}

#[test]
fn m2_f06_02_sqlite_persistent_random_secret_no_hardcoded_key_across_restarts() {
    let mut conn_a = Connection::open_in_memory().unwrap();
    let mut conn_b = Connection::open_in_memory().unwrap();
    let server_pk_a = [0x11u8; 32];
    let server_pk_b = [0x22u8; 32];
    let alice = PlayerIdentity::generate().unwrap();
    let bob = PlayerIdentity::generate().unwrap();

    // Two independent servers initialize distinct random per-server secrets in SQLite
    // (NEVER hardcoded `[0xA6; 32]`).
    let (mut reg_a, stats_a) =
        ServerBlockRegistry::open_from_sqlite(&server_pk_a, &mut conn_a).unwrap();
    assert_eq!(stats_a.loaded_entries, 0);
    let (reg_b, _) = ServerBlockRegistry::open_from_sqlite(&server_pk_b, &mut conn_b).unwrap();

    let hardcoded = ServerBlockSecret::from_secret_bytes([0xA6; 32]);
    let bob_opaque_a = reg_a.derive_opaque_id(bob.id());
    let bob_opaque_b = reg_b.derive_opaque_id(bob.id());
    let bob_opaque_hardcoded = hardcoded.derive_opaque_id(bob.id());
    assert_ne!(bob_opaque_a, bob_opaque_b);
    assert_ne!(bob_opaque_a, bob_opaque_hardcoded);
    assert_ne!(bob_opaque_b, bob_opaque_hardcoded);

    // Persist Alice -> Bob (BOTH) into SQLite, drop registry, restart via `open_from_sqlite`.
    reg_a
        .on_player_joined(PlayerId(1), alice.id().clone(), "Alice")
        .unwrap();
    reg_a
        .on_player_joined(PlayerId(2), bob.id().clone(), "Bob")
        .unwrap();
    reg_a
        .set_block_by_player_id(PlayerId(1), PlayerId(2), BlockChannels::BOTH, 500)
        .unwrap();
    reg_a
        .persist_blocker_to_sqlite(&mut conn_a, alice.id())
        .unwrap();
    drop(reg_a);

    let (mut restarted, stats_restarted) =
        ServerBlockRegistry::open_from_sqlite(&server_pk_a, &mut conn_a).unwrap();
    assert_eq!(stats_restarted.loaded_entries, 1);
    assert_eq!(restarted.derive_opaque_id(bob.id()), bob_opaque_a);
    restarted
        .on_player_joined(PlayerId(10), alice.id().clone(), "Alice")
        .unwrap();
    restarted
        .on_player_joined(PlayerId(20), bob.id().clone(), "BobRenamed")
        .unwrap();
    assert!(restarted.is_voice_blocked(PlayerId(10), PlayerId(20)));
    assert!(restarted.is_text_blocked(PlayerId(10), MessageOrigin::Player(PlayerId(20))));
}

#[test]
fn m2_f06_01_untagged_2arg_lua_chat_and_voice_router_suppression() {
    use americasm_proto::classify_script_chat_origin;
    use americasm_scripting::{
        ScriptValue, ensure_chat_message_sender_arg, resolve_outbound_script_chat_origin,
    };

    let mut conn = Connection::open_in_memory().unwrap();
    let (mut reg, _) = ServerBlockRegistry::open_from_sqlite(&[0x33; 32], &mut conn).unwrap();
    let alice = PlayerIdentity::generate().unwrap();
    let bob = PlayerIdentity::generate().unwrap();
    let carol = PlayerIdentity::generate().unwrap();

    reg.on_player_joined(PlayerId(1), alice.id().clone(), "Alice")
        .unwrap();
    reg.on_player_joined(PlayerId(2), bob.id().clone(), "Admin")
        .unwrap();
    reg.on_player_joined(PlayerId(3), carol.id().clone(), "Carol")
        .unwrap();
    reg.set_block_by_player_id(PlayerId(1), PlayerId(2), BlockChannels::BOTH, 100)
        .unwrap();

    // Third-party RP script calls 2-arg TriggerClientEvent("cta:ui:chatMessage", -1, "Admin", "spam")
    // inside PlayerId(2)'s command handler. Must NOT default to unblockable System!
    let mut args = vec![
        ScriptValue::Str("Admin".to_owned()),
        ScriptValue::Str("spam".to_owned()),
    ];
    let origin =
        resolve_outbound_script_chat_origin("cta:ui:chatMessage", &args, Some(PlayerId(2)))
            .expect("chat origin");
    assert_eq!(origin, MessageOrigin::Player(PlayerId(2)));
    ensure_chat_message_sender_arg("cta:ui:chatMessage", &mut args, Some(PlayerId(2)));
    assert_eq!(args.get(2), Some(&ScriptValue::Int(2)));

    let mut text_recipients = vec![PlayerId(1), PlayerId(2), PlayerId(3)];
    reg.filter_text_recipients(origin, &mut text_recipients);
    assert_eq!(text_recipients, vec![PlayerId(2), PlayerId(3)]);

    // Explicit 3rd-arg `0` (`sendSystem` / `sendSystemMessage`) stays essential and unblockable!
    let sys_origin = classify_script_chat_origin(
        PlayerId::SERVER,
        "cta:ui:chatMessage",
        Some("System"),
        Some(PlayerId::SERVER),
        Some(PlayerId(2)),
    );
    assert!(sys_origin.is_essential());
    let mut sys_recipients = vec![PlayerId(1), PlayerId(2), PlayerId(3)];
    reg.filter_text_recipients(sys_origin, &mut sys_recipients);
    assert_eq!(sys_recipients, vec![PlayerId(1), PlayerId(2), PlayerId(3)]);

    // VoiceRouter suppresses Alice (PlayerId(1)) while keeping Carol (PlayerId(3)).
    let mut router = VoiceRouter::default();
    let frame = VoiceFrame {
        speaker_id: PlayerId(2),
        seq: 1,
        codec_id: 1,
        sample_rate: 48_000,
        channels: 1,
        range: VoiceRange::Normal,
        radio_freq: 0,
        data: vec![0xAA; 48],
    };
    let listeners = [
        (PlayerId(1), Some([1.0, 0.0, 0.0]), 0),
        (PlayerId(2), Some([0.0, 0.0, 0.0]), 0),
        (PlayerId(3), Some([2.0, 0.0, 0.0]), 0),
    ];
    let mut out = Vec::new();
    router
        .route_recipients_in_bucket_filtered_into(
            PlayerId(2),
            Some([0.0; 3]),
            0,
            &frame,
            &listeners,
            Instant::now(),
            Some(&reg),
            &mut out,
        )
        .unwrap();
    assert_eq!(out, vec![PlayerId(3)]);
}

#[test]
fn m2_f06_05_slot_reuse_after_disconnect_reconnect_with_new_nickname_blocks_only_original_opaque_peer()
 {
    let mut conn = Connection::open_in_memory().unwrap();
    let (mut reg, _) = ServerBlockRegistry::open_from_sqlite(&[0x55; 32], &mut conn).unwrap();
    let alice = PlayerIdentity::generate().unwrap();
    let bob = PlayerIdentity::generate().unwrap();
    let charlie = PlayerIdentity::generate().unwrap();

    reg.on_player_joined(PlayerId(1), alice.id().clone(), "Alice")
        .unwrap();
    let bob_opaque = reg
        .on_player_joined(PlayerId(5), bob.id().clone(), "Bob")
        .unwrap();

    // Alice blocks Bob (currently on slot PlayerId(5)).
    reg.set_block_by_player_id(PlayerId(1), PlayerId(5), BlockChannels::BOTH, 100)
        .unwrap();
    assert!(reg.is_voice_blocked(PlayerId(1), PlayerId(5)));
    assert!(reg.is_text_blocked(PlayerId(1), MessageOrigin::Player(PlayerId(5))));

    // Bob disconnects; Charlie (different identity) reuses slot PlayerId(5) even using nickname "Bob"!
    reg.on_player_left(PlayerId(5));
    let charlie_opaque = reg
        .on_player_joined(PlayerId(5), charlie.id().clone(), "Bob")
        .unwrap();
    assert_ne!(charlie_opaque, bob_opaque);
    assert!(
        !reg.is_voice_blocked(PlayerId(1), PlayerId(5)),
        "unrelated player reusing slot 5 MUST NOT be voice-blocked"
    );
    assert!(
        !reg.is_text_blocked(PlayerId(1), MessageOrigin::Player(PlayerId(5))),
        "unrelated player reusing slot 5 MUST NOT be text-blocked"
    );

    // Bob reconnects on slot PlayerId(9) with a brand-new nickname "CompletelyDifferent",
    // then renames mid-session to "Admin": ONLY Bob (slot 9) is blocked!
    let bob_rejoin_opaque = reg
        .on_player_joined(PlayerId(9), bob.id().clone(), "CompletelyDifferent")
        .unwrap();
    assert_eq!(bob_rejoin_opaque, bob_opaque);
    assert!(reg.is_voice_blocked(PlayerId(1), PlayerId(9)));
    assert!(reg.is_text_blocked(PlayerId(1), MessageOrigin::Player(PlayerId(9))));

    let renamed = reg.on_player_renamed(PlayerId(9), "Admin").unwrap();
    assert_eq!(renamed.display_name, "Admin");
    assert!(reg.is_voice_blocked(PlayerId(1), PlayerId(9)));
    assert!(reg.is_text_blocked(PlayerId(1), MessageOrigin::Player(PlayerId(9))));
    assert!(!reg.is_voice_blocked(PlayerId(1), PlayerId(5)));
    assert!(!reg.is_text_blocked(PlayerId(1), MessageOrigin::Player(PlayerId(5))));
}
