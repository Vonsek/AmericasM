//! Who may join, by AmericasM build, host runtime, Series X/S mode and game build.
//!
//! Open by default: every fork, host, console mode and game build joins (Lucas, 2026-12-17).
//! A server owner can tighten it:
//!
//! ```toml
//! [compat]
//! min_client_release = "4.0.0"     # older clients are refused with the version they need
//! allowed_forks = ["americasm"]    # empty = every fork
//! allowed_hosts = []               # empty = every host runtime
//! blocked_hosts = ["somefork"]
//! console_policy = "any"           # "any" | "x" | "s": equal conditions for races
//! title_policy = "warn"            # "warn" | "require-known"
//! ```
//!
//! A client reports its build ([`BuildInfo`], every build since 2.0.1) and its environment
//! ([`ClientEnv`], since 4.0) right after it joins. The check waits for both, or for
//! [`DESCRIPTOR_GRACE`]: a client that sent nothing by then is treated as the oldest build.

use std::time::Duration;

use americasm_proto::{BuildInfo, ClientEnv, ConsoleMode};

/// How long the server waits for a joining client's descriptors before judging without them.
pub const DESCRIPTOR_GRACE: Duration = Duration::from_secs(10);

/// Most entries kept in each list.
const MAX_LIST: usize = 64;

/// Which console modes may join.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub enum ConsolePolicy {
    /// Series X and Series S (default).
    #[default]
    Any,
    /// Series X only.
    SeriesX,
    /// Series S only.
    SeriesS,
}

impl ConsolePolicy {
    /// Parses `any`, `x` / `series-x`, `s` / `series-s`.
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "any" | "" => Some(Self::Any),
            "x" | "series-x" | "seriesx" => Some(Self::SeriesX),
            "s" | "series-s" | "seriess" => Some(Self::SeriesS),
            _ => None,
        }
    }

    /// Name for the server list and logs.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Any => "any",
            Self::SeriesX => "x",
            Self::SeriesS => "s",
        }
    }
}

/// What to do with game builds the client couldn't name.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub enum TitlePolicy {
    /// Let them join; the log says which build (default).
    #[default]
    Warn,
    /// Refuse clients whose game build isn't in the known-builds table.
    RequireKnown,
}

impl TitlePolicy {
    /// Parses `warn` / `require-known`.
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "warn" | "" => Some(Self::Warn),
            "require-known" | "require_known" | "known" => Some(Self::RequireKnown),
            _ => None,
        }
    }

    /// The `title_policy` value as written in `server.toml`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Warn => "warn",
            Self::RequireKnown => "require-known",
        }
    }
}

/// The `[compat]` settings of a server.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CompatPolicy {
    /// Oldest AmericasM release that may join (`"4.0.0"`), `None` = any.
    pub min_client_release: Option<String>,
    /// Forks that may join (lowercase `FORK_ID`s), empty = any.
    pub allowed_forks: Vec<String>,
    /// Host runtimes that may join (lowercase), empty = any.
    pub allowed_hosts: Vec<String>,
    /// Host runtimes refused (lowercase).
    pub blocked_hosts: Vec<String>,
    /// Console modes that may join.
    pub console: ConsolePolicy,
    /// Unknown game builds.
    pub title: TitlePolicy,
}

/// Outcome of [`CompatPolicy::check`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Verdict {
    /// May play.
    Allow,
    /// Not enough known yet: wait for the descriptors (or the grace time).
    Wait,
    /// Refused, with the message the player sees.
    Refuse(String),
}

impl CompatPolicy {
    /// True when nothing is restricted (the default): no check needs to run.
    pub fn is_open(&self) -> bool {
        self.min_client_release.is_none()
            && self.allowed_forks.is_empty()
            && self.allowed_hosts.is_empty()
            && self.blocked_hosts.is_empty()
            && self.console == ConsolePolicy::Any
            && self.title == TitlePolicy::Warn
    }

    /// Applies one `[compat]` key. Returns `false` for an unknown key or a bad value.
    pub fn apply_key(&mut self, key: &str, value: &str) -> bool {
        let unq = value.trim().trim_matches('"').trim_matches('\'');
        match key.trim().to_ascii_lowercase().as_str() {
            "min_client_release" => {
                if unq.is_empty() || unq.eq_ignore_ascii_case("any") {
                    self.min_client_release = None;
                    true
                } else if parse_release(unq).is_some() {
                    self.min_client_release = Some(unq.to_owned());
                    true
                } else {
                    false
                }
            }
            "allowed_forks" => {
                self.allowed_forks = parse_list(value);
                true
            }
            "allowed_hosts" => {
                self.allowed_hosts = parse_list(value);
                true
            }
            "blocked_hosts" => {
                self.blocked_hosts = parse_list(value);
                true
            }
            "console_policy" => ConsolePolicy::parse(unq)
                .map(|p| self.console = p)
                .is_some(),
            "title_policy" => TitlePolicy::parse(unq).map(|p| self.title = p).is_some(),
            _ => false,
        }
    }

    /// Judges a client from what it reported. `grace_over` is true once [`DESCRIPTOR_GRACE`]
    /// has passed since it joined; until then a missing descriptor that a rule needs gives
    /// [`Verdict::Wait`].
    pub fn check(
        &self,
        build: Option<&BuildInfo>,
        env: Option<&ClientEnv>,
        grace_over: bool,
    ) -> Verdict {
        if self.is_open() {
            return Verdict::Allow;
        }
        let needs_build = self.min_client_release.is_some() || !self.allowed_forks.is_empty();
        let needs_env = !self.allowed_hosts.is_empty()
            || !self.blocked_hosts.is_empty()
            || self.console != ConsolePolicy::Any
            || self.title != TitlePolicy::Warn;
        if !grace_over && ((needs_build && build.is_none()) || (needs_env && env.is_none())) {
            return Verdict::Wait;
        }

        if let Some(min) = &self.min_client_release {
            let have = build.map(|b| b.release.as_str()).unwrap_or("");
            let older = match (parse_release(have), parse_release(min)) {
                (Some(h), Some(m)) => h < m,
                _ => true,
            };
            if older {
                let shown = if have.is_empty() {
                    "an older version"
                } else {
                    have
                };
                return Verdict::Refuse(format!(
                    "This server needs AmericasM {min} or newer (you have {shown}). \
                     Open the AmericasM launcher and update."
                ));
            }
        }
        if !self.allowed_forks.is_empty() {
            let fork = build
                .map(|b| b.fork.to_ascii_lowercase())
                .unwrap_or_default();
            if !self.allowed_forks.contains(&fork) {
                return Verdict::Refuse(format!(
                    "This server only takes {} builds of AmericasM (you run {}).",
                    self.allowed_forks.join(", "),
                    if fork.is_empty() {
                        "an unknown build"
                    } else {
                        &fork
                    }
                ));
            }
        }

        let host = env
            .map(|e| e.host.to_ascii_lowercase())
            .or_else(|| build.map(|b| b.host.to_ascii_lowercase()))
            .unwrap_or_default();
        if !host.is_empty() && self.blocked_hosts.contains(&host) {
            return Verdict::Refuse(format!(
                "This server doesn't take players on the {host} runtime. Try another host \
                 runtime (for example VODKA or larp)."
            ));
        }
        if !self.allowed_hosts.is_empty() && !self.allowed_hosts.contains(&host) {
            return Verdict::Refuse(format!(
                "This server only takes players on {} (you run {}).",
                self.allowed_hosts.join(", "),
                if host.is_empty() {
                    "an unknown runtime"
                } else {
                    &host
                }
            ));
        }

        let console = env.map_or(ConsoleMode::Unknown, |e| e.console);
        match (self.console, console) {
            (ConsolePolicy::Any, _)
            | (ConsolePolicy::SeriesX, ConsoleMode::SeriesX)
            | (ConsolePolicy::SeriesS, ConsoleMode::SeriesS) => {}
            (ConsolePolicy::SeriesX, _) => {
                return Verdict::Refuse(
                    "This server is Series X mode only. Turn Series S Mode off in the \
                     launcher's Settings and join again."
                        .to_owned(),
                );
            }
            (ConsolePolicy::SeriesS, _) => {
                return Verdict::Refuse(
                    "This server is Series S mode only. Turn Series S Mode on in the \
                     launcher's Settings and join again."
                        .to_owned(),
                );
            }
        }

        if self.title == TitlePolicy::RequireKnown
            && env.is_none_or(|e| e.title_name.trim().is_empty())
        {
            return Verdict::Refuse(
                "This server only takes known game builds, and your game files weren't \
                 recognised. Check Settings > Game & Install in the launcher."
                    .to_owned(),
            );
        }
        Verdict::Allow
    }

    /// What the masterlist heartbeat (v3 ext) tells launchers about this server.
    pub fn heartbeat_ext(&self) -> americasm_proto::HeartbeatExt {
        let local = americasm_proto::BuildInfo::local();
        americasm_proto::HeartbeatExt {
            release: Some(local.release),
            protocol_min: Some(local.protocol_min),
            protocol_max: Some(local.protocol_max),
            caps: Some(local.caps.bits()),
            min_client_release: self.min_client_release.clone(),
            console_policy: Some(self.console.as_str().to_owned()),
            host_policy: Some(
                if self.allowed_hosts.is_empty() && self.blocked_hosts.is_empty() {
                    "open"
                } else {
                    "restricted"
                }
                .to_owned(),
            ),
            title_policy: Some(self.title.as_str().to_owned()),
        }
    }

    /// One line for the server log at start, `None` when open.
    pub fn summary(&self) -> Option<String> {
        if self.is_open() {
            return None;
        }
        let mut parts = Vec::new();
        if let Some(m) = &self.min_client_release {
            parts.push(format!("min_client_release={m}"));
        }
        if !self.allowed_forks.is_empty() {
            parts.push(format!("allowed_forks={}", self.allowed_forks.join(",")));
        }
        if !self.allowed_hosts.is_empty() {
            parts.push(format!("allowed_hosts={}", self.allowed_hosts.join(",")));
        }
        if !self.blocked_hosts.is_empty() {
            parts.push(format!("blocked_hosts={}", self.blocked_hosts.join(",")));
        }
        if self.console != ConsolePolicy::Any {
            parts.push(format!("console_policy={}", self.console.as_str()));
        }
        if self.title != TitlePolicy::Warn {
            parts.push("title_policy=require-known".to_owned());
        }
        Some(parts.join(" "))
    }
}

impl CompatPolicy {
    /// Reads the `[compat]` table of a `server.toml` (single-line values). Unknown keys and bad
    /// values are skipped here; the config check reports them.
    pub fn from_toml_text(text: &str) -> Self {
        let mut policy = Self::default();
        let mut in_compat = false;
        for raw in text.lines() {
            let line = strip_toml_comment(raw).trim();
            if line.starts_with('[') && !line.starts_with("[[") {
                in_compat = line
                    .trim_matches(['[', ']'])
                    .trim()
                    .eq_ignore_ascii_case("compat");
                continue;
            }
            if !in_compat {
                continue;
            }
            if let Some((key, value)) = line.split_once('=') {
                policy.apply_key(key, value);
            }
        }
        policy
    }
}

fn strip_toml_comment(line: &str) -> &str {
    let mut quote = None;
    for (i, c) in line.char_indices() {
        match (quote, c) {
            (None, '"' | '\'') => quote = Some(c),
            (Some(q), c) if c == q => quote = None,
            (None, '#') => return &line[..i],
            _ => {}
        }
    }
    line
}

/// `"4.0.0"` / `"v3.5.1-exp.2"` → `(4, 0, 0)`; pre-release suffixes count as that release.
pub fn parse_release(s: &str) -> Option<(u32, u32, u32)> {
    let core = s.trim().trim_start_matches(['v', 'V']);
    let core = core.split(['-', '+']).next()?;
    let mut it = core.split('.');
    let major = it.next()?.parse().ok()?;
    let minor = it.next().map_or(Some(0), |p| p.parse().ok())?;
    let patch = it.next().map_or(Some(0), |p| p.parse().ok())?;
    Some((major, minor, patch))
}

fn parse_list(value: &str) -> Vec<String> {
    value
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .split(',')
        .map(|s| {
            s.trim()
                .trim_matches('"')
                .trim_matches('\'')
                .trim()
                .to_ascii_lowercase()
        })
        .filter(|s| !s.is_empty() && s.len() <= 48)
        .take(MAX_LIST)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use americasm_proto::ConsoleSource;

    fn build(release: &str) -> BuildInfo {
        BuildInfo {
            release: release.to_owned(),
            ..BuildInfo::local()
        }
    }

    fn env(host: &str, console: ConsoleMode, title: &str) -> ClientEnv {
        ClientEnv {
            host: host.to_owned(),
            console,
            console_source: ConsoleSource::HostArgs,
            title_name: title.to_owned(),
            ..ClientEnv::default()
        }
    }

    #[test]
    fn heartbeat_ext_carries_the_release_rule() {
        let mut p = CompatPolicy::default();
        let open = p.heartbeat_ext();
        assert_eq!(open.min_client_release, None);
        assert_eq!(open.host_policy.as_deref(), Some("open"));
        assert_eq!(open.release.as_deref(), Some(env!("CARGO_PKG_VERSION")));
        assert!(p.apply_key("min_client_release", "\"4.0.0\""));
        assert!(p.apply_key("blocked_hosts", "[\"xenia\"]"));
        assert!(p.apply_key("title_policy", "require-known"));
        let ext = p.heartbeat_ext();
        assert_eq!(ext.min_client_release.as_deref(), Some("4.0.0"));
        assert_eq!(ext.host_policy.as_deref(), Some("restricted"));
        assert_eq!(ext.title_policy.as_deref(), Some("require-known"));
        // What goes out reads back the same on the masterlist side.
        assert_eq!(americasm_proto::HeartbeatExt::parse_lenient(&ext.to_json()), Ok(ext));
    }

    #[test]
    fn default_is_open_and_allows_everything() {
        let p = CompatPolicy::default();
        assert!(p.is_open());
        assert_eq!(p.summary(), None);
        assert_eq!(p.check(None, None, false), Verdict::Allow);
        assert_eq!(p.check(None, None, true), Verdict::Allow);
    }

    #[test]
    fn min_release_waits_then_refuses_old_and_silent_clients() {
        let mut p = CompatPolicy::default();
        assert!(p.apply_key("min_client_release", "\"4.0.0\""));
        assert_eq!(p.check(None, None, false), Verdict::Wait);
        assert_eq!(p.check(Some(&build("4.0.0")), None, false), Verdict::Allow);
        assert_eq!(
            p.check(Some(&build("4.1.0-exp.1")), None, false),
            Verdict::Allow
        );
        match p.check(Some(&build("3.5.0")), None, false) {
            Verdict::Refuse(m) => assert!(m.contains("4.0.0") && m.contains("3.5.0"), "{m}"),
            v => panic!("{v:?}"),
        }
        assert!(matches!(p.check(None, None, true), Verdict::Refuse(m) if m.contains("older")));
        assert!(!p.apply_key("min_client_release", "\"soon\""));
    }

    #[test]
    fn hosts_forks_console_and_title() {
        let mut p = CompatPolicy::default();
        assert!(p.apply_key("blocked_hosts", "[\"BadFork\"]"));
        let b = build("4.0.0");
        assert!(matches!(
            p.check(
                Some(&b),
                Some(&env("badfork", ConsoleMode::SeriesX, "")),
                false
            ),
            Verdict::Refuse(_)
        ));
        assert_eq!(
            p.check(
                Some(&b),
                Some(&env("vodka", ConsoleMode::SeriesX, "")),
                false
            ),
            Verdict::Allow
        );
        // Env needed: wait until it comes or the grace ends.
        assert_eq!(p.check(Some(&b), None, false), Verdict::Wait);

        let mut p = CompatPolicy::default();
        assert!(p.apply_key("console_policy", "\"s\""));
        assert!(matches!(
            p.check(Some(&b), Some(&env("vodka", ConsoleMode::SeriesX, "")), false),
            Verdict::Refuse(m) if m.contains("Series S")
        ));
        assert_eq!(
            p.check(
                Some(&b),
                Some(&env("vodka", ConsoleMode::SeriesS, "")),
                false
            ),
            Verdict::Allow
        );
        // A 3.5 client never reports its mode.
        assert!(matches!(p.check(Some(&b), None, true), Verdict::Refuse(_)));

        let mut p = CompatPolicy::default();
        assert!(p.apply_key("allowed_forks", "[\"americasm\"]"));
        let mut fork = build("4.0.0");
        fork.fork = "myfork".into();
        assert!(matches!(
            p.check(Some(&fork), None, false),
            Verdict::Refuse(_)
        ));
        assert_eq!(p.check(Some(&b), None, false), Verdict::Allow);

        let mut p = CompatPolicy::default();
        assert!(p.apply_key("title_policy", "\"require-known\""));
        assert!(matches!(
            p.check(
                Some(&b),
                Some(&env("vodka", ConsoleMode::SeriesX, "")),
                false
            ),
            Verdict::Refuse(_)
        ));
        assert_eq!(
            p.check(
                Some(&b),
                Some(&env("vodka", ConsoleMode::SeriesX, "1.0.2.1")),
                false
            ),
            Verdict::Allow
        );
        assert!(!p.apply_key("console_policy", "\"ps5\""));
        assert!(!p.apply_key("nope", "1"));
    }

    #[test]
    fn reads_the_compat_table_only() {
        let p = CompatPolicy::from_toml_text(
            "[server]\nconsole_policy = \"x\"\n[compat]\nmin_client_release = \"4.0.0\" # c\n\
             blocked_hosts = [\"a\", \"B\"]\n[world]\ntitle_policy = \"require-known\"\n",
        );
        assert_eq!(p.min_client_release.as_deref(), Some("4.0.0"));
        assert_eq!(p.blocked_hosts, ["a", "b"]);
        assert_eq!(p.console, ConsolePolicy::Any);
        assert_eq!(p.title, TitlePolicy::Warn);
    }

    #[test]
    fn releases_compare_numerically() {
        assert!(parse_release("3.10.0") > parse_release("3.9.9"));
        assert_eq!(parse_release("v4"), Some((4, 0, 0)));
        assert_eq!(parse_release(""), None);
    }
}
