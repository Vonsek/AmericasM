//! Beards through the engine's outfit collection (3.0.0 beard fix).
//!
//! `metaped_direct_equip_item` puts a beard on the worn list with a loaded drawable, but the
//! beard is bound to the head piece (style tag `0xFB1D65C5 = head`) and a single-item equip does
//! not rebuild that binding: the mesh stays where the ped stood when it was equipped, or does
//! not show on the face. The game's own script natives dress a ped through an outfit
//! collection: new collection, copy the ped's look into it, insert pieces, force-apply. The
//! apply rebuilds the whole look, head binding included.
//!
//! Engine calls (ENGINE_ATLAS §11b, wrappers re-read 2026-12-11):
//! - new `0x1AD8D40(u32* out_id, u8* out_reused, u8 kind = 6)`; `(u16)id == 0xFFFF` is invalid
//! - valid `0x1AAB2B0(id) -> bool`, copy `0x1AD8A60(CPed*, id) -> bool`
//! - insert `0x1D8E120(u32 pair[2] = {piece, variant}, id, 0, 0)`
//! - apply `0x2772770(id, CPed*, u64 ref16[2], 0, 0u64, 0u32) -> bool`
//! - release `0x2776B30(id, u8[12]*, u8[4]*) -> bool`, else destroy `0x1AD8A70(id)`
//!
//! Each of these takes the outfit lock `0x7895AB8` itself.

/// Variant hash every catalog piece is worn in (`base`).
pub const OUTFIT_VARIANT_BASE: u32 = 0x44E2_1C90;

/// Absolute addresses of the engine's outfit-collection functions.
#[derive(Copy, Clone, Debug)]
pub struct OutfitCollectionFns {
    pub new_coll: usize,
    pub is_valid: usize,
    pub copy_from_ped: usize,
    pub insert_item: usize,
    pub force_apply: usize,
    pub try_release: usize,
    pub destroy: usize,
}

impl OutfitCollectionFns {
    /// All seven addresses, or `None` when any signature is missing on this build.
    pub fn resolve(base: usize, r: &crate::discovery::ResolvedMetaPedWardrobe) -> Option<Self> {
        let abs = |rva: Option<usize>| rva.filter(|&v| v != 0).map(|v| base + v);
        Some(Self {
            new_coll: abs(r.look_inv_new)?,
            is_valid: abs(r.outfit_coll_is_valid)?,
            copy_from_ped: abs(r.look_inv_attach)?,
            insert_item: abs(r.outfit_coll_insert_item)?,
            force_apply: abs(r.look_inv_fill)?,
            try_release: abs(r.outfit_coll_try_release)?,
            destroy: abs(r.outfit_coll_destroy)?,
        })
    }
}

/// Result of one apply attempt.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum OutfitApply {
    /// The look (with the pieces) was rebuilt on the ped.
    Applied,
    /// No free collection, the copy failed, or the engine refused the apply.
    Failed(&'static str),
}

/// Rebuilds `ped`'s look through an outfit collection seeded from what it wears now, with
/// `pieces` inserted on top. Returns the outcome and how many inserts the engine accepted.
///
/// # Safety
/// Main script tick thread only. `ped` must be a live, validated `CPed*`. All addresses in `f`
/// must be resolved from the running module.
pub unsafe fn apply_catalog_pieces(
    f: &OutfitCollectionFns,
    ped: usize,
    pieces: &[u32],
) -> (OutfitApply, usize) {
    type NewFn = unsafe extern "C" fn(*mut u32, *mut u8, u8);
    type ValidFn = unsafe extern "C" fn(u32) -> bool;
    type CopyFn = unsafe extern "C" fn(usize, u32) -> bool;
    type InsertFn = unsafe extern "C" fn(*const [u32; 2], u32, u64, u64) -> bool;
    type ApplyFn = unsafe extern "C" fn(u32, usize, *mut [u64; 2], u64, u64, u32) -> bool;
    type ReleaseFn = unsafe extern "C" fn(u32, *mut [u8; 16], *mut [u8; 16]) -> bool;
    type DestroyFn = unsafe extern "C" fn(u32);

    // SAFETY: the caller guarantees every address is a resolved engine function with these
    // signatures (checked against the native wrappers, ENGINE_ATLAS §11b).
    let (new_coll, is_valid, copy_from_ped, insert, force_apply, try_release, destroy) = unsafe {
        (
            std::mem::transmute::<usize, NewFn>(f.new_coll),
            std::mem::transmute::<usize, ValidFn>(f.is_valid),
            std::mem::transmute::<usize, CopyFn>(f.copy_from_ped),
            std::mem::transmute::<usize, InsertFn>(f.insert_item),
            std::mem::transmute::<usize, ApplyFn>(f.force_apply),
            std::mem::transmute::<usize, ReleaseFn>(f.try_release),
            std::mem::transmute::<usize, DestroyFn>(f.destroy),
        )
    };

    let mut coll: u32 = 0xFFFF_FFFF;
    let mut reused: u8 = 0;
    // SAFETY: out-params are valid locals; kind 6 = scripts (the native's own value).
    unsafe { new_coll(&mut coll, &mut reused, 6) };
    if (coll & 0xFFFF) == 0xFFFF {
        return (OutfitApply::Failed("no_collection"), 0);
    }
    // Start from what the ped wears now, so the pieces are added instead of replacing the look.
    // SAFETY: `coll` is a live collection id, `ped` a validated ped.
    let seeded = unsafe { is_valid(coll) && copy_from_ped(ped, coll) };
    let mut accepted = 0usize;
    let outcome = if !seeded {
        OutfitApply::Failed("copy_from_ped")
    } else {
        for &piece in pieces.iter().filter(|&&p| p != 0) {
            let with_base = [piece, OUTFIT_VARIANT_BASE];
            let plain = [piece, 0u32];
            // SAFETY: pair arrays live across the call; trailing args are the native's zeros.
            let ok = unsafe { insert(&with_base, coll, 0, 0) || insert(&plain, coll, 0, 0) };
            if ok {
                accepted += 1;
            }
        }
        let mut zero = [0u64; 2];
        // SAFETY: `zero` is the 16-byte ref block the native passes; flags all 0.
        if unsafe { force_apply(coll, ped, &mut zero, 0, 0, 0) } {
            OutfitApply::Applied
        } else {
            OutfitApply::Failed("apply")
        }
    };
    let (mut a, mut b) = ([0u8; 16], [0u8; 16]);
    // SAFETY: buffers are larger than the 12 and 4 bytes the engine writes.
    if !unsafe { try_release(coll, &mut a, &mut b) } {
        unsafe { destroy(coll) };
    }
    (outcome, accepted)
}

/// Pieces of a wardrobe item list that must go through the outfit collection: beards and their
/// colour items (both are bound to the head piece).
pub fn head_bound_pieces(items: &[u32]) -> Vec<u32> {
    items
        .iter()
        .copied()
        .filter(|&h| is_head_bound_piece(h))
        .collect()
}

/// `true` for a catalog beard or a beard colour item.
pub fn is_head_bound_piece(hash: u32) -> bool {
    use crate::metaped_wardrobe::{WardrobeSlot, beard_color_for_hair_color, find_item_by_hash};
    if hash == 0 {
        return false;
    }
    if find_item_by_hash(hash).is_some_and(|it| it.slot == WardrobeSlot::FacialHair) {
        return true;
    }
    // The four beard colour items `beard_color_for_hair_color` can return.
    [0x0900_2D44, 0x474B_29D9, 0xCA00_E972, 0]
        .into_iter()
        .any(|hair| beard_color_for_hair_color(hair) == hash)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn beard_and_its_colour_are_head_bound() {
        let items = [0x1037_C777, 0x046E_B6DA, 0x83AA_2AEA, 0x1234_5678];
        assert_eq!(head_bound_pieces(&items), vec![0x046E_B6DA, 0x83AA_2AEA]);
        assert!(!is_head_bound_piece(0));
    }
}
