//! Crash signatures and crash IDs from `asi-crash.log`.
//!
//! A crash signature names where the game died, in a form that is the same on every PC with the
//! same build: the first stack frame that is not Windows itself, as
//! `title-<title build>+0x<offset>`, `americasm.asi-<version>+0x<offset>` or
//! `<module>+0x<offset>`. A Rust panic is `americasm.asi-<version>!<source file>:<line>`.
//! The crash ID is three words picked by the signature's hash (`otter-maple-comet`): easy to
//! say on Discord, the same for everyone who hit the same crash.
//!
//! The client writes the report (`crates/americasm-client-asi/src/crash.rs`); keep the parser in
//! step with its format.

/// The fixed word list for crash IDs. Never reorder or change it: that would change every ID.
pub const WORDS: [&str; 256] = [
    "acorn", "amber", "anchor", "apple", "arrow", "aspen", "atlas", "autumn", "badge", "bagel",
    "bamboo", "banjo", "barley", "basil", "beacon", "beetle", "berry", "bison", "blossom",
    "bluebird", "bonfire", "breeze", "brick", "bridge", "brook", "bubble", "bucket", "buffalo",
    "butter", "cabin", "cactus", "camel", "candle", "canoe", "canyon", "carrot", "castle", "cedar",
    "cello", "cherry", "chess", "chimney", "cider", "citrus", "cliff", "clover", "cobalt",
    "coconut", "comet", "compass", "copper", "coral", "cotton", "cougar", "coyote", "crane",
    "crayon", "cricket", "crystal", "cupcake", "daisy", "dawn", "delta", "desert", "diamond",
    "dolphin", "dragon", "drum", "dune", "eagle", "echo", "ember", "emerald", "falcon", "feather",
    "fern", "fiddle", "fig", "firefly", "flint", "forest", "fossil", "fox", "galaxy", "garden",
    "garnet", "gecko", "geyser", "ginger", "glacier", "globe", "goose", "granite", "grape",
    "harbor", "hawk", "hazel", "heron", "hickory", "honey", "horizon", "husky", "iceberg", "igloo",
    "indigo", "iris", "island", "ivory", "jaguar", "jasmine", "jelly", "jungle", "kayak", "kettle",
    "kiwi", "koala", "lagoon", "lantern", "lark", "lava", "lemon", "lilac", "lily", "lime",
    "llama", "lobster", "lotus", "lynx", "magnet", "mango", "maple", "marble", "meadow", "melon",
    "meteor", "mint", "mirror", "moose", "mosaic", "moss", "mountain", "mustang", "nebula",
    "nectar", "nickel", "nutmeg", "oak", "oasis", "ocean", "olive", "onyx", "orbit", "orchid",
    "otter", "owl", "paddle", "panda", "papaya", "parrot", "peach", "pearl", "pebble", "pecan",
    "pelican", "pepper", "piano", "pine", "pixel", "planet", "plum", "polar", "pony", "poppy",
    "prism", "puffin", "pumpkin", "quartz", "quill", "rabbit", "raccoon", "radish", "rain",
    "raven", "reef", "ribbon", "river", "robin", "rocket", "rose", "ruby", "saffron", "sage",
    "salmon", "sapphire", "satin", "seal", "sequoia", "shell", "sierra", "silver", "sky",
    "sparrow", "spruce", "squid", "star", "stone", "storm", "sugar", "summit", "sunset", "swan",
    "tango", "thistle", "thunder", "tiger", "timber", "toast", "topaz", "torch", "tulip", "tundra",
    "turtle", "valley", "velvet", "violet", "volcano", "waffle", "walnut", "walrus", "wave",
    "willow", "window", "winter", "wolf", "yak", "zebra", "zephyr", "zinnia", "lemur", "bramble",
    "cobble", "dingo", "ferret", "glider", "harp", "acacia", "bobcat", "cashew", "domino", "elk",
    "fjord", "hammock", "jade", "kelp", "mesa", "nugget",
];

/// Modules that belong to Windows or the C runtime: a crash inside them is blamed on the first
/// frame below them.
const SYSTEM_MODULES: &[&str] = &[
    "ntdll.dll",
    "kernelbase.dll",
    "kernel32.dll",
    "ucrtbase.dll",
    "msvcrt.dll",
    "win32u.dll",
    "user32.dll",
    "gdi32.dll",
    "gdi32full.dll",
    "combase.dll",
    "rpcrt4.dll",
    "d3d12.dll",
    "d3d12core.dll",
    "dxgi.dll",
];

fn is_system_module(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    SYSTEM_MODULES.contains(&n.as_str())
        || n.starts_with("vcruntime")
        || n.starts_with("msvcp")
        || n.starts_with("api-ms-win-")
}

/// One crash as the launcher shows and reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CrashInfo {
    /// See the module docs.
    pub signature: String,
    /// Three words from [`WORDS`], joined with `-`.
    pub crash_id: String,
    /// `ACCESS_VIOLATION`, `STACK_OVERFLOW`, `panic`, ...
    pub kind: String,
    /// `true` when the report says the process ended (an unhandled exception or a panic that
    /// reached the final filter), not only a first-chance exception.
    pub fatal: bool,
    /// Title build from the report (`675b2000-3000`), empty when it predates the field.
    pub title_build: String,
    /// AmericasM client version from the report, empty when unknown.
    pub asi_version: String,
    /// Last resource that started, from the report's context line.
    pub last_resource: String,
    /// Last game native a script called (`0x...`), from the context line.
    pub last_native: String,
}

/// The three-word ID for `signature`.
pub fn crash_id_for(signature: &str) -> String {
    let h = blake3::hash(signature.as_bytes());
    let b = h.as_bytes();
    format!(
        "{}-{}-{}",
        WORDS[b[0] as usize], WORDS[b[1] as usize], WORDS[b[2] as usize]
    )
}

fn field<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let mut rest = line;
    while let Some(i) = rest.find(key) {
        let before_ok = i == 0 || rest.as_bytes()[i - 1] == b' ';
        let after = &rest[i + key.len()..];
        if before_ok {
            return after.split_whitespace().next();
        }
        rest = after;
    }
    None
}

/// `title+0x00613b56` → `("title", 0x613b56)`; `trampoline-or-jit` → `None`.
fn parse_label(label: &str) -> Option<(&str, u64)> {
    let (module, off) = label.rsplit_once("+0x")?;
    let off = u64::from_str_radix(off.trim_end_matches(')'), 16).ok()?;
    (!module.is_empty()).then_some((module, off))
}

/// The label in parentheses after `marker` on `line` (`rip=0x... (title+0x10)` → `title+0x10`).
fn paren_after<'a>(line: &'a str, marker: &str) -> Option<&'a str> {
    let i = line.find(marker)?;
    let rest = &line[i + marker.len()..];
    let open = rest.find('(')?;
    let close = rest[open..].find(')')?;
    Some(&rest[open + 1..open + close])
}

fn normalize(module: &str, offset: u64, title_build: &str, asi_version: &str) -> String {
    let lower = module.to_ascii_lowercase();
    if lower == "title" {
        let build = if title_build.is_empty() {
            "unknown"
        } else {
            title_build
        };
        format!("title-{build}+0x{offset:08x}")
    } else if lower == "americasm.asi" || lower == "americasm.dll" {
        let v = if asi_version.is_empty() {
            "unknown"
        } else {
            asi_version
        };
        format!("americasm.asi-{v}+0x{offset:08x}")
    } else {
        format!("{lower}+0x{offset:08x}")
    }
}

/// One report block: its header line and the indented lines below it.
struct Block<'a> {
    header: &'a str,
    body: Vec<&'a str>,
}

fn blocks(text: &str) -> Vec<Block<'_>> {
    let mut out: Vec<Block<'_>> = Vec::new();
    for line in text.lines() {
        let t = line.trim_start();
        if t.starts_with("[americasm-veh]") || t.starts_with("[americasm-panic]") {
            out.push(Block {
                header: t,
                body: Vec::new(),
            });
        } else if line.starts_with(' ')
            && let Some(b) = out.last_mut()
        {
            b.body.push(line);
        }
    }
    out
}

/// Reads the newest crash in `log` (the text of `asi-crash.log`). The report that ended the
/// process wins: an unhandled exception, then a panic, then a first-chance exception.
/// `fallback_version` is used when the report doesn't name the client version.
pub fn parse_crash_log(log: &str, fallback_version: &str) -> Option<CrashInfo> {
    let all = blocks(log);
    let pick = all
        .iter()
        .rposition(|b| b.header.contains(" UNHANDLED "))
        .or_else(|| {
            all.iter()
                .rposition(|b| b.header.starts_with("[americasm-panic]"))
        })
        .or_else(|| all.len().checked_sub(1))?;
    let b = &all[pick];

    let mut info = CrashInfo {
        signature: String::new(),
        crash_id: String::new(),
        kind: String::new(),
        fatal: b.header.contains(" UNHANDLED "),
        title_build: field(b.header, "title_build=").unwrap_or("").to_owned(),
        asi_version: String::new(),
        last_resource: String::new(),
        last_native: String::new(),
    };
    for l in &b.body {
        let t = l.trim_start();
        if let Some(ctx) = t.strip_prefix("context:") {
            info.asi_version = field(ctx, "asi=").unwrap_or("").to_owned();
            if info.title_build.is_empty() {
                info.title_build = field(ctx, "title_build=")
                    .filter(|v| *v != "unknown")
                    .unwrap_or("")
                    .to_owned();
            }
            info.last_resource = field(ctx, "last_resource=")
                .filter(|v| *v != "none")
                .unwrap_or("")
                .to_owned();
            info.last_native = field(ctx, "last_native=")
                .filter(|v| {
                    !v.trim_start_matches("0x")
                        .trim_start_matches('0')
                        .is_empty()
                })
                .unwrap_or("")
                .to_owned();
        }
    }
    if info.asi_version.is_empty() {
        info.asi_version = fallback_version.to_owned();
    }
    let clean = |s: &str| -> String {
        s.chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_'))
            .take(40)
            .collect()
    };
    info.title_build = clean(&info.title_build);
    info.asi_version = clean(&info.asi_version);

    if b.header.starts_with("[americasm-panic]") {
        info.kind = "panic".to_owned();
        info.fatal = true;
        // `... at <file>:<line>:<col>: <message>`
        let place = b
            .header
            .split_once(" at ")
            .map(|(_, r)| r.split(": ").next().unwrap_or(r))
            .unwrap_or("<unknown>");
        let mut parts = place.rsplitn(3, ':');
        let _col = parts.next();
        let line = parts.next().unwrap_or("0");
        let file = parts.next().unwrap_or(place).replace('\\', "/");
        let v = if info.asi_version.is_empty() {
            "unknown"
        } else {
            &info.asi_version
        };
        info.signature = format!("americasm.asi-{v}!{file}:{line}");
    } else {
        info.kind = paren_after(b.header, "exception=")
            .unwrap_or("EXCEPTION")
            .to_owned();
        // Frames, newest first: the faulting address, then the stack scan's return addresses.
        let mut frames: Vec<&str> = Vec::new();
        if let Some(l) = paren_after(b.header, " rip=") {
            frames.push(l);
        }
        let mut in_scan = false;
        for l in &b.body {
            let t = l.trim_start();
            if t.starts_with("stack scan") {
                in_scan = true;
                continue;
            }
            if in_scan {
                if let Some(rest) = t.strip_prefix("ret ") {
                    if let Some(l) = rest.rfind('(').map(|i| &rest[i + 1..]) {
                        frames.push(l.trim_end_matches(')'));
                    }
                    continue;
                }
                in_scan = false;
            }
        }
        let parsed: Vec<(&str, u64)> = frames.iter().filter_map(|f| parse_label(f)).collect();
        let blame = parsed
            .iter()
            .find(|(m, _)| !is_system_module(m))
            .or_else(|| parsed.first());
        info.signature = match blame {
            Some((m, off)) => normalize(m, *off, &info.title_build, &info.asi_version),
            None => format!("unknown+{}", info.kind.to_ascii_lowercase()),
        };
    }
    // The game's own hang watchdog writes to address 0 on purpose when its main loop has not
    // ticked for 30 s; the client marks that report. Still fatal, but a freeze, not a bad pointer.
    if b.body
        .iter()
        .any(|l| l.trim_start().starts_with("verdict: hang_kill"))
    {
        info.kind = "HANG_KILL".to_owned();
        info.fatal = true;
    }
    info.crash_id = crash_id_for(&info.signature);
    Some(info)
}

#[cfg(test)]
mod tests {
    use super::*;

    const UNHANDLED: &str = "\
[americasm-veh] first-chance exception=0xc0000005 (ACCESS_VIOLATION) sha=abc rip=0x00007ff600613b56 (title+0x00613b56) rsp=0x1 fault_addr=0x0000000000000008 access=read title_base=0x00007ff600000000 title_build=675b2000-9a3000
  RAX=0x0
[americasm-veh] UNHANDLED process terminating exception=0xc0000005 (ACCESS_VIOLATION) sha=abc rip=0x00007ffa10001234 (ntdll.dll+0x00001234) rsp=0x1 fault_addr=0x0000000000000008 access=read title_base=0x00007ff600000000 title_build=675b2000-9a3000
  RAX=0x0 RBX=0x0
  stack scan from rsp (newest first):
    ret [rsp+0x0008] 0x00007ffa10002000 (kernelbase.dll+0x00002000)
    ret [rsp+0x0040] 0x00007ff6006fa435 (title+0x006fa435)
    ret [rsp+0x0080] 0x00007ff6006f9b1e (title+0x006f9b1e)
  stack (handler):
    #0 0x1 (americasm.asi+0x00000010)
  breadcrumbs:
    [x] world_ready
  context: asi=3.6.0 title_build=675b2000-9a3000 last_resource=qb-core last_native=0x61e3f9c208a4f29d
";

    #[test]
    fn word_list_is_unique_and_ids_are_stable() {
        let set: std::collections::HashSet<_> = WORDS.iter().collect();
        assert_eq!(set.len(), WORDS.len());
        assert!(
            WORDS
                .iter()
                .all(|w| w.bytes().all(|b| b.is_ascii_lowercase()))
        );
        // Pinned: changing the hash or the list would change every crash ID players have seen.
        assert_eq!(
            crash_id_for("title-675b2000-9a3000+0x006fa435"),
            crash_id_for("title-675b2000-9a3000+0x006fa435")
        );
        assert_eq!(crash_id_for("example"), PINNED_EXAMPLE_ID);
        assert_ne!(crash_id_for("a"), crash_id_for("b"));
    }

    const PINNED_EXAMPLE_ID: &str = "orbit-onyx-garden";

    #[test]
    fn unhandled_report_blames_first_non_system_frame() {
        let c = parse_crash_log(UNHANDLED, "9.9.9").unwrap();
        assert!(c.fatal);
        assert_eq!(c.kind, "ACCESS_VIOLATION");
        assert_eq!(c.signature, "title-675b2000-9a3000+0x006fa435");
        assert_eq!(c.title_build, "675b2000-9a3000");
        assert_eq!(c.asi_version, "3.6.0");
        assert_eq!(c.last_resource, "qb-core");
        assert_eq!(c.last_native, "0x61e3f9c208a4f29d");
        assert_eq!(c.crash_id, crash_id_for(&c.signature));
        assert_eq!(c.crash_id.split('-').count(), 3);
    }

    #[test]
    fn same_place_same_id_on_every_pc() {
        // Different addresses (ASLR), registers and breadcrumbs: same signature.
        let other = UNHANDLED
            .replace("0x00007ff6", "0x00007ff7")
            .replace("qb-core", "es_extended")
            .replace("RAX=0x0 RBX=0x0", "RAX=0x5 RBX=0x9");
        let a = parse_crash_log(UNHANDLED, "").unwrap();
        let b = parse_crash_log(&other, "").unwrap();
        assert_eq!(a.signature, b.signature);
        assert_eq!(a.crash_id, b.crash_id);
        // Another title build is another signature.
        let c =
            parse_crash_log(&UNHANDLED.replace("675b2000-9a3000", "11112222-9a3000"), "").unwrap();
        assert_ne!(a.signature, c.signature);
    }

    #[test]
    fn first_chance_only_and_old_reports_still_get_an_id() {
        // An old client: no title_build, no context line.
        let old = "[americasm-veh] first-chance exception=0xc0000005 (ACCESS_VIOLATION) rip=0x00007ff600613b56 (title+0x00613b56) rsp=0x1 fault_addr=n/a title_base=0x00007ff600000000\n";
        let c = parse_crash_log(old, "3.5.1").unwrap();
        assert!(!c.fatal);
        assert_eq!(c.signature, "title-unknown+0x00613b56");
        assert_eq!(c.asi_version, "3.5.1");
        // Only a JIT frame: blamed on it rather than nothing.
        let jit = "[americasm-veh] UNHANDLED process terminating exception=0xc00000fd (STACK_OVERFLOW) rip=0x1 (trampoline-or-jit) rsp=0x1 fault_addr=n/a title_base=0x0\n";
        let c = parse_crash_log(jit, "").unwrap();
        assert_eq!(c.signature, "unknown+stack_overflow");
        assert_eq!(c.kind, "STACK_OVERFLOW");
    }

    #[test]
    fn panic_signature_uses_file_and_line_not_message() {
        let log = "[americasm-panic] sha=abc thread=main at crates/americasm-client-asi/src/runtime.rs:120:9: index out of bounds: the len is 3 but the index is 7\n  stack:\n    #0 0x1 (americasm.asi+0x00000010)\n  context: asi=3.6.0 title_build=675b2000-9a3000 last_resource=none last_native=0x0000000000000000\n";
        let c = parse_crash_log(log, "").unwrap();
        assert_eq!(c.kind, "panic");
        assert!(c.fatal);
        assert_eq!(
            c.signature,
            "americasm.asi-3.6.0!crates/americasm-client-asi/src/runtime.rs:120"
        );
        assert_eq!(c.last_resource, "");
        assert_eq!(c.last_native, "");
        let other = log.replace("index is 7", "index is 9");
        assert_eq!(parse_crash_log(&other, "").unwrap().crash_id, c.crash_id);
    }

    #[test]
    fn nothing_to_read_is_none() {
        assert!(parse_crash_log("", "1").is_none());
        assert!(parse_crash_log("random text\nmore\n", "1").is_none());
    }

    #[test]
    fn game_hang_watchdog_kill_is_its_own_kind() {
        let log = "[americasm-veh] first-chance exception=0xc0000005 (ACCESS_VIOLATION) sha=1 rip=0x1 (title+0x02215c35) rsp=0x1 fault_addr=0x0000000000000000 access=write title_base=0x0\n  verdict: hang_kill (the game's own watchdog: its main loop did not tick for 30 s)\n";
        let c = parse_crash_log(log, "3.5.0").unwrap();
        assert_eq!(c.kind, "HANG_KILL");
        assert!(c.fatal);
        assert_eq!(c.signature, "title-unknown+0x02215c35");
    }
}
