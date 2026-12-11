//! This game's weapon items, and the FiveM (GTA V) weapon hashes resources still pass.
//!
//! The game knows weapons only by its own item hashes: 168 item definitions, read live on
//! 2026-12-10 from the item definition registry (`K:\AmericasM-tools\ida\weapon-re\item_probe.py`).
//! None of the GTA V weapon hashes exist here, so giving `WEAPON_PISTOL` (`0x1B06D571`) does
//! nothing in the engine. [`game_item_for`] turns such a hash into a real item of the same kind.
//! The items' names are not known; each alias points at the first item of its group.

/// What kind of weapon an item is (the item's weapon group, `joaat("group_<name>")`).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum WeaponGroup {
    Unarmed,
    Melee,
    Pistol,
    Revolver,
    Smg,
    Rifle,
    Shotgun,
    Sniper,
    Launcher,
    Heavy,
    Thrown,
    StunGun,
}

/// The game's weapon items by group (live read, 2026-12-10).
pub const GROUP_ITEMS: &[(WeaponGroup, &[u32])] = &[
    (
        WeaponGroup::Pistol,
        &[
            0x29EB_8AE0,
            0x362C_337E,
            0x5875_B5DC,
            0x58A6_DAA2,
            0x6370_1876,
            0x7F02_43FE,
            0x9FCA_D864,
            0xA0F6_D6A7,
            0xB46F_4EFE,
            0xCECD_88AB,
        ],
    ),
    (
        WeaponGroup::Revolver,
        &[
            0x40C2_BFB8,
            0x6390_0E61,
            0x796A_1F2A,
            0xA96D_4140,
            0xB094_2FB7,
        ],
    ),
    (
        WeaponGroup::Smg,
        &[
            0x241C_85A2,
            0x3B20_9582,
            0x42A2_194A,
            0x5EA6_E528,
            0x78F7_8BAD,
            0x817F_229B,
            0x9B87_7501,
            0xEDDA_1BF8,
        ],
    ),
    (
        WeaponGroup::Rifle,
        &[
            0x01B4_2DD9,
            0x1CDD_313E,
            0x298D_4E30,
            0x5694_B416,
            0x5DD5_E66D,
            0x7708_0F3E,
            0xA13B_CF8E,
            0xACBF_3E81,
            0xB371_B958,
            0xCF33_9C0D,
            0xD20C_3144,
            0xE685_E32F,
        ],
    ),
    (
        WeaponGroup::Shotgun,
        &[
            0x218C_BD7D,
            0x2E40_179C,
            0x3A7F_4DE1,
            0x6231_5124,
            0x6EE1_85AC,
            0x73C0_E6BD,
            0x8A47_693C,
            0xA4C5_1AAE,
            0xDD26_FA33,
            0xE33B_F980,
            0xF238_661C,
            0xF6A4_9C8C,
        ],
    ),
    (
        WeaponGroup::Sniper,
        &[
            0x13A8_DC79,
            0x2F82_4957,
            0x3DB0_3763,
            0xC4E9_D4ED,
            0xF6F0_83A9,
        ],
    ),
    (
        WeaponGroup::Launcher,
        &[
            0x1FEF_3CBD,
            0x5DDF_8E20,
            0x7115_D13A,
            0x9A60_5B86,
            0x9C77_67FE,
        ],
    ),
    (WeaponGroup::Heavy, &[0xD188_2243, 0xF2FB_85F4]),
    (
        WeaponGroup::Thrown,
        &[
            0x0015_E293,
            0x25EA_E03C,
            0x517A_B3F0,
            0x7834_603F,
            0x82AC_E2D4,
            0xB6BB_BE49,
            0xC24E_18BF,
        ],
    ),
    (WeaponGroup::StunGun, &[0xF591_E1D5]),
    (
        WeaponGroup::Melee,
        &[
            0x0208_AC5F,
            0x027D_F103,
            0x1D1E_ABBB,
            0x1F1A_340C,
            0x25DC_BACC,
            0x29E4_8687,
            0x2ADA_4BA0,
            0x2B14_D923,
            0x2EDA_FB4B,
            0x3043_58ED,
            0x3BB4_EDF6,
            0x3DEF_9F33,
            0x44B3_E022,
            0x4969_611C,
            0x5357_41A4,
            0x573F_E73A,
            0x57DF_654F,
            0x6531_E559,
            0x6B99_2EEE,
            0x6D3C_24F6,
            0x72E7_B75C,
            0x74FB_F8D2,
            0x7B80_6ACE,
            0x8A54_5EC9,
            0x8D61_85FC,
            0x92B2_4A47,
            0x98E7_9C22,
            0xA17B_7528,
            0xA856_495A,
            0xBB98_E9A9,
            0xC64C_C482,
            0xCD41_EFD4,
            0xD39B_ACD9,
            0xD5B2_8DE0,
            0xDC97_2F17,
            0xE957_8D10,
            0xEC26_DA4A,
            0xED6E_6008,
            0xF59F_9D17,
            0xFB1F_3128,
        ],
    ),
    (
        WeaponGroup::Unarmed,
        &[
            0x0567_1924,
            0x117C_38E9,
            0x3657_0765,
            0x49D2_7B05,
            0x51F4_6B13,
            0x5595_784F,
            0x7CE5_574E,
            0xAA9A_07A0,
            0xCA18_897A,
            0xD09C_7B82,
            0xE55C_5763,
            0xE7A0_6CE9,
            0xED1C_DFF9,
            0xF0C8_AEDA,
        ],
    ),
];

/// The pistol item verified live to be given and drawn (2026-12-10).
pub const DEFAULT_PISTOL_ITEM: u32 = 0x29EB_8AE0;

/// `joaat("weapon_unarmed")`: what the HUD shows for empty hands; not an item.
pub const GTA_UNARMED_HASH: u32 = 0xA271_9263;

/// Items held in the hand that are not weapons, by the name players type (`/gadget <name>`):
/// the game gives them with no ammo count (it refuses one), and they never hurt anyone.
pub const HANDHELD_ITEMS: &[(&str, u32)] = &[
    ("rod", 0xCCCA_787D),
    ("binoculars", 0xA120_AF7B),
    ("flashlight", 0xEBA4_BBDE),
];

/// Whether `hash` is one of [`HANDHELD_ITEMS`].
#[must_use]
pub fn is_handheld_item(hash: u32) -> bool {
    HANDHELD_ITEMS.iter().any(|&(_, h)| h == hash)
}

/// The handheld item a player named (`"binoculars"`, also `"binos"`, `"torch"` or `"fishing"`).
#[must_use]
pub fn handheld_item_named(name: &str) -> Option<u32> {
    let name = name.trim().to_ascii_lowercase();
    let name = match name.as_str() {
        "binos" | "binocular" => "binoculars",
        "torch" | "light" => "flashlight",
        "fishing" | "fishingrod" | "fishing_rod" => "rod",
        other => other,
    };
    HANDHELD_ITEMS
        .iter()
        .find(|&&(n, _)| n == name)
        .map(|&(_, h)| h)
}

/// FiveM / GTA V weapon hashes (`joaat("weapon_<name>")`) by the group they belong to. Melee and
/// thrown weapons are left out: which of this game's items is a knife or a grenade is not known.
const GTA_ALIASES: &[(WeaponGroup, &[u32])] = &[
    (
        WeaponGroup::Pistol,
        &[
            0x1B06_D571, // weapon_pistol
            0xBFE2_56D4, // weapon_pistol_mk2
            0x5EF9_FEC4, // weapon_combatpistol
            0x22D8_FE39, // weapon_appistol
            0x99AE_EB3B, // weapon_pistol50
            0xBFD2_1232, // weapon_snspistol
            0xD205_520E, // weapon_heavypistol
            0x0838_39C4, // weapon_vintagepistol
            0x2B5E_F5EC, // weapon_ceramicpistol
            0x97EA_20B8, // weapon_doubleaction
        ],
    ),
    (
        WeaponGroup::Revolver,
        &[
            0xC1B3_C3D1, // weapon_revolver
            0xCB96_392F, // weapon_revolver_mk2
            0xDC4D_B296, // weapon_marksmanpistol
        ],
    ),
    (
        WeaponGroup::Smg,
        &[
            0x1353_2244, // weapon_microsmg
            0x2BE6_766B, // weapon_smg
            0x78A9_7CD0, // weapon_smg_mk2
            0xEFE7_E2DF, // weapon_assaultsmg
            0x0A3D_4D34, // weapon_combatpdw
            0xDB1A_A450, // weapon_machinepistol
            0xBD24_8B55, // weapon_minismg
        ],
    ),
    (
        WeaponGroup::Rifle,
        &[
            0xBFEF_FF6D, // weapon_assaultrifle
            0x394F_415C, // weapon_assaultrifle_mk2
            0x83BF_0278, // weapon_carbinerifle
            0xFAD1_F1C9, // weapon_carbinerifle_mk2
            0xAF11_3F99, // weapon_advancedrifle
            0xC0A3_098D, // weapon_specialcarbine
            0x7F22_9F94, // weapon_bullpuprifle
            0x624F_E830, // weapon_compactrifle
            0x6101_2683, // weapon_gusenberg
            0x9D07_F764, // weapon_mg
            0x7FD6_2962, // weapon_combatmg
        ],
    ),
    (
        WeaponGroup::Shotgun,
        &[
            0x1D07_3A89, // weapon_pumpshotgun
            0x7846_A318, // weapon_sawnoffshotgun
            0xE284_C527, // weapon_assaultshotgun
            0x9D61_E50F, // weapon_bullpupshotgun
            0x3AAB_BBAA, // weapon_heavyshotgun
            0xEF95_1FBB, // weapon_dbshotgun
            0x12E8_2D3D, // weapon_autoshotgun
            0xA89C_B99E, // weapon_musket
        ],
    ),
    (
        WeaponGroup::Sniper,
        &[
            0x05FC_3C11, // weapon_sniperrifle
            0x0C47_2FE2, // weapon_heavysniper
            0xC734_385A, // weapon_marksmanrifle
            0x0A91_4799, // weapon_heavysniper_mk2
        ],
    ),
    (
        WeaponGroup::Launcher,
        &[
            0xB1CA_77B1, // weapon_rpg
            0xA284_510B, // weapon_grenadelauncher
            0x63AB_0442, // weapon_hominglauncher
            0x7F74_97E5, // weapon_firework
        ],
    ),
    (WeaponGroup::Heavy, &[0x42BF_8A85]),   // weapon_minigun
    (WeaponGroup::StunGun, &[0x3656_C8C1]), // weapon_stungun
];

fn find_group(table: &[(WeaponGroup, &[u32])], hash: u32) -> Option<WeaponGroup> {
    table
        .iter()
        .find(|(_, hashes)| hashes.contains(&hash))
        .map(|&(group, _)| group)
}

/// The group of one of this game's weapon items; `None` for anything else.
#[must_use]
pub fn item_group(item: u32) -> Option<WeaponGroup> {
    find_group(GROUP_ITEMS, item)
}

/// The group of a weapon hash: a game item, or a FiveM / GTA V weapon hash.
#[must_use]
pub fn weapon_group(hash: u32) -> Option<WeaponGroup> {
    item_group(hash).or_else(|| find_group(GTA_ALIASES, hash))
}

/// The game item to give for `hash`: a FiveM / GTA V weapon hash becomes the first item of its
/// group (the verified pistol for pistols); anything else is returned unchanged.
#[must_use]
pub fn game_item_for(hash: u32) -> u32 {
    if item_group(hash).is_some() {
        return hash;
    }
    match find_group(GTA_ALIASES, hash) {
        Some(WeaponGroup::Pistol) => DEFAULT_PISTOL_ITEM,
        Some(group) => GROUP_ITEMS
            .iter()
            .find(|(g, _)| *g == group)
            .and_then(|(_, items)| items.first().copied())
            .unwrap_or(hash),
        None => hash,
    }
}

/// Whether `hash` means empty hands: `0`, the HUD's unarmed hash, or an unarmed item.
#[must_use]
pub fn is_unarmed(hash: u32) -> bool {
    hash == 0 || hash == GTA_UNARMED_HASH || item_group(hash) == Some(WeaponGroup::Unarmed)
}

/// Whether `hash` is a close-range weapon (empty hands or a melee item).
#[must_use]
pub fn is_close_range(hash: u32) -> bool {
    is_unarmed(hash) || weapon_group(hash) == Some(WeaponGroup::Melee)
}

/// A gun that fires bullets through the engine's fire call (not thrown, launched or a stun gun).
pub fn is_firearm(hash: u32) -> bool {
    matches!(
        weapon_group(hash),
        Some(
            WeaponGroup::Pistol
                | WeaponGroup::Revolver
                | WeaponGroup::Smg
                | WeaponGroup::Rifle
                | WeaponGroup::Shotgun
                | WeaponGroup::Sniper
                | WeaponGroup::Heavy
        )
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handheld_items_are_named_and_never_weapons() {
        assert_eq!(handheld_item_named(" Binoculars "), Some(0xA120_AF7B));
        assert_eq!(handheld_item_named("torch"), Some(0xEBA4_BBDE));
        assert_eq!(handheld_item_named("fishing"), Some(0xCCCA_787D));
        assert_eq!(handheld_item_named("pistol"), None);
        for &(_, hash) in HANDHELD_ITEMS {
            assert!(is_handheld_item(hash));
            assert!(weapon_group(hash).is_none() && !is_firearm(hash));
        }
        assert!(!is_handheld_item(DEFAULT_PISTOL_ITEM) && !is_handheld_item(0));
    }

    #[test]
    fn firearms_are_the_bullet_guns() {
        assert!(is_firearm(DEFAULT_PISTOL_ITEM));
        assert!(
            is_firearm(0x1b06_d571),
            "the GTA pistol hash maps to the pistol"
        );
        assert!(!is_firearm(0));
        assert!(!is_firearm(0xA271_9263), "unarmed");
        assert!(!is_firearm(0x9999_9999), "unknown");
    }

    #[test]
    fn the_game_has_168_items_in_these_groups_and_no_gta_hash_among_them() {
        let all: Vec<u32> = GROUP_ITEMS
            .iter()
            .flat_map(|(_, h)| h.iter().copied())
            .collect();
        let mut dedup = all.clone();
        dedup.sort_unstable();
        dedup.dedup();
        assert_eq!(dedup.len(), all.len(), "an item is listed twice");
        // 168 definitions minus the 47 outside these groups (no group, three unnamed groups).
        assert_eq!(all.len(), 121);
        for (_, aliases) in GTA_ALIASES {
            for a in *aliases {
                assert!(item_group(*a).is_none(), "alias {a:08x} is a real item");
            }
        }
        assert!(item_group(GTA_UNARMED_HASH).is_none());
    }

    #[test]
    fn gta_weapon_hashes_become_real_items_of_the_same_kind() {
        assert_eq!(game_item_for(0x1B06_D571), DEFAULT_PISTOL_ITEM);
        assert_eq!(game_item_for(453_432_689), 0x29EB_8AE0);
        assert_eq!(
            item_group(game_item_for(0x83BF_0278)),
            Some(WeaponGroup::Rifle)
        );
        assert_eq!(
            item_group(game_item_for(0x1D07_3A89)),
            Some(WeaponGroup::Shotgun)
        );
        assert_eq!(
            item_group(game_item_for(0x3656_C8C1)),
            Some(WeaponGroup::StunGun)
        );
        // Real items and unknown hashes pass through.
        assert_eq!(game_item_for(0x6370_1876), 0x6370_1876);
        assert_eq!(game_item_for(0xDEAD_BEEF), 0xDEAD_BEEF);
        assert_eq!(game_item_for(0), 0);
    }

    #[test]
    fn unarmed_and_melee_are_close_range() {
        assert!(is_unarmed(0) && is_unarmed(GTA_UNARMED_HASH) && is_unarmed(0x0567_1924));
        assert!(!is_unarmed(DEFAULT_PISTOL_ITEM));
        assert!(is_close_range(0x0208_AC5F));
        assert!(!is_close_range(DEFAULT_PISTOL_ITEM) && !is_close_range(0x1B06_D571));
        assert_eq!(weapon_group(0x1B06_D571), Some(WeaponGroup::Pistol));
    }
}
