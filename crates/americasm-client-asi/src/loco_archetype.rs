//! Per-ped `LocoArchetypeGroup` override so MP MetaPed bases move like Jason (male) or Lucia
//! (female) instead of the generic NPC locomotion group.
//!
//! The engine re-resolves the group every component update and prefers the override at
//! `comp + 0x20` over the model record's `LocoArchetypeGroup` (`model_info + 0x110`), so a single
//! `u32` write is enough. All RVAs are AOB-resolved; the call degrades to a no-op when absent.

use crate::discovery::{is_readable_range, is_writable_range};

/// `joaat("jason")`: Jason's locomotion archetype group.
pub const LOCO_GROUP_JASON: u32 = 0x257E_5BAC;
/// `joaat("lucia")`: Lucia's locomotion archetype group.
pub const LOCO_GROUP_LUCIA: u32 = 0x2FE5_AF54;

const MIN_USER_ADDR: usize = 0x1_0000;
const MAX_USER_ADDR: usize = 0x7FFF_FFFF_0000;
/// Ped entity handles carry type bits `0x60000` under mask `0x3E0000`.
const HANDLE_TYPE_MASK: u32 = 0x003E_0000;
const HANDLE_TYPE_PED: u32 = 0x0006_0000;

const COMP_OWNER_PED: usize = 0x08;
const COMP_CURRENT_GROUP: usize = 0x1C;
const COMP_OVERRIDE_GROUP: usize = 0x20;
const COMP_MIN_LEN: usize = 0x24;

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum LocoOverrideResult {
    /// Override written this call; the engine applies it on the next component update.
    Applied,
    /// Override was already in place.
    AlreadySet,
    /// Signature missing, bad handle, component not created yet, or group not registered.
    Unavailable,
}

/// Picks the protagonist locomotion group for a ped: `true` = female (Lucia), `false` = male.
#[inline]
pub const fn protagonist_loco_group(is_female: bool) -> u32 {
    if is_female {
        LOCO_GROUP_LUCIA
    } else {
        LOCO_GROUP_JASON
    }
}

#[inline]
fn plausible(ptr: usize) -> bool {
    (MIN_USER_ADDR..MAX_USER_ADDR).contains(&ptr)
}

/// Sets the per-ped locomotion archetype group override. Cheap enough to call every tick; it only
/// writes when the stored override differs.
///
/// `ped_ptr` may be `0` to skip the owner cross-check.
///
/// # Safety
/// Main script tick thread only. `base` must be the game image base, the RVAs must come from the
/// verified signature profile, and `ped_handle` must be a live ped.
pub unsafe fn apply_loco_group_override(
    base: usize,
    comp_getter_rva: Option<usize>,
    group_find_rva: Option<usize>,
    ped_handle: u32,
    ped_ptr: usize,
    group_hash: u32,
) -> LocoOverrideResult {
    let Some(getter_rva) = comp_getter_rva else {
        return LocoOverrideResult::Unavailable;
    };
    if !plausible(base) || group_hash == 0 || ped_handle & HANDLE_TYPE_MASK != HANDLE_TYPE_PED {
        return LocoOverrideResult::Unavailable;
    }
    type CompGetFn = unsafe extern "C" fn(u32) -> *mut u8;
    type GroupFindFn = unsafe extern "C" fn(u32) -> *const u8;

    let get: CompGetFn = unsafe { std::mem::transmute(base + getter_rva) };
    let comp = unsafe { get(ped_handle) } as usize;
    if !plausible(comp) || !is_readable_range(comp, COMP_MIN_LEN) {
        return LocoOverrideResult::Unavailable;
    }
    if ped_ptr != 0 {
        let owner = unsafe { ((comp + COMP_OWNER_PED) as *const usize).read_unaligned() } & !0xF;
        if owner != ped_ptr & !0xF {
            return LocoOverrideResult::Unavailable;
        }
    }
    // Only override with a group the engine has registered; otherwise leave the model default.
    if let Some(find_rva) = group_find_rva {
        let find: GroupFindFn = unsafe { std::mem::transmute(base + find_rva) };
        if (unsafe { find(group_hash) }).is_null() {
            return LocoOverrideResult::Unavailable;
        }
    }
    let slot = (comp + COMP_OVERRIDE_GROUP) as *mut u32;
    if unsafe { slot.read_unaligned() } == group_hash {
        return LocoOverrideResult::AlreadySet;
    }
    if !is_writable_range(slot as usize, 4) {
        return LocoOverrideResult::Unavailable;
    }
    unsafe { slot.write_unaligned(group_hash) };
    LocoOverrideResult::Applied
}

/// Reads `(applied_group, override_group)` for logging and tests.
///
/// # Safety
/// Same contract as [`apply_loco_group_override`].
pub unsafe fn read_loco_group_state(
    base: usize,
    comp_getter_rva: Option<usize>,
    ped_handle: u32,
) -> Option<(u32, u32)> {
    let getter_rva = comp_getter_rva?;
    if !plausible(base) || ped_handle & HANDLE_TYPE_MASK != HANDLE_TYPE_PED {
        return None;
    }
    type CompGetFn = unsafe extern "C" fn(u32) -> *mut u8;
    let get: CompGetFn = unsafe { std::mem::transmute(base + getter_rva) };
    let comp = unsafe { get(ped_handle) } as usize;
    if !plausible(comp) || !is_readable_range(comp, COMP_MIN_LEN) {
        return None;
    }
    Some(unsafe {
        (
            ((comp + COMP_CURRENT_GROUP) as *const u32).read_unaligned(),
            ((comp + COMP_OVERRIDE_GROUP) as *const u32).read_unaligned(),
        )
    })
}

/// MP MetaPed base models (male, female) that get the protagonists' movement task data.
pub const MP_BASE_MALE_MODEL: u64 = 0x682F_7549_0EDA_43FB;
pub const MP_BASE_FEMALE_MODEL: u64 = 0x7993_ED5C_A897_8529;
const MODEL_INFO_KEY: usize = 0x60;
/// Model-record fields where Jason and Lucia agree with each other and differ from both MP
/// bases (movement handover, section 7): `(offset, MP base value, protagonist value)`.
/// `+0x228` is `standard_ped` -> `player_zero`; `+0x11C` is `default` -> `0x44A6ED03`.
const PROTAGONIST_MOVEMENT_FIELDS: [(usize, u32, u32); 2] = [
    (0x228, 0xA122_F760, 0x0D71_14C9),
    (0x11C, 0xE4DF_46D5, 0x44A6_ED03),
];
const MODEL_INFO_MIN_LEN: usize = 0x22C;

/// Gives an MP base model record the protagonists' movement data so its peds can sprint like
/// Jason/Lucia. Must run before the ped is created from the record. Writes only fields that
/// still hold the stock MP value; returns how many fields now carry the protagonist value.
///
/// # Safety
/// Main script tick thread only; `model_info` must come from the engine's model lookup.
pub unsafe fn apply_protagonist_movement_fields(model_info: usize, model_hash: u64) -> usize {
    // Every body the Creator offers (all MP player bases) moves like the protagonists.
    if model_hash != MP_BASE_MALE_MODEL
        && model_hash != MP_BASE_FEMALE_MODEL
        && !crate::metaped_wardrobe::is_player_base_model(model_hash)
    {
        return 0;
    }
    if !plausible(model_info) || !is_readable_range(model_info, MODEL_INFO_MIN_LEN) {
        return 0;
    }
    // The record must be the model we were asked about.
    if unsafe { ((model_info + MODEL_INFO_KEY) as *const u64).read_unaligned() } != model_hash {
        return 0;
    }
    let mut done = 0;
    for (off, stock, protagonist) in PROTAGONIST_MOVEMENT_FIELDS {
        let slot = (model_info + off) as *mut u32;
        let cur = unsafe { slot.read_unaligned() };
        if cur == protagonist {
            done += 1;
        } else if cur == stock && is_writable_range(slot as usize, 4) {
            unsafe { slot.write_unaligned(protagonist) };
            done += 1;
        }
    }
    done
}

/// Animation network parameter that picks the movement context (and so the gait profile).
pub const MOVE_CONTEXT_PARAM: u32 = 0xEACE_A4DE;
/// `joaat("default")`: the context whose gait profile runs walk, jog, run and sprint.
pub const MOVE_CONTEXT_DEFAULT: u32 = 0xE4DF_46D5;
const ANIM_NET_OFF: usize = 0x40;
const ANIM_PARAM_FLAGS: u16 = 0x8000;

/// Puts the ped's movement context back to `default`. The MP base ped boots in a context whose
/// gait profile has one level (walk, ratio up to 1.0), so Shift could never sprint. Only writes
/// when the value differs, like the engine's own setter. Returns `true` when it wrote.
///
/// # Safety
/// Main script tick thread only. `base` must be the game image base, the RVAs must come from the
/// verified signature profile, and `ped_handle` must be a live ped.
pub unsafe fn apply_default_move_context(
    base: usize,
    anim_comp_rva: Option<usize>,
    get_param_rva: Option<usize>,
    set_param_rva: Option<usize>,
    ped_handle: u32,
) -> bool {
    let (Some(comp_rva), Some(get_rva), Some(set_rva)) =
        (anim_comp_rva, get_param_rva, set_param_rva)
    else {
        return false;
    };
    if !plausible(base) || ped_handle & HANDLE_TYPE_MASK != HANDLE_TYPE_PED {
        return false;
    }
    type AnimCompFn = unsafe extern "C" fn(u32) -> *mut u8;
    type GetParamFn = unsafe extern "C" fn(*mut u8, *mut u32, u32) -> u8;
    type SetParamFn = unsafe extern "C" fn(*mut u8, u32, *const u32, u16);

    let anim_comp: AnimCompFn = unsafe { std::mem::transmute(base + comp_rva) };
    let comp = unsafe { anim_comp(ped_handle) } as usize;
    if !plausible(comp) || !is_readable_range(comp, ANIM_NET_OFF + 8) {
        return false;
    }
    let net = (comp + ANIM_NET_OFF) as *mut u8;
    let get: GetParamFn = unsafe { std::mem::transmute(base + get_rva) };
    let mut cur = 0u32;
    if unsafe { get(net, &mut cur, MOVE_CONTEXT_PARAM) } != 0 && cur == MOVE_CONTEXT_DEFAULT {
        return false;
    }
    let set: SetParamFn = unsafe { std::mem::transmute(base + set_rva) };
    let value = MOVE_CONTEXT_DEFAULT;
    unsafe { set(net, MOVE_CONTEXT_PARAM, &value, ANIM_PARAM_FLAGS) };
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protagonist_movement_fields_are_the_handover_hashes() {
        use crate::metaped_wardrobe::joaat;
        assert_eq!(joaat("standard_ped"), PROTAGONIST_MOVEMENT_FIELDS[0].1);
        assert_eq!(joaat("player_zero"), PROTAGONIST_MOVEMENT_FIELDS[0].2);
        assert_eq!(joaat("default"), PROTAGONIST_MOVEMENT_FIELDS[1].1);
    }

    #[test]
    fn protagonist_movement_fields_only_touch_mp_bases_with_stock_values() {
        let mut rec = vec![0u8; 0x2A0];
        let p = rec.as_mut_ptr() as usize;
        let put = |off: usize, v: u32| unsafe { ((p + off) as *mut u32).write_unaligned(v) };
        unsafe { ((p + MODEL_INFO_KEY) as *mut u64).write_unaligned(MP_BASE_MALE_MODEL) };
        put(0x228, 0xA122_F760);
        put(0x11C, 0x1234_5678); // unexpected value: left alone
        // A different model hash is never touched.
        assert_eq!(
            unsafe { apply_protagonist_movement_fields(p, 0xFBF1_DAE4_1545_B75D) },
            0
        );
        assert_eq!(
            unsafe { apply_protagonist_movement_fields(p, MP_BASE_MALE_MODEL) },
            1
        );
        let get = |off: usize| unsafe { ((p + off) as *const u32).read_unaligned() };
        assert_eq!(get(0x228), 0x0D71_14C9);
        assert_eq!(get(0x11C), 0x1234_5678);
        // Idempotent.
        assert_eq!(
            unsafe { apply_protagonist_movement_fields(p, MP_BASE_MALE_MODEL) },
            1
        );
        drop(rec);
    }

    #[test]
    fn protagonist_groups_are_lowercase_joaat() {
        assert_eq!(crate::metaped_wardrobe::joaat("jason"), LOCO_GROUP_JASON);
        assert_eq!(crate::metaped_wardrobe::joaat("lucia"), LOCO_GROUP_LUCIA);
        assert_eq!(protagonist_loco_group(false), LOCO_GROUP_JASON);
        assert_eq!(protagonist_loco_group(true), LOCO_GROUP_LUCIA);
    }

    #[test]
    fn missing_signature_or_bad_handle_is_a_noop() {
        let r = unsafe {
            apply_loco_group_override(0x1_4000_0000, None, None, 0x86_0000, 0, LOCO_GROUP_JASON)
        };
        assert_eq!(r, LocoOverrideResult::Unavailable);
        // 0x86_0000 has ped type bits; 0x4_0000 (vehicle) does not.
        let r = unsafe {
            apply_loco_group_override(
                0x1_4000_0000,
                Some(0x10),
                None,
                0x4_0000,
                0,
                LOCO_GROUP_JASON,
            )
        };
        assert_eq!(r, LocoOverrideResult::Unavailable);
    }
}
