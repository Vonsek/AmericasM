//! The control panel's Health card: one line per thing a server owner cares about, in plain
//! words, green, amber or red, each with what to do about it.
//!
//! Pure: the server gathers [`HealthInputs`] and this file turns them into lines and JSON.

use std::fmt::Write as _;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Ok,
    Warn,
    Bad,
    Unknown,
}

impl Level {
    fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Warn => "warn",
            Self::Bad => "bad",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Line {
    pub key: &'static str,
    pub level: Level,
    pub title: String,
    pub fix: Option<String>,
}

/// The server list as this server sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Listing {
    /// `visibility private`: not on the list on purpose.
    Private,
    /// Heartbeats on, none answered yet.
    Waiting,
    Accepted {
        secs_ago: u64,
    },
    Refused(String),
}

/// The last "can players reach me?" test.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reach {
    NotTested,
    Testing,
    Done {
        ip: String,
        game: bool,
        assets: Option<bool>,
        secs_ago: u64,
    },
    Failed(String),
}

#[derive(Clone, Debug)]
pub struct HealthInputs {
    pub uptime_secs: u64,
    pub players: u32,
    pub max_players: u32,
    /// Resources the config starts that aren't running, and whether each was found at all.
    pub not_running: Vec<(String, bool)>,
    pub running: usize,
    pub game_port: u16,
    pub assets_port: Option<u16>,
    pub listing: Listing,
    /// `visibility = "private"` with a join code: the list knows the server but never shows it.
    pub unlisted: bool,
    /// The short code from the server list (`AM-ABCD-EFGH`), once it answered.
    pub join_code: Option<String>,
    pub reach: Reach,
    pub database: bool,
    /// Name and age (seconds) of the newest backup, if any.
    pub newest_backup: Option<(String, u64)>,
}

fn ago(secs: u64) -> String {
    match secs {
        0..=59 => "just now".to_owned(),
        60..=3599 => format!("{} min ago", secs / 60),
        3600..=172_799 => format!("{} h ago", secs / 3600),
        _ => format!("{} days ago", secs / 86_400),
    }
}

fn span(secs: u64) -> String {
    match secs {
        0..=59 => "less than a minute".to_owned(),
        60..=3599 => format!("{} min", secs / 60),
        3600..=172_799 => format!("{} h {} min", secs / 3600, secs % 3600 / 60),
        _ => format!("{} days", secs / 86_400),
    }
}

fn line(key: &'static str, level: Level, title: impl Into<String>, fix: Option<String>) -> Line {
    Line {
        key,
        level,
        title: title.into(),
        fix,
    }
}

pub fn lines(i: &HealthInputs) -> Vec<Line> {
    let mut out = Vec::new();
    out.push(line(
        "running",
        Level::Ok,
        format!(
            "Server running for {}, {} of {} players online",
            span(i.uptime_secs),
            i.players,
            i.max_players
        ),
        None,
    ));

    out.push(if i.not_running.is_empty() {
        line(
            "resources",
            Level::Ok,
            format!("All {} scripts started", i.running),
            None,
        )
    } else {
        let names: Vec<&str> = i.not_running.iter().map(|(n, _)| n.as_str()).collect();
        let missing: Vec<&str> = i
            .not_running
            .iter()
            .filter(|(_, found)| !found)
            .map(|(n, _)| n.as_str())
            .collect();
        let fix = if missing.is_empty() {
            "Open Resources and press Start, or read the red message above for the reason.".to_owned()
        } else {
            format!(
                "{} isn't in the resources folder. Put the folder there, or switch it off in Resources.",
                missing.join(", ")
            )
        };
        line(
            "resources",
            Level::Bad,
            format!("{} didn't start: {}", plural(names.len(), "script"), names.join(", ")),
            Some(fix),
        )
    });

    out.push(match &i.reach {
        Reach::NotTested => line(
            "reach",
            Level::Unknown,
            "Can players reach you from the internet? Not tested yet",
            Some("Press Test now. The server list tries to reach your game port.".to_owned()),
        ),
        Reach::Testing => line("reach", Level::Unknown, "Testing if players can reach you...", None),
        Reach::Done {
            ip,
            game,
            assets,
            secs_ago,
        } => {
            let when = ago(*secs_ago);
            match (game, assets) {
                (true, Some(false)) => line(
                    "reach",
                    Level::Warn,
                    format!("Players reach your game port, but not the downloads port ({ip}, tested {when})"),
                    Some(format!(
                        "Open TCP port {} too (router or firewall), or players can't download your scripts.",
                        i.assets_port.unwrap_or(30122)
                    )),
                ),
                (true, _) => line(
                    "reach",
                    Level::Ok,
                    format!("Players can reach you at {ip}:{} (tested {when})", i.game_port),
                    None,
                ),
                (false, _) => line(
                    "reach",
                    Level::Bad,
                    format!("Players can't reach {ip}:{} from the internet (tested {when})", i.game_port),
                    Some(format!(
                        "On a home PC: forward UDP {} and TCP {} on your router to this PC, and allow the server in Windows Firewall. Some providers share one address between homes (CGNAT); then use a VPS. On a VPS: open the ports in its firewall.",
                        i.game_port,
                        i.assets_port.unwrap_or(30122)
                    )),
                ),
            }
        }
        Reach::Failed(e) => line(
            "reach",
            Level::Unknown,
            "Couldn't test if players can reach you",
            Some(format!("The server list didn't answer ({e}). Try again in a minute.")),
        ),
    });

    out.push(match &i.listing {
        Listing::Private => line(
            "listing",
            Level::Ok,
            "Not on the public server list (private)",
            Some("Players join with your address. To be listed, choose Public in Setup.".to_owned()),
        ),
        Listing::Waiting => line(
            "listing",
            Level::Unknown,
            "Waiting for the server list to answer",
            None,
        ),
        Listing::Accepted { secs_ago } if *secs_ago <= 180 && i.unlisted => line(
            "listing",
            Level::Ok,
            "Not on the public server list (private)",
            Some("Friends join with your join code or your address. To be listed, choose Public in Setup.".to_owned()),
        ),
        Listing::Accepted { secs_ago } if *secs_ago <= 180 => line(
            "listing",
            Level::Ok,
            format!("On the public server list (last update {})", ago(*secs_ago)),
            None,
        ),
        Listing::Accepted { secs_ago } => line(
            "listing",
            Level::Warn,
            format!("The server list last answered {}", ago(*secs_ago)),
            Some("Check this machine's internet connection.".to_owned()),
        ),
        Listing::Refused(e) if e.contains("rejected") => line(
            "listing",
            Level::Bad,
            "The server list refused this server",
            Some(format!("It said: {e}. See AM-301 in ERRORS.md.")),
        ),
        Listing::Refused(e) => line(
            "listing",
            Level::Warn,
            "The server can't reach the server list",
            Some(format!(
                "Check this machine's internet connection and firewall ({e}). Players can still join with your address. See AM-302 in ERRORS.md."
            )),
        ),
    });

    if let Some(code) = &i.join_code {
        out.push(line(
            "join_code",
            Level::Ok,
            format!("Join code: {code}"),
            Some("Players type it in Direct Connect instead of your address.".to_owned()),
        ));
    }

    out.push(if i.database {
        line(
            "database",
            Level::Ok,
            "Saving player data in the database",
            None,
        )
    } else {
        line(
            "database",
            Level::Warn,
            "No database: characters, money and cars are lost at restart",
            Some("Add db_path \"americasm.db\" to the config file and restart.".to_owned()),
        )
    });

    out.push(match &i.newest_backup {
        Some((name, age)) if *age <= 7 * 86_400 => line(
            "backup",
            Level::Ok,
            format!("Last backup {} ({name})", ago(*age)),
            None,
        ),
        Some((_, age)) => line(
            "backup",
            Level::Warn,
            format!("Last backup {}", ago(*age)),
            Some("Make a fresh one: type backup in the console below.".to_owned()),
        ),
        None if i.database => line(
            "backup",
            Level::Warn,
            "No backup yet",
            Some("Type backup in the console below. Keep a copy somewhere else too.".to_owned()),
        ),
        None => line("backup", Level::Unknown, "No backup (no database)", None),
    });
    out
}

fn plural(n: usize, word: &str) -> String {
    if n == 1 {
        format!("1 {word}")
    } else {
        format!("{n} {word}s")
    }
}

fn json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '<' => out.push_str("\\u003c"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

pub fn to_json(lines: &[Line]) -> String {
    let worst = if lines.iter().any(|l| l.level == Level::Bad) {
        Level::Bad
    } else if lines.iter().any(|l| l.level == Level::Warn) {
        Level::Warn
    } else {
        Level::Ok
    };
    let items: Vec<String> = lines
        .iter()
        .map(|l| {
            format!(
                r#"{{"key":"{}","level":"{}","title":{},"fix":{}}}"#,
                l.key,
                l.level.as_str(),
                json_str(&l.title),
                l.fix.as_deref().map_or_else(|| "null".to_owned(), json_str)
            )
        })
        .collect();
    format!(
        r#"{{"overall":"{}","lines":[{}]}}"#,
        worst.as_str(),
        items.join(",")
    )
}

/// Reads the server list's `/v1/reach` answer: (public address, game reachable, downloads).
pub fn parse_reach_answer(body: &str) -> Option<(String, bool, Option<bool>)> {
    let field = |key: &str| -> Option<&str> {
        let i = body.find(&format!("\"{key}\":"))? + key.len() + 3;
        let rest = body[i..].trim_start();
        let end = rest.find([',', '}']).unwrap_or(rest.len());
        Some(rest[..end].trim())
    };
    let ip = field("ip")?.trim_matches('"');
    if ip.is_empty()
        || ip.len() > 64
        || !ip
            .chars()
            .all(|c| c.is_ascii_hexdigit() || c == '.' || c == ':')
    {
        return None;
    }
    let game = match field("game_reachable")? {
        "true" => true,
        "false" => false,
        _ => return None,
    };
    let assets = match field("assets_reachable") {
        Some("true") => Some(true),
        Some("false") => Some(false),
        _ => None,
    };
    Some((ip.to_owned(), game, assets))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> HealthInputs {
        HealthInputs {
            uptime_secs: 600,
            players: 2,
            max_players: 64,
            not_running: Vec::new(),
            running: 33,
            game_port: 30120,
            assets_port: Some(30122),
            listing: Listing::Accepted { secs_ago: 20 },
            unlisted: false,
            join_code: None,
            reach: Reach::NotTested,
            database: true,
            newest_backup: Some(("2026-12-17.sqlite".to_owned(), 3600)),
        }
    }

    fn find<'a>(l: &'a [Line], key: &str) -> &'a Line {
        l.iter().find(|x| x.key == key).unwrap()
    }

    #[test]
    fn a_healthy_server_is_green_except_the_untested_reach() {
        let l = lines(&base());
        assert_eq!(
            find(&l, "running").title,
            "Server running for 10 min, 2 of 64 players online"
        );
        assert_eq!(find(&l, "resources").title, "All 33 scripts started");
        assert_eq!(find(&l, "reach").level, Level::Unknown);
        assert_eq!(find(&l, "listing").level, Level::Ok);
        assert_eq!(find(&l, "backup").level, Level::Ok);
        assert!(to_json(&l).starts_with(r#"{"overall":"ok""#));
    }

    #[test]
    fn a_code_only_server_says_private_and_shows_its_code() {
        let mut i = base();
        i.unlisted = true;
        i.join_code = Some("AM-K7QP-3XWD".into());
        let l = lines(&i);
        assert!(
            find(&l, "listing")
                .title
                .contains("Not on the public server list")
        );
        assert_eq!(find(&l, "join_code").title, "Join code: AM-K7QP-3XWD");
        assert!(!lines(&base()).iter().any(|x| x.key == "join_code"));
    }

    #[test]
    fn problems_say_what_to_do() {
        let mut i = base();
        i.not_running = vec![("asx-core".into(), true), ("my-map".into(), false)];
        i.reach = Reach::Done {
            ip: "203.0.113.5".into(),
            game: false,
            assets: Some(false),
            secs_ago: 5,
        };
        i.database = false;
        i.newest_backup = None;
        let l = lines(&i);
        let r = find(&l, "resources");
        assert_eq!(r.level, Level::Bad);
        assert!(
            r.title.contains("2 scripts didn't start: asx-core, my-map"),
            "{}",
            r.title
        );
        assert!(
            r.fix
                .as_ref()
                .unwrap()
                .starts_with("my-map isn't in the resources folder")
        );
        let reach = find(&l, "reach");
        assert_eq!(reach.level, Level::Bad);
        assert!(reach.fix.as_ref().unwrap().contains("UDP 30120"));
        assert_eq!(find(&l, "database").level, Level::Warn);
        assert!(to_json(&l).starts_with(r#"{"overall":"bad""#));
    }

    #[test]
    fn downloads_port_closed_is_amber() {
        let mut i = base();
        i.reach = Reach::Done {
            ip: "203.0.113.5".into(),
            game: true,
            assets: Some(false),
            secs_ago: 5,
        };
        let r = find(&lines(&i), "reach").clone();
        assert_eq!(r.level, Level::Warn);
        assert!(r.fix.unwrap().contains("TCP port 30122"));
    }

    #[test]
    fn reach_answers_are_read_strictly() {
        assert_eq!(
            parse_reach_answer(
                r#"{"ok":true,"ip":"203.0.113.5","game_reachable":true,"rtt_ms":40,"assets_reachable":null}"#
            ),
            Some(("203.0.113.5".to_owned(), true, None))
        );
        assert_eq!(
            parse_reach_answer(
                r#"{"ip":"2001:db8::1","game_reachable":false,"assets_reachable":false}"#
            ),
            Some(("2001:db8::1".to_owned(), false, Some(false)))
        );
        assert_eq!(
            parse_reach_answer(r#"{"ip":"<b>","game_reachable":true}"#),
            None
        );
        assert_eq!(
            parse_reach_answer(r#"{"error":"reach_rate_limited"}"#),
            None
        );
    }

    #[test]
    fn json_is_escaped() {
        let l = vec![line("x", Level::Ok, "a \"b\" <c>", Some("d\\e".into()))];
        assert_eq!(
            to_json(&l),
            r#"{"overall":"ok","lines":[{"key":"x","level":"ok","title":"a \"b\" \u003cc>","fix":"d\\e"}]}"#
        );
    }
}
