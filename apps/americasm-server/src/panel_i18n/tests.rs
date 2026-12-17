//! Checks for the panel's languages: every language has every sentence with the same {n} parts,
//! and every sentence the panel, `/setup` and the health card show is in the catalogue.

use std::collections::BTreeMap;

use super::{BUILTIN_PANEL_HTML, BUILTIN_PANEL_I18N_JS, BUILTIN_PANEL_JS, BUILTIN_SETUP_HTML};
use crate::health::{HealthInputs, Listing, Reach, lines};

const CATALOG: &str = include_str!("catalog.json");
const LANGS: [&str; 6] = ["sv", "pt-BR", "es", "de", "fr", "pl"];
/// Page text that stays as it is in every language (names, numbers, commands).
const NOT_TRANSLATED: [&str; 9] = [
    "AM",
    "25 Hz · 0 us",
    "0 ent · 0 cells",
    "vehicles",
    "status | players | resources | pcap start | backup...",
    "OneSync Infinity",
    "Anti-Cheat v2",
    "LMP3 / V2 Peers",
    "Sunny Bay Roleplay",
];

type Table = BTreeMap<String, String>;

/// A JSON string at `s[*i]` (which is `"`).
fn json_string(s: &[char], i: &mut usize) -> String {
    assert_eq!(s[*i], '"');
    *i += 1;
    let mut out = String::new();
    loop {
        let c = s[*i];
        *i += 1;
        match c {
            '"' => return out,
            '\\' => {
                let e = s[*i];
                *i += 1;
                match e {
                    'n' => out.push('\n'),
                    't' => out.push('\t'),
                    'u' => {
                        let hex: String = s[*i..*i + 4].iter().collect();
                        *i += 4;
                        out.push(char::from_u32(u32::from_str_radix(&hex, 16).unwrap()).unwrap());
                    }
                    other => out.push(other),
                }
            }
            c => out.push(c),
        }
    }
}

fn skip_ws(s: &[char], i: &mut usize) {
    while *i < s.len() && (s[*i].is_whitespace() || s[*i] == ',' || s[*i] == ':') {
        *i += 1;
    }
}

/// `{ "lang": { "English": "translation" } }`: only strings, two levels.
fn parse_catalog() -> BTreeMap<String, Table> {
    let s: Vec<char> = CATALOG.chars().collect();
    let mut i = 0;
    skip_ws(&s, &mut i);
    assert_eq!(s[i], '{');
    i += 1;
    let mut out = BTreeMap::new();
    loop {
        skip_ws(&s, &mut i);
        if s[i] == '}' {
            break;
        }
        let lang = json_string(&s, &mut i);
        skip_ws(&s, &mut i);
        assert_eq!(s[i], '{', "language {lang}");
        i += 1;
        let mut table = Table::new();
        loop {
            skip_ws(&s, &mut i);
            if s[i] == '}' {
                i += 1;
                break;
            }
            let k = json_string(&s, &mut i);
            skip_ws(&s, &mut i);
            let v = json_string(&s, &mut i);
            assert!(table.insert(k.clone(), v).is_none(), "{lang}: {k} twice");
        }
        out.insert(lang, table);
    }
    out
}

fn holes(s: &str) -> Vec<String> {
    let mut v: Vec<String> = s
        .match_indices('{')
        .filter_map(|(at, _)| {
            let rest = &s[at + 1..];
            let end = rest.find('}')?;
            rest[..end]
                .chars()
                .all(|c| c.is_ascii_digit())
                .then(|| rest[..end].to_owned())
        })
        .filter(|n| !n.is_empty())
        .collect();
    v.sort();
    v
}

/// Whether `text` is `key` with each {n} standing for some text (as the panel's tx() does).
fn matches_template(key: &str, text: &str) -> bool {
    fn go(parts: &[&str], text: &str, first: bool) -> bool {
        let Some((head, rest)) = parts.split_first() else {
            return text.is_empty();
        };
        if first {
            return text.strip_prefix(head).is_some_and(|t| go(rest, t, false));
        }
        if rest.is_empty() {
            return text.len() > head.len() && text.ends_with(head);
        }
        // At least one character for the hole, then this fixed part.
        (1..=text.len()).any(|n| {
            text.is_char_boundary(n)
                && text[n..]
                    .strip_prefix(head)
                    .is_some_and(|t| go(rest, t, false))
        })
    }
    let mut parts: Vec<&str> = Vec::new();
    let mut rest = key;
    while let Some(at) = rest.find('{') {
        let Some(end) = rest[at..].find('}') else {
            break;
        };
        parts.push(&rest[..at]);
        rest = &rest[at + end + 1..];
    }
    parts.push(rest);
    parts.len() > 1 && go(&parts, text, true)
}

fn decode(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
}

/// The sentences of a page as the panel's walker sees them.
fn page_sentences(html: &str) -> Vec<String> {
    let mut out = Vec::new();
    let title = html
        .split("<title>")
        .nth(1)
        .unwrap()
        .split("</title>")
        .next()
        .unwrap();
    out.push(decode(title));
    let body = &html[html.find("<body").unwrap()..];
    let mut i = 0;
    let mut skip: Option<String> = None;
    let mut sentence: Option<(String, String, usize)> = None;
    while i < body.len() {
        if body[i..].starts_with('<') {
            let end = i + body[i..].find('>').unwrap();
            let tag = &body[i + 1..end];
            let name: String = tag
                .trim_start_matches('/')
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric())
                .collect();
            let closing = tag.starts_with('/');
            if let Some(stop) = &skip {
                if closing && &name == stop {
                    skip = None;
                }
            } else if let Some((outer, text, kids)) = &mut sentence {
                if closing && name == *outer {
                    out.push(text.split_whitespace().collect::<Vec<_>>().join(" "));
                    sentence = None;
                } else if !closing {
                    text.push_str(&format!("{{{kids}}}"));
                    *kids += 1;
                    let inner_end = body[end..].find(&format!("</{name}>")).unwrap() + end;
                    let inner = decode(body[end + 1..inner_end].trim());
                    if name != "code" {
                        out.push(inner);
                    }
                    i = inner_end + name.len() + 3;
                    continue;
                }
            } else if !closing {
                for attr in ["placeholder", "title", "aria-label"] {
                    let pat = format!(" {attr}=\"");
                    if let Some(at) = tag.find(&pat) {
                        let v = &tag[at + pat.len()..];
                        out.push(decode(&v[..v.find('"').unwrap()]));
                    }
                }
                if ["script", "style", "code", "textarea"].contains(&name.as_str()) {
                    skip = Some(name.clone());
                } else if tag.contains(" data-i18n") {
                    sentence = Some((name.clone(), String::new(), 0));
                }
            }
            i = end + 1;
            continue;
        }
        let next = body[i..].find('<').map_or(body.len(), |n| i + n);
        let text = decode(&body[i..next]);
        if let Some((_, s, _)) = &mut sentence {
            s.push_str(&text);
        } else if skip.is_none() {
            out.push(text.trim().to_owned());
        }
        i = next;
    }
    out.into_iter()
        .filter(|s| s.chars().any(|c| c.is_ascii_alphabetic()))
        .collect()
}

/// Every `L("...")` and `N_("...")` in the panel code.
fn code_sentences(js: &str) -> Vec<String> {
    let mut out = Vec::new();
    for marker in ["L(\"", "N_(\""] {
        for (at, _) in js.match_indices(marker) {
            let before = js[..at].chars().last().unwrap_or(' ');
            if before.is_ascii_alphanumeric() || before == '_' {
                continue;
            }
            let rest = &js[at + marker.len()..];
            out.push(rest[..rest.find('"').unwrap()].to_owned());
        }
    }
    out
}

#[test]
fn every_language_has_every_sentence_with_the_same_parts() {
    let cat = parse_catalog();
    let names: Vec<&String> = cat.keys().collect();
    assert_eq!(names.len(), LANGS.len(), "languages: {names:?}");
    let first = &cat[LANGS[0]];
    assert!(first.len() > 300);
    for lang in LANGS {
        let table = cat.get(lang).unwrap_or_else(|| panic!("no {lang}"));
        assert_eq!(
            table.keys().collect::<Vec<_>>(),
            first.keys().collect::<Vec<_>>(),
            "{lang} has other sentences than {}",
            LANGS[0]
        );
        for (en, tr) in table {
            assert!(!tr.trim().is_empty(), "{lang}: empty for {en}");
            assert_eq!(
                holes(en),
                holes(tr),
                "{lang}: {{n}} parts differ for {en:?} -> {tr:?}"
            );
            assert!(!tr.contains('<'), "{lang}: markup in {tr:?}");
        }
    }
}

#[test]
fn every_sentence_on_the_pages_and_in_the_code_is_translated() {
    let cat = parse_catalog();
    let sv = &cat["sv"];
    let mut missing = Vec::new();
    for html in [BUILTIN_PANEL_HTML, BUILTIN_SETUP_HTML] {
        for s in page_sentences(html) {
            if !sv.contains_key(&s) && !NOT_TRANSLATED.contains(&s.as_str()) {
                missing.push(s);
            }
        }
    }
    for s in code_sentences(BUILTIN_PANEL_JS) {
        if !sv.contains_key(&s) {
            missing.push(s);
        }
    }
    assert!(
        missing.is_empty(),
        "not in panel_i18n/catalog.json: {missing:#?}"
    );
}

#[test]
fn every_health_line_is_translated() {
    let cat = parse_catalog();
    let sv = &cat["sv"];
    let known = |s: &str| sv.contains_key(s) || sv.keys().any(|k| matches_template(k, s));
    let base = HealthInputs {
        uptime_secs: 30,
        players: 2,
        max_players: 64,
        not_running: Vec::new(),
        running: 12,
        game_port: 30120,
        assets_port: Some(30122),
        listing: Listing::Private,
        reach: Reach::NotTested,
        database: true,
        newest_backup: None,
    };
    let mut cases = Vec::new();
    for up in [30, 600, 7_200, 500_000] {
        cases.push(HealthInputs {
            uptime_secs: up,
            ..base.clone()
        });
    }
    cases.push(HealthInputs {
        not_running: vec![("a".into(), true)],
        ..base.clone()
    });
    cases.push(HealthInputs {
        not_running: vec![("a".into(), true), ("b".into(), false)],
        ..base.clone()
    });
    for reach in [
        Reach::Testing,
        Reach::Failed("timeout".into()),
        Reach::Done {
            ip: "1.2.3.4".into(),
            game: true,
            assets: Some(false),
            secs_ago: 5,
        },
        Reach::Done {
            ip: "1.2.3.4".into(),
            game: true,
            assets: Some(true),
            secs_ago: 120,
        },
        Reach::Done {
            ip: "1.2.3.4".into(),
            game: false,
            assets: None,
            secs_ago: 9_000,
        },
    ] {
        cases.push(HealthInputs {
            reach,
            ..base.clone()
        });
    }
    for listing in [
        Listing::Waiting,
        Listing::Accepted { secs_ago: 30 },
        Listing::Accepted { secs_ago: 400_000 },
        Listing::Refused("rejected: bad key".into()),
        Listing::Refused("connect failed".into()),
    ] {
        cases.push(HealthInputs {
            listing,
            ..base.clone()
        });
    }
    cases.push(HealthInputs {
        database: false,
        ..base.clone()
    });
    cases.push(HealthInputs {
        newest_backup: Some(("a.db".into(), 60)),
        ..base.clone()
    });
    cases.push(HealthInputs {
        newest_backup: Some(("a.db".into(), 900_000)),
        ..base.clone()
    });
    let mut missing = Vec::new();
    for c in &cases {
        for l in lines(c) {
            for s in std::iter::once(l.title.clone()).chain(l.fix.clone()) {
                if !known(&s) {
                    missing.push(s);
                }
            }
        }
    }
    missing.dedup();
    assert!(
        missing.is_empty(),
        "health lines not in panel_i18n/catalog.json: {missing:#?}"
    );
}

#[test]
fn the_language_code_loads_before_the_panel_and_keeps_the_rules() {
    for html in [BUILTIN_PANEL_HTML, BUILTIN_SETUP_HTML] {
        let i18n = html
            .find("<script src=\"/i18n.js\"></script>")
            .expect("i18n.js");
        let panel = html
            .find("<script src=\"/panel.js\"></script>")
            .expect("panel.js");
        assert!(i18n < panel, "i18n.js must load first");
        assert!(html.contains("id=\"lang-pick\""), "language switch");
    }
    assert!(BUILTIN_PANEL_I18N_JS.starts_with("\"use strict\";"));
    for lang in [
        "\"sv\"",
        "\"pt-BR\"",
        "\"es\"",
        "\"de\"",
        "\"fr\"",
        "\"pl\"",
    ] {
        assert!(BUILTIN_PANEL_I18N_JS.contains(lang));
    }
    assert!(!BUILTIN_PANEL_I18N_JS.contains("innerHTML"));
    assert!(!BUILTIN_PANEL_I18N_JS.contains("eval("));
    assert!(
        !BUILTIN_PANEL_I18N_JS
            .to_ascii_lowercase()
            .contains("gradient(")
    );
    assert!(matches_template("{0} min ago", "5 min ago"));
    assert!(matches_template(
        "Last backup {0} ({1})",
        "Last backup 5 min ago (a.db)"
    ));
    assert!(!matches_template("{0} min", "5 min ago"));
}
