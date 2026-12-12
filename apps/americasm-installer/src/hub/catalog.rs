//! Combine one discovery round with Quick Play's local metadata, never with trust keys.
use super::{HubServerEntry, sanitize_direct_connect_addr, sort_hub_entries};
use americasm_browser::{LanDiscoveryEntry, validate_direct_connect};
use americasm_proto::{MAX_ALLOWED_PLAYERS, ServerListing};
use std::collections::BTreeMap;

pub(super) const MAX_LISTED: usize = 512;

fn gamemode(tags: &[String]) -> String {
    for tag in tags {
        if let Some((key, mode)) = tag.split_once(':')
            && (key.eq_ignore_ascii_case("gamemode") || key.eq_ignore_ascii_case("mode"))
            && !mode.trim().is_empty()
        {
            return mode.trim().to_owned();
        }
    }
    for tag in tags {
        let label = match tag.trim().to_ascii_lowercase().as_str() {
            "rp-starter" | "rp" | "roleplay" => "Roleplay",
            "blank-sandbox" | "sandbox" => "Sandbox",
            "freeroam" => "Freeroam",
            "race" | "racing" => "Race",
            "deathmatch" | "dm" => "Deathmatch",
            "drift" => "Drift",
            "pvp" => "PvP",
            "survival" => "Survival",
            _ => continue,
        };
        return label.to_owned();
    }
    String::new()
}

fn label(text: &str) -> String {
    text.trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(128)
        .collect()
}

fn accepted_endpoint(raw: &str) -> Option<String> {
    let endpoint = validate_direct_connect(raw).ok()?.endpoint;
    // Listing rows must survive the exact same normalization as the Join button.
    let target = sanitize_direct_connect_addr(&endpoint).ok()?;
    (target.to_server_addr() == endpoint).then_some(endpoint)
}

/// Replace transient results. A single address can belong to both live tabs, plus
/// Favorites and Recent. Directory membership alone is not a successful UDP ping.
pub fn merge_discovery(
    entries: &mut Vec<HubServerEntry>,
    listings: Vec<ServerListing>,
    lan: Vec<LanDiscoveryEntry>,
) {
    let mut by_endpoint = BTreeMap::new();
    for mut saved in entries.drain(..) {
        if !saved.saved && !saved.favorite && saved.last_connected_unix == 0 {
            continue;
        }
        saved.listed = false;
        saved.lan = false;
        saved.players = None;
        saved.ping_ms = None;
        saved.online = None;
        saved.tags.clear();
        saved.gamemode.clear();
        by_endpoint.insert(saved.endpoint.to_ascii_lowercase(), saved);
    }
    for listing in listings.into_iter().take(MAX_LISTED) {
        if !(1..=MAX_ALLOWED_PLAYERS).contains(&listing.max_players)
            || listing.players > listing.max_players
        {
            continue;
        }
        let Some(endpoint) = accepted_endpoint(&listing.endpoint) else {
            continue;
        };
        let row = by_endpoint
            .entry(endpoint.clone())
            .or_insert_with(|| HubServerEntry {
                endpoint,
                ..Default::default()
            });
        if row.listed {
            continue;
        }
        row.listed = true;
        if row.name.is_empty() {
            row.name = label(&listing.name);
        }
        row.profile = listing.profile.to_string();
        row.players = Some((listing.players, listing.max_players));
        row.tags = listing.tags.iter().take(32).map(|s| label(s)).collect();
        row.gamemode = gamemode(&row.tags);
    }
    for local in lan {
        if !(1..=MAX_ALLOWED_PLAYERS).contains(&local.max_players)
            || local.players > local.max_players
        {
            continue;
        }
        let Some(endpoint) = accepted_endpoint(&local.addr.to_string()) else {
            continue;
        };
        let row = by_endpoint
            .entry(endpoint.clone())
            .or_insert_with(|| HubServerEntry {
                endpoint,
                ..Default::default()
            });
        row.lan = true;
        if row.name.is_empty() {
            row.name = label(&local.name);
        }
        row.profile = local.profile.to_string();
        row.players = Some((local.players, local.max_players));
        row.online = Some(true);
        row.ping_ms = Some(local.rtt_ms);
    }
    entries.extend(by_endpoint.into_values());
    sort_hub_entries(entries);
}

/// Window updates can reorder rows between the two clicks of a double click.
pub fn confirms_selection(rows: &[HubServerEntry], index: usize, selected: Option<&str>) -> bool {
    rows.get(index)
        .is_some_and(|row| selected == Some(row.endpoint.as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub::{HubTab, filter_hub_servers};
    use americasm_proto::ServerProfile;

    fn listing(addr: &str) -> ServerListing {
        ServerListing {
            name: "Listed".into(),
            endpoint: addr.into(),
            profile: ServerProfile::High,
            players: 2,
            max_players: 64,
            tags: vec!["rp-starter".into(), "whitelisted".into()],
            server_id: "example".into(),
            last_seen_unix: 1,
        }
    }

    #[test]
    fn hub_catalog_retains_current_advertised_counts_when_wan_ping_is_disabled() {
        let endpoint = "play.example:30120";
        let mut rows = vec![];
        merge_discovery(&mut rows, vec![listing(endpoint)], vec![]);
        crate::hub::mark_ping_offline(&mut rows, endpoint);
        assert_eq!(rows[0].players, Some((2, 64)));
        assert_eq!(rows[0].ping_ms, None);
        assert_ne!(rows[0].online, Some(true));
    }

    #[test]
    fn hub_catalog_second_click_only_joins_the_same_endpoint() {
        let mut rows = vec![];
        merge_discovery(&mut rows, vec![listing("b.example")], vec![]);
        let selected = rows[0].endpoint.clone();
        assert!(confirms_selection(&rows, 0, Some(&selected)));
        let mut first = listing("a.example");
        first.name = "AAA".into();
        merge_discovery(&mut rows, vec![first, listing("b.example")], vec![]);
        assert!(!confirms_selection(&rows, 0, Some(&selected)));
        assert!(!confirms_selection(&rows, 5, Some(&selected)));
        assert!(!confirms_selection(&rows, 1, None));
    }

    #[test]
    fn hub_catalog_preserves_saved_metadata_and_accepts_both_sources() {
        let endpoint = "127.0.0.1:30120";
        let saved = HubServerEntry {
            name: "Local name".to_owned(),
            endpoint: endpoint.to_owned(),
            favorite: true,
            last_connected_unix: 99,
            ..Default::default()
        };
        let lan = LanDiscoveryEntry {
            addr: endpoint.parse().unwrap(),
            profile: ServerProfile::High,
            players: 7,
            max_players: 64,
            name: "Live name".into(),
            rtt_ms: 13,
        };
        let mut rows = vec![saved];
        merge_discovery(
            &mut rows,
            vec![listing("127.0.0.1"), listing(endpoint)],
            vec![lan],
        );
        assert_eq!(rows.len(), 1);
        assert!(rows[0].favorite);
        assert_eq!(rows[0].last_connected_unix, 99);
        assert_eq!(rows[0].players, Some((7, 64)));
        assert_eq!(rows[0].ping_ms, Some(13));
        assert_eq!(rows[0].name, "Local name");
        for tab in [
            HubTab::Internet,
            HubTab::Lan,
            HubTab::Favorites,
            HubTab::Recents,
        ] {
            assert_eq!(filter_hub_servers(&rows, "Roleplay", tab).len(), 1);
            assert_eq!(filter_hub_servers(&rows, "whitelisted", tab).len(), 1);
        }
        merge_discovery(&mut rows, vec![], vec![]);
        assert!(filter_hub_servers(&rows, "", HubTab::Internet).is_empty());
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].ping_ms, None);
        assert_eq!(rows[0].players, None);
    }

    #[test]
    fn hub_catalog_rejects_bad_rows_and_withdraws_stale_listings() {
        let mut rows = Vec::new();
        let mut invalid_count = listing("other.local:3501");
        invalid_count.players = 66;
        let mut mode = listing("Play.Example:30120");
        mode.tags = vec!["gamemode:Free Build".into()];
        merge_discovery(
            &mut rows,
            vec![
                mode,
                listing("bad/name"),
                invalid_count,
                listing("play.example"),
            ],
            vec![],
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].endpoint, "play.example:30120");
        assert_eq!(rows[0].gamemode, "Free Build");
        assert_eq!(rows[0].online, None);
        assert_eq!(rows[0].ping_ms, None);
        merge_discovery(&mut rows, vec![], vec![]);
        assert!(rows.is_empty());
    }
}
