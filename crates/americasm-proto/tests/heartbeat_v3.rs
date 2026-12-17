//! Heartbeat v3 (signed ext next to the v2 heartbeat) and its golden wire vectors.
//!
//! `heartbeat_golden.jsonl` holds one heartbeat body per line, exactly as a server posts it:
//! a v2 heartbeat (no ext), a v3 heartbeat, and a v3 heartbeat whose ext has a field no
//! release knows yet. AmericasM-Ops keeps a byte-identical copy (`tools/sync-proto.sh`).
//!
//! Regenerate with `AMERICASM_UPDATE_GOLDEN=1 cargo test -p americasm-proto --test heartbeat_v3`.

use americasm_proto::{
    HeartbeatExt, PlayerIdentity, ServerLocale, ServerMetadata, ServerPrivacy, ServerProfile,
    SignedHeartbeat, client_needs_update,
};

const TS: u64 = 1_765_000_000;
const GOLDEN: &str = include_str!("heartbeat_golden.jsonl");

fn identity() -> PlayerIdentity {
    PlayerIdentity::from_secret_bytes([9u8; 32])
}

fn v2() -> SignedHeartbeat {
    SignedHeartbeat::sign_with_locale(
        &identity(),
        "Golden RP",
        "203.0.113.20:30120",
        ServerProfile::High,
        5,
        64,
        vec!["rp".into()],
        false,
        ServerMetadata::default(),
        ServerPrivacy::default(),
        ServerLocale::default(),
        TS,
    )
}

fn ext() -> HeartbeatExt {
    HeartbeatExt {
        release: Some("4.0.0".into()),
        protocol_min: Some(2),
        protocol_max: Some(3),
        caps: Some(0x3f),
        min_client_release: Some("4.0.0".into()),
        console_policy: Some("any".into()),
        host_policy: Some("open".into()),
        title_policy: Some("warn".into()),
    }
}

fn bodies() -> Vec<String> {
    let plain = v2();
    let mut v3 = v2();
    v3.attach_ext(&identity(), &ext());
    let mut future = v2();
    future.attach_ext_raw(
        &identity(),
        r#"{"v":4,"release":"4.1.0","min_client_release":"4.1.0","seasons":{"winter":true},"lobby_slots":[1,2]}"#
            .to_owned(),
    );
    vec![plain.to_json(), v3.to_json(), future.to_json()]
}

#[test]
fn golden_vectors_match_the_current_encoder() {
    let want = bodies().join("\n") + "\n";
    if std::env::var_os("AMERICASM_UPDATE_GOLDEN").is_some() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/heartbeat_golden.jsonl");
        std::fs::write(path, &want).unwrap();
        return;
    }
    assert_eq!(
        GOLDEN, want,
        "heartbeat wire bytes changed: old masterlists would drop servers"
    );
}

#[test]
fn golden_vectors_verify_and_read() {
    let lines: Vec<&str> = GOLDEN.lines().collect();
    assert_eq!(lines.len(), 3);
    let hbs: Vec<SignedHeartbeat> = lines
        .iter()
        .map(|l| SignedHeartbeat::parse_json(l).unwrap())
        .collect();
    for hb in &hbs {
        hb.verify(TS).unwrap();
    }
    assert_eq!(hbs[0].verified_ext(), Ok(None));
    assert_eq!(hbs[1].verified_ext(), Ok(Some(ext())));
    let future = hbs[2].verified_ext().unwrap().unwrap();
    assert_eq!(future.release.as_deref(), Some("4.1.0"));
    assert_eq!(future.min_client_release.as_deref(), Some("4.1.0"));
    assert_eq!(future.caps, None);
}

#[test]
fn the_v2_signature_does_not_cover_the_ext() {
    // An older masterlist skips `ext` and `ext_sig_hex`: what it verifies is the v2 heartbeat.
    let mut hb = v2();
    let v2_sig = hb.signature_hex.clone();
    hb.attach_ext(&identity(), &ext());
    assert_eq!(hb.signature_hex, v2_sig);
    let mut stripped = SignedHeartbeat::parse_json(&hb.to_json()).unwrap();
    stripped.ext = None;
    stripped.ext_sig_hex = None;
    stripped.verify(TS).unwrap();
    assert_eq!(stripped.to_json(), v2().to_json());
}

#[test]
fn tampered_or_moved_ext_is_refused() {
    let mut hb = v2();
    hb.attach_ext(&identity(), &ext());
    let mut bad = hb.clone();
    bad.ext = Some(bad.ext.unwrap().replace("4.0.0", "1.0.0"));
    assert!(bad.verified_ext().is_err());

    // The same ext and signature on a later heartbeat of the same server do not verify.
    let mut later = SignedHeartbeat::sign_with_locale(
        &identity(),
        "Golden RP",
        "203.0.113.20:30120",
        ServerProfile::High,
        6,
        64,
        vec!["rp".into()],
        false,
        ServerMetadata::default(),
        ServerPrivacy::default(),
        ServerLocale::default(),
        TS + 30,
    );
    later.ext = hb.ext.clone();
    later.ext_sig_hex = hb.ext_sig_hex.clone();
    assert!(later.verified_ext().is_err());

    let mut half = hb.clone();
    half.ext_sig_hex = None;
    assert!(half.verified_ext().is_err());

    // Another key cannot sign an ext for this server.
    let mut foreign = hb.clone();
    foreign.attach_ext(&PlayerIdentity::from_secret_bytes([1u8; 32]), &ext());
    assert!(foreign.verified_ext().is_err());
}

#[test]
fn lenient_ext_parse_skips_bad_values_but_not_bad_json() {
    let e = HeartbeatExt::parse_lenient(
        r#"{"release":"<script>","min_client_release":"soon","protocol_max":300,"caps":"zz","x":null}"#,
    )
    .unwrap();
    assert_eq!(e, HeartbeatExt::default());
    let e = HeartbeatExt::parse_lenient(r#" {"min_client_release":"v4.0.0-exp.1"} "#).unwrap();
    assert_eq!(e.min_client_release.as_deref(), Some("v4.0.0-exp.1"));
    assert!(HeartbeatExt::parse_lenient("[1]").is_err());
    assert!(HeartbeatExt::parse_lenient(r#"{"a":1} {"#).is_err());
    assert!(HeartbeatExt::parse_lenient(r#"{"a":"#).is_err());
}

#[test]
fn oversized_ext_is_not_sent() {
    let mut hb = v2();
    hb.attach_ext_raw(&identity(), format!(r#"{{"pad":"{}"}}"#, "x".repeat(2000)));
    assert_eq!(hb.ext, None);
    assert_eq!(hb.to_json(), v2().to_json());
    let mut empty = v2();
    empty.attach_ext(&identity(), &HeartbeatExt::default());
    assert_eq!(empty.to_json(), v2().to_json());
}

#[test]
fn needs_update_compares_releases() {
    assert!(client_needs_update("4.0.0", "3.5.1"));
    assert!(!client_needs_update("4.0.0", "4.0.0"));
    assert!(!client_needs_update("4.0.0", "v4.0.1-exp.2"));
    assert!(client_needs_update("4.0.0", ""));
    assert!(!client_needs_update("garbage", "1.0.0"));
    assert!(client_needs_update("3.10", "3.9.9"));
}
