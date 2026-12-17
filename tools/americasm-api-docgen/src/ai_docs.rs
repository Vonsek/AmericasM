//! Files for AI coding assistants: API maturity levels, `llms.txt`, `llms-full.txt`,
//! per-page Markdown and the SDK `AGENTS.md`. Everything comes from the same tables as the
//! rest of the generator, so it can't drift from the build.

use std::collections::{BTreeMap, HashSet};

/// How far a name has been checked.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum Level {
    Implemented,
    Mapped,
    Partial,
    Untested,
    Stub,
}

impl Level {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Implemented => "implemented",
            Self::Mapped => "mapped",
            Self::Partial => "partial",
            Self::Untested => "untested",
            Self::Stub => "stub",
        }
    }

    /// One line per level, shown in `americasm-api.json` and the guides.
    pub const LEGEND: &'static [(Level, &'static str)] = &[
        (
            Level::Implemented,
            "In the engine's scripting table with a signature and a test. Use it.",
        ),
        (
            Level::Mapped,
            "A named game native: the call runs, but its behaviour is not checked against FiveM.",
        ),
        (
            Level::Partial,
            "Works for the common case; the note says what is missing.",
        ),
        (
            Level::Untested,
            "Exists, but nobody has checked it in the game yet.",
        ),
        (
            Level::Stub,
            "Accepted so converted FiveM scripts load, but does nothing.",
        ),
    ];

    fn parse(text: &str) -> Option<Self> {
        match text {
            "partial" => Some(Self::Partial),
            "untested" => Some(Self::Untested),
            "stub" => Some(Self::Stub),
            _ => None,
        }
    }
}

/// What kind of name an override is for.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum Kind {
    Function,
    Event,
    Native,
    Export,
}

impl Kind {
    fn parse(text: &str) -> Option<Self> {
        match text {
            "function" => Some(Self::Function),
            "event" => Some(Self::Event),
            "native" => Some(Self::Native),
            "export" => Some(Self::Export),
            _ => None,
        }
    }
}

/// A maturity level other than the default, with the reason.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Override {
    pub level: Level,
    pub note: String,
}

/// The parsed `docs/ai/maturity.txt`.
#[derive(Clone, Debug, Default)]
pub struct Maturity {
    map: BTreeMap<(Kind, String), Override>,
}

impl Maturity {
    /// Reads the override file: `kind | name | level | note`, `#` starts a comment.
    pub fn parse(text: &str) -> Result<Self, String> {
        let mut map = BTreeMap::new();
        for (idx, raw) in text.lines().enumerate() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let at = |msg: &str| format!("maturity.txt line {}: {msg}", idx + 1);
            let parts: Vec<&str> = line.splitn(4, '|').map(str::trim).collect();
            let [kind, name, level, note] = parts[..] else {
                return Err(at("expected `kind | name | level | note`"));
            };
            let kind = Kind::parse(kind)
                .ok_or_else(|| at("kind must be function, event, native or export"))?;
            let level =
                Level::parse(level).ok_or_else(|| at("level must be partial, untested or stub"))?;
            if name.is_empty() || note.is_empty() {
                return Err(at("name and note must not be empty"));
            }
            let entry = Override {
                level,
                note: note.to_owned(),
            };
            if map.insert((kind, name.to_owned()), entry).is_some() {
                return Err(at("duplicate entry"));
            }
        }
        Ok(Self { map })
    }

    /// Fails when an override names something that is not in the API.
    pub fn check_names(&self, known: &HashSet<(Kind, String)>) -> Result<(), String> {
        self.check_names_where(known, true)
    }

    /// Like `check_names`; with `natives` false the named natives are not checked (the
    /// table was not available, for example in a test that points at a folder without it).
    pub fn check_names_where(
        &self,
        known: &HashSet<(Kind, String)>,
        natives: bool,
    ) -> Result<(), String> {
        let missing: Vec<String> = self
            .map
            .keys()
            .filter(|key| (natives || key.0 != Kind::Native) && !known.contains(*key))
            .map(|(kind, name)| format!("{kind:?} {name}"))
            .collect();
        if missing.is_empty() {
            Ok(())
        } else {
            Err(format!(
                "docs/ai/maturity.txt names things that are not in the API: {}",
                missing.join(", ")
            ))
        }
    }

    /// Level and note of one name; `default` is used when there is no override.
    pub fn level(&self, kind: Kind, name: &str, default: Level) -> (Level, Option<&str>) {
        match self.map.get(&(kind, name.to_owned())) {
            Some(o) => (o.level, Some(o.note.as_str())),
            None => (default, None),
        }
    }

    pub fn entries(&self) -> impl Iterator<Item = (&Kind, &String, &Override)> {
        self.map.iter().map(|((k, n), o)| (k, n, o))
    }
}

/// Name of the SDK `AGENTS.md` inside the generator's output folder (it is copied to
/// `sdk/AGENTS.md`, so it doesn't collide with other files named AGENTS.md).
pub const SDK_AGENTS_FILE: &str = "SDK_AGENTS.md";

/// The committed override file, read at build time.
pub fn embedded_maturity() -> Maturity {
    Maturity::parse(include_str!("../../../docs/ai/maturity.txt"))
        .expect("docs/ai/maturity.txt is valid")
}

/// Counts shown in the generated text.
#[derive(Clone, Copy, Debug)]
pub struct Counts {
    pub functions: usize,
    pub events: usize,
    pub natives: usize,
    pub exports: usize,
}

/// One guide page for the indexes.
#[derive(Clone, Debug)]
pub struct Page {
    /// File name without extension, for example `modding-sdk`.
    pub slug: &'static str,
    pub title: &'static str,
    pub summary: &'static str,
    /// The page as Markdown.
    pub markdown: String,
}

fn url(base: &str, file: &str) -> String {
    format!("{}/{file}", base.trim_end_matches('/'))
}

/// `llms.txt`: the short index.
pub fn render_llms_txt(base: &str, version: &str, counts: Counts, pages: &[Page]) -> String {
    let mut out = String::new();
    out.push_str("# AmericasM\n\n");
    out.push_str(&format!(
        "> AmericasM is a multiplayer mod for GTA IV with a FiveM-style resource system (Lua 5.4, JavaScript, TypeScript, C#). This is the documentation for version {version}: {} functions, {} events, {} resource exports and {} named game natives, each marked with how far it has been checked.\n\n",
        counts.functions, counts.events, counts.exports, counts.natives
    ));
    out.push_str("Read this index first, then only the pages you need. Use only names that exist in the API file, and check each name's `maturity` before you rely on it.\n\n");
    out.push_str("## Guides\n\n");
    for page in pages {
        out.push_str(&format!(
            "- [{}]({}): {}\n",
            page.title,
            url(base, &format!("{}.md", page.slug)),
            page.summary
        ));
    }
    out.push_str("\n## Machine-readable\n\n");
    out.push_str(&format!(
        "- [americasm-api.json]({}): every function, event, resource export and named native with its parameters, side and maturity\n",
        url(base, "americasm-api.json")
    ));
    out.push_str(&format!(
        "- [americasm.d.ts]({}): TypeScript declarations\n",
        url(base, "sdk/americasm.d.ts")
    ));
    out.push_str(&format!(
        "- [americasm_natives.lua]({}): LuaLS definitions\n",
        url(base, "sdk/americasm_natives.lua")
    ));
    out.push_str(&format!(
        "- [AGENTS.md]({}): rules for assistants working in the SDK\n",
        url(base, "AGENTS.md")
    ));
    out.push_str("\n## Optional\n\n");
    out.push_str(&format!(
        "- [llms-full.txt]({}): all of the guides and the API reference in one file\n",
        url(base, "llms-full.txt")
    ));
    out.push_str("- [Source repository](https://github.com/Vonsek/AmericasM): code, examples and the bundled resources\n");
    out
}

/// `llms-full.txt`: everything in one file.
pub fn render_llms_full(version: &str, pages: &[Page]) -> String {
    let mut out = format!(
        "# AmericasM documentation {version}\n\nAll guides in one file. Names are listed with their maturity in americasm-api.json.\n"
    );
    for page in pages {
        out.push_str(&format!("\n\n---\n\n<!-- page: {}.md -->\n\n", page.slug));
        out.push_str(page.markdown.trim_end());
        out.push('\n');
    }
    out
}

/// The API maturity section added to the Markdown reference page: the names that are not
/// plain `implemented`, so an assistant sees the limits next to the reference.
pub fn render_limits_section(maturity: &Maturity) -> String {
    let mut out = String::from(
        "\n\n## Names with limits\n\nEverything else in this reference is `implemented` (functions, events, exports) or `mapped` (named game natives). The names below differ:\n\n| Name | Kind | Level | Note |\n|---|---|---|---|\n",
    );
    let mut any = false;
    for (kind, name, o) in maturity.entries() {
        any = true;
        out.push_str(&format!(
            "| `{name}` | {kind:?} | {} | {} |\n",
            o.level.as_str(),
            o.note.replace('|', "/")
        ));
    }
    if !any {
        out.push_str("| (none) | | | |\n");
    }
    out
}

/// `AGENTS.md` for the SDK folder and the npm types package.
pub fn render_sdk_agents(version: &str, counts: Counts) -> String {
    format!(
        "# AGENTS.md: AmericasM SDK\n\n\
This folder holds the generated editor files for AmericasM {version}. They describe {} functions, {} events, {} resource exports and {} named game natives.\n\n\
## Do\n\n\
- Look a name up in `americasm_natives.lua` or `americasm.d.ts` (or `americasm-api.json` in the docs) before you use it. If it is not there, it is not part of the documented API: say so and ask.\n\
- Check the side. A function marked `[client]` does not exist in server scripts, and the other way round.\n\
- Check `maturity` in `americasm-api.json`. `implemented` is safe. `mapped`, `partial`, `untested` and `stub` need a note to the user and a test in the game.\n\
- Use only the built-in events listed in the API. Give your own events a prefix (`myresource:event`).\n\
- Validate everything a client sends. Keep money, items and permissions on the server.\n\
- Ask for the least permission: declare only the scripts, files and dependencies a resource uses.\n\n\
## Don't\n\n\
- Don't edit the files in this folder by hand. They are generated by `tools/gen-api.sh` from the engine.\n\
- Don't copy FiveM function names from memory. AmericasM implements part of FiveM's API; see `docs/FIVEM_READINESS.md`.\n\
- Don't claim something works because it type checks. Say what you ran (`americasm-cli validate`, `americasm-cli test`) and what still needs the game.\n\n\
More: https://americasm.tech/llms.txt\n",
        counts.functions, counts.events, counts.exports, counts.natives
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overrides_parse_and_reject_bad_lines() {
        let m = Maturity::parse("# c\nnative | Foo | stub | does nothing | really\n").unwrap();
        let (level, note) = m.level(Kind::Native, "Foo", Level::Mapped);
        assert_eq!(level, Level::Stub);
        assert_eq!(note, Some("does nothing | really"));
        assert_eq!(m.level(Kind::Native, "Bar", Level::Mapped).0, Level::Mapped);
        assert!(Maturity::parse("native | Foo | fine | x").is_err());
        assert!(Maturity::parse("thing | Foo | stub | x").is_err());
        assert!(Maturity::parse("native | Foo | stub").is_err());
        assert!(Maturity::parse("native | Foo | stub | a\nnative | Foo | stub | b").is_err());
    }

    #[test]
    fn unknown_names_fail_the_check() {
        let m = Maturity::parse("native | Gone | stub | x").unwrap();
        let known: HashSet<_> = [(Kind::Native, "Here".to_owned())].into();
        assert!(m.check_names(&known).unwrap_err().contains("Gone"));
    }

    #[test]
    fn llms_index_links_every_page() {
        let pages = vec![Page {
            slug: "a",
            title: "A",
            summary: "s",
            markdown: "# A\n".into(),
        }];
        let counts = Counts {
            functions: 1,
            events: 2,
            natives: 3,
            exports: 4,
        };
        let txt = render_llms_txt("https://x.test/docs/", "4.0.0", counts, &pages);
        assert!(txt.starts_with("# AmericasM\n"));
        assert!(txt.contains("[A](https://x.test/docs/a.md): s"));
        assert!(txt.contains("https://x.test/docs/americasm-api.json"));
        assert!(render_llms_full("4.0.0", &pages).contains("<!-- page: a.md -->"));
    }
}
