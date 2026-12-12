//! Network work for one Quick Play refresh. The window owns the only receiver.
//! A closed window drops the receiver, so late results cannot target a recycled HWND.
use super::catalog::merge_discovery;
use super::{
    HubPingResult, HubServerEntry, apply_ping_result, mark_ping_offline, probe_server_udp,
};
use americasm_browser::{
    CTA_LAN_PING_PORT, LanDiscoveryEntry, LanScanner, fetch_masterlist_servers,
};
use americasm_proto::{DEFAULT_PUBLIC_MASTERLIST_URL, ServerListing};
use std::net::{IpAddr, SocketAddr};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

pub enum Update {
    Discovered {
        listings: Vec<ServerListing>,
        local: Vec<LanDiscoveryEntry>,
        directory_failed: bool,
        lan_failed: bool,
    },
    Status(Vec<Result<HubPingResult, String>>),
    Finished,
}

impl Update {
    pub fn apply(self, entries: &mut Vec<HubServerEntry>) {
        match self {
            Self::Discovered {
                listings, local, ..
            } => merge_discovery(entries, listings, local),
            Self::Status(batch) => {
                for result in batch {
                    match result {
                        Ok(status) => apply_ping_result(entries, &status),
                        Err(endpoint) => mark_ping_offline(entries, &endpoint),
                    }
                }
            }
            Self::Finished => {}
        }
    }
}

fn masterlist_url() -> String {
    std::env::var("AMERICASM_MASTERLIST_URL")
        .or_else(|_| std::env::var("CTA_MASTERLIST_URL"))
        .ok()
        .map(|s| s.trim().trim_end_matches('/').to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_PUBLIC_MASTERLIST_URL.to_owned())
}

fn scan(target: SocketAddr) -> Result<Vec<LanDiscoveryEntry>, americasm_browser::BrowserError> {
    let mut scanner = LanScanner::new();
    scanner.start_scan(target)?;
    let start = Instant::now();
    while start.elapsed() < Duration::from_millis(350) {
        scanner.poll();
        thread::sleep(Duration::from_millis(20));
    }
    scanner.poll();
    Ok(scanner.entries())
}

fn should_probe(row: &HubServerEntry) -> bool {
    if row.lan {
        return false;
    }
    // A user-saved destination is an explicit choice. Directory rows alone must not
    // cause local network probes or resolve arbitrary hostnames in the background.
    if row.saved || row.last_connected_unix != 0 {
        return true;
    }
    let Ok(addr) = row.endpoint.parse::<SocketAddr>() else {
        return false;
    };
    match addr.ip().to_canonical() {
        IpAddr::V4(ip) => {
            !(ip.is_private()
                || ip.is_loopback()
                || ip.is_link_local()
                || ip.is_multicast()
                || ip.is_broadcast()
                || ip.is_documentation()
                || matches!(
                    ip.octets(),
                    [0 | 224..=255, ..] | [100, 64..=127, ..] | [198, 18..=19, ..]
                ))
        }
        IpAddr::V6(ip) => {
            (ip.segments()[0] & 0xe000) == 0x2000
                && !matches!(
                    ip.segments(),
                    [0x2001, 0x0db8, ..] | [0x3fff, 0..=0xfff, ..]
                )
        }
    }
}

pub fn start(
    entries: Vec<HubServerEntry>,
    notify: impl Fn() + Send + Sync + 'static,
) -> std::io::Result<Receiver<Update>> {
    let (tx, rx) = mpsc::channel();
    thread::Builder::new()
        .name("quick-play".into())
        .spawn(move || {
            let deliver = |event| {
                if tx.send(event).is_err() {
                    return false;
                }
                notify();
                true
            };
            let target = SocketAddr::from(([255; 4], CTA_LAN_PING_PORT));
            let local = thread::Builder::new()
                .name("quick-play-lan".into())
                .spawn(move || scan(target));
            let listing = fetch_masterlist_servers(&masterlist_url(), Duration::from_secs(3));
            let local = local
                .ok()
                .and_then(|task| task.join().ok())
                .and_then(Result::ok);
            let directory_failed = listing.is_err();
            let lan_failed = local.is_none();
            let listings = listing
                .unwrap_or_default()
                .into_iter()
                .take(super::catalog::MAX_LISTED)
                .collect::<Vec<_>>();
            let local = local.unwrap_or_default();
            let mut candidates = entries;
            merge_discovery(&mut candidates, listings.clone(), local.clone());
            if !deliver(Update::Discovered {
                listings,
                local,
                directory_failed,
                lan_failed,
            }) {
                return;
            }
            // Keep the existing 32-probe limit. Four lanes bound concurrency. Send
            // small batches so slow endpoints do not force a redraw per datagram.
            let targets = candidates
                .iter()
                .filter(|row| should_probe(row))
                .take(32)
                .collect::<Vec<_>>();
            thread::scope(|scope| {
                for group in targets.chunks(8) {
                    scope.spawn(move || {
                        let mut batch = Vec::new();
                        for entry in group {
                            let result =
                                probe_server_udp(&entry.endpoint, Duration::from_millis(550))
                                    .ok_or_else(|| entry.endpoint.clone());
                            batch.push(result);
                            if batch.len() == 2
                                && !deliver(Update::Status(std::mem::take(&mut batch)))
                            {
                                return;
                            }
                        }
                        if !batch.is_empty() {
                            deliver(Update::Status(batch));
                        }
                    });
                }
            });
            deliver(Update::Finished);
        })?;
    Ok(rx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hub_refresh_does_not_send_directory_probes_to_local_addresses() {
        for endpoint in [
            "0.0.0.0:30120",
            "127.0.0.1:30120",
            "10.1.1.1:30120",
            "192.168.3.1:30120",
            "[::1]:30120",
            "[::ffff:127.0.0.1]:30120",
            "[fe80::1]:30120",
            "[fc00::1]:30120",
            "local.test:30120",
            "255.255.255.255:30120",
        ] {
            let row = HubServerEntry {
                endpoint: endpoint.into(),
                listed: true,
                ..Default::default()
            };
            assert!(!should_probe(&row), "{endpoint}");
        }
        let mut row = HubServerEntry {
            endpoint: "localhost:30120".into(),
            saved: true,
            ..Default::default()
        };
        assert!(should_probe(&row));
        row.lan = true;
        assert!(!should_probe(&row));
    }

    #[test]
    fn hub_refresh_applies_late_status_only_to_the_matching_row() {
        let mut entries = vec![HubServerEntry {
            endpoint: "127.0.0.1:30120".into(),
            favorite: true,
            last_connected_unix: 12,
            ..Default::default()
        }];
        let status = HubPingResult {
            endpoint: "127.0.0.1:30121".into(),
            rtt_ms: 24,
            server_name: Some("Different".into()),
            player_count: 4,
            max_players: 32,
        };
        apply_ping_result(&mut entries, &status);
        assert!(entries[0].players.is_none());
        assert_eq!(entries[0].last_connected_unix, 12);
        assert!(entries[0].favorite);
    }
}
