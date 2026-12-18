//! Game characters a player can be: every human model of the game that loads as the player,
//! grouped for the Character Creator's browser. Shared by the client (browser, gender, which
//! clothing rules apply) and the server (only listed models are accepted, and a server can lock
//! groups behind a permission).

use std::sync::OnceLock;

#[rustfmt::skip]
mod table;

pub use table::PED_MODELS;

/// The browser's groups, in the order the Creator shows them.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, PartialOrd, Ord)]
pub enum PedGroup {
    /// The Creator's own player bodies (the only ones with body sliders), and the protagonists.
    Player,
    Story,
    Police,
    Gangs,
    Men,
    Women,
    Workers,
    Other,
}

impl PedGroup {
    pub const ALL: [PedGroup; 8] = [
        PedGroup::Player,
        PedGroup::Story,
        PedGroup::Police,
        PedGroup::Gangs,
        PedGroup::Men,
        PedGroup::Women,
        PedGroup::Workers,
        PedGroup::Other,
    ];

    /// Name shown in the Creator.
    pub const fn label(self) -> &'static str {
        match self {
            PedGroup::Player => "Player bodies",
            PedGroup::Story => "Story characters",
            PedGroup::Police => "Police & law",
            PedGroup::Gangs => "Gangs",
            PedGroup::Men => "Men",
            PedGroup::Women => "Women",
            PedGroup::Workers => "Workers",
            PedGroup::Other => "Other",
        }
    }

    /// Short lowercase name used in `server.toml` (`locked_groups`) and in the permission
    /// `character.group.<name>`.
    pub const fn slug(self) -> &'static str {
        match self {
            PedGroup::Player => "player",
            PedGroup::Story => "story",
            PedGroup::Police => "police",
            PedGroup::Gangs => "gangs",
            PedGroup::Men => "men",
            PedGroup::Women => "women",
            PedGroup::Workers => "workers",
            PedGroup::Other => "other",
        }
    }

    /// The group named `name` (its slug or label, any case).
    pub fn parse(name: &str) -> Option<PedGroup> {
        let n = name.trim();
        PedGroup::ALL
            .into_iter()
            .find(|g| g.slug().eq_ignore_ascii_case(n) || g.label().eq_ignore_ascii_case(n))
    }

    /// The permission a player needs when a server locks this group.
    pub fn permission(self) -> String {
        format!("character.group.{}", self.slug())
    }
}

/// One playable model.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PedModelInfo {
    /// Model key (`MurmurHash3_x64_128` low 64 bits of the lowercase model name).
    pub key: u64,
    /// The game's model name.
    pub model: &'static str,
    /// Name shown in the Creator.
    pub name: &'static str,
    pub group: PedGroup,
    pub female: bool,
    /// Outfit presets the model has (0 = it dresses at random from its own pieces).
    pub outfits: u8,
}

/// The Creator's four player bodies, in the Creator's order: the only models with body sliders
/// and the player head, dressed from the player catalog instead of their own outfits.
pub const CREATOR_BODIES: [u64; 4] = [
    0x682F_7549_0EDA_43FB,
    0x0439_4769_D393_0D70,
    0x16B3_17AF_C9C8_EF3E,
    0x7993_ED5C_A897_8529,
];

/// Whether `key` is one of the [`CREATOR_BODIES`].
pub fn is_creator_body(key: u64) -> bool {
    CREATOR_BODIES.contains(&key)
}

fn index() -> &'static [(u64, u16)] {
    static INDEX: OnceLock<Vec<(u64, u16)>> = OnceLock::new();
    INDEX.get_or_init(|| {
        let mut v: Vec<(u64, u16)> = PED_MODELS
            .iter()
            .enumerate()
            .map(|(i, m)| (m.key, i as u16))
            .collect();
        v.sort_unstable();
        v
    })
}

/// Whether `key` can be a player's character: a Creator player body or a listed game character.
pub fn is_playable(key: u64) -> bool {
    is_creator_body(key) || ped_model_info(key).is_some()
}

/// The ped model keys one resource's streamed files add: a `.yft` model counts as a ped only
/// when the same resource also streams a `.ymt` (its ped metadata) with the same file name, so a
/// streamed vehicle or prop is not a model a player can be. Names compare in any case; each key
/// is the file name without its extension, hashed like every model key.
pub fn stream_ped_model_keys<'a>(paths: impl IntoIterator<Item = &'a str>) -> Vec<u64> {
    let mut yft = Vec::new();
    let mut ymt = std::collections::HashSet::new();
    for path in paths {
        let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
        let Some((stem, ext)) = name.rsplit_once('.') else {
            continue;
        };
        if stem.is_empty() {
            continue;
        }
        let stem = stem.to_ascii_lowercase();
        if ext.eq_ignore_ascii_case("yft") {
            yft.push(stem);
        } else if ext.eq_ignore_ascii_case("ymt") {
            ymt.insert(stem);
        }
    }
    let mut keys: Vec<u64> = yft
        .iter()
        .filter(|stem| ymt.contains(*stem))
        .map(|stem| crate::weapon_drops::rage9_model_key_u64(stem))
        .collect();
    keys.sort_unstable();
    keys.dedup();
    keys
}

/// The playable model with this key.
pub fn ped_model_info(key: u64) -> Option<&'static PedModelInfo> {
    let idx = index();
    idx.binary_search_by_key(&key, |&(k, _)| k)
        .ok()
        .and_then(|i| PED_MODELS.get(usize::from(idx[i].1)))
}

/// Position of the model in [`PED_MODELS`].
pub fn ped_model_position(key: u64) -> Option<usize> {
    let idx = index();
    idx.binary_search_by_key(&key, |&(k, _)| k)
        .ok()
        .map(|i| usize::from(idx[i].1))
}

/// GlobalState key the server publishes its `[characters]` rules under, for the Creator.
pub const CHARACTER_RULES_BAG_KEY: &str = "americasm:characters";

/// The `[characters]` rules as the GlobalState value: `game=1;locked=police,gangs`.
pub fn encode_character_rules(game_characters: bool, locked: &[PedGroup]) -> String {
    let locked: Vec<&str> = locked.iter().map(|g| g.slug()).collect();
    format!(
        "game={};locked={}",
        u8::from(game_characters),
        locked.join(",")
    )
}

/// Reads [`encode_character_rules`]'s value (anything unreadable: game characters allowed,
/// nothing locked).
pub fn decode_character_rules(value: &str) -> (bool, Vec<PedGroup>) {
    let mut game = true;
    let mut locked = Vec::new();
    for part in value.split(';') {
        match part.split_once('=') {
            Some(("game", v)) => game = v.trim() != "0",
            Some(("locked", v)) => {
                for g in v.split(',').filter_map(PedGroup::parse) {
                    if !locked.contains(&g) {
                        locked.push(g);
                    }
                }
            }
            _ => {}
        }
    }
    (game, locked)
}

/// Models of `group` whose name or model name contains `query` (any case; empty = all), in
/// catalog order. `group = None` searches every group.
pub fn search(group: Option<PedGroup>, query: &str) -> Vec<&'static PedModelInfo> {
    let q = query.trim().to_ascii_lowercase();
    PED_MODELS
        .iter()
        .filter(|m| group.is_none_or(|g| m.group == g))
        .filter(|m| {
            q.is_empty() || m.name.to_ascii_lowercase().contains(&q) || m.model.contains(q.as_str())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_unique_and_found() {
        let mut keys: Vec<u64> = PED_MODELS.iter().map(|m| m.key).collect();
        keys.sort_unstable();
        keys.dedup();
        assert_eq!(keys.len(), PED_MODELS.len());
        for (i, m) in PED_MODELS.iter().enumerate() {
            assert_eq!(ped_model_info(m.key).map(|f| f.model), Some(m.model));
            assert_eq!(ped_model_position(m.key), Some(i));
        }
        assert!(ped_model_info(0).is_none());
    }

    #[test]
    fn streamed_peds_need_a_yft_and_a_ymt_of_the_same_name() {
        let m = &PED_MODELS[10];
        let yft = format!("stream/peds/{}.YFT", m.model);
        let ymt = format!("stream/meta/{}.ymt", m.model);
        let ydd = format!("stream/peds/{}.ydd", m.model);
        assert_eq!(
            stream_ped_model_keys([yft.as_str(), ymt.as_str(), ydd.as_str()]),
            vec![m.key]
        );
        // A streamed vehicle (a .yft with no ped metadata) is not a ped model.
        assert!(stream_ped_model_keys(["stream/adder.yft", "stream/adder.ytd"]).is_empty());
        // Drawables or metadata alone add nothing either.
        assert!(stream_ped_model_keys([ydd.as_str(), ymt.as_str()]).is_empty());
        assert!(stream_ped_model_keys(["noext", "stream/.yft", "stream/.ymt"]).is_empty());
    }

    #[test]
    fn player_bodies_come_first() {
        let first: Vec<u64> = PED_MODELS.iter().take(4).map(|m| m.key).collect();
        assert_eq!(first, CREATOR_BODIES.to_vec());
        assert!(PED_MODELS[3].female);
    }

    #[test]
    fn groups_parse_by_slug_or_label() {
        assert_eq!(PedGroup::parse("police"), Some(PedGroup::Police));
        assert_eq!(PedGroup::parse("Police & law"), Some(PedGroup::Police));
        assert_eq!(PedGroup::parse("aliens"), None);
        assert_eq!(PedGroup::Police.permission(), "character.group.police");
    }

    #[test]
    fn character_rules_roundtrip() {
        let v = encode_character_rules(false, &[PedGroup::Police, PedGroup::Gangs]);
        assert_eq!(v, "game=0;locked=police,gangs");
        assert_eq!(
            decode_character_rules(&v),
            (false, vec![PedGroup::Police, PedGroup::Gangs])
        );
        assert_eq!(decode_character_rules("game=1;locked="), (true, vec![]));
        assert_eq!(decode_character_rules("garbage"), (true, vec![]));
    }

    #[test]
    fn search_filters_by_group_and_text() {
        let police = search(Some(PedGroup::Police), "");
        assert!(police.iter().all(|m| m.group == PedGroup::Police));
        assert!(!search(None, "male 1").is_empty());
    }
}
