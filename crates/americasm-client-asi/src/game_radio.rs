//! Reads the game's own radio for `GetPlayerRadioState`: whether the player sits in a vehicle,
//! whether a station plays, and which.
//!
//! The radio object and its fields on build 1.0.2.1 (`b99f876b`) come from
//! GTA-VI-Spotify-Radio (MIT, Copyright (c) 2026 c4k3ss); see THIRD_PARTY_NOTICES.md. Only plain
//! reads: no game function is called and nothing is written. The global and the vtable are
//! found by the `game_radio_global` and `game_radio_vtable` patterns in
//! `americasm-signatures.toml`; the object is used only when its vtable is that one, so on a build
//! where either pattern is missing the radio reads as unknown.

use americasm_scripting::GameRadioState;

use std::sync::OnceLock;

/// Pattern for the global holding the radio object (RVA `0xab5_cdf8` on 1.0.2.1).
const GLOBAL_SIG: &str = "game_radio_global";
/// Pattern for the radio object's vtable (RVA `0x61d_a110` on 1.0.2.1).
const VTABLE_SIG: &str = "game_radio_vtable";
/// Station the player hears (0 out of a car, and for passengers).
const O_CURRENT: usize = 0xF60;
/// The player's vehicle, driver or passenger.
const O_PLAYER_VEHICLE: usize = 0xF90;
/// `1` while the radio is on.
const O_ON: usize = 0x1000;
/// Station -> its asset record; the record's name hash is at +8.
const ST_ASSET: usize = 0x360;

fn read_u64(addr: usize) -> Option<usize> {
    if !crate::discovery::is_readable_range(addr, 8) {
        return None;
    }
    // SAFETY: the range was just checked to be committed and readable.
    Some(unsafe { std::ptr::read_unaligned(addr as *const u64) } as usize)
}

fn read_u32(addr: usize) -> Option<u32> {
    if !crate::discovery::is_readable_range(addr, 4) {
        return None;
    }
    // SAFETY: as above.
    Some(unsafe { std::ptr::read_unaligned(addr as *const u32) })
}

fn read_u8(addr: usize) -> Option<u8> {
    if !crate::discovery::is_readable_range(addr, 1) {
        return None;
    }
    // SAFETY: as above.
    Some(unsafe { std::ptr::read_volatile(addr as *const u8) })
}

static RVAS: OnceLock<Option<(usize, usize)>> = OnceLock::new();

/// The RVAs of the radio global and of the radio vtable, once the signature patterns were
/// resolved (`None` before that, and for good when either pattern is missing).
pub(crate) fn radio_rvas() -> Option<(usize, usize)> {
    if let Some(rvas) = RVAS.get() {
        return *rvas;
    }
    let map = crate::discovery::last_resolved_symbol_map();
    if map.is_empty() {
        return None;
    }
    let rvas = rvas_from(&map);
    crate::diag_log::log(
        "game_radio",
        &rvas.map_or_else(
            || "radio patterns not found: the game radio reads as unknown".to_owned(),
            |(g, v)| format!("radio global {g:#x} vtable {v:#x}"),
        ),
    );
    *RVAS.get_or_init(|| rvas)
}

fn rvas_from(map: &std::collections::HashMap<String, usize>) -> Option<(usize, usize)> {
    Some((*map.get(GLOBAL_SIG)?, *map.get(VTABLE_SIG)?))
}

/// The radio object, if the game image at `base` (of `size` bytes) has one where expected.
pub(crate) fn radio_object(base: usize, size: usize) -> Option<usize> {
    let (global, vtable) = radio_rvas()?;
    radio_object_at(base, size, global, vtable)
}

fn radio_object_at(base: usize, size: usize, global: usize, vtable: usize) -> Option<usize> {
    if base == 0 || size <= global + 8 {
        return None;
    }
    let radio = read_u64(base + global)?;
    if radio == 0 || read_u64(radio)? != base + vtable {
        return None;
    }
    Some(radio)
}

/// The local player's radio, read from the game at `base`. `known` is false when the build or
/// the object does not match.
pub fn read(base: usize, size: usize) -> GameRadioState {
    let Some(radio) = radio_object(base, size) else {
        return GameRadioState::default();
    };
    let (Some(vehicle), Some(current), Some(on)) = (
        read_u64(radio + O_PLAYER_VEHICLE),
        read_u64(radio + O_CURRENT),
        read_u8(radio + O_ON),
    ) else {
        return GameRadioState::default();
    };
    let station = if current == 0 {
        0
    } else {
        read_u64(current + ST_ASSET)
            .filter(|&asset| asset != 0)
            .and_then(|asset| read_u32(asset + 8))
            .unwrap_or(0)
    };
    GameRadioState {
        known: true,
        in_vehicle: vehicle != 0,
        on: on == 1 && current != 0,
        station,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_image_without_the_radio_reads_as_unknown() {
        assert_eq!(read(0, 0), GameRadioState::default());
        // A small readable buffer stands in for an image that is too short.
        let buf = [0u8; 64];
        assert!(!read(buf.as_ptr() as usize, buf.len()).known);
    }

    #[test]
    fn both_patterns_are_needed() {
        let mut map = std::collections::HashMap::new();
        map.insert(GLOBAL_SIG.to_owned(), 0xab5_cdf8);
        assert_eq!(rvas_from(&map), None);
        map.insert(VTABLE_SIG.to_owned(), 0x61d_a110);
        assert_eq!(rvas_from(&map), Some((0xab5_cdf8, 0x61d_a110)));
    }

    #[test]
    fn the_object_needs_the_vtable() {
        // A fake image: the global at 0x10 points at an object whose first word is the vtable.
        let mut img = vec![0u64; 8];
        let base = img.as_mut_ptr() as usize;
        img[2] = (base + 0x20) as u64; // global -> object at +0x20
        img[4] = (base + 0x30) as u64; // object's vtable word
        let size = img.len() * 8;
        assert_eq!(radio_object_at(base, size, 0x10, 0x30), Some(base + 0x20));
        assert_eq!(radio_object_at(base, size, 0x10, 0x38), None);
        assert_eq!(radio_object_at(base, 0x10, 0x10, 0x30), None);
    }
}
