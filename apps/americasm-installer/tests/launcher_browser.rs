use americasm_installer::probe_server_udp;
use americasm_proto::{Lmp2Frame, ServerProfile, encode_discover_response, parse_lmp2_frame};
use std::net::UdpSocket;
use std::time::Duration;

#[test]
fn launcher_waits_for_the_valid_reply_in_the_same_probe_window() {
    let mock = UdpSocket::bind("127.0.0.1:0").unwrap();
    let endpoint = mock.local_addr().unwrap().to_string();
    mock.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let task = std::thread::spawn(move || {
        let mut buf = [0; 512];
        let (size, peer) = mock.recv_from(&mut buf).unwrap();
        let Lmp2Frame::Discover { nonce } = parse_lmp2_frame(&buf[..size]).unwrap() else {
            panic!("expected status request");
        };
        let mut stale = nonce;
        stale[0] ^= 1;
        for id in [stale, nonce] {
            let frame = encode_discover_response(id, ServerProfile::High, 7, 64, "Live");
            assert!(frame.len() <= size);
            mock.send_to(&frame, peer).unwrap();
        }
    });
    let row = probe_server_udp(&endpoint, Duration::from_secs(2));
    task.join().unwrap();
    let row = row.expect("the first, stale response must not hide the live one");
    assert_eq!(row.endpoint, endpoint);
    assert_eq!(row.server_name.as_deref(), Some("Live"));
    assert_eq!((row.player_count, row.max_players), (7, 64));
}
