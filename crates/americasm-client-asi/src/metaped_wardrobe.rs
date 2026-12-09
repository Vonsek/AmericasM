//! Clean-room RAGE9 MetaPed wardrobe catalog, non-blocking async streaming/direct-equip queue,
//! body-layer-guarded removal, and pointer-validated body-shape slider application.
//!
//! All engine addresses are supplied dynamically via [`ResolvedMetaPedWardrobe`] (zero hardcoded
//! RVAs). Every pointer dereference is guarded by [`is_plausible_user_ptr`] and
//! [`is_readable_range`] so invalid pointers or despawned peds can never crash the host process.

#![deny(unsafe_op_in_unsafe_fn)]

use std::collections::HashMap;
use std::ptr;

use crate::discovery::{ResolvedMetaPedWardrobe, is_readable_range};

// ---------------------------------------------------------------------------
// Clean-room RAGE9 hashing primitives (MurmurHash3_x64_128 low 64 & joaat32)
// ---------------------------------------------------------------------------

/// Computes the 64-bit RAGE9 model key (`MurmurHash3_x64_128` low 64 bits, seed 0) of an ASCII
/// model name (lowercased, no NUL terminator).
pub fn murmur3_x64_128_lo(name: &str) -> u64 {
    const C1: u64 = 0x87c3_7b91_1142_53d5;
    const C2: u64 = 0x4cf5_ad43_2745_937f;

    #[inline]
    fn fmix64(mut k: u64) -> u64 {
        k ^= k >> 33;
        k = k.wrapping_mul(0xff51_afd7_ed55_8ccd);
        k ^= k >> 33;
        k = k.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
        k ^ (k >> 33)
    }

    let bytes: Vec<u8> = name.bytes().map(|b| b.to_ascii_lowercase()).collect();
    let len = bytes.len();
    let nblocks = len / 16;

    let mut h1: u64 = 0;
    let mut h2: u64 = 0;

    for i in 0..nblocks {
        let base = i * 16;
        let mut k1 = u64::from_le_bytes(bytes[base..base + 8].try_into().unwrap_or([0; 8]));
        let mut k2 = u64::from_le_bytes(bytes[base + 8..base + 16].try_into().unwrap_or([0; 8]));

        k1 = k1.wrapping_mul(C1).rotate_left(31).wrapping_mul(C2);
        h1 ^= k1;
        h1 = h1
            .rotate_left(27)
            .wrapping_add(h2)
            .wrapping_mul(5)
            .wrapping_add(0x52dc_e729);

        k2 = k2.wrapping_mul(C2).rotate_left(33).wrapping_mul(C1);
        h2 ^= k2;
        h2 = h2
            .rotate_left(31)
            .wrapping_add(h1)
            .wrapping_mul(5)
            .wrapping_add(0x3849_5ab5);
    }

    let tail = &bytes[nblocks * 16..];
    let mut k1: u64 = 0;
    let mut k2: u64 = 0;

    for (idx, &b) in tail.iter().enumerate() {
        if idx >= 8 {
            k2 ^= u64::from(b) << ((idx - 8) * 8);
        } else {
            k1 ^= u64::from(b) << (idx * 8);
        }
    }
    if tail.len() > 8 {
        k2 = k2.wrapping_mul(C2).rotate_left(33).wrapping_mul(C1);
        h2 ^= k2;
    }
    if !tail.is_empty() {
        k1 = k1.wrapping_mul(C1).rotate_left(31).wrapping_mul(C2);
        h1 ^= k1;
    }

    h1 ^= len as u64;
    h2 ^= len as u64;
    h1 = h1.wrapping_add(h2);
    h2 = h2.wrapping_add(h1);
    h1 = fmix64(h1);
    h2 = fmix64(h2);
    h1.wrapping_add(h2)
}

/// Computes the lowercase 32-bit Jenkins One-At-A-Time (`joaat`) hash used by MetaPed categories
/// and wardrobe identifiers.
pub fn joaat(s: &str) -> u32 {
    let mut h: u32 = 0;
    for b in s.bytes() {
        h = h.wrapping_add(u32::from(b.to_ascii_lowercase()));
        h = h.wrapping_add(h.wrapping_shl(10));
        h ^= h >> 6;
    }
    h = h.wrapping_add(h.wrapping_shl(3));
    h ^= h >> 11;
    h.wrapping_add(h.wrapping_shl(15))
}

// ---------------------------------------------------------------------------
// Curated Clean-Room MetaPed Base Models (10) & Wardrobe Catalog (111 items)
// ---------------------------------------------------------------------------

/// Gender classification for MetaPed models and wardrobe items.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum WardrobeGender {
    Male,
    Female,
    Any,
}

impl WardrobeGender {
    /// Returns `true` if an item with gender `self` can be equipped on a ped of `ped_gender`.
    #[inline]
    pub const fn matches(self, ped_gender: Self) -> bool {
        matches!(
            (self, ped_gender),
            (Self::Any, _)
                | (_, Self::Any)
                | (Self::Male, Self::Male)
                | (Self::Female, Self::Female)
        )
    }

    /// Short display badge for UI labels.
    #[inline]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Male => "Male",
            Self::Female => "Female",
            Self::Any => "Any",
        }
    }
}

/// Customizable MetaPed base ped model entry.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct BaseMetaPedModel {
    pub model_name: &'static str,
    pub display_name: &'static str,
    pub gender: WardrobeGender,
    pub model_key: u64,
}

/// 10 verified customizable Male & Female base MetaPed models (starting with `ag_beu_player01_m_00`
/// and `ag_beu_player02_f_00`, followed by additional MP/story/ambient MetaPed bases).
pub const BASE_METAPED_MODELS: &[BaseMetaPedModel] = &[
    BaseMetaPedModel {
        model_name: "ag_beu_player01_m_00",
        display_name: "MP Male 01 (Customizable)",
        gender: WardrobeGender::Male,
        model_key: 0x682F_7549_0EDA_43FB,
    },
    BaseMetaPedModel {
        model_name: "ag_beu_player02_f_00",
        display_name: "MP Female 02 (Customizable)",
        gender: WardrobeGender::Female,
        model_key: 0xFAAF_CB17_DB44_46FE,
    },
    BaseMetaPedModel {
        model_name: "ag_beu_player03_m_00",
        display_name: "MP Male 03 (Customizable)",
        gender: WardrobeGender::Male,
        model_key: 0x0439_4769_D393_0D70,
    },
    BaseMetaPedModel {
        model_name: "ag_tss_player01_m_00",
        display_name: "TSS Male 01 (Customizable)",
        gender: WardrobeGender::Male,
        model_key: 0x16B3_17AF_C9C8_EF3E,
    },
    BaseMetaPedModel {
        model_name: "ag_tss_player02_f_00",
        display_name: "TSS Female 02 (Customizable)",
        gender: WardrobeGender::Female,
        model_key: 0x7993_ED5C_A897_8529,
    },
    BaseMetaPedModel {
        model_name: "player_story000_00",
        display_name: "Story Protagonist Base",
        gender: WardrobeGender::Male,
        model_key: 0x6B13_B6B4_3F95_9856,
    },
    BaseMetaPedModel {
        model_name: "a_m_m_aa_corporate_formal_mixed_high_00",
        display_name: "Corporate Male (MetaPed)",
        gender: WardrobeGender::Male,
        model_key: 0x37E4_6824_DE00_01A9,
    },
    BaseMetaPedModel {
        model_name: "a_m_m_aa_bigshot_beachpop_mixed_high_00",
        display_name: "Beach Casual Male (MetaPed)",
        gender: WardrobeGender::Male,
        model_key: 0x32ED_CFD0_1740_03E8,
    },
    BaseMetaPedModel {
        model_name: "a_f_m_aa_corporate_formal_mixed_high_00",
        display_name: "Corporate Female (MetaPed)",
        gender: WardrobeGender::Female,
        model_key: 0x05FE_32FB_3876_D61D,
    },
    BaseMetaPedModel {
        model_name: "a_f_m_aa_touristhigh_mixed_mixed_high_00",
        display_name: "Casual Female (MetaPed)",
        gender: WardrobeGender::Female,
        model_key: 0x7CA6_31FE_DD1F_9B70,
    },
];

/// Returns the catalog gender for a known `model_key`, defaulting to [`WardrobeGender::Any`].
pub fn model_gender(model_key: u64) -> WardrobeGender {
    BASE_METAPED_MODELS
        .iter()
        .find(|m| m.model_key == model_key)
        .map_or(WardrobeGender::Any, |m| m.gender)
}

/// Wardrobe slot category in the Character Creator and direct-equip catalog.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum WardrobeSlot {
    Hair,
    FacialHair,
    Eyebrows,
    HairColor,
    Top,
    Pants,
    Shoes,
    Accessory,
}

/// Single verified 32-bit RAGE9 MetaPed wardrobe item.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct WardrobeItem {
    pub hash: u32,
    pub gender: WardrobeGender,
    pub slot: WardrobeSlot,
    pub sub_category: &'static str,
    pub display_name: &'static str,
}

/// All 111 curated PE/catalog-verified MetaPed wardrobe items across Hair (16), Facial Hair (16),
/// Eyebrows (5), Facial Hair & Brow Color (10), Tops/Jackets (16), Pants (16), Shoes (16), and
/// Hats/Glasses/Accessories (16).
pub const WARDROBE_CATALOG: &[WardrobeItem] = &[
    // --- Hair (16 items, Any) ---
    WardrobeItem { hash: 0xFBBF_3287, gender: WardrobeGender::Any, slot: WardrobeSlot::Hair, sub_category: "Hairstyles", display_name: "Angular Lines Buzz Cut" },
    WardrobeItem { hash: 0x0AD3_D798, gender: WardrobeGender::Any, slot: WardrobeSlot::Hair, sub_category: "Hairstyles", display_name: "Aqua Blue Twinkle Buzz Cut" },
    WardrobeItem { hash: 0x8EFB_448A, gender: WardrobeGender::Any, slot: WardrobeSlot::Hair, sub_category: "Hairstyles", display_name: "Backswept Mullet" },
    WardrobeItem { hash: 0x3CF0_7332, gender: WardrobeGender::Any, slot: WardrobeSlot::Hair, sub_category: "Hairstyles", display_name: "Backswept Spiky" },
    WardrobeItem { hash: 0x935C_3E48, gender: WardrobeGender::Any, slot: WardrobeSlot::Hair, sub_category: "Hairstyles", display_name: "Beachy Waves" },
    WardrobeItem { hash: 0x1037_C777, gender: WardrobeGender::Any, slot: WardrobeSlot::Hair, sub_category: "Hairstyles", display_name: "Beaded Cornrows Fade" },
    WardrobeItem { hash: 0x69D7_CBBD, gender: WardrobeGender::Any, slot: WardrobeSlot::Hair, sub_category: "Hairstyles", display_name: "Black Ear Web Buzz Cut" },
    WardrobeItem { hash: 0x9A1F_F76A, gender: WardrobeGender::Any, slot: WardrobeSlot::Hair, sub_category: "Hairstyles", display_name: "Black Parallel Bars Faux Hawk" },
    WardrobeItem { hash: 0xE6A5_5669, gender: WardrobeGender::Any, slot: WardrobeSlot::Hair, sub_category: "Hairstyles", display_name: "Black Web Fade & Mohawk" },
    WardrobeItem { hash: 0xAB8F_7BDD, gender: WardrobeGender::Any, slot: WardrobeSlot::Hair, sub_category: "Hairstyles", display_name: "Black Web Faux Hawk" },
    WardrobeItem { hash: 0x29C6_BDA7, gender: WardrobeGender::Any, slot: WardrobeSlot::Hair, sub_category: "Hairstyles", display_name: "Black-Blonde Ombre Web Skullet" },
    WardrobeItem { hash: 0x3F0A_22D4, gender: WardrobeGender::Any, slot: WardrobeSlot::Hair, sub_category: "Hairstyles", display_name: "Bleached Cobra Faux Hawk" },
    WardrobeItem { hash: 0x7C47_AE26, gender: WardrobeGender::Any, slot: WardrobeSlot::Hair, sub_category: "Hairstyles", display_name: "Bleached Flames Buzz Cut" },
    WardrobeItem { hash: 0x685F_13E9, gender: WardrobeGender::Any, slot: WardrobeSlot::Hair, sub_category: "Hairstyles", display_name: "Bleached Geo Diamond Faux Hawk" },
    WardrobeItem { hash: 0xFBE0_74E4, gender: WardrobeGender::Any, slot: WardrobeSlot::Hair, sub_category: "Hairstyles", display_name: "90s Beachy Waves" },
    WardrobeItem { hash: 0xB54C_9127, gender: WardrobeGender::Any, slot: WardrobeSlot::Hair, sub_category: "Hairstyles", display_name: "90s Preppy" },
    // --- Facial Hair / Beard (16 items, Male) ---
    WardrobeItem { hash: 0x8806_044F, gender: WardrobeGender::Male, slot: WardrobeSlot::FacialHair, sub_category: "Facial Hair", display_name: "5 O'Clock Shadow" },
    WardrobeItem { hash: 0x24CD_C4D4, gender: WardrobeGender::Male, slot: WardrobeSlot::FacialHair, sub_category: "Facial Hair", display_name: "Boxed Beard" },
    WardrobeItem { hash: 0x5245_9A07, gender: WardrobeGender::Male, slot: WardrobeSlot::FacialHair, sub_category: "Facial Hair", display_name: "Chevron Beardstache" },
    WardrobeItem { hash: 0x6731_42A6, gender: WardrobeGender::Male, slot: WardrobeSlot::FacialHair, sub_category: "Facial Hair", display_name: "Chevron Mustache" },
    WardrobeItem { hash: 0x1139_9DAC, gender: WardrobeGender::Male, slot: WardrobeSlot::FacialHair, sub_category: "Facial Hair", display_name: "Chevron Woodsprite" },
    WardrobeItem { hash: 0x04BC_FEF3, gender: WardrobeGender::Male, slot: WardrobeSlot::FacialHair, sub_category: "Facial Hair", display_name: "Circle Beard & Goatee" },
    WardrobeItem { hash: 0xE219_B9AD, gender: WardrobeGender::Male, slot: WardrobeSlot::FacialHair, sub_category: "Facial Hair", display_name: "Circle Beard & Growth" },
    WardrobeItem { hash: 0xB0AF_6339, gender: WardrobeGender::Male, slot: WardrobeSlot::FacialHair, sub_category: "Facial Hair", display_name: "Designer Stubble" },
    WardrobeItem { hash: 0xBA1E_795F, gender: WardrobeGender::Male, slot: WardrobeSlot::FacialHair, sub_category: "Facial Hair", display_name: "Door Knocker" },
    WardrobeItem { hash: 0x8C5B_9DDA, gender: WardrobeGender::Male, slot: WardrobeSlot::FacialHair, sub_category: "Facial Hair", display_name: "Friendly Mutton Chops" },
    WardrobeItem { hash: 0x0CB6_8EE6, gender: WardrobeGender::Male, slot: WardrobeSlot::FacialHair, sub_category: "Facial Hair", display_name: "Full Beard & Chin Puff" },
    WardrobeItem { hash: 0x6F65_5A02, gender: WardrobeGender::Male, slot: WardrobeSlot::FacialHair, sub_category: "Facial Hair", display_name: "Garibaldi" },
    WardrobeItem { hash: 0x96CA_28CB, gender: WardrobeGender::Male, slot: WardrobeSlot::FacialHair, sub_category: "Facial Hair", display_name: "Half Horseshoe & Chin Patch" },
    WardrobeItem { hash: 0x078C_943A, gender: WardrobeGender::Male, slot: WardrobeSlot::FacialHair, sub_category: "Facial Hair", display_name: "Half Horseshoe Mustache" },
    WardrobeItem { hash: 0x195A_26F5, gender: WardrobeGender::Male, slot: WardrobeSlot::FacialHair, sub_category: "Facial Hair", display_name: "Heavy Growth" },
    WardrobeItem { hash: 0x4398_7B75, gender: WardrobeGender::Male, slot: WardrobeSlot::FacialHair, sub_category: "Facial Hair", display_name: "Heavy Stubble" },
    // --- Eyebrows (5 items, Any) ---
    WardrobeItem { hash: 0x87DC_3486, gender: WardrobeGender::Any, slot: WardrobeSlot::Eyebrows, sub_category: "Eyebrows", display_name: "Black Gel" },
    WardrobeItem { hash: 0xC585_3363, gender: WardrobeGender::Any, slot: WardrobeSlot::Eyebrows, sub_category: "Eyebrows", display_name: "Clear Glossy Soap" },
    WardrobeItem { hash: 0x3FB3_91E1, gender: WardrobeGender::Any, slot: WardrobeSlot::Eyebrows, sub_category: "Eyebrows", display_name: "Pale Brown Gel" },
    WardrobeItem { hash: 0xFE41_A91E, gender: WardrobeGender::Any, slot: WardrobeSlot::Eyebrows, sub_category: "Eyebrows", display_name: "Ruby Red Gel" },
    WardrobeItem { hash: 0x299E_5342, gender: WardrobeGender::Any, slot: WardrobeSlot::Eyebrows, sub_category: "Eyebrows", display_name: "White Gel" },
    // --- Facial Hair & Brow Color (10 items, Any) ---
    WardrobeItem { hash: 0x37C7_EC24, gender: WardrobeGender::Any, slot: WardrobeSlot::HairColor, sub_category: "Facial Hair & Brow Color", display_name: "Balayage Blonde" },
    WardrobeItem { hash: 0x60F8_5E8E, gender: WardrobeGender::Any, slot: WardrobeSlot::HairColor, sub_category: "Facial Hair & Brow Color", display_name: "Blonde Ash" },
    WardrobeItem { hash: 0xCEA0_725E, gender: WardrobeGender::Any, slot: WardrobeSlot::HairColor, sub_category: "Facial Hair & Brow Color", display_name: "Blonde Balayage" },
    WardrobeItem { hash: 0xA1A0_5CA2, gender: WardrobeGender::Any, slot: WardrobeSlot::HairColor, sub_category: "Facial Hair & Brow Color", display_name: "Brown with Blonde Highlights" },
    WardrobeItem { hash: 0x2B79_10FF, gender: WardrobeGender::Any, slot: WardrobeSlot::HairColor, sub_category: "Facial Hair & Brow Color", display_name: "Copper Brown" },
    WardrobeItem { hash: 0xFE4C_15FC, gender: WardrobeGender::Any, slot: WardrobeSlot::HairColor, sub_category: "Facial Hair & Brow Color", display_name: "Dark Blonde Ombre" },
    WardrobeItem { hash: 0x76A7_0332, gender: WardrobeGender::Any, slot: WardrobeSlot::HairColor, sub_category: "Facial Hair & Brow Color", display_name: "Dark Brown" },
    WardrobeItem { hash: 0x3C48_1C27, gender: WardrobeGender::Any, slot: WardrobeSlot::HairColor, sub_category: "Facial Hair & Brow Color", display_name: "Dark Brown Variegated" },
    WardrobeItem { hash: 0x0F89_3530, gender: WardrobeGender::Any, slot: WardrobeSlot::HairColor, sub_category: "Facial Hair & Brow Color", display_name: "Dark Chestnut Brown" },
    WardrobeItem { hash: 0xE932_0A85, gender: WardrobeGender::Any, slot: WardrobeSlot::HairColor, sub_category: "Facial Hair & Brow Color", display_name: "Extra Light Blonde" },
    // --- Tops & Jackets (16 items: 8 Male, 8 Female) ---
    WardrobeItem { hash: 0xC04C_0DEC, gender: WardrobeGender::Male, slot: WardrobeSlot::Top, sub_category: "T-Shirts & Tops", display_name: "247 Big Chug T-Shirt (Light Pink)" },
    WardrobeItem { hash: 0xCF26_ABA1, gender: WardrobeGender::Male, slot: WardrobeSlot::Top, sub_category: "T-Shirts & Tops", display_name: "247 Chuggernaut T-Shirt (White)" },
    WardrobeItem { hash: 0x2468_B0C7, gender: WardrobeGender::Male, slot: WardrobeSlot::Top, sub_category: "Hoodies", display_name: "777 Hoodie (Black)" },
    WardrobeItem { hash: 0xA810_36B8, gender: WardrobeGender::Male, slot: WardrobeSlot::Top, sub_category: "Hoodies", display_name: "Abuse Hoodie (Off-White)" },
    WardrobeItem { hash: 0xD1D1_E5C2, gender: WardrobeGender::Male, slot: WardrobeSlot::Top, sub_category: "Hoodies", display_name: "Basic Zipped Hoodie (Dark Blue)" },
    WardrobeItem { hash: 0x0C6B_C76F, gender: WardrobeGender::Male, slot: WardrobeSlot::Top, sub_category: "Jackets & Coats", display_name: "Adorn Bomber Jacket (Black, Beige & Red)" },
    WardrobeItem { hash: 0xCC33_0494, gender: WardrobeGender::Male, slot: WardrobeSlot::Top, sub_category: "Jackets & Coats", display_name: "AES Bomber Jacket (Black)" },
    WardrobeItem { hash: 0x0A9E_B194, gender: WardrobeGender::Male, slot: WardrobeSlot::Top, sub_category: "Jackets & Coats", display_name: "Benefactor Denim Jacket (Dark Faded Indigo)" },
    WardrobeItem { hash: 0xC289_6A70, gender: WardrobeGender::Female, slot: WardrobeSlot::Top, sub_category: "T-Shirts & Tops", display_name: "247 Big Chug T-Shirt (Light Pink)" },
    WardrobeItem { hash: 0x7B58_5C0F, gender: WardrobeGender::Female, slot: WardrobeSlot::Top, sub_category: "T-Shirts & Tops", display_name: "247 Chuggernaut T-Shirt (White)" },
    WardrobeItem { hash: 0x7ED8_F429, gender: WardrobeGender::Female, slot: WardrobeSlot::Top, sub_category: "Hoodies", display_name: "Baddie Cropped Hoodie (Light Gray)" },
    WardrobeItem { hash: 0xF183_CFBF, gender: WardrobeGender::Female, slot: WardrobeSlot::Top, sub_category: "Hoodies", display_name: "Baddie Zipped Hoodie (Cornflower Blue)" },
    WardrobeItem { hash: 0x1BE2_FD88, gender: WardrobeGender::Female, slot: WardrobeSlot::Top, sub_category: "Hoodies", display_name: "Basic Zipped Hoodie (Gray Heather)" },
    WardrobeItem { hash: 0x315C_9C28, gender: WardrobeGender::Female, slot: WardrobeSlot::Top, sub_category: "Jackets & Coats", display_name: "Andy's Biker Jacket (Black Leather)" },
    WardrobeItem { hash: 0xBD12_0A32, gender: WardrobeGender::Female, slot: WardrobeSlot::Top, sub_category: "Jackets & Coats", display_name: "Anna Rex Frayed Jacket (Faded Indigo)" },
    WardrobeItem { hash: 0x397A_0304, gender: WardrobeGender::Female, slot: WardrobeSlot::Top, sub_category: "Jackets & Coats", display_name: "Baddie Cropped Denim Jacket (Faded Black)" },
    // --- Pants (16 items: 8 Male, 8 Female) ---
    WardrobeItem { hash: 0x9D58_B3A0, gender: WardrobeGender::Male, slot: WardrobeSlot::Pants, sub_category: "Pants", display_name: "AAA Track Pants (Black)" },
    WardrobeItem { hash: 0x0A2F_89BC, gender: WardrobeGender::Male, slot: WardrobeSlot::Pants, sub_category: "Pants", display_name: "Bigness Popper Joggers (Blue & Cinnamon)" },
    WardrobeItem { hash: 0x239B_E3CC, gender: WardrobeGender::Male, slot: WardrobeSlot::Pants, sub_category: "Pants", display_name: "Classic Joggers (Black)" },
    WardrobeItem { hash: 0x9189_88BB, gender: WardrobeGender::Male, slot: WardrobeSlot::Pants, sub_category: "Pants", display_name: "Cuffed Joggers (Black)" },
    WardrobeItem { hash: 0x3177_DB2B, gender: WardrobeGender::Male, slot: WardrobeSlot::Pants, sub_category: "Pants", display_name: "Cuffed Sweatpants (Dark Blue)" },
    WardrobeItem { hash: 0x1B3B_55D9, gender: WardrobeGender::Male, slot: WardrobeSlot::Pants, sub_category: "Pants", display_name: "Distressed Leather Jeans (Black)" },
    WardrobeItem { hash: 0x6FA7_2E98, gender: WardrobeGender::Male, slot: WardrobeSlot::Pants, sub_category: "Pants", display_name: "Distressed Regular Fit Jeans (Sand Wash)" },
    WardrobeItem { hash: 0x22E2_568E, gender: WardrobeGender::Male, slot: WardrobeSlot::Pants, sub_category: "Pants", display_name: "Distressed Slim Fit Jeans (Raw Indigo)" },
    WardrobeItem { hash: 0x0161_CA1E, gender: WardrobeGender::Female, slot: WardrobeSlot::Pants, sub_category: "Pants", display_name: "Adorn Baggy Jeans (Light Gray Paisley)" },
    WardrobeItem { hash: 0x97B2_9BB9, gender: WardrobeGender::Female, slot: WardrobeSlot::Pants, sub_category: "Pants", display_name: "Baggy Cargo Jeans (Indigo & Silver)" },
    WardrobeItem { hash: 0xE088_AD64, gender: WardrobeGender::Female, slot: WardrobeSlot::Pants, sub_category: "Pants", display_name: "Baggy Cargos (Black)" },
    WardrobeItem { hash: 0x0FB3_0FE7, gender: WardrobeGender::Female, slot: WardrobeSlot::Pants, sub_category: "Pants", display_name: "Baggy Jeans (Black Leather)" },
    WardrobeItem { hash: 0xD4FE_0A26, gender: WardrobeGender::Female, slot: WardrobeSlot::Pants, sub_category: "Pants", display_name: "Bigness Popper Joggers (Blue & Cinnamon)" },
    WardrobeItem { hash: 0xF1C8_56BD, gender: WardrobeGender::Female, slot: WardrobeSlot::Pants, sub_category: "Pants", display_name: "Broker Joggers (Light Gray Heather)" },
    WardrobeItem { hash: 0x0527_B547, gender: WardrobeGender::Female, slot: WardrobeSlot::Pants, sub_category: "Pants", display_name: "Cuffed Joggers (Black)" },
    WardrobeItem { hash: 0x9983_4301, gender: WardrobeGender::Female, slot: WardrobeSlot::Pants, sub_category: "Pants", display_name: "Cuffed Sweatpants (Dark Gray Heather)" },
    // --- Shoes (16 items: 8 Male, 8 Female) ---
    WardrobeItem { hash: 0x32ED_DEE1, gender: WardrobeGender::Male, slot: WardrobeSlot::Shoes, sub_category: "Shoes", display_name: "Aged Eris Rook 1 High (Navy & White)" },
    WardrobeItem { hash: 0xB4C7_E277, gender: WardrobeGender::Male, slot: WardrobeSlot::Shoes, sub_category: "Shoes", display_name: "Ankle Cushion Logger Boots (Black)" },
    WardrobeItem { hash: 0xC736_956B, gender: WardrobeGender::Male, slot: WardrobeSlot::Shoes, sub_category: "Shoes", display_name: "Basic Cross Trainers (Beige & Red)" },
    WardrobeItem { hash: 0x7A64_625A, gender: WardrobeGender::Male, slot: WardrobeSlot::Shoes, sub_category: "Shoes", display_name: "Basic Slides (Black & White Checked)" },
    WardrobeItem { hash: 0x8CDE_9F61, gender: WardrobeGender::Male, slot: WardrobeSlot::Shoes, sub_category: "Shoes", display_name: "Basketball Low Tops (Black & White)" },
    WardrobeItem { hash: 0xAA78_111C, gender: WardrobeGender::Male, slot: WardrobeSlot::Shoes, sub_category: "Shoes", display_name: "Bocadillos Flip Flops (Yellow & Blue)" },
    WardrobeItem { hash: 0x3DBB_2BBA, gender: WardrobeGender::Male, slot: WardrobeSlot::Shoes, sub_category: "Shoes", display_name: "Canvas High Tops (Tiger Camo)" },
    WardrobeItem { hash: 0x3EC9_2954, gender: WardrobeGender::Male, slot: WardrobeSlot::Shoes, sub_category: "Shoes", display_name: "Canvas Low Tops (Almond)" },
    WardrobeItem { hash: 0x402A_97EB, gender: WardrobeGender::Female, slot: WardrobeSlot::Shoes, sub_category: "Shoes", display_name: "Aged Eris Rook 1 High (Blue & White)" },
    WardrobeItem { hash: 0xAF3B_792A, gender: WardrobeGender::Female, slot: WardrobeSlot::Shoes, sub_category: "Shoes", display_name: "Ankle Cushion Logger Boots (Black)" },
    WardrobeItem { hash: 0xABDD_BA20, gender: WardrobeGender::Female, slot: WardrobeSlot::Shoes, sub_category: "Shoes", display_name: "Ankle Strap Stilettos (Black Diamante)" },
    WardrobeItem { hash: 0xD59D_86AE, gender: WardrobeGender::Female, slot: WardrobeSlot::Shoes, sub_category: "Shoes", display_name: "Ankle Work Boots (Black)" },
    WardrobeItem { hash: 0x6752_9CC3, gender: WardrobeGender::Female, slot: WardrobeSlot::Shoes, sub_category: "Shoes", display_name: "Ballet Flats (Black Mesh)" },
    WardrobeItem { hash: 0xFCB8_2413, gender: WardrobeGender::Female, slot: WardrobeSlot::Shoes, sub_category: "Shoes", display_name: "Basic Cross Trainers (Beige & Red)" },
    WardrobeItem { hash: 0xB3F2_6C1D, gender: WardrobeGender::Female, slot: WardrobeSlot::Shoes, sub_category: "Shoes", display_name: "Basic Slides (Black & White Paisley)" },
    WardrobeItem { hash: 0x43AC_F15D, gender: WardrobeGender::Female, slot: WardrobeSlot::Shoes, sub_category: "Shoes", display_name: "Basketball Low Tops (Almond & White)" },
    // --- Hats, Glasses & Accessories (16 items: 8 Male, 8 Female) ---
    WardrobeItem { hash: 0xED84_3525, gender: WardrobeGender::Male, slot: WardrobeSlot::Accessory, sub_category: "Hats & Caps", display_name: "'J' Baseball Cap (Vibrant Magenta)" },
    WardrobeItem { hash: 0x35D3_D400, gender: WardrobeGender::Male, slot: WardrobeSlot::Accessory, sub_category: "Hats & Caps", display_name: "Adorn Tied Bandana (Black Paisley)" },
    WardrobeItem { hash: 0xA71F_3E5D, gender: WardrobeGender::Male, slot: WardrobeSlot::Accessory, sub_category: "Hats & Caps", display_name: "Aimtru Boonie Hat (Black)" },
    WardrobeItem { hash: 0x6E2A_9DB7, gender: WardrobeGender::Female, slot: WardrobeSlot::Accessory, sub_category: "Hats & Caps", display_name: "'L' Baseball Cap (Light Teal)" },
    WardrobeItem { hash: 0x09E2_13DE, gender: WardrobeGender::Female, slot: WardrobeSlot::Accessory, sub_category: "Hats & Caps", display_name: "Aimtru Boonie Hat (Black)" },
    WardrobeItem { hash: 0x49E1_B68A, gender: WardrobeGender::Female, slot: WardrobeSlot::Accessory, sub_category: "Hats & Caps", display_name: "Akedo Bucket Hat (Retro Pixelated)" },
    WardrobeItem { hash: 0x614A_7A58, gender: WardrobeGender::Male, slot: WardrobeSlot::Accessory, sub_category: "Glasses", display_name: "Browline Shades (Black)" },
    WardrobeItem { hash: 0x063F_058E, gender: WardrobeGender::Male, slot: WardrobeSlot::Accessory, sub_category: "Glasses", display_name: "Classic Aviators (Gold & Purple)" },
    WardrobeItem { hash: 0x4DE8_A2C7, gender: WardrobeGender::Male, slot: WardrobeSlot::Accessory, sub_category: "Glasses", display_name: "Curved Wrap Shades (Black)" },
    WardrobeItem { hash: 0xAA43_93DC, gender: WardrobeGender::Female, slot: WardrobeSlot::Accessory, sub_category: "Glasses", display_name: "Butterfly Shades (Black)" },
    WardrobeItem { hash: 0x25AC_7B5A, gender: WardrobeGender::Female, slot: WardrobeSlot::Accessory, sub_category: "Glasses", display_name: "Cat Eye Shades (Black)" },
    WardrobeItem { hash: 0xE9B9_82D4, gender: WardrobeGender::Female, slot: WardrobeSlot::Accessory, sub_category: "Glasses", display_name: "Donnie's Aviators (Gold & Yellow)" },
    WardrobeItem { hash: 0x0EB4_140C, gender: WardrobeGender::Male, slot: WardrobeSlot::Accessory, sub_category: "Necklaces & Chains", display_name: "Chunky Curb Chain (Platinum)" },
    WardrobeItem { hash: 0x7394_658E, gender: WardrobeGender::Male, slot: WardrobeSlot::Accessory, sub_category: "Necklaces & Chains", display_name: "Classic Cuban Chain (Gold)" },
    WardrobeItem { hash: 0x2C07_2DCD, gender: WardrobeGender::Female, slot: WardrobeSlot::Accessory, sub_category: "Necklaces & Chains", display_name: "Bead Choker (Monochrome)" },
    WardrobeItem { hash: 0x4472_1EF4, gender: WardrobeGender::Female, slot: WardrobeSlot::Accessory, sub_category: "Necklaces & Chains", display_name: "Beaded Choker (Black & Teal)" },
];

/// Returns all verified wardrobe items matching `slot` and `gender`.
pub fn items_for_slot_and_gender(
    slot: WardrobeSlot,
    gender: WardrobeGender,
) -> Vec<&'static WardrobeItem> {
    WARDROBE_CATALOG
        .iter()
        .filter(|item| item.slot == slot && item.gender.matches(gender))
        .collect()
}

/// Counts verified wardrobe items matching `slot` and `gender` without allocating.
pub fn count_for_slot_and_gender(slot: WardrobeSlot, gender: WardrobeGender) -> usize {
    WARDROBE_CATALOG
        .iter()
        .filter(|item| item.slot == slot && item.gender.matches(gender))
        .count()
}

/// Returns the `index`-th item (0-based) for `(slot, gender)` without allocating.
pub fn item_at_slot_and_gender(
    slot: WardrobeSlot,
    gender: WardrobeGender,
    index: usize,
) -> Option<&'static WardrobeItem> {
    WARDROBE_CATALOG
        .iter()
        .filter(|item| item.slot == slot && item.gender.matches(gender))
        .nth(index)
}

/// Looks up a catalog item by its 32-bit RAGE9 wardrobe item hash.
pub fn find_item_by_hash(hash: u32) -> Option<&'static WardrobeItem> {
    if hash == 0 {
        return None;
    }
    WARDROBE_CATALOG.iter().find(|item| item.hash == hash)
}

// ---------------------------------------------------------------------------
// Protected Base Body Categories & Body-Shape Control IDs
// ---------------------------------------------------------------------------

pub const CAT_BASETOPS: u32 = 0x3459_6CE1;
pub const CAT_BASEBOTTOMS: u32 = 0x4E34_7DC1;
pub const CAT_BODYUPPERS: u32 = 0x3817_131D;
pub const CAT_BODYLOWERS: u32 = 0x4492_5BFD;
pub const CAT_FULLBODY: u32 = 0xAC82_AD6B;
pub const CAT_HEADS: u32 = 0x378A_D10C;
pub const CAT_EYES: u32 = 0xEA24_B45E;
pub const CAT_TEETH: u32 = 0x96ED_AE5C;
pub const CAT_SKINTONE: u32 = 0x2B7F_9BC8;

/// Base skin/body categories that must NEVER be removed by wardrobe clear/strip operations.
pub const PROTECTED_BODY_CATEGORIES: &[u32] = &[
    CAT_BASETOPS,
    CAT_BASEBOTTOMS,
    CAT_BODYUPPERS,
    CAT_BODYLOWERS,
    CAT_FULLBODY,
    CAT_HEADS,
    CAT_EYES,
    CAT_TEETH,
    CAT_SKINTONE,
];

/// Non-covering accessory categories safe to clear even if a ped lacks `basetops`/`basebottoms`.
pub const SAFE_ACCESSORY_ONLY_CATEGORIES: &[u32] = &[
    0x9925_C067, // hats (joaat("hats"))
    0x5E47_CA60, // glasses (joaat("glasses"))
    0x7A96_FACA, // eyewear
    0x5FC2_9285, // necklaces / jewelry
];

/// Returns `true` if `cat` is a protected base body/skin category that must never be removed.
#[inline]
pub fn is_protected_body_category(cat: u32) -> bool {
    PROTECTED_BODY_CATEGORIES.contains(&cat)
}

/// Returns `true` if the ped currently wears base body layers (`basetops`+`basebottoms` or
/// `bodyuppers`+`bodylowers`), meaning outer clothing can be safely stripped without hollow gaps.
pub fn has_base_body_layers(worn_categories: &[u32]) -> bool {
    let has_base_pair =
        worn_categories.contains(&CAT_BASETOPS) && worn_categories.contains(&CAT_BASEBOTTOMS);
    let has_body_pair =
        worn_categories.contains(&CAT_BODYUPPERS) && worn_categories.contains(&CAT_BODYLOWERS);
    has_base_pair || has_body_pair
}

/// Filters `requested` category hashes through the critical body-layer guard:
/// - Never includes any [`PROTECTED_BODY_CATEGORIES`].
/// - If the ped lacks both `basetops`+`basebottoms` and `bodyuppers`+`bodylowers`, only allows
///   known accessory categories so outer garments are never stripped into an invisible torso/legs.
pub fn filter_safe_remove_categories(requested: &[u32], worn_categories: &[u32]) -> Vec<u32> {
    let can_strip_covering = has_base_body_layers(worn_categories);
    let mut out = Vec::with_capacity(requested.len());
    for &cat in requested {
        if cat == 0 || is_protected_body_category(cat) {
            continue;
        }
        if !can_strip_covering && !SAFE_ACCESSORY_ONLY_CATEGORIES.contains(&cat) {
            continue;
        }
        if !out.contains(&cat) {
            out.push(cat);
        }
    }
    out
}

/// Body-shape parameter store control IDs (`type == 0x2DEEFADD`).
pub const CTRL_CHEST_FAT_MORE: u32 = 0xFBC1_8785;
pub const CTRL_CHEST_FAT_LESS: u32 = 0x4716_4EB7;
pub const CTRL_CHEST_MUSCLE: u32 = 0xF8CA_1901;
pub const CTRL_BELLY_FAT_MORE: u32 = 0xEFC8_58C0;
pub const CTRL_BELLY_FAT_LESS: u32 = 0x74A5_940E;
pub const CTRL_BELLY_MUSCLE: u32 = 0x860A_629A;
pub const CTRL_HIP_FAT_MORE: u32 = 0x0978_BF99;
pub const CTRL_HIP_FAT_LESS: u32 = 0x596B_89F1;
pub const CTRL_HIP_WIDTH: u32 = 0x6C83_D62B;
pub const CTRL_THIGH_MUSCLE: u32 = 0x9E37_DC2E;
pub const CTRL_SHOULDER_MUSCLE: u32 = 0xAB82_DA7B;
pub const CTRL_BICEPS: u32 = 0xC0FD_5915;
pub const CTRL_BACK_MUSCLE: u32 = 0x083E_8443;

/// Safe minimum and maximum range for `body_set_control_param`.
pub const BODY_SLIDER_MIN: f32 = -0.5;
pub const BODY_SLIDER_MAX: f32 = 1.5;

/// Clamps a body-shape slider to `[-0.5, 1.5]`, returning `None` for NaN/Inf.
#[inline]
pub fn clamp_body_slider(v: f32) -> Option<f32> {
    v.is_finite().then(|| v.clamp(BODY_SLIDER_MIN, BODY_SLIDER_MAX))
}

/// Encodes an optional body-shape morph float (`[-0.5, +1.5]` in 0.1 steps) into a compact `u8`
/// (`0` = default/`None`, `1..=21` = `-0.5..=+1.5`) for zero-breakage multiplayer & SQLite sync.
pub fn encode_body_slider_u8(v: Option<f32>) -> u8 {
    let Some(clamped) = v.and_then(clamp_body_slider) else {
        return 0;
    };
    if clamped.abs() < 0.01 {
        return 0;
    }
    let step = ((clamped - BODY_SLIDER_MIN) * 10.0).round() as i32;
    (step.clamp(0, 20) + 1) as u8
}

/// Decodes a compact `u8` encoded by [`encode_body_slider_u8`] back into an optional `[-0.5, +1.5]` float.
pub fn decode_body_slider_u8(raw: u8) -> Option<f32> {
    if raw == 0 || raw > 21 {
        return None;
    }
    let val = (((i32::from(raw) - 1) as f32) * 0.1 + BODY_SLIDER_MIN) * 10.0;
    let rounded = val.round() / 10.0;
    if rounded.abs() < 0.01 {
        None
    } else {
        Some(rounded.clamp(BODY_SLIDER_MIN, BODY_SLIDER_MAX))
    }
}

/// Optional body-shape morph sliders (`[-0.5, 1.5]`, `None` = unchanged).
#[derive(Copy, Clone, Debug, Default, PartialEq)]
pub struct BodyShapeSliders {
    pub chest: Option<f32>,
    pub belly: Option<f32>,
    pub muscle: Option<f32>,
    pub hip: Option<f32>,
    pub shoulder: Option<f32>,
}

impl BodyShapeSliders {
    /// Returns `true` if at least one finite slider is requested.
    pub fn has_any(&self) -> bool {
        self.chest.and_then(clamp_body_slider).is_some()
            || self.belly.and_then(clamp_body_slider).is_some()
            || self.muscle.and_then(clamp_body_slider).is_some()
            || self.hip.and_then(clamp_body_slider).is_some()
            || self.shoulder.and_then(clamp_body_slider).is_some()
    }

    /// Expands the high-level sliders into `(control_id, clamped_value)` pairs for
    /// `body_set_control_param`.
    pub fn to_control_pairs(&self) -> Vec<(u32, f32)> {
        let mut pairs = Vec::with_capacity(10);
        if let Some(v) = self.chest.and_then(clamp_body_slider) {
            if v >= 0.0 {
                pairs.push((CTRL_CHEST_FAT_MORE, v));
                pairs.push((CTRL_CHEST_FAT_LESS, 0.0));
            } else {
                pairs.push((CTRL_CHEST_FAT_MORE, 0.0));
                pairs.push((CTRL_CHEST_FAT_LESS, -v));
            }
        }
        if let Some(v) = self.belly.and_then(clamp_body_slider) {
            if v >= 0.0 {
                pairs.push((CTRL_BELLY_FAT_MORE, v));
                pairs.push((CTRL_BELLY_FAT_LESS, 0.0));
            } else {
                pairs.push((CTRL_BELLY_FAT_MORE, 0.0));
                pairs.push((CTRL_BELLY_FAT_LESS, -v));
            }
        }
        if let Some(v) = self.muscle.and_then(clamp_body_slider) {
            pairs.push((CTRL_CHEST_MUSCLE, v));
            pairs.push((CTRL_BELLY_MUSCLE, v));
            pairs.push((CTRL_BICEPS, v));
            pairs.push((CTRL_BACK_MUSCLE, v));
            pairs.push((CTRL_THIGH_MUSCLE, v));
        }
        if let Some(v) = self.hip.and_then(clamp_body_slider) {
            if v >= 0.0 {
                pairs.push((CTRL_HIP_FAT_MORE, v));
                pairs.push((CTRL_HIP_FAT_LESS, 0.0));
            } else {
                pairs.push((CTRL_HIP_FAT_MORE, 0.0));
                pairs.push((CTRL_HIP_FAT_LESS, -v));
            }
            pairs.push((CTRL_HIP_WIDTH, v));
        }
        if let Some(v) = self.shoulder.and_then(clamp_body_slider) {
            pairs.push((CTRL_SHOULDER_MUSCLE, v));
        }
        pairs
    }
}

// ---------------------------------------------------------------------------
// ABI Structs (16-byte aligned Key & Pos4, 32-byte zeroed Delegate)
// ---------------------------------------------------------------------------

/// 16-byte aligned MetaPed 12-byte asset key buffer.
#[repr(C, align(16))]
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct AlignedKey16 {
    pub bytes: [u8; 16],
}

/// 16-byte aligned 4-float position vector required by `metaped_request_asset` (`vmovaps`).
#[repr(C, align(16))]
#[derive(Copy, Clone, Debug, Default)]
pub struct AlignedPos4 {
    pub xyzw: [f32; 4],
}

impl AlignedPos4 {
    #[inline]
    pub const fn from_xyz(pos: [f32; 3]) -> Self {
        Self {
            xyzw: [pos[0], pos[1], pos[2], 0.0],
        }
    }
}

/// Zeroed 32-byte RAGE9 delegate (`{ ctx, invoke, copy, destroy }`).
#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct RageDelegate {
    pub ctx: usize,
    pub invoke: usize,
    pub copy: usize,
    pub destroy: usize,
}

/// Category hash slice passed to `metaped_remove_categories`.
#[repr(C)]
#[derive(Copy, Clone, Debug)]
struct CategorySlice {
    ptr: *const u32,
    count: u32,
    pad: u32,
}

/// Worn component descriptor read safely from `CMetaPed`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct WornComponent {
    pub item_hash: u32,
    pub category_hash: u32,
}

// ---------------------------------------------------------------------------
// Pointer Validation & Safe Engine Helpers
// ---------------------------------------------------------------------------

const MIN_USER_PTR: usize = 0x0000_0000_0001_0000;
const MAX_USER_PTR: usize = 0x0000_7FFF_FFFF_0000;

const PED_MODEL_INFO_OFF: usize = 0x20;
const PED_ECS_HANDLE_OFF: usize = 0x9C;
const MODEL_INFO_GENDER_HASH_OFF: usize = 0x264;
const GENDER_MALE_HASH: u32 = 0xF6A7_0676;

const METAPED_COMP_COUNT_OFF: usize = 0x160;
const METAPED_COMP_BLOCKS_OFF: usize = 0x168;
const METAPED_MAX_COMPONENTS: usize = 512;

/// Returns `true` if `addr` is inside the canonical Windows x64 user-space range.
#[inline]
pub const fn is_plausible_user_ptr(addr: usize) -> bool {
    addr >= MIN_USER_PTR && addr < MAX_USER_PTR
}

/// Resolves a function pointer `base + rva` and verifies the target prologue is readable.
#[inline]
fn resolve_fn_addr(base: usize, rva: Option<usize>) -> Option<usize> {
    let addr = base.checked_add(rva?)?;
    (is_plausible_user_ptr(addr) && is_readable_range(addr, 16)).then_some(addr)
}

/// Safely reads `(ecs_handle, gender_bit)` from a live `CPed*`, returning `None` if `ped_ptr` or
/// its `CBaseModelInfo*` is invalid or unreadable.
pub fn read_ped_ecs_and_gender(ped_ptr: usize) -> Option<(u32, u32)> {
    if !is_plausible_user_ptr(ped_ptr) || !is_readable_range(ped_ptr, PED_ECS_HANDLE_OFF + 4) {
        return None;
    }
    // SAFETY: `is_readable_range(ped_ptr, 0xA0)` verified committed readable memory.
    let (model_info, ecs_handle) = unsafe {
        let mi = ptr::read_unaligned((ped_ptr + PED_MODEL_INFO_OFF) as *const usize);
        let ecs = ptr::read_unaligned((ped_ptr + PED_ECS_HANDLE_OFF) as *const u32);
        (mi, ecs)
    };
    if !is_plausible_user_ptr(model_info)
        || !is_readable_range(model_info, MODEL_INFO_GENDER_HASH_OFF + 4)
    {
        return None;
    }
    // SAFETY: `is_readable_range(model_info, 0x268)` verified committed readable memory.
    let gender_hash =
        unsafe { ptr::read_unaligned((model_info + MODEL_INFO_GENDER_HASH_OFF) as *const u32) };
    let gender_bit = u32::from(gender_hash != 0 && gender_hash != GENDER_MALE_HASH);
    Some((ecs_handle, gender_bit))
}

/// Safely inspects all currently worn `CMetaPed` components on `ped_ptr`.
pub fn inspect_worn_components(
    base: usize,
    resolved: &ResolvedMetaPedWardrobe,
    ped_ptr: usize,
) -> Vec<WornComponent> {
    let Some((ecs_handle, _)) = read_ped_ecs_and_gender(ped_ptr) else {
        return Vec::new();
    };
    let Some(get_meta_addr) = resolve_fn_addr(base, resolved.ped_comp_variation_get) else {
        return Vec::new();
    };
    type GetMetaPedFn = unsafe extern "C" fn(u32) -> usize;
    // SAFETY: `get_meta_addr` resolved from verified AOB and verified readable.
    let get_meta: GetMetaPedFn = unsafe { std::mem::transmute(get_meta_addr) };
    // SAFETY: `ecs_handle` read from validated `CPed*`.
    let meta = unsafe { get_meta(ecs_handle) };
    if !is_plausible_user_ptr(meta) || !is_readable_range(meta, METAPED_COMP_BLOCKS_OFF + 8) {
        return Vec::new();
    }
    // SAFETY: `meta + 0x160` verified readable.
    let raw_count = unsafe { ptr::read_unaligned((meta + METAPED_COMP_COUNT_OFF) as *const u32) };
    let count = (raw_count as usize).min(METAPED_MAX_COMPONENTS);
    if count == 0 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let block_slot = meta + METAPED_COMP_BLOCKS_OFF + (i / 3) * 8;
        if !is_readable_range(block_slot, 8) {
            break;
        }
        // SAFETY: `block_slot` verified readable.
        let block = unsafe { ptr::read_unaligned(block_slot as *const usize) };
        if !is_plausible_user_ptr(block) {
            continue;
        }
        let entry = block + (i % 3) * 0x28;
        if !is_readable_range(entry, 0x10) {
            continue;
        }
        // SAFETY: `entry` verified readable.
        let def = unsafe { ptr::read_unaligned(entry as *const usize) };
        if !is_plausible_user_ptr(def) || !is_readable_range(def, 0x58) {
            continue;
        }
        // SAFETY: `def + 0x50..0x58` verified readable.
        let (item_hash, category_hash) = unsafe {
            (
                ptr::read_unaligned((def + 0x50) as *const u32),
                ptr::read_unaligned((def + 0x54) as *const u32),
            )
        };
        if item_hash != 0 {
            out.push(WornComponent {
                item_hash,
                category_hash,
            });
        }
    }
    out
}

/// Safely removes a single wardrobe item by hash, refusing to remove protected base body layers.
pub fn remove_item_guarded(
    base: usize,
    resolved: &ResolvedMetaPedWardrobe,
    ped_ptr: usize,
    item_hash: u32,
) -> bool {
    if item_hash == 0 {
        return false;
    }
    let Some((ecs_handle, _)) = read_ped_ecs_and_gender(ped_ptr) else {
        return false;
    };
    let Some(remove_addr) = resolve_fn_addr(base, resolved.metaped_remove_item) else {
        return false;
    };
    let worn = inspect_worn_components(base, resolved, ped_ptr);
    if let Some(comp) = worn.iter().find(|c| c.item_hash == item_hash)
        && is_protected_body_category(comp.category_hash)
    {
        return false;
    }
    type RemoveItemFn = unsafe extern "C" fn(u32, u32, u8);
    // SAFETY: `remove_addr` resolved from verified AOB and verified readable.
    let remove_fn: RemoveItemFn = unsafe { std::mem::transmute(remove_addr) };
    // SAFETY: `ecs_handle` read from validated `CPed*`, protected body layers already guarded.
    unsafe { remove_fn(ecs_handle, item_hash, 0) };
    true
}

/// Safely removes a set of wardrobe categories after filtering through the base body-layer guard.
pub fn remove_categories_guarded(
    base: usize,
    resolved: &ResolvedMetaPedWardrobe,
    ped_ptr: usize,
    categories: &[u32],
) -> usize {
    if categories.is_empty() || read_ped_ecs_and_gender(ped_ptr).is_none() {
        return 0;
    }
    let Some(remove_cats_addr) = resolve_fn_addr(base, resolved.metaped_remove_categories) else {
        return 0;
    };
    let worn_cats: Vec<u32> = inspect_worn_components(base, resolved, ped_ptr)
        .into_iter()
        .map(|c| c.category_hash)
        .collect();
    let safe_cats = filter_safe_remove_categories(categories, &worn_cats);
    if safe_cats.is_empty() {
        return 0;
    }
    let slice = CategorySlice {
        ptr: safe_cats.as_ptr(),
        count: safe_cats.len() as u32,
        pad: 0,
    };
    type RemoveCatsFn = unsafe extern "C" fn(usize, *const CategorySlice, *mut u8, u32);
    // SAFETY: `remove_cats_addr` resolved from verified AOB and verified readable.
    let remove_cats: RemoveCatsFn = unsafe { std::mem::transmute(remove_cats_addr) };
    // SAFETY: `ped_ptr` validated readable, `safe_cats` lives across the call, protected categories excluded.
    unsafe { remove_cats(ped_ptr, &slice, ptr::null_mut(), 0x1D) };
    safe_cats.len()
}

/// Safely resolves the body-shape parameter store pointer for `ped_ptr` using the 3 ECS component
/// type bytes (`g_body_comp_type1/2/3`) and `body_entity_from_ecs_id`.
fn resolve_body_param_store(
    base: usize,
    resolved: &ResolvedMetaPedWardrobe,
    ped_ptr: usize,
) -> Option<usize> {
    let (ecs_handle, _) = read_ped_ecs_and_gender(ped_ptr)?;
    let ent_from_ecs_addr = resolve_fn_addr(base, resolved.body_entity_from_ecs_id)?;
    let t1_addr = base.checked_add(resolved.g_body_comp_type1?)?;
    let t2_addr = base.checked_add(resolved.g_body_comp_type2?)?;
    let t3_addr = base.checked_add(resolved.g_body_comp_type3?)?;
    if !is_readable_range(t1_addr, 1)
        || !is_readable_range(t2_addr, 1)
        || !is_readable_range(t3_addr, 1)
    {
        return None;
    }
    // SAFETY: all 3 global component type byte addresses verified readable.
    let (t1, t2, t3) = unsafe {
        (
            ptr::read_unaligned(t1_addr as *const u8),
            ptr::read_unaligned(t2_addr as *const u8),
            ptr::read_unaligned(t3_addr as *const u8),
        )
    };

    type BodyEntFromEcsFn = unsafe extern "C" fn(u32) -> usize;
    // SAFETY: `ent_from_ecs_addr` resolved from verified AOB and verified readable.
    let body_ent_fn: BodyEntFromEcsFn = unsafe { std::mem::transmute(ent_from_ecs_addr) };
    // SAFETY: `ecs_handle` read from validated `CPed*`.
    let ent = unsafe { body_ent_fn(ecs_handle) };

    fn comp_lookup(obj: usize, ty: u8) -> Option<usize> {
        if !is_plausible_user_ptr(obj) {
            return None;
        }
        let table_off = 0x18usize.checked_add(usize::from(ty) * 6)?;
        if !is_readable_range(obj.checked_add(table_off)?, 6) {
            return None;
        }
        for k in 0..6usize {
            // SAFETY: `[obj + table_off, obj + table_off + 6)` verified readable.
            let slot = unsafe { ptr::read_unaligned((obj + table_off + k) as *const u8) };
            if slot != 0x1E {
                let ptr_addr = obj.checked_add(0xA0usize + usize::from(slot) * 8)?;
                if !is_readable_range(ptr_addr, 8) {
                    return None;
                }
                // SAFETY: `ptr_addr` verified readable.
                let comp = unsafe { ptr::read_unaligned(ptr_addr as *const usize) };
                return is_plausible_user_ptr(comp).then_some(comp);
            }
        }
        None
    }

    let x = comp_lookup(ent, t3)?;
    if !is_readable_range(x.checked_add(8)?, 8) {
        return None;
    }
    // SAFETY: `x + 8` verified readable.
    let obj = unsafe { ptr::read_unaligned((x + 8) as *const usize) };
    let a = comp_lookup(obj, t1)?;
    if !is_readable_range(a.checked_add(0x18)?, 8) {
        return None;
    }
    // SAFETY: `a + 0x18` verified readable.
    let c = unsafe { ptr::read_unaligned((a + 0x18) as *const usize) };
    if !is_plausible_user_ptr(c) {
        return None;
    }
    let idx_addr = c.checked_add(0xC0usize + usize::from(t2))?;
    if !is_readable_range(idx_addr, 1) {
        return None;
    }
    // SAFETY: `idx_addr` verified readable.
    let idx = unsafe { ptr::read_unaligned(idx_addr as *const u8) };
    if idx == 0xFF {
        return None;
    }
    let store_slot = c.checked_add(0x10usize + usize::from(idx) * 8)?;
    if !is_readable_range(store_slot, 8) {
        return None;
    }
    // SAFETY: `store_slot` verified readable.
    let store = unsafe { ptr::read_unaligned(store_slot as *const usize) };
    if !is_plausible_user_ptr(store) || !is_readable_range(store, 0xF0) {
        return None;
    }
    Some(store)
}

/// Safely applies body-shape sliders to `ped_ptr` via `body_set_control_param`.
/// Returns the number of controls applied (`0` if symbols/store are unavailable or ped invalid).
pub fn apply_body_shape_sliders(
    base: usize,
    resolved: &ResolvedMetaPedWardrobe,
    ped_ptr: usize,
    sliders: &BodyShapeSliders,
) -> usize {
    let pairs = sliders.to_control_pairs();
    if pairs.is_empty() {
        return 0;
    }
    let Some(set_param_addr) = resolve_fn_addr(base, resolved.body_set_control_param) else {
        return 0;
    };
    let Some(store) = resolve_body_param_store(base, resolved, ped_ptr) else {
        return 0;
    };
    type SetControlParamFn = unsafe extern "C" fn(usize, u32, f32);
    // SAFETY: `set_param_addr` resolved from verified AOB and verified readable.
    let set_param: SetControlParamFn = unsafe { std::mem::transmute(set_param_addr) };
    for &(ctrl_id, value) in &pairs {
        // SAFETY: `store` validated readable across the entire ECS chain, `value` clamped finite.
        unsafe { set_param(store, ctrl_id, value) };
    }
    pairs.len()
}

// ---------------------------------------------------------------------------
// Non-Blocking Async Streaming & Direct-Equip Queue (`MetaPedWardrobeManager`)
// ---------------------------------------------------------------------------

/// High-level wardrobe + body-shape application request for a local or remote ped.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WardrobeRequest {
    /// Non-zero 32-bit RAGE9 MetaPed wardrobe item hashes to stream & equip.
    pub items: Vec<u32>,
    /// Optional 32-bit item hashes to remove safely before equipping.
    pub remove_items: Vec<u32>,
    /// Optional category hashes to clear safely (body-layer-guarded) before equipping.
    pub remove_categories: Vec<u32>,
    /// Optional body-shape sliders (`chest`, `belly`, `muscle`, `hip`, `shoulder`).
    pub body_shape: BodyShapeSliders,
}

impl WardrobeRequest {
    /// Builds a [`WardrobeRequest`] from a Character Creator [`crate::overlay_ui::CreatorAppearanceDraft`].
    pub fn from_draft(draft: &crate::overlay_ui::CreatorAppearanceDraft) -> Self {
        let mut items = Vec::with_capacity(8);
        for hash in [
            draft.hair_item_hash,
            draft.hair_color_item_hash,
            draft.beard_item_hash,
            draft.eyebrows_item_hash,
            draft.top_item_hash,
            draft.pants_item_hash,
            draft.shoes_item_hash,
            draft.accessory_item_hash,
        ] {
            if hash != 0 && !items.contains(&hash) {
                items.push(hash);
            }
        }
        Self {
            items,
            remove_items: Vec::new(),
            remove_categories: Vec::new(),
            body_shape: BodyShapeSliders {
                chest: draft.body_chest.and_then(clamp_body_slider),
                belly: draft.body_belly.and_then(clamp_body_slider),
                muscle: draft.body_muscle.and_then(clamp_body_slider),
                hip: draft.body_hip.and_then(clamp_body_slider),
                shoulder: draft.body_shoulder.and_then(clamp_body_slider),
            },
        }
    }

    /// Returns `true` if the request contains no items, removals, or body-shape sliders.
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
            && self.remove_items.is_empty()
            && self.remove_categories.is_empty()
            && !self.body_shape.has_any()
    }
}

/// Summary counters returned by [`MetaPedWardrobeManager::tick`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct WardrobeTickStats {
    pub requested: usize,
    pub equipped: usize,
    pub body_applied: usize,
    pub expired: usize,
    pub active_peds: usize,
}

#[derive(Clone, Debug)]
enum ItemState {
    PendingBuild,
    Streaming {
        key: AlignedKey16,
        ticks_waited: u16,
    },
    ReadyToEquip {
        key: AlignedKey16,
        retries: u8,
    },
    Done,
}

#[derive(Clone, Debug)]
struct QueuedItem {
    item_hash: u32,
    state: ItemState,
}

#[derive(Clone, Debug)]
struct PedWardrobeJob {
    ped_ptr: usize,
    pos: [f32; 3],
    removals_done: bool,
    remove_items: Vec<u32>,
    remove_categories: Vec<u32>,
    items: Vec<QueuedItem>,
    body_shape: BodyShapeSliders,
    body_done: bool,
}

/// Maximum ticks to wait for a single MetaPed asset to stream before expiring it cleanly.
const MAX_STREAM_WAIT_TICKS: u16 = 180;
/// Maximum busy-queue retries for `metaped_direct_equip_item`.
const MAX_EQUIP_RETRIES: u8 = 16;

/// Non-blocking per-ped MetaPed streaming, direct-equip, guarded removal, and body-shape manager.
///
/// Designed for both the local player (`ped_key = 0`) and remote multiplayer peds
/// (`ped_key = player_id as u64` or entity key). Never holds dangling engine callbacks or blocks
/// the game thread.
#[derive(Debug, Default)]
pub struct MetaPedWardrobeManager {
    jobs: HashMap<u64, PedWardrobeJob>,
}

impl MetaPedWardrobeManager {
    /// Creates an empty wardrobe manager.
    pub fn new() -> Self {
        Self {
            jobs: HashMap::new(),
        }
    }

    /// Returns the number of peds with active wardrobe jobs.
    pub fn pending_count(&self) -> usize {
        self.jobs.len()
    }

    /// Cancels and removes any queued wardrobe work for `ped_key` (e.g., on remote ped despawn).
    pub fn cancel_ped(&mut self, ped_key: u64) {
        self.jobs.remove(&ped_key);
    }

    /// Clears all queued wardrobe jobs.
    pub fn clear(&mut self) {
        self.jobs.clear();
    }

    /// Queues (or replaces) a non-blocking wardrobe & body-shape application for `ped_key`.
    pub fn queue_ped_wardrobe(
        &mut self,
        ped_key: u64,
        ped_ptr: usize,
        pos: [f32; 3],
        req: &WardrobeRequest,
    ) {
        if !is_plausible_user_ptr(ped_ptr) || req.is_empty() {
            self.jobs.remove(&ped_key);
            return;
        }
        let mut items = Vec::with_capacity(req.items.len());
        for &hash in &req.items {
            if hash != 0 && !items.iter().any(|q: &QueuedItem| q.item_hash == hash) {
                items.push(QueuedItem {
                    item_hash: hash,
                    state: ItemState::PendingBuild,
                });
            }
        }
        let remove_items: Vec<u32> = req.remove_items.iter().copied().filter(|&h| h != 0).collect();
        let remove_categories: Vec<u32> = req
            .remove_categories
            .iter()
            .copied()
            .filter(|&c| c != 0 && !is_protected_body_category(c))
            .collect();
        let body_done = !req.body_shape.has_any();
        let removals_done = remove_items.is_empty() && remove_categories.is_empty();
        if items.is_empty() && body_done && removals_done {
            self.jobs.remove(&ped_key);
            return;
        }
        self.jobs.insert(
            ped_key,
            PedWardrobeJob {
                ped_ptr,
                pos,
                removals_done,
                remove_items,
                remove_categories,
                items,
                body_shape: req.body_shape,
                body_done,
            },
        );
    }

    /// Advances all queued ped wardrobe jobs by one non-blocking game tick.
    ///
    /// - Validates every `ped_ptr` via [`read_ped_ecs_and_gender`] before touching engine state.
    /// - Evicts jobs whose `ped_ptr` became unreadable/despawned without ever dereferencing stale memory.
    /// - Streams assets via `metaped_build_var12_item` (`pack=0`, `key[10]=0x0F`),
    ///   `metaped_is_asset_resident`, and `metaped_request_asset` (with 16-byte aligned `pos4`
    ///   and zeroed 32-byte delegates).
    /// - Equips resident assets via `metaped_direct_equip_item(ped, key, 1, 0, ...)`.
    /// - Applies guarded removals and `body_set_control_param` body-shape sliders safely.
    pub fn tick(
        &mut self,
        base: usize,
        resolved: &ResolvedMetaPedWardrobe,
    ) -> WardrobeTickStats {
        let mut stats = WardrobeTickStats::default();
        if self.jobs.is_empty() || base == 0 {
            return stats;
        }

        let build_addr = resolve_fn_addr(base, resolved.metaped_build_var12_item);
        let resident_addr = resolve_fn_addr(base, resolved.metaped_is_asset_resident);
        let request_addr = resolve_fn_addr(base, resolved.metaped_request_asset);
        let equip_addr = resolve_fn_addr(base, resolved.metaped_direct_equip_item);
        let can_equip = build_addr.is_some()
            && resident_addr.is_some()
            && request_addr.is_some()
            && equip_addr.is_some();

        let mut finished_keys = Vec::new();

        for (&ped_key, job) in &mut self.jobs {
            // Re-validate ped pointer on every tick before touching any engine function.
            let Some((_ecs, gender_bit)) = read_ped_ecs_and_gender(job.ped_ptr) else {
                stats.expired += 1;
                finished_keys.push(ped_key);
                continue;
            };

            // 1. Body-layer-guarded removals (once per job).
            if !job.removals_done {
                for &item_hash in &job.remove_items {
                    let _ = remove_item_guarded(base, resolved, job.ped_ptr, item_hash);
                }
                if !job.remove_categories.is_empty() {
                    let _ = remove_categories_guarded(
                        base,
                        resolved,
                        job.ped_ptr,
                        &job.remove_categories,
                    );
                }
                job.removals_done = true;
            }

            // 2. Non-blocking async streaming + direct equip for each wardrobe item.
            if can_equip {
                let build_fn: unsafe extern "C" fn(*mut u8, u32, u32, u32) -> *mut u8 =
                    // SAFETY: `build_addr` resolved from verified AOB and verified readable.
                    unsafe { std::mem::transmute(build_addr.unwrap_or(0)) };
                let is_resident_fn: unsafe extern "C" fn(*const u8) -> u8 =
                    // SAFETY: `resident_addr` resolved from verified AOB and verified readable.
                    unsafe { std::mem::transmute(resident_addr.unwrap_or(0)) };
                let request_fn: unsafe extern "C" fn(
                    *mut u8,
                    *const u8,
                    u32,
                    *const AlignedPos4,
                    *const RageDelegate,
                    *const RageDelegate,
                ) =
                    // SAFETY: `request_addr` resolved from verified AOB and verified readable.
                    unsafe { std::mem::transmute(request_addr.unwrap_or(0)) };
                let direct_equip_fn: unsafe extern "C" fn(
                    usize,
                    *const u8,
                    u32,
                    u64,
                    *const RageDelegate,
                    *const RageDelegate,
                ) -> u8 =
                    // SAFETY: `equip_addr` resolved from verified AOB and verified readable.
                    unsafe { std::mem::transmute(equip_addr.unwrap_or(0)) };

                let pos4 = AlignedPos4::from_xyz(job.pos);
                let empty_d0 = RageDelegate::default();
                let empty_d1 = RageDelegate::default();

                for item in &mut job.items {
                    match &mut item.state {
                        ItemState::PendingBuild => {
                            let mut key = AlignedKey16::default();
                            // SAFETY: `key` is 16-byte aligned; `pack=0` resolves default pack.
                            unsafe {
                                build_fn(key.bytes.as_mut_ptr(), item.item_hash, gender_bit, 0);
                            }
                            let built_hash = u32::from_le_bytes([
                                key.bytes[0],
                                key.bytes[1],
                                key.bytes[2],
                                key.bytes[3],
                            ]);
                            if built_hash != item.item_hash {
                                // Item has no variant for this ped's gender — skip cleanly.
                                item.state = ItemState::Done;
                                stats.expired += 1;
                                continue;
                            }
                            // Request all LODs matching the game's StreamAndEquipItem.
                            key.bytes[10] = 0x0F;

                            // SAFETY: `key` is valid 16-byte aligned asset key.
                            let resident = unsafe { is_resident_fn(key.bytes.as_ptr()) } != 0;
                            if resident {
                                item.state = ItemState::ReadyToEquip { key, retries: 0 };
                            } else {
                                let mut out_key = AlignedKey16::default();
                                // SAFETY: `out_key`, `key`, `pos4` are 16-byte aligned; delegates zeroed.
                                unsafe {
                                    request_fn(
                                        out_key.bytes.as_mut_ptr(),
                                        key.bytes.as_ptr(),
                                        0,
                                        &pos4,
                                        &empty_d0,
                                        &empty_d1,
                                    );
                                }
                                if out_key.bytes[..12] == key.bytes[..12] {
                                    stats.requested += 1;
                                    item.state = ItemState::Streaming {
                                        key,
                                        ticks_waited: 0,
                                    };
                                } else {
                                    // Engine rejected asset request — do not stall.
                                    item.state = ItemState::Done;
                                    stats.expired += 1;
                                }
                            }
                        }
                        ItemState::Streaming { key, ticks_waited } => {
                            // SAFETY: `key` is valid 16-byte aligned asset key.
                            let resident = unsafe { is_resident_fn(key.bytes.as_ptr()) } != 0;
                            if resident {
                                let ready_key = *key;
                                item.state = ItemState::ReadyToEquip {
                                    key: ready_key,
                                    retries: 0,
                                };
                            } else {
                                *ticks_waited = ticks_waited.saturating_add(1);
                                if *ticks_waited >= MAX_STREAM_WAIT_TICKS {
                                    item.state = ItemState::Done;
                                    stats.expired += 1;
                                }
                            }
                        }
                        ItemState::ReadyToEquip { key, retries } => {
                            // Re-verify ped pointer immediately before direct equip.
                            if read_ped_ecs_and_gender(job.ped_ptr).is_none() {
                                item.state = ItemState::Done;
                                stats.expired += 1;
                                continue;
                            }
                            // SAFETY: `job.ped_ptr` validated readable, `key` resident & aligned,
                            // mode=1 (item), stamp=0, zeroed delegates.
                            let ok = unsafe {
                                direct_equip_fn(
                                    job.ped_ptr,
                                    key.bytes.as_ptr(),
                                    1,
                                    0,
                                    &empty_d0,
                                    &empty_d1,
                                )
                            };
                            if ok != 0 {
                                item.state = ItemState::Done;
                                stats.equipped += 1;
                            } else {
                                *retries = retries.saturating_add(1);
                                if *retries >= MAX_EQUIP_RETRIES {
                                    item.state = ItemState::Done;
                                    stats.expired += 1;
                                }
                            }
                        }
                        ItemState::Done => {}
                    }
                }
            } else {
                // Direct-equip symbols absent on this build: mark items done cleanly.
                for item in &mut job.items {
                    item.state = ItemState::Done;
                }
            }

            // 3. Body-shape sliders (applied once per job via pointer-validated store).
            if !job.body_done {
                let applied = apply_body_shape_sliders(base, resolved, job.ped_ptr, &job.body_shape);
                stats.body_applied += applied;
                job.body_done = true;
            }

            let all_items_done = job.items.iter().all(|i| matches!(i.state, ItemState::Done));
            if job.removals_done && job.body_done && all_items_done {
                finished_keys.push(ped_key);
            }
        }

        for k in finished_keys {
            self.jobs.remove(&k);
        }
        stats.active_peds = self.jobs.len();
        stats
    }
}

// ---------------------------------------------------------------------------
// Unit Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn base_metaped_model_hashes_match_murmur3_x64_128_lo() {
        assert_eq!(BASE_METAPED_MODELS.len(), 10);
        assert_eq!(BASE_METAPED_MODELS[0].model_name, "ag_beu_player01_m_00");
        assert_eq!(BASE_METAPED_MODELS[1].model_name, "ag_beu_player02_f_00");
        for model in BASE_METAPED_MODELS {
            assert_eq!(
                murmur3_x64_128_lo(model.model_name),
                model.model_key,
                "hash mismatch for {}",
                model.model_name
            );
        }
        // Extra spec verification anchors:
        assert_eq!(murmur3_x64_128_lo("coquette4"), 0x96F7_9E5E_3405_B7E9);
        assert_eq!(murmur3_x64_128_lo("tempesta"), 0xC5DF_EB18_0225_A12A);
        assert_eq!(joaat("skintone"), CAT_SKINTONE);
        assert_eq!(joaat("basetops"), CAT_BASETOPS);
        assert_eq!(joaat("basebottoms"), CAT_BASEBOTTOMS);
    }

    #[test]
    fn wardrobe_catalog_has_111_unique_items_and_gender_filtering_works() {
        assert_eq!(WARDROBE_CATALOG.len(), 111);
        assert_eq!(count_for_slot_and_gender(WardrobeSlot::Hair, WardrobeGender::Male), 16);
        assert_eq!(count_for_slot_and_gender(WardrobeSlot::Hair, WardrobeGender::Female), 16);
        assert_eq!(count_for_slot_and_gender(WardrobeSlot::FacialHair, WardrobeGender::Male), 16);
        assert_eq!(count_for_slot_and_gender(WardrobeSlot::FacialHair, WardrobeGender::Female), 0);
        assert_eq!(count_for_slot_and_gender(WardrobeSlot::Eyebrows, WardrobeGender::Any), 5);
        assert_eq!(count_for_slot_and_gender(WardrobeSlot::HairColor, WardrobeGender::Any), 10);
        assert_eq!(count_for_slot_and_gender(WardrobeSlot::Top, WardrobeGender::Male), 8);
        assert_eq!(count_for_slot_and_gender(WardrobeSlot::Top, WardrobeGender::Female), 8);
        assert_eq!(count_for_slot_and_gender(WardrobeSlot::Pants, WardrobeGender::Male), 8);
        assert_eq!(count_for_slot_and_gender(WardrobeSlot::Pants, WardrobeGender::Female), 8);
        assert_eq!(count_for_slot_and_gender(WardrobeSlot::Shoes, WardrobeGender::Male), 8);
        assert_eq!(count_for_slot_and_gender(WardrobeSlot::Shoes, WardrobeGender::Female), 8);
        assert_eq!(count_for_slot_and_gender(WardrobeSlot::Accessory, WardrobeGender::Male), 8);
        assert_eq!(count_for_slot_and_gender(WardrobeSlot::Accessory, WardrobeGender::Female), 8);
    }

    #[test]
    fn body_layer_guard_never_removes_protected_categories() {
        let req = [CAT_BASETOPS, CAT_HEADS, CAT_SKINTONE, 0x1234_5678, SAFE_ACCESSORY_ONLY_CATEGORIES[0]];
        // Without base body layers: only accessories are allowed.
        let filtered_no_base = filter_safe_remove_categories(&req, &[0x1234_5678]);
        assert_eq!(filtered_no_base, vec![SAFE_ACCESSORY_ONLY_CATEGORIES[0]]);

        // With basetops + basebottoms: non-protected outer clothes allowed, protected still blocked.
        let filtered_with_base =
            filter_safe_remove_categories(&req, &[CAT_BASETOPS, CAT_BASEBOTTOMS]);
        assert_eq!(
            filtered_with_base,
            vec![0x1234_5678, SAFE_ACCESSORY_ONLY_CATEGORIES[0]]
        );
    }

    #[test]
    fn body_shape_sliders_clamp_safely_and_reject_non_finite() {
        let s = BodyShapeSliders {
            chest: Some(2.5),
            belly: Some(-1.2),
            muscle: Some(f32::NAN),
            hip: Some(0.4),
            shoulder: Some(f32::INFINITY),
        };
        let pairs = s.to_control_pairs();
        assert!(pairs.contains(&(CTRL_CHEST_FAT_MORE, 1.5)));
        assert!(pairs.contains(&(CTRL_BELLY_FAT_LESS, 0.5)));
        assert!(pairs.contains(&(CTRL_HIP_WIDTH, 0.4)));
        assert!(!pairs.iter().any(|&(id, _)| id == CTRL_SHOULDER_MUSCLE));
        assert!(!pairs.iter().any(|&(id, _)| id == CTRL_BICEPS));
    }

    #[test]
    fn manager_safely_evicts_unreadable_or_null_ped_pointers_without_crashing() {
        let mut mgr = MetaPedWardrobeManager::new();
        let req = WardrobeRequest {
            items: vec![0xFBBF_3287, 0xC04C_0DEC],
            ..WardrobeRequest::default()
        };
        // Null pointer rejected upfront.
        mgr.queue_ped_wardrobe(1, 0, [0.0; 3], &req);
        assert_eq!(mgr.pending_count(), 0);

        // Plausible but unmapped address is queued, then safely evicted on tick without crashing.
        mgr.queue_ped_wardrobe(2, 0x0000_0000_1234_0000, [10.0, 20.0, 30.0], &req);
        assert_eq!(mgr.pending_count(), 1);
        let stats = mgr.tick(0x0000_7FF7_0000_0000, &ResolvedMetaPedWardrobe::default());
        assert_eq!(stats.expired, 1);
        assert_eq!(stats.active_peds, 0);
        assert_eq!(mgr.pending_count(), 0);
    }

    #[test]
    fn resolved_metaped_wardrobe_resolves_all_29_symbols() {
        let names = [
            "model_info_from_hash",
            "ped_pool",
            "ped_comp_variation_get",
            "metaped_build_var12_item",
            "resolve_ped_from_ref",
            "metaped_remove_categories",
            "metaped_remove_item",
            "metaped_is_asset_resident",
            "metaped_request_asset",
            "metaped_direct_equip_item",
            "metaped_stream_and_equip_item",
            "metaped_outfit_record",
            "metaped_default_look",
            "look_inv_new",
            "look_inv_attach",
            "look_inv_fill",
            "look_inv_build_async",
            "look_inv_on_built",
            "look_inv_on_failed",
            "body_entity_from_ecs_id",
            "body_set_control_param",
            "g_body_comp_type1",
            "g_body_comp_type2",
            "g_body_comp_type3",
            "skel_get_bone_index",
            "skel_update_object_matrices",
            "skel_pose_from_anim_frame",
            "skel_get_bone_world_pos",
            "skel_get_bone_world_rot",
        ];
        let mut map = HashMap::new();
        for (i, name) in names.iter().enumerate() {
            map.insert((*name).to_owned(), 0x1000 + i * 0x10);
        }
        let resolved = ResolvedMetaPedWardrobe::from_symbol_map(&map);
        assert_eq!(resolved.resolved_count(), 29);
        assert!(resolved.has_direct_equip_pipeline());
        assert!(resolved.has_remove_pipeline());
        assert!(resolved.has_body_shape_pipeline());
    }

    #[test]
    fn alignment_and_size_invariants_match_rage9_abi() {
        assert_eq!(std::mem::align_of::<AlignedKey16>(), 16);
        assert_eq!(std::mem::size_of::<AlignedKey16>(), 16);
        assert_eq!(std::mem::align_of::<AlignedPos4>(), 16);
        assert_eq!(std::mem::size_of::<AlignedPos4>(), 16);
        assert_eq!(std::mem::size_of::<RageDelegate>(), 32);
    }

    #[test]
    fn character_creator_emits_real_wardrobe_hashes_and_filters_by_gender() {
        use crate::overlay_ui::{
            CreatorField, DEFAULT_RP_PED_MODEL, HitAction, InWorldHudSnapshot, OverlayCanvas,
            OverlayCommand, RP_PED_PRESETS, StandaloneOverlayUi,
        };
        use std::time::Instant;

        assert_eq!(DEFAULT_RP_PED_MODEL, 0x682F_7549_0EDA_43FB);
        assert_eq!(RP_PED_PRESETS.len(), 10);
        assert_eq!(RP_PED_PRESETS[1].1, 0xFAAF_CB17_DB44_46FE);

        let mut ui = StandaloneOverlayUi::new("https://americasm.tech");
        let mut canvas = OverlayCanvas::new(1280, 720);
        let hud = InWorldHudSnapshot::default();
        ui.enter_world();
        ui.open_character_creator("Vance");
        ui.render(&mut canvas, &hud);

        let click_action = |ui: &mut StandaloneOverlayUi,
                            canvas: &mut OverlayCanvas,
                            target: HitAction|
         -> Option<OverlayCommand> {
            ui.render(canvas, &hud);
            let rect = ui
                .hit_rects
                .iter()
                .find_map(|&(r, a)| (a == target).then_some(r))
                .expect("expected hit rect for creator control");
            ui.on_left_click(rect.x + rect.w / 2, rect.y + rect.h / 2, Instant::now())
        };

        // Step Hair, Facial Hair, Top, Pants, Shoes, Accessory, and Body Muscle on Male 01.
        for field in [
            CreatorField::HairStyle,
            CreatorField::BeardStyle,
            CreatorField::TopStyle,
            CreatorField::PantsStyle,
            CreatorField::ShoesStyle,
            CreatorField::AccStyle,
            CreatorField::BodyMuscle,
        ] {
            let cmd = click_action(&mut ui, &mut canvas, HitAction::CreatorAdjust(field, 1));
            assert!(matches!(
                cmd,
                Some(OverlayCommand::PreviewCharacterAppearance(_))
            ));
        }

        let male_draft = ui.creator_appearance;
        assert_eq!(male_draft.hair_item_hash, 0xFBBF_3287);
        assert_eq!(male_draft.beard_item_hash, 0x8806_044F);
        assert_eq!(male_draft.top_item_hash, 0xC04C_0DEC);
        assert_eq!(male_draft.pants_item_hash, 0x9D58_B3A0);
        assert_eq!(male_draft.shoes_item_hash, 0x32ED_DEE1);
        assert_eq!(male_draft.accessory_item_hash, 0xED84_3525);
        assert_eq!(male_draft.body_muscle, Some(0.1));

        let req = WardrobeRequest::from_draft(&male_draft);
        assert_eq!(req.items.len(), 6);
        assert_eq!(req.body_shape.muscle, Some(0.1));

        // Switch to Female 02 (`ag_beu_player02_f_00`): beard resets to 0, clothing re-syncs to Female items.
        let next = click_action(&mut ui, &mut canvas, HitAction::CreatorNextModel);
        assert_eq!(
            next,
            Some(OverlayCommand::PreviewCharacterModel(0xFAAF_CB17_DB44_46FE))
        );
        let fem_draft = ui.creator_appearance;
        assert_eq!(fem_draft.beard_style, 0);
        assert_eq!(fem_draft.beard_item_hash, 0);
        assert_eq!(fem_draft.top_item_hash, 0xC289_6A70);
        assert_eq!(fem_draft.pants_item_hash, 0x0161_CA1E);
        assert_eq!(fem_draft.shoes_item_hash, 0x402A_97EB);
        assert_eq!(fem_draft.accessory_item_hash, 0x6E2A_9DB7);
    }

    #[test]
    fn body_slider_u8_codec_roundtrips_all_steps_and_state_bag_sync() {
        assert_eq!(encode_body_slider_u8(None), 0);
        assert_eq!(encode_body_slider_u8(Some(0.0)), 0);
        assert_eq!(decode_body_slider_u8(0), None);
        assert_eq!(decode_body_slider_u8(99), None);

        for step in -5..=15 {
            let v = (step as f32) * 0.1;
            let enc = encode_body_slider_u8(Some(v));
            let dec = decode_body_slider_u8(enc);
            if step == 0 {
                assert_eq!(enc, 0);
                assert_eq!(dec, None);
            } else {
                let got = dec.expect("non-zero step decodes");
                assert!((got - v).abs() < 1e-5, "step={step} v={v} got={got}");
            }
        }

        // Verify full StateBag -> ParsedAppearance -> WardrobeRequest multiplayer body morph sync.
        let parsed = crate::world_sync::ParsedAppearance {
            pants_texture: encode_body_slider_u8(Some(0.4)),
            shoes_texture: encode_body_slider_u8(Some(0.3)),
            accessories_texture: encode_body_slider_u8(Some(-0.2)),
            ..Default::default()
        };
        let req = crate::world_sync::parsed_appearance_to_wardrobe_request(&parsed);
        assert_eq!(req.body_shape.muscle, Some(0.4));
        assert_eq!(req.body_shape.chest, Some(0.3));
        assert_eq!(req.body_shape.belly, Some(-0.2));
    }
}
