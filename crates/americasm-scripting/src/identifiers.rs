//! Player identifiers as server scripts see them (`GetPlayerIdentifiers`,
//! `GetNumPlayerIdentifiers`, `GetPlayerIdentifier`, `GetPlayerIdentifierByType`).
//!
//! Every identifier is `type:value`. A player's list starts with the `cta:` identity (from the
//! player's own Ed25519 key), then the identifiers the server checked during this session, always
//! in the same order: `steam:`, `discord:`, any other checked type, and `ip:` last. Every script
//! runtime builds the list here, so they all agree on order, count and index.

/// Where an identifier of this type sits in a player's list; lower comes first.
pub fn identifier_rank(id: &str) -> u8 {
    let kind = id.split_once(':').map_or("", |(kind, _)| kind);
    match kind.to_ascii_lowercase().as_str() {
        "cta" => 0,
        "steam" => 1,
        "discord" => 2,
        "ip" => 9,
        _ => 5,
    }
}

/// A player's identifier list: `cta` first, then `others` by [`identifier_rank`] (keeping
/// their given order within one type), each once, empty and type-less entries dropped.
pub fn identifier_list<'a>(
    cta: Option<&'a str>,
    others: impl IntoIterator<Item = &'a str>,
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    if let Some(cta) = cta.filter(|c| !c.is_empty()) {
        out.push(cta.to_owned());
    }
    let mut rest: Vec<&str> = others
        .into_iter()
        .filter(|id| id.split_once(':').is_some_and(|(k, v)| !k.is_empty() && !v.is_empty()))
        .collect();
    rest.sort_by_key(|id| identifier_rank(id));
    for id in rest {
        if !out.iter().any(|have| have == id) {
            out.push(id.to_owned());
        }
    }
    out
}

/// `GetPlayerIdentifierByType`: the first identifier whose type is `kind` (any case, with or
/// without a trailing `:`). `license` and `license2` name the player's `cta:` identity under
/// that type, for scripts that key players by licence.
pub fn identifier_by_type(ids: &[String], kind: &str) -> Option<String> {
    let kind = kind.trim().trim_end_matches(':').to_ascii_lowercase();
    if kind.is_empty() {
        return None;
    }
    let of = |t: &str| {
        ids.iter()
            .find(|id| {
                id.split_once(':')
                    .is_some_and(|(k, _)| k.eq_ignore_ascii_case(t))
            })
            .cloned()
    };
    of(&kind).or_else(|| {
        matches!(kind.as_str(), "license" | "license2").then(|| {
            of("cta").map(|c| {
                let rest = c.split_once(':').map_or(c.as_str(), |(_, v)| v);
                format!("{kind}:{rest}")
            })
        })?
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const CTA: &str = "cta:781102fde72001a654b472d8e19c6922";

    #[test]
    fn cta_comes_first_then_steam_discord_others_and_ip_last() {
        let ids = identifier_list(
            Some(CTA),
            [
                "ip:203.0.113.25",
                "discord:123456789012345678",
                "github:42",
                "steam:110000112345678",
            ],
        );
        assert_eq!(
            ids,
            [
                CTA,
                "steam:110000112345678",
                "discord:123456789012345678",
                "github:42",
                "ip:203.0.113.25",
            ]
        );
    }

    #[test]
    fn duplicates_empty_and_typeless_entries_are_dropped() {
        let ids = identifier_list(
            Some(CTA),
            ["steam:1", "steam:1", "", "nocolon", "steam:", CTA, "ip:::1"],
        );
        assert_eq!(ids, [CTA, "steam:1", "ip:::1"]);
    }

    #[test]
    fn only_cta_and_nothing() {
        assert_eq!(identifier_list(Some(CTA), []), [CTA]);
        assert!(identifier_list(None, []).is_empty());
        assert!(identifier_list(Some(""), []).is_empty());
    }

    #[test]
    fn by_type_matches_the_list_and_keeps_license() {
        let ids = identifier_list(
            Some(CTA),
            ["steam:110000112345678", "ip:203.0.113.25"],
        );
        for id in &ids {
            let kind = id.split_once(':').unwrap().0;
            assert_eq!(identifier_by_type(&ids, kind).as_ref(), Some(id));
            assert_eq!(identifier_by_type(&ids, &format!("{}:", kind.to_uppercase())).as_ref(), Some(id));
        }
        assert_eq!(identifier_by_type(&ids, "discord"), None);
        assert_eq!(identifier_by_type(&ids, ""), None);
        assert_eq!(
            identifier_by_type(&ids, "license").as_deref(),
            Some("license:781102fde72001a654b472d8e19c6922")
        );
        assert_eq!(
            identifier_by_type(&ids, "license2").as_deref(),
            Some("license2:781102fde72001a654b472d8e19c6922")
        );
        assert_eq!(identifier_by_type(&[], "license"), None);
    }
}
