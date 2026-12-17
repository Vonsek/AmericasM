//! Errors that say how to fix them.
//!
//! Every problem a server owner can run into while starting the server, loading the config or
//! starting resources has a code (`AM-101` ...), a one-sentence title in plain words and what to
//! do. The console, the control panel and `americasm-cli doctor` show the same text, and
//! `docs/ERRORS.md` is generated from [`CATALOG`] (a test fails when they drift apart).
//!
//! Script runtime errors (Lua/JS stack traces) are not here: those get their own hints from the
//! scripting runtime. This catalog covers the server, its config and the resource lifecycle.
//!
//! Existing messages are not rewritten: [`classify`] recognises them and adds the code, so the
//! detailed message (file, line, port) stays exactly as it was.

/// One known problem.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FriendlyError {
    /// `AM-101` ...
    pub code: &'static str,
    /// One sentence in plain words.
    pub title: &'static str,
    /// What to do, in plain words.
    pub fix: &'static str,
}

/// Where the guide lives (the anchor is the lower-case code).
pub const ERRORS_DOC_URL: &str = "https://github.com/Vonsek/AmericasM/blob/main/docs/ERRORS.md";

macro_rules! fe {
    ($code:literal, $title:literal, $fix:literal) => {
        FriendlyError {
            code: $code,
            title: $title,
            fix: $fix,
        }
    };
}

/// All known problems. 1xx = starting the server, 2xx = resources, 3xx = server list, 4xx = platform features.
pub const CATALOG: &[FriendlyError] = &[
    fe!(
        "AM-101",
        "Another program already uses the server's port.",
        "Close the other program (often a second copy of the server that is still running), or give this server another port in the config, for example 0.0.0.0:30130."
    ),
    fe!(
        "AM-102",
        "The server isn't allowed to use the address in its config.",
        "Use 0.0.0.0 with a port above 1024 (for example 0.0.0.0:30120) as the server address, or use an address that belongs to this computer."
    ),
    fe!(
        "AM-103",
        "The config file named on the command line doesn't exist.",
        "Check the path after --config, or start the server without --config: it then makes a server.cfg with good defaults."
    ),
    fe!(
        "AM-104",
        "The config file has a mistake.",
        "Open the file named in the message, go to the line it gives and fix that line. A missing quote or an unknown setting name is the usual cause."
    ),
    fe!(
        "AM-105",
        "The database address in the config isn't valid.",
        "Write it as mysql://user:password@host/name or postgres://user:password@host/name, or remove database_url to use the built-in database."
    ),
    fe!(
        "AM-106",
        "The server can't reach its database.",
        "Start the database server, check the address, user and password in database_url, or remove database_url to use the built-in database."
    ),
    fe!(
        "AM-107",
        "The server can't open its own database file.",
        "Make sure the server folder isn't read-only and that no other copy of the server is running from the same folder."
    ),
    fe!(
        "AM-108",
        "The resources folder is missing.",
        "Put the resources folder from the download next to americasm-server, or point resources_dir in the config to where it is."
    ),
    fe!(
        "AM-109",
        "The server can't write files in its folder.",
        "Move the server to a folder you own (for example Documents) or give your user write access to it. Program Files is read-only."
    ),
    fe!(
        "AM-201",
        "A resource in the start list isn't in the resources folder.",
        "Copy that resource's folder into resources, or switch it off in the control panel (Resources) or remove its line from the config."
    ),
    fe!(
        "AM-202",
        "A resource needs another resource that isn't installed.",
        "Install the resource it names as missing (from the Scripts page or its GitHub page), or switch off the resource that needs it."
    ),
    fe!(
        "AM-203",
        "A resource needs a newer or older version of another resource.",
        "Update the resource it depends on to the version it asks for, or use a version of this resource that fits the one you have."
    ),
    fe!(
        "AM-204",
        "Two or more resources need each other, so none of them can start first.",
        "Remove one of the dependencies from the resources named in the message. Usually one of them was edited by hand."
    ),
    fe!(
        "AM-205",
        "A resource's manifest (resource.toml or fxmanifest.lua) has a mistake.",
        "Open the manifest of the resource named in the message and fix the line it points to, or reinstall the resource."
    ),
    fe!(
        "AM-206",
        "A resource's TypeScript didn't compile.",
        "Fix the TypeScript error the message shows (file and line), or reinstall the resource."
    ),
    fe!(
        "AM-207",
        "A resource hit a script error while starting.",
        "Read the error line under it: it names the file and line. Update or reinstall the resource, or switch it off and ask its author."
    ),
    fe!(
        "AM-208",
        "This server only runs signed resources, and this one isn't signed by a trusted key.",
        "Install the signed version of the resource, add its author's key to resource_signing_pubkeys, or turn off require_signed_resources."
    ),
    fe!(
        "AM-209",
        "A resource took too long and was stopped so the server keeps running smoothly.",
        "Restart the resource from the control panel. If it happens again, update it or tell its author: it does too much work at once."
    ),
    fe!(
        "AM-210",
        "A resource asked the database for a table that doesn't exist yet.",
        "Usually the resource that creates the table (often a core resource) didn't start. Fix the first error in the log, then restart the server."
    ),
    fe!(
        "AM-301",
        "The server list refused this server.",
        "Read the reason in the message. Common causes: the name or description has words the list doesn't allow, or the server's ports can't be reached from the internet."
    ),
    fe!(
        "AM-302",
        "The server can't reach the server list.",
        "Check this computer's internet connection and firewall. Players can still join with the address; the server keeps trying."
    ),
    fe!(
        "AM-401",
        "This player is banned from all AmericasM servers.",
        "The player sees the reason and an appeal link. A server owner can switch the check off for a private server in the config. Only the AmericasM team adds or removes these bans."
    ),
    fe!(
        "AM-402",
        "This server blocks client mods and the player runs one.",
        "The message names the file. The player removes it and joins again. A server owner can lower or switch off pure mode ([pure] level) in the config."
    ),
    fe!(
        "AM-403",
        "A screenshot request was refused.",
        "Screenshots need the server's screenshot switch on, permission for the caller, an upload address on the server's allow list, and at least five seconds between requests for the same player."
    ),
    fe!(
        "AM-410",
        "This server has no licence for a protected resource.",
        "Buy or request the licence from the resource's creator and give them this server's id. The creator grants it, then restart the resource."
    ),
    fe!(
        "AM-411",
        "A protected resource file is damaged or its key no longer fits.",
        "Download the newest copy from the creator. If the creator replaced the key (to withdraw a leaked build), only the newest file works."
    ),
];

/// Looks up a code (`AM-101` or `am-101`).
pub fn lookup(code: &str) -> Option<&'static FriendlyError> {
    CATALOG.iter().find(|e| e.code.eq_ignore_ascii_case(code))
}

/// Link to the guide entry for `code`.
pub fn doc_url(code: &str) -> String {
    format!("{ERRORS_DOC_URL}#{}", code.to_ascii_lowercase())
}

/// Finds the code for an existing error or log message, if it is a known problem.
pub fn classify(message: &str) -> Option<&'static FriendlyError> {
    let m = message.to_ascii_lowercase();
    let has = |s: &str| m.contains(s);
    let code = if has("already in use") {
        "AM-101"
    } else if has("cannot bind") {
        "AM-102"
    } else if has("config file '") && has("was not found") {
        "AM-103"
    } else if has("config error in") || has("invalid server.toml") {
        "AM-104"
    } else if has("database_url is not valid") || has("invalid database_url") {
        "AM-105"
    } else if has("cannot reach the configured database") || has("cannot resolve") {
        "AM-106"
    } else if has("could not open the local database") || has("sqlite parent directory") {
        "AM-107"
    } else if has("resources folder") && has("was not found") {
        "AM-108"
    } else if has("could not create admin_token") || has("read-only file system") {
        "AM-109"
    } else if has(".sig.json") || has("require_signed_resources") {
        "AM-208"
    } else if (has("listed in") && has("not found in"))
        || (has("missing resource '") && !has("depends on"))
    {
        "AM-201"
    } else if has("depends on missing resource") {
        "AM-202"
    } else if has("but found version") {
        "AM-203"
    } else if has("dependency cycle") {
        "AM-204"
    } else if has("invalid resource.toml manifest")
        || has("skipped invalid resource manifest")
        || has("failed to load (")
        || has("validation error")
    {
        "AM-205"
    } else if has("did not compile") {
        "AM-206"
    } else if has("quarantined runaway") || has("watchdog aborted") {
        "AM-209"
    } else if has("no such table") || (has("doesn't exist") && has("table")) {
        "AM-210"
    } else if has("failed to auto-ensure") || has("failed to start '") {
        "AM-207"
    } else if has("masterlist rejected") {
        "AM-301"
    } else if has("masterlist heartbeat failed") || has("masterlist heartbeats disabled") {
        "AM-302"
    } else {
        return None;
    };
    lookup(code)
}

/// The resource a log or error message is about, if it names one (`resource=x` or `'x'`).
pub fn resource_in(message: &str) -> Option<String> {
    if let Some(i) = message.find("resource=") {
        let rest = &message[i + "resource=".len()..];
        let name: String = rest
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
            .collect();
        if !name.is_empty() {
            return Some(name);
        }
    }
    let start = message.find("resource '")? + "resource '".len();
    let end = message[start..].find('\'')? + start;
    Some(message[start..end].to_owned()).filter(|s| !s.is_empty())
}

/// Adds the code, title and guide link to a startup error. Unknown messages come back as they
/// were.
pub fn decorate(message: &str) -> String {
    let Some(e) = classify(message) else {
        return message.to_owned();
    };
    // Messages that already carry their own precise "Fix:" line keep it; the general advice
    // is only added where there is none.
    let fix = if message.contains("Fix:") {
        String::new()
    } else {
        format!("\n  How to fix: {}", e.fix)
    };
    format!(
        "[{}] {}\n{}{fix}\n  Guide: {}",
        e.code,
        e.title,
        message.trim_end(),
        doc_url(e.code)
    )
}

/// `docs/ERRORS.md`, generated from [`CATALOG`].
pub fn render_errors_md() -> String {
    let mut out = String::from(
        "# Server errors and how to fix them\n\n\
         <!-- Generated from apps/americasm-server/src/friendly_errors.rs. Edit the catalog there; \
         a test checks this file matches. -->\n\n\
         When something goes wrong the server shows a code such as `AM-101` in its window, in the \
         control panel and in `americasm-cli doctor`. Find the code below.\n\n\
         - 1xx: starting the server\n- 2xx: resources (scripts)\n- 3xx: the server list\n- 4xx: platform features (bans, pure mode, screenshots, protected resources)\n\n\
         Script errors inside a resource (a Lua or JavaScript error with a file and line) are \
         explained right under the error in the log.\n",
    );
    for e in CATALOG {
        out.push_str(&format!(
            "\n## {}\n\n**{}**\n\nHow to fix: {}\n",
            e.code, e.title, e.fix
        ));
    }
    out
}

/// `GET /v1/problems`: the known problems among recent warnings and errors, newest first, one
/// per code and resource.
/// `entries` are `(level, message, unix_secs)`, oldest first.
pub fn problems_json(entries: &[(&str, &str, u64)]) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    problems_json_at(entries, now)
}

/// [`problems_json`] at a given time: problems older than 30 minutes are left out, so a banner
/// goes away once the problem stops happening.
pub fn problems_json_at(entries: &[(&str, &str, u64)], now_unix: u64) -> String {
    const MAX_AGE_SECS: u64 = 30 * 60;
    let mut seen = std::collections::HashSet::new();
    let mut items = Vec::new();
    for &(level, message, unix_secs) in entries.iter().rev() {
        if now_unix.saturating_sub(unix_secs) > MAX_AGE_SECS {
            continue;
        }
        if !matches!(level, "WARN" | "ERROR") {
            continue;
        }
        let Some(e) = classify(message) else {
            continue;
        };
        let resource = resource_in(message);
        if !seen.insert((e.code, resource.clone())) {
            continue;
        }
        items.push(format!(
            r#"{{"code":"{}","title":"{}","fix":"{}","url":"{}","resource":{},"detail":"{}","unix_secs":{}}}"#,
            e.code,
            json_escape(e.title),
            json_escape(e.fix),
            doc_url(e.code),
            resource.map_or_else(|| "null".to_owned(), |r| format!("\"{}\"", json_escape(&r))),
            json_escape(message),
            unix_secs
        ));
        if items.len() >= 20 {
            break;
        }
    }
    format!(r#"{{"problems":[{}]}}"#, items.join(","))
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            c if (c as u32) < 0x20 => {}
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_are_unique_and_well_formed() {
        let mut seen = std::collections::HashSet::new();
        for e in CATALOG {
            assert!(seen.insert(e.code), "duplicate {}", e.code);
            assert!(e.code.starts_with("AM-") && e.code.len() == 6, "{}", e.code);
            assert!(e.title.ends_with('.') && e.fix.ends_with('.'), "{}", e.code);
            for word in ["OneSync", "LMP", "AEAD", "UDP"] {
                assert!(!e.title.contains(word), "{} title uses {word}", e.code);
            }
        }
    }

    #[test]
    fn errors_md_matches_the_catalog() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/ERRORS.md");
        let on_disk = std::fs::read_to_string(path).unwrap_or_default();
        assert_eq!(
            on_disk.replace("\r\n", "\n"),
            render_errors_md(),
            "docs/ERRORS.md is out of date: run `cargo test -p americasm-server --lib friendly_errors -- --ignored regenerate`"
        );
        for e in CATALOG {
            assert!(
                on_disk.contains(&format!("## {}", e.code)),
                "{} has no entry",
                e.code
            );
        }
    }

    #[test]
    #[ignore = "writes docs/ERRORS.md"]
    fn regenerate() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/ERRORS.md");
        std::fs::write(path, render_errors_md()).unwrap();
    }

    /// The 20 most common failures, as the server and its log really word them.
    #[test]
    fn common_failures_get_their_code() {
        let cases = [
            (
                "Startup error: UDP port 30120 (0.0.0.0:30120) is already in use by another program.",
                "AM-101",
            ),
            (
                "Startup error: TCP port 40120 (127.0.0.1:40120) is already in use by another program.",
                "AM-101",
            ),
            (
                "Startup error: cannot bind UDP address '10.9.9.9:30120' (port 30120): Cannot assign requested address.",
                "AM-102",
            ),
            (
                "Startup error: config file 'my.cfg' was not found.\n  Fix: Check the --config path",
                "AM-103",
            ),
            (
                "Config error in server.toml (line 4, column 7): expected `=`.",
                "AM-104",
            ),
            (
                "Startup error: database_url is not valid (unknown scheme).",
                "AM-105",
            ),
            (
                "Startup error: cannot reach the configured database (mysql://u:***@db/x).",
                "AM-106",
            ),
            (
                "Startup error: could not open the local database 'americasm.db' (locked).",
                "AM-107",
            ),
            (
                "Startup error: resources folder 'resources' was not found.",
                "AM-108",
            ),
            (
                "could not create admin_token.txt; disabling built-in localhost Web Admin Panel (err=Permission denied)",
                "AM-109",
            ),
            (
                "Startup error: resource 'asx-bank' listed in server.cfg was not found in 'resources'.",
                "AM-201",
            ),
            (
                "failed to auto-ensure configured resource (resource=asx-jobs, err=resource error: resource 'asx-jobs' depends on missing resource 'asx-core')",
                "AM-202",
            ),
            (
                "resource error: resource 'race' requires 'americasm-lib >=5.0', but found version '4.0.0'",
                "AM-203",
            ),
            (
                "resource error: dependency cycle detected: a -> b -> a",
                "AM-204",
            ),
            (
                "skipped invalid resource manifest (resource_dir=broken, err=invalid resource.toml manifest: missing name)",
                "AM-205",
            ),
            (
                "resource error: resource 'ts-demo' did not compile: main.ts:3: expected ';'",
                "AM-206",
            ),
            (
                "failed to auto-ensure configured resource (resource=shop, err=script runtime error in 'shop': attempt to index a nil value)",
                "AM-207",
            ),
            (
                "script runtime error in 'pack': failed Ed25519 bundle tree .sig.json verification: bad signature",
                "AM-208",
            ),
            (
                "quarantined runaway Lua resource after watchdog abort and disposed all handles (resource=asx-core)",
                "AM-209",
            ),
            (
                "[asx-vehicles] database error: runtime error: MySQL: SQL execute error: no such table: res_mysql__asx_vehicles",
                "AM-210",
            ),
            (
                "masterlist heartbeat failed (url=https://americasm.tech, err=masterlist rejected the heartbeat with HTTP 403: banned word)",
                "AM-301",
            ),
            (
                "masterlist heartbeat failed (url=https://americasm.tech, err=connection refused)",
                "AM-302",
            ),
        ];
        for (msg, code) in cases {
            assert_eq!(classify(msg).map(|e| e.code), Some(code), "{msg}");
        }
        assert!(classify("player joined").is_none());
        // `americasm-cli doctor` wording.
        for (msg, code) in [
            ("UDP port 30120 (0.0.0.0:30120) is already in use", "AM-101"),
            ("invalid server.toml (expected `=`)", "AM-104"),
            ("invalid database_url (bad scheme)", "AM-105"),
            ("cannot resolve MySQL host 'db' (no such host)", "AM-106"),
            (
                "SQLite parent directory for 'x/americasm.db' does not exist",
                "AM-107",
            ),
            (
                "listed in server.toml but not found in 'resources'",
                "AM-201",
            ),
            (
                "dependency problem (resource 'a' depends on missing resource 'b')",
                "AM-202",
            ),
            ("validation error: missing name", "AM-205"),
        ] {
            assert_eq!(classify(msg).map(|e| e.code), Some(code), "{msg}");
        }
    }

    #[test]
    fn resource_names_are_found() {
        assert_eq!(
            resource_in("x (resource=asx-core, err=y)").as_deref(),
            Some("asx-core")
        );
        assert_eq!(resource_in("script runtime error in 'shop': boom"), None);
        assert_eq!(
            resource_in("resource 'race' requires").as_deref(),
            Some("race")
        );
    }

    #[test]
    fn problems_list_dedupes_and_skips_info() {
        let e = |t: u64, level: &'static str, msg: &'static str| (level, msg, t);
        let q = "quarantined runaway Lua resource after watchdog abort (resource=asx-core)";
        let json = problems_json_at(
            &[
                e(1, "ERROR", q),
                e(2, "ERROR", q),
                e(3, "INFO", "masterlist heartbeat failed"),
                e(4, "WARN", "no such table: \"x\""),
            ],
            10,
        );
        assert_eq!(json.matches("AM-209").count(), 1, "listed once: {json}");
        assert!(json.contains(r#""resource":"asx-core""#));
        assert!(!json.contains("AM-302"));
        assert!(json.find("AM-210") < json.find("AM-209"), "newest first");
        assert!(json.contains(r#"no such table: \"x\""#));
        let old = problems_json_at(&[e(1, "ERROR", q)], 1 + 31 * 60);
        assert_eq!(old, r#"{"problems":[]}"#, "old problems drop off");
    }

    #[test]
    fn decorate_adds_code_and_link() {
        let text = decorate("Startup error: resources folder 'resources' was not found.");
        assert!(text.starts_with("[AM-108] The resources folder is missing."));
        assert!(text.contains("How to fix: "));
        assert!(text.ends_with("ERRORS.md#am-108"));
        assert_eq!(decorate("something else"), "something else");
        let own = decorate("Startup error: resources folder 'r' was not found.\n  Fix: Copy it.");
        assert!(own.contains("Fix: Copy it.") && !own.contains("How to fix"));
    }
}
