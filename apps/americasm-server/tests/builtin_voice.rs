//! Built-in voice: two scripted clients on loopback, no audio device. Checks which voice
//! packets the server delivers, and so who hears whom, for proximity loudness levels, radio
//! channels and phone calls, with the routing set the way scripts set it (server-side
//! `voice:range`, `voice:radio_freq` and `voice:call` State Bags).

use std::thread;
use std::time::{Duration, Instant};

use americasm_proto::{
    BagValue, ClientTransport, ConnectionStatus, PlayerId, PlayerIdentity, PlayerState, VoiceFrame,
    VoiceRange,
};
use americasm_server::{
    Server, ServerConfig, VOICE_CALL_BAG_KEY, VOICE_RANGE_BAG_KEY,
    is_client_writable_player_bag_key,
};

const RADIO_BAG: &str = "voice:radio_freq";

struct Pair {
    server: Server,
    a: ClientTransport,
    b: ClientTransport,
    a_id: PlayerId,
    b_id: PlayerId,
    seq: u32,
}

fn pump(server: &mut Server, clients: &mut [&mut ClientTransport], d: Duration) {
    let deadline = Instant::now() + d;
    while Instant::now() < deadline {
        server.step(Instant::now());
        for c in clients.iter_mut() {
            let _ = c.poll();
        }
        thread::sleep(Duration::from_millis(3));
    }
}

impl Pair {
    fn new() -> Self {
        let mut server = Server::bind(ServerConfig {
            bind: "127.0.0.1:0".to_owned(),
            tick_rate_hz: 50,
            enable_anticheat: false,
            ..ServerConfig::default()
        })
        .expect("bind");
        let addr = server.local_addr().to_string();
        let mut a = ClientTransport::new();
        let mut b = ClientTransport::new();
        a.set_identity(PlayerIdentity::generate().expect("identity"));
        b.set_identity(PlayerIdentity::generate().expect("identity"));
        a.connect(&addr, "Ana", 0).expect("connect a");
        b.connect(&addr, "Ben", 0).expect("connect b");
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline
            && !(a.status() == ConnectionStatus::Connected
                && b.status() == ConnectionStatus::Connected)
        {
            pump(
                &mut server,
                &mut [&mut a, &mut b],
                Duration::from_millis(10),
            );
        }
        assert_eq!(a.status(), ConnectionStatus::Connected);
        assert_eq!(b.status(), ConnectionStatus::Connected);
        let a_id = a.local_player_id().expect("a id");
        let b_id = b.local_player_id().expect("b id");
        let mut pair = Self {
            server,
            a,
            b,
            a_id,
            b_id,
            seq: 0,
        };
        pair.settle();
        pair
    }

    fn settle(&mut self) {
        pump(
            &mut self.server,
            &mut [&mut self.a, &mut self.b],
            Duration::from_millis(120),
        );
        self.a.drain_voice_frames();
        self.b.drain_voice_frames();
    }

    fn place(&mut self, a_pos: [f32; 3], b_pos: [f32; 3]) {
        for (c, pos) in [(&mut self.a, a_pos), (&mut self.b, b_pos)] {
            c.send_local_state(&PlayerState {
                pos,
                ..PlayerState::default()
            })
            .expect("send state");
        }
        self.settle();
    }

    fn bag(&mut self, who: PlayerId, key: &str, value: BagValue) {
        self.server.set_player_state_bag(who, key, value, true);
        self.settle();
    }

    /// `speaker` (`true` = A) sends three frames claiming `range` on `radio_freq`. Returns how
    /// many reached the other client and whether any came back to the speaker.
    fn talk(&mut self, a_speaks: bool, range: VoiceRange, radio_freq: u32) -> (usize, bool) {
        let (speaker_id, listener_id) = if a_speaks {
            (self.a_id, self.b_id)
        } else {
            (self.b_id, self.a_id)
        };
        for _ in 0..3 {
            self.seq += 1;
            let frame = VoiceFrame {
                speaker_id,
                seq: self.seq,
                codec_id: 0,
                sample_rate: 48_000,
                channels: 1,
                range,
                radio_freq,
                data: vec![0x5a; 80],
            };
            let speaker = if a_speaks { &mut self.a } else { &mut self.b };
            speaker.send_voice_frame(&frame).expect("send voice");
        }
        pump(
            &mut self.server,
            &mut [&mut self.a, &mut self.b],
            Duration::from_millis(150),
        );
        let (heard, echoed) = if a_speaks {
            (self.b.drain_voice_frames(), self.a.drain_voice_frames())
        } else {
            (self.a.drain_voice_frames(), self.b.drain_voice_frames())
        };
        for f in &heard {
            assert_eq!(f.speaker_id, speaker_id, "frames name the real speaker");
            assert_ne!(f.speaker_id, listener_id);
        }
        (heard.len(), !echoed.is_empty())
    }

    fn hears(&mut self, a_speaks: bool, range: VoiceRange, radio_freq: u32) -> bool {
        let (n, echoed) = self.talk(a_speaks, range, radio_freq);
        assert!(!echoed, "a speaker never receives its own voice");
        n > 0
    }
}

#[test]
fn proximity_loudness_levels_are_server_authoritative() {
    let mut p = Pair::new();
    let level = |s: &str| BagValue::Str(s.to_owned());
    // (server level, distance m, heard?) — whisper 3 m, normal 12 m, shout 30 m.
    let cases = [
        ("whisper", 2.0, true),
        ("whisper", 8.0, false),
        ("normal", 8.0, true),
        ("normal", 20.0, false),
        ("shout", 20.0, true),
        ("shout", 40.0, false),
    ];
    for (name, dist, expected) in cases {
        p.bag(p.a_id, VOICE_RANGE_BAG_KEY, level(name));
        p.place([0.0, 0.0, 0.0], [dist, 0.0, 0.0]);
        // The client claims shout every time; the server's level decides.
        assert_eq!(
            p.hears(true, VoiceRange::Shout, 0),
            expected,
            "server level {name} at {dist} m"
        );
    }

    // The forwarded frame carries the server's level, not the client's claim.
    p.bag(p.a_id, VOICE_RANGE_BAG_KEY, level("whisper"));
    p.place([0.0, 0.0, 0.0], [1.0, 0.0, 0.0]);
    p.a.send_voice_frame(&VoiceFrame {
        speaker_id: p.a_id,
        seq: 999,
        codec_id: 0,
        sample_rate: 48_000,
        channels: 1,
        range: VoiceRange::Shout,
        radio_freq: 0,
        data: vec![1; 40],
    })
    .expect("send");
    pump(
        &mut p.server,
        &mut [&mut p.a, &mut p.b],
        Duration::from_millis(150),
    );
    let got = p.b.drain_voice_frames();
    assert!(!got.is_empty());
    assert!(got.iter().all(|f| f.range == VoiceRange::Whisper));

    // With no server level the client's own claim applies (older resources keep working).
    p.bag(p.a_id, VOICE_RANGE_BAG_KEY, BagValue::Null);
    p.place([0.0, 0.0, 0.0], [20.0, 0.0, 0.0]);
    assert!(!p.hears(true, VoiceRange::Normal, 0));
    assert!(p.hears(true, VoiceRange::Shout, 0));

    // Both directions: B hears A and A hears B at the same distance.
    p.place([0.0, 0.0, 0.0], [5.0, 0.0, 0.0]);
    assert!(p.hears(true, VoiceRange::Normal, 0));
    assert!(p.hears(false, VoiceRange::Normal, 0));
}

#[test]
fn radio_reaches_channel_members_only_and_stops_on_leave() {
    let mut p = Pair::new();
    // Far apart and in different routing buckets: proximity cannot carry anything.
    p.place([0.0, 0.0, 0.0], [2_000.0, 0.0, 0.0]);
    assert!(p.server.set_player_routing_bucket(p.b_id, 3));
    p.settle();
    assert!(!p.hears(true, VoiceRange::Shout, 0));

    // A claims channel 7 without being tuned: dropped.
    p.bag(p.b_id, RADIO_BAG, BagValue::Int(7));
    assert!(!p.hears(true, VoiceRange::Normal, 7), "untuned speaker");

    // Both on 7: both directions.
    p.bag(p.a_id, RADIO_BAG, BagValue::Int(7));
    assert!(p.hears(true, VoiceRange::Normal, 7));
    assert!(p.hears(false, VoiceRange::Normal, 7));

    // B switches to 8: A's channel-7 audio no longer reaches B.
    p.bag(p.b_id, RADIO_BAG, BagValue::Int(8));
    assert!(!p.hears(true, VoiceRange::Normal, 7));
    assert!(
        !p.hears(false, VoiceRange::Normal, 7),
        "B is not on 7 any more"
    );

    // B back on 7, then leaves the radio (0): delivery stops.
    p.bag(p.b_id, RADIO_BAG, BagValue::Int(7));
    assert!(p.hears(true, VoiceRange::Normal, 7));
    p.bag(p.b_id, RADIO_BAG, BagValue::Int(0));
    assert!(!p.hears(true, VoiceRange::Normal, 7));
}

#[test]
fn phone_calls_reach_call_parties_only_after_answer_and_stop_on_hang_up() {
    let mut p = Pair::new();
    p.place([0.0, 0.0, 0.0], [3_000.0, 0.0, 0.0]);
    assert!(p.server.set_player_routing_bucket(p.b_id, 9));
    p.settle();
    assert!(!p.hears(true, VoiceRange::Shout, 0));

    // A rings B: nothing flows while it rings.
    p.bag(
        p.a_id,
        VOICE_CALL_BAG_KEY,
        BagValue::Int(i64::from(p.b_id.0)),
    );
    assert!(!p.hears(true, VoiceRange::Normal, 0), "ringing");
    assert!(!p.hears(false, VoiceRange::Normal, 0), "ringing");

    // B answers: both hear each other across distance and routing buckets.
    p.bag(
        p.b_id,
        VOICE_CALL_BAG_KEY,
        BagValue::Int(i64::from(p.a_id.0)),
    );
    assert!(p.hears(true, VoiceRange::Whisper, 0));
    assert!(p.hears(false, VoiceRange::Whisper, 0));

    // B hangs up: delivery stops both ways even though A still names B.
    p.bag(p.b_id, VOICE_CALL_BAG_KEY, BagValue::Int(0));
    assert!(!p.hears(true, VoiceRange::Normal, 0));
    assert!(!p.hears(false, VoiceRange::Normal, 0));

    // Answer again, then A hangs up (bag removed).
    p.bag(
        p.b_id,
        VOICE_CALL_BAG_KEY,
        BagValue::Int(i64::from(p.a_id.0)),
    );
    assert!(p.hears(true, VoiceRange::Normal, 0));
    p.bag(p.a_id, VOICE_CALL_BAG_KEY, BagValue::Null);
    assert!(!p.hears(true, VoiceRange::Normal, 0));
    assert!(!p.hears(false, VoiceRange::Normal, 0));
}

#[test]
fn clients_cannot_write_voice_routing_bags() {
    for key in [VOICE_RANGE_BAG_KEY, VOICE_CALL_BAG_KEY, RADIO_BAG] {
        assert!(!is_client_writable_player_bag_key(key), "{key}");
    }
}
