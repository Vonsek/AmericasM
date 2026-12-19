//! Mixed-version sessions against a live server: a newer client, an older client, and the
//! current client, all on one server.

#![forbid(unsafe_code)]

use std::io;
use std::net::{SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

use americasm_proto::{
    BuildInfo, ClientEnv, ClientEvent, ConsoleMode, ConsoleSource, ClientTransport, ConnectionStatus, EVENT_COMPAT_BUILD, Lmp2Frame,
    MAX_WIRE_PACKET_SIZE, PACKET_HEADER_SIZE, Packet, PacketPayload, PlayerId, PlayerIdentity,
    RELEASE_VERSION, ReliableChannel, ReliableLane, ReliableMsg, SessionCipher,
    client_finish_handshake, decode_packet, encode_client_auth, encode_client_hello, encode_packet,
    generate_random_8, generate_x25519_keypair, handshake_transcript_hash, parse_lmp2_frame,
};
use americasm_server::{Server, ServerConfig};

/// Hand-driven client so a test controls the exact inner bytes it sends, and checks every
/// packet it receives with the strict decoder that builds up to 2.0.0 ship.
struct RawClient {
    socket: UdpSocket,
    server_addr: SocketAddr,
    cipher: SessionCipher,
    reliable: ReliableChannel,
    player_id: PlayerId,
    /// Reliable messages received in order.
    received: Vec<ReliableMsg>,
    /// Length of every inner `WorldEnvState` packet received.
    env_packet_lens: Vec<usize>,
    /// Highest cumulative ACK the server sent for the Events lane.
    events_lane_ack: u32,
}

impl RawClient {
    /// Runs the handshake and sends `Hello` followed by `hello_trailer` (bytes a newer client
    /// build might append to the message).
    fn connect(server: &mut Server, nickname: &str, hello_trailer: &[u8]) -> Self {
        let mut client = Self::handshake(server);
        client.send_hello(2, nickname, hello_trailer);
        client.pump(server, Duration::from_secs(2), |c| c.player_id.is_valid());
        assert!(
            client.player_id.is_valid(),
            "{nickname} must receive Welcome"
        );
        client
    }

    /// Runs the LMP2 handshake only; no `Hello` is sent yet.
    fn handshake(server: &mut Server) -> Self {
        let server_addr = server.local_addr();
        let socket = UdpSocket::bind("127.0.0.1:0").expect("bind raw client");
        socket.set_nonblocking(true).expect("nonblocking");
        let identity = PlayerIdentity::generate().expect("identity");
        let (eph_secret, eph_pub) = generate_x25519_keypair().expect("x25519");
        let client_random = generate_random_8().expect("random");
        let ed_pub = identity.verifying_key_bytes();
        let mut buf = [0u8; MAX_WIRE_PACKET_SIZE + 64];

        socket
            .send_to(
                &encode_client_hello(client_random, eph_pub, ed_pub),
                server_addr,
            )
            .expect("send ClientHello");
        let len = recv_spin(&socket, &mut buf, server);
        let Lmp2Frame::ServerChallenge {
            cookie_epoch,
            cookie_mac,
            server_static_x25519,
            server_ed_pub,
            ..
        } = parse_lmp2_frame(&buf[..len]).expect("challenge frame")
        else {
            panic!("expected ServerChallenge");
        };
        let transcript = handshake_transcript_hash(
            &client_random,
            &eph_pub,
            &ed_pub,
            &server_static_x25519,
            &server_ed_pub,
            cookie_epoch,
            &cookie_mac,
        );
        let auth = encode_client_auth(
            client_random,
            cookie_epoch,
            cookie_mac,
            eph_pub,
            ed_pub,
            identity.sign(&transcript),
        );
        socket.send_to(&auth, server_addr).expect("send ClientAuth");
        let len = recv_spin(&socket, &mut buf, server);
        let Lmp2Frame::ServerHello {
            session_id,
            server_eph_pub,
            server_sig,
            ..
        } = parse_lmp2_frame(&buf[..len]).expect("server hello frame")
        else {
            panic!("expected ServerHello");
        };
        let cipher = client_finish_handshake(
            eph_secret,
            server_static_x25519,
            server_ed_pub,
            transcript,
            session_id,
            server_eph_pub,
            server_sig,
        )
        .expect("finish handshake");

        Self {
            socket,
            server_addr,
            cipher,
            reliable: ReliableChannel::new(),
            player_id: PlayerId::NONE,
            received: Vec::new(),
            env_packet_lens: Vec::new(),
            events_lane_ack: 0,
        }
    }

    fn send_hello(&mut self, protocol_version: u8, nickname: &str, hello_trailer: &[u8]) {
        let hello = self.reliable.queue_reliable(
            ReliableMsg::Hello {
                protocol_version,
                nickname: nickname.to_owned(),
                ped_model: 0x1002,
            },
            Instant::now(),
        );
        let mut inner = encode_packet(&hello).expect("encode Hello");
        inner.extend_from_slice(hello_trailer);
        self.send_inner(&inner);
    }

    fn send_inner(&mut self, inner: &[u8]) {
        let mut wire = Vec::with_capacity(inner.len() + 64);
        self.cipher.encrypt_into(inner, &mut wire).expect("encrypt");
        self.socket
            .send_to(&wire, self.server_addr)
            .expect("send inner");
    }

    /// Queues `msg` on the reliable channel and returns its encoded inner packet.
    fn reliable_wire(&mut self, msg: ReliableMsg) -> Vec<u8> {
        let pkt = self.reliable.queue_reliable(msg, Instant::now());
        encode_packet(&pkt).expect("encode reliable")
    }

    fn drain(&mut self) {
        let mut wire = [0u8; MAX_WIRE_PACKET_SIZE + 64];
        let mut plain = Vec::with_capacity(MAX_WIRE_PACKET_SIZE);
        loop {
            let len = match self.socket.recv_from(&mut wire) {
                Ok((len, _)) => len,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => panic!("raw client recv failed: {e}"),
            };
            self.cipher
                .decrypt_into(&wire[..len], &mut plain)
                .expect("AEAD decrypt");
            // Strict decode: every packet sent to this client must be readable by a build
            // that rejects unknown tags and trailing bytes.
            let pkt: Packet = decode_packet(&plain)
                .unwrap_or_else(|err| panic!("server sent a packet old clients reject: {err}"));
            let lane = ReliableLane::from_flag_bits(pkt.header.flags);
            if lane == ReliableLane::Events {
                self.events_lane_ack = self.events_lane_ack.max(pkt.header.ack);
            }
            self.reliable.process_ack_for_flags(
                pkt.header.flags,
                pkt.header.ack,
                pkt.header.ack_bits,
                Instant::now(),
            );
            if let PacketPayload::Reliable(msg) = pkt.payload {
                if matches!(msg, ReliableMsg::WorldEnvState(_)) {
                    self.env_packet_lens.push(plain.len());
                }
                self.reliable
                    .on_receive_reliable_on_lane(lane, pkt.header.seq, msg);
                for ordered in self.reliable.drain_ordered() {
                    if let ReliableMsg::Welcome { player_id, .. } = &ordered {
                        self.player_id = *player_id;
                    }
                    self.received.push(ordered);
                }
            }
        }
        for ack in self.reliable.build_all_pending_acks() {
            let inner = encode_packet(&ack).expect("encode ack");
            self.send_inner(&inner);
        }
    }

    fn pump(
        &mut self,
        server: &mut Server,
        timeout: Duration,
        mut done: impl FnMut(&Self) -> bool,
    ) {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            server.step(Instant::now());
            self.drain();
            if done(self) {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn received_event(&self, name: &str) -> bool {
        self.received
            .iter()
            .any(|m| matches!(m, ReliableMsg::NetEvent { name: n, .. } if n == name))
    }
}

fn recv_spin(socket: &UdpSocket, buf: &mut [u8], server: &mut Server) -> usize {
    for _ in 0..400 {
        match socket.recv_from(buf) {
            Ok((len, _)) => return len,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                server.step(Instant::now());
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(e) => panic!("handshake recv failed: {e}"),
        }
    }
    panic!("timed out waiting for handshake response");
}

fn bind_server() -> Server {
    Server::bind(ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        name: "Crossplay".to_owned(),
        ..ServerConfig::default()
    })
    .expect("bind server")
}

fn chat(sender_id: PlayerId, message: &str) -> ReliableMsg {
    ReliableMsg::Chat {
        sender_id,
        sender_name: String::new(),
        message: message.to_owned(),
    }
}

/// A client from a newer release sends a `Hello` with extra fields, a reliable message tag
/// this server has never heard of, and an unknown unreliable message. The server must admit
/// it, acknowledge the unknown message, keep it connected, and keep processing what follows.
#[test]
fn newer_client_with_unknown_messages_stays_connected_and_keeps_its_lane() {
    let mut server = bind_server();
    let mut observer = ClientTransport::new();
    observer
        .connect(&server.local_addr().to_string(), "Observer", 0)
        .expect("connect observer");
    let mut observer_events: Vec<ClientEvent> = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && observer.status() != ConnectionStatus::Connected {
        server.step(Instant::now());
        observer_events.extend(observer.poll().events);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(observer.status(), ConnectionStatus::Connected);

    let mut future = RawClient::connect(&mut server, "FutureBuild", &[0xf0, 0x0d, 0x01]);

    // Reliable seq with a tag from the future, then a normal chat line behind it.
    let mut unknown = future.reliable_wire(chat(future.player_id, "placeholder"));
    let unknown_seq = u32::from_le_bytes(unknown[6..10].try_into().unwrap());
    unknown[PACKET_HEADER_SIZE] = 201;
    unknown.truncate(PACKET_HEADER_SIZE + 1);
    unknown.extend_from_slice(b"payload of a message this server cannot read");
    future.send_inner(&unknown);
    let chat_wire = future.reliable_wire(chat(future.player_id, "still here"));
    future.send_inner(&chat_wire);

    // And an unknown unreliable message.
    let mut unreliable = encode_packet(&future.reliable.build_unreliable(
        americasm_proto::UnreliableMsg::Keepalive {
            nonce: 1,
            client_time_ms: 2,
        },
    ))
    .unwrap();
    unreliable[PACKET_HEADER_SIZE] = 99;
    future.send_inner(&unreliable);

    let deadline = Instant::now() + Duration::from_secs(3);
    let mut chat_seen = false;
    while Instant::now() < deadline && !(chat_seen && future.events_lane_ack > unknown_seq) {
        server.step(Instant::now());
        future.drain();
        observer_events.extend(observer.poll().events);
        chat_seen = observer_events
            .iter()
            .any(|e| matches!(e, ClientEvent::Chat { message, .. } if message == "still here"));
        std::thread::sleep(Duration::from_millis(5));
    }

    assert!(
        future.events_lane_ack > unknown_seq,
        "server must acknowledge the unknown reliable sequence (ack {} <= seq {unknown_seq})",
        future.events_lane_ack
    );
    assert!(
        chat_seen,
        "the chat line queued behind the unknown message must still be delivered"
    );
    assert_eq!(
        server.stats().real_players,
        2,
        "the newer client must not be struck or kicked"
    );
    assert!(
        !future
            .received
            .iter()
            .any(|m| matches!(m, ReliableMsg::Disconnect { .. })),
        "the newer client must not be disconnected"
    );
}

/// A client that predates the build descriptor never sends one. The server must keep every
/// packet for it readable by the strict decoder, keep `WorldEnvState` in the pre-2.0 layout,
/// and not send it the descriptor event.
#[test]
fn older_client_only_receives_packets_its_strict_decoder_accepts() {
    let mut server = bind_server();
    let mut legacy = RawClient::connect(&mut server, "LegacyBuild", &[]);
    legacy.pump(&mut server, Duration::from_millis(600), |_| false);

    assert!(
        !legacy.env_packet_lens.is_empty(),
        "the server sends WorldEnvState on join"
    );
    assert!(
        legacy
            .env_packet_lens
            .iter()
            .all(|&len| len == PACKET_HEADER_SIZE + 22),
        "WorldEnvState must keep the pre-2.0 layout: {:?}",
        legacy.env_packet_lens
    );
    assert!(!legacy.received_event(EVENT_COMPAT_BUILD));
    assert!(server.client_build_info(legacy.player_id).is_none());
    assert_eq!(server.stats().real_players, 1);
}

/// Two current builds exchange descriptors in both directions.
#[test]
fn current_client_and_server_exchange_build_descriptors() {
    let mut server = bind_server();
    let mut client = ClientTransport::new();
    client
        .connect(&server.local_addr().to_string(), "Current", 0)
        .expect("connect");
    let mut events: Vec<ClientEvent> = Vec::new();

    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && client.server_build_info().is_none() {
        server.step(Instant::now());
        events.extend(client.poll().events);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(client.status(), ConnectionStatus::Connected);
    assert_eq!(client.server_build_info(), Some(&BuildInfo::local()));
    let report = client.server_compat();
    assert!(report.is_compatible() && report.tolerates_unknown() && report.same_release);

    let player_id = client.local_player_id().expect("player id");
    assert_eq!(
        server.client_build_info(player_id),
        Some(&BuildInfo::local())
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, ClientEvent::NetEvent { name, .. } if name == EVENT_COMPAT_BUILD)),
        "the descriptor event is engine-internal and must not reach scripts"
    );
}

/// #292: the "Client outdated" rejection names the running release, not a stale constant.
#[test]
fn outdated_protocol_rejection_names_the_running_release() {
    let mut server = bind_server();
    let mut client = RawClient::handshake(&mut server);
    client.send_hello(1, "Old", &[]);
    let reason = |c: &RawClient| {
        c.received.iter().find_map(|m| match m {
            ReliableMsg::Disconnect { reason } => Some(reason.clone()),
            _ => None,
        })
    };
    client.pump(&mut server, Duration::from_secs(2), |c| reason(c).is_some());
    let reason = reason(&client).expect("server must answer protocol v1 with Disconnect");
    assert!(
        reason.contains(&format!("AmericasM v{RELEASE_VERSION}")),
        "{reason}"
    );
    assert!(!reason.contains("1.1.0"), "{reason}");
}

/// A 4.0 client tells the server its environment once; the first descriptor is kept, the
/// event never reaches scripts, and a malformed one is ignored without a kick.
#[test]
fn client_environment_descriptor_is_stored_once() {
    let mut server = bind_server();
    let mut client = ClientTransport::new();
    client
        .connect(&server.local_addr().to_string(), "EnvClient", 0)
        .expect("connect");
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && client.server_build_info().is_none() {
        server.step(Instant::now());
        let _ = client.poll();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(client.status(), ConnectionStatus::Connected);
    let player_id = client.local_player_id().expect("player id");
    assert!(server.client_env(player_id).is_none());

    let env = ClientEnv {
        console: ConsoleMode::SeriesS,
        console_source: ConsoleSource::HostArgs,
        host: "kelvaroq".into(),
        host_family: "play".into(),
        title_name: "1.0.2.1".into(),
        os: "windows 10.0.22631".into(),
        script_api: americasm_proto::CLIENT_SCRIPT_API_LEVEL,
        ..ClientEnv::default()
    };
    client
        .send_net_event(americasm_proto::EVENT_CLIENT_ENV, b"CE\x07\x09broken")
        .unwrap();
    client
        .send_net_event(americasm_proto::EVENT_CLIENT_ENV, &env.encode())
        .unwrap();
    let mut later = env.clone();
    later.console = ConsoleMode::SeriesX;
    client
        .send_net_event(americasm_proto::EVENT_CLIENT_ENV, &later.encode())
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && server.client_env(player_id).is_none() {
        server.step(Instant::now());
        let _ = client.poll();
        std::thread::sleep(Duration::from_millis(5));
    }
    for _ in 0..20 {
        server.step(Instant::now());
        let _ = client.poll();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(server.client_env(player_id), Some(&env));
    assert_eq!(client.status(), ConnectionStatus::Connected);
}

/// `[compat] min_client_release` refuses an older client with the version it needs; the
/// default (open) rules keep it.
#[test]
fn compat_rules_refuse_an_older_client_with_a_clear_reason() {
    use americasm_server::compat_policy::CompatPolicy;
    for (min, kept) in [(None, true), (Some("99.0.0"), false)] {
        let mut server = bind_server();
        if let Some(min) = min {
            let mut policy = CompatPolicy::default();
            assert!(policy.apply_key("min_client_release", min));
            server.set_compat_policy(policy);
        }
        let mut client = ClientTransport::new();
        client
            .connect(&server.local_addr().to_string(), "Compat", 0)
            .expect("connect");
        let mut reason = None;
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && reason.is_none() {
            server.step(Instant::now());
            for ev in client.poll().events {
                if let ClientEvent::Disconnected { reason: r } = ev {
                    reason = Some(r);
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        if kept {
            assert!(reason.is_none(), "{reason:?}");
            assert_eq!(client.status(), ConnectionStatus::Connected);
        } else {
            let reason = reason.expect("refused");
            assert!(reason.contains("99.0.0"), "{reason}");
        }
    }
}
