//! Mixed-version wire behaviour: what a build does with bytes from a newer or older peer.

use std::time::Instant;

use americasm_proto::{
    CodecError, DecodedPacket, MIN_SUPPORTED_PROTOCOL_VERSION, PACKET_HEADER_SIZE,
    PROTOCOL_VERSION, Packet, PacketHeader, PacketPayload, PlayerId, ReliableChannel, ReliableLane,
    ReliableMsg, UnreliableMsg, WorldEnvState, decode_packet, decode_packet_compat, encode_packet,
    header_flags, protocol_version_supported, reliable_tag_known, unreliable_tag_known,
};

fn packet(flags: u8, seq: u32, payload: PacketPayload) -> Packet {
    Packet {
        header: PacketHeader {
            version: PROTOCOL_VERSION,
            flags,
            seq,
            ack: 0,
            ack_bits: 0,
        },
        payload,
    }
}

fn ping(nonce: u32) -> ReliableMsg {
    ReliableMsg::Ping {
        nonce,
        client_time_ms: 0,
    }
}

fn ping_wire(seq: u32) -> Vec<u8> {
    encode_packet(&packet(
        header_flags::RELIABLE,
        seq,
        PacketPayload::Reliable(ping(seq)),
    ))
    .unwrap()
}

fn keepalive_wire() -> Vec<u8> {
    encode_packet(&packet(
        header_flags::UNRELIABLE,
        1,
        PacketPayload::Unreliable(UnreliableMsg::Keepalive {
            nonce: 1,
            client_time_ms: 2,
        }),
    ))
    .unwrap()
}

#[test]
fn unknown_reliable_tag_is_skippable_but_strict_decode_rejects_it() {
    let mut wire = ping_wire(7);
    wire[PACKET_HEADER_SIZE] = 200;
    wire.extend_from_slice(&[9, 9, 9, 9, 9, 9]);

    assert_eq!(decode_packet(&wire), Err(CodecError::InvalidTag(200)));
    let DecodedPacket::Skipped(skipped) = decode_packet_compat(&wire).unwrap() else {
        panic!("unknown reliable tag must be skipped");
    };
    assert!(skipped.reliable);
    assert_eq!(skipped.tag, 200);
    assert_eq!(skipped.header.seq, 7);
}

#[test]
fn unknown_unreliable_tag_is_skippable() {
    let mut wire = keepalive_wire();
    wire[PACKET_HEADER_SIZE] = 77;
    let DecodedPacket::Skipped(skipped) = decode_packet_compat(&wire).unwrap() else {
        panic!("unknown unreliable tag must be skipped");
    };
    assert!(!skipped.reliable);
    assert_eq!(skipped.tag, 77);
}

#[test]
fn trailing_bytes_from_a_newer_peer_are_ignored_on_known_messages() {
    for mut wire in [ping_wire(3), keepalive_wire()] {
        let strict = decode_packet(&wire).unwrap();
        wire.extend_from_slice(&[0xde, 0xad, 0xbe]);
        assert_eq!(decode_packet(&wire), Err(CodecError::TrailingBytes(3)));
        assert_eq!(
            decode_packet_compat(&wire).unwrap(),
            DecodedPacket::Known {
                packet: strict,
                trailing: 3
            }
        );
    }
}

#[test]
fn compat_decode_still_rejects_broken_known_messages_and_headers() {
    // Known tag, body cut short.
    let wire = ping_wire(3);
    assert!(matches!(
        decode_packet_compat(&wire[..wire.len() - 2]),
        Err(CodecError::Truncated { .. })
    ));
    // Reliable packet with no tag byte at all.
    assert!(matches!(
        decode_packet_compat(&wire[..PACKET_HEADER_SIZE]),
        Err(CodecError::Truncated { .. })
    ));
    // Bad magic and unsupported versions never reach the skip path.
    let mut bad_magic = wire.clone();
    bad_magic[0] = b'X';
    assert_eq!(decode_packet_compat(&bad_magic), Err(CodecError::BadMagic));
    for version in [
        0u8,
        MIN_SUPPORTED_PROTOCOL_VERSION - 1,
        PROTOCOL_VERSION + 1,
        255,
    ] {
        assert!(!protocol_version_supported(version));
        let mut bad_version = wire.clone();
        bad_version[4] = version;
        assert_eq!(
            decode_packet_compat(&bad_version),
            Err(CodecError::UnsupportedVersion(version))
        );
        assert_eq!(
            decode_packet(&bad_version),
            Err(CodecError::UnsupportedVersion(version))
        );
    }
    for version in MIN_SUPPORTED_PROTOCOL_VERSION..=PROTOCOL_VERSION {
        assert!(protocol_version_supported(version));
    }
}

/// `reliable_tag_known` / `unreliable_tag_known` must agree with the real decoders, or a
/// message would be skipped although this build could read it (or the reverse).
#[test]
fn tag_tables_match_the_decoders() {
    for tag in 0..=u8::MAX {
        let mut reliable = ping_wire(1);
        reliable.truncate(PACKET_HEADER_SIZE);
        reliable.push(tag);
        assert_eq!(
            decode_packet(&reliable) == Err(CodecError::InvalidTag(tag)),
            !reliable_tag_known(tag),
            "reliable tag {tag}"
        );

        let mut unreliable = keepalive_wire();
        unreliable.truncate(PACKET_HEADER_SIZE);
        unreliable.push(tag);
        assert_eq!(
            decode_packet(&unreliable) == Err(CodecError::InvalidTag(tag)),
            !unreliable_tag_known(tag),
            "unreliable tag {tag}"
        );
    }
}

#[test]
fn skipped_sequence_is_acknowledged_and_does_not_stall_its_lane() {
    let now = Instant::now();
    let mut sender = ReliableChannel::new();
    let mut receiver = ReliableChannel::new();
    for n in 1..=3 {
        let _ = sender.queue_reliable(ping(n), now);
    }
    assert_eq!(sender.in_flight_count(), 3);

    // Seq 2 is a message the receiver cannot decode; 1 and 3 are fine. Deliver out of order.
    receiver.on_receive_reliable_on_lane(ReliableLane::Events, 3, ping(3));
    receiver.on_receive_skipped_on_lane(ReliableLane::Events, 2);
    assert!(receiver.drain_ordered().is_empty());
    receiver.on_receive_reliable_on_lane(ReliableLane::Events, 1, ping(1));
    assert_eq!(receiver.drain_ordered(), vec![ping(1), ping(3)]);

    // The cumulative ACK covers the skipped sequence, so the sender stops retransmitting it.
    let ack = receiver.build_ack_only().header;
    assert_eq!(ack.ack, 3);
    sender.process_ack_for_flags(ack.flags, ack.ack, ack.ack_bits, now);
    assert_eq!(sender.in_flight_count(), 0);

    // Duplicates and other lanes are unaffected.
    receiver.on_receive_skipped_on_lane(ReliableLane::Events, 2);
    receiver.on_receive_skipped_on_lane(ReliableLane::Events, 0);
    assert!(receiver.drain_ordered().is_empty());
    receiver.on_receive_reliable_on_lane(ReliableLane::StateBags, 1, ping(9));
    assert_eq!(receiver.drain_ordered(), vec![ping(9)]);
}

/// Pre-2.0 decoders reject any byte after `server_controls_population`. The 2.0 trailing
/// flag is therefore only on the wire when it is set, and absent means `false`.
#[test]
fn world_env_state_keeps_the_pre_2_0_layout_unless_wanted_police_is_enabled() {
    let encode = |env: WorldEnvState| {
        encode_packet(&packet(
            header_flags::RELIABLE,
            1,
            PacketPayload::Reliable(ReliableMsg::WorldEnvState(env)),
        ))
        .unwrap()
    };
    let legacy = encode(WorldEnvState::default());
    let wanted = WorldEnvState {
        enable_wanted_police: true,
        ..WorldEnvState::default()
    };
    let extended = encode(wanted.clone());
    // tag(1) + h/m/s(3) + weather(4) + next(4) + pct(4) + freeze(1) + density(4) + ctl(1)
    assert_eq!(legacy.len(), PACKET_HEADER_SIZE + 22);
    assert_eq!(extended.len(), legacy.len() + 1);

    let decode_env = |wire: &[u8]| match decode_packet(wire).unwrap().payload {
        PacketPayload::Reliable(ReliableMsg::WorldEnvState(env)) => env,
        other => panic!("unexpected payload {other:?}"),
    };
    assert_eq!(decode_env(&legacy), WorldEnvState::default());
    assert_eq!(decode_env(&extended), wanted);
    // A 2.0.0 server always wrote the byte, including an explicit zero.
    let mut explicit_false = legacy.clone();
    explicit_false.push(0);
    assert_eq!(decode_env(&explicit_false), WorldEnvState::default());
    let _ = PlayerId::NONE;
}
