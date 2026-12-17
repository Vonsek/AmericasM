//! Pure mode (P14): a server can refuse players who run extra client mods.
//!
//! `[pure] level = 0|1|2` in the server config. 0 is off (the default). The client reports what
//! it loads besides the game and AmericasM itself; [`check`] decides. This is not anticheat and
//! is not sold as one: a modified client can lie. It stops honest mistakes and casual mods.

/// Error code shown to a refused player.
pub const PURE_ERROR_CODE: &str = "AM-402";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PureLevel {
    /// Nothing is checked.
    Off,
    /// Graphics-only mods are allowed (reshade, enb, texture packs); plugins and data changes are not.
    Visual,
    /// Nothing extra is allowed.
    Strict,
}

impl PureLevel {
    pub fn from_config(n: i64) -> Option<Self> {
        match n {
            0 => Some(Self::Off),
            1 => Some(Self::Visual),
            2 => Some(Self::Strict),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModKind {
    /// An ASI or DLL plugin that runs code in the game.
    Plugin,
    /// A graphics layer (reshade, enb, dxgi/d3d wrapper).
    Graphics,
    /// A changed game data file or a mod folder.
    DataFile,
}

/// One thing the client loads besides the game.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientModule {
    pub name: String,
    pub kind: ModKind,
}

/// Names that are part of AmericasM or the game host and are never a "mod". The host itself
/// must work with every host fork, so this is matched on file name only.
const ALLOWED: &[&str] = &[
    "americasm.asi",
    "americasm-client.dll",
    "americasm-launcher.exe",
    "dinput8.dll",
    "xinput1_4.dll",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PureViolation {
    pub file: String,
}

impl PureViolation {
    /// Friendly refusal naming the file.
    pub fn refusal_text(&self, level: PureLevel) -> String {
        format!(
            "[{PURE_ERROR_CODE}] This server blocks client mods ({}). Remove \"{}\" and join again.",
            if level == PureLevel::Strict {
                "strict"
            } else {
                "graphics only"
            },
            self.file
        )
    }
}

fn is_allowed(m: &ClientModule) -> bool {
    let name = m
        .name
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(&m.name)
        .to_ascii_lowercase();
    ALLOWED.contains(&name.as_str())
}

/// Returns the first module the level does not allow.
pub fn check(level: PureLevel, modules: &[ClientModule]) -> Result<(), PureViolation> {
    if level == PureLevel::Off {
        return Ok(());
    }
    for m in modules {
        if is_allowed(m) {
            continue;
        }
        let ok = match (level, m.kind) {
            (PureLevel::Visual, ModKind::Graphics) => true,
            _ => false,
        };
        if !ok {
            let file = m
                .name
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or(&m.name)
                .to_owned();
            return Err(PureViolation { file });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(name: &str, kind: ModKind) -> ClientModule {
        ClientModule {
            name: name.to_owned(),
            kind,
        }
    }

    #[test]
    fn off_changes_nothing() {
        assert!(check(PureLevel::Off, &[m("cheat.asi", ModKind::Plugin)]).is_ok());
    }

    #[test]
    fn strict_refuses_a_plugin_and_names_the_file() {
        let err = check(
            PureLevel::Strict,
            &[m("C:\\Game\\scripts\\trainer.asi", ModKind::Plugin)],
        )
        .unwrap_err();
        assert_eq!(err.file, "trainer.asi");
        assert!(err.refusal_text(PureLevel::Strict).contains("trainer.asi"));
    }

    #[test]
    fn visual_allows_graphics_but_not_plugins_or_data() {
        assert!(check(PureLevel::Visual, &[m("reshade.dll", ModKind::Graphics)]).is_ok());
        assert!(check(PureLevel::Visual, &[m("x.asi", ModKind::Plugin)]).is_err());
        assert!(check(PureLevel::Visual, &[m("handling.meta", ModKind::DataFile)]).is_err());
        assert!(check(PureLevel::Strict, &[m("reshade.dll", ModKind::Graphics)]).is_err());
    }

    #[test]
    fn the_host_and_our_own_files_are_never_mods() {
        let own = [
            m("D:/g/AmericasM.asi", ModKind::Plugin),
            m("dinput8.dll", ModKind::Plugin),
        ];
        assert!(check(PureLevel::Strict, &own).is_ok());
    }

    #[test]
    fn config_levels() {
        assert_eq!(PureLevel::from_config(2), Some(PureLevel::Strict));
        assert_eq!(PureLevel::from_config(3), None);
    }
}
