//! QA-only wardrobe sweep. It puts every catalog item of the Creator ped's gender on the ped in
//! turn, checks that the engine lists the item as worn, and asks the overlay for a frame of each.
//!
//! It runs only when `AMERICASM_QA_CAPTURE_DIR` is set, while the Creator is open, after a
//! `wardrobe_sweep.req` file appears in that folder. The file holds `key=value` lines:
//! `slots=Top,Accessory` (or `all`), `start=0`, `limit=100000`, `settle_ms=350`, `capture=1`.
//! A `wardrobe_sweep.stop` file ends a running sweep. Results go to a CSV in the same folder.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::metaped_wardrobe::{
    WardrobeGender, WardrobeItem, WardrobeSlot, WornComponent, items_for_slot_and_gender,
};
use crate::world_sync::ParsedAppearance;

/// Longest wait for one item to show up as worn before it is logged as a failure.
const WORN_TIMEOUT: Duration = Duration::from_secs(6);
/// Longest wait for the overlay to write the frame of one item.
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(3);

const ALL_SLOTS: [WardrobeSlot; 8] = [
    WardrobeSlot::Hair,
    WardrobeSlot::HairColor,
    WardrobeSlot::FacialHair,
    WardrobeSlot::Eyebrows,
    WardrobeSlot::Top,
    WardrobeSlot::Pants,
    WardrobeSlot::Shoes,
    WardrobeSlot::Accessory,
];

/// What the sweep was asked to cover.
#[derive(Clone, Debug, PartialEq)]
pub struct SweepRequest {
    pub slots: Vec<WardrobeSlot>,
    pub start: usize,
    pub limit: usize,
    pub settle: Duration,
    pub capture: bool,
    /// Body model to swap the Creator ped to first (`model=0x...`).
    pub model: Option<u64>,
    /// Items to skip between two tested ones (`stride=1` tests every item).
    pub stride: usize,
}

impl Default for SweepRequest {
    fn default() -> Self {
        Self {
            slots: ALL_SLOTS.to_vec(),
            start: 0,
            limit: usize::MAX,
            settle: Duration::from_millis(350),
            capture: true,
            model: None,
            stride: 1,
        }
    }
}

fn slot_from_name(name: &str) -> Option<WardrobeSlot> {
    Some(match name.trim().to_ascii_lowercase().as_str() {
        "hair" => WardrobeSlot::Hair,
        "haircolor" | "hair_color" => WardrobeSlot::HairColor,
        "facialhair" | "facial_hair" | "beard" => WardrobeSlot::FacialHair,
        "eyebrows" | "brows" => WardrobeSlot::Eyebrows,
        "top" | "tops" => WardrobeSlot::Top,
        "pants" => WardrobeSlot::Pants,
        "shoes" => WardrobeSlot::Shoes,
        "accessory" | "accessories" => WardrobeSlot::Accessory,
        _ => return None,
    })
}

const fn slot_name(slot: WardrobeSlot) -> &'static str {
    match slot {
        WardrobeSlot::Hair => "hair",
        WardrobeSlot::HairColor => "haircolor",
        WardrobeSlot::FacialHair => "beard",
        WardrobeSlot::Eyebrows => "brows",
        WardrobeSlot::Top => "top",
        WardrobeSlot::Pants => "pants",
        WardrobeSlot::Shoes => "shoes",
        WardrobeSlot::Accessory => "acc",
    }
}

const fn gender_name(g: WardrobeGender) -> &'static str {
    match g {
        WardrobeGender::Male => "male",
        WardrobeGender::Female => "female",
        WardrobeGender::Any => "any",
    }
}

/// Parses the request file. Unknown keys are ignored; a bad value keeps the default.
pub fn parse_request(text: &str) -> SweepRequest {
    let mut req = SweepRequest::default();
    for line in text.lines() {
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let v = v.trim();
        match k.trim() {
            "slots" if !v.eq_ignore_ascii_case("all") => {
                let slots: Vec<WardrobeSlot> = v.split(',').filter_map(slot_from_name).collect();
                if !slots.is_empty() {
                    req.slots = slots;
                }
            }
            "start" => req.start = v.parse().unwrap_or(req.start),
            "limit" => req.limit = v.parse().unwrap_or(req.limit),
            "settle_ms" => {
                if let Ok(ms) = v.parse::<u64>() {
                    req.settle = Duration::from_millis(ms.clamp(50, 5_000));
                }
            }
            "capture" => req.capture = v != "0",
            "model" => {
                req.model =
                    u64::from_str_radix(v.trim_start_matches("0x").replace('_', "").as_str(), 16)
                        .ok()
                        .filter(|&m| m != 0);
            }
            "stride" => req.stride = v.parse::<usize>().unwrap_or(1).max(1),
            _ => {}
        }
    }
    req
}

/// One item to test, with its 1-based Creator index in its slot (the synced drawable value).
#[derive(Copy, Clone, Debug)]
struct SweepEntry {
    item: &'static WardrobeItem,
    slot_index: usize,
}

/// Builds the ordered list of items for `gender`, slot by slot in catalog order.
fn build_entries(req: &SweepRequest, gender: WardrobeGender) -> Vec<SweepEntry> {
    let mut out = Vec::new();
    for &slot in &req.slots {
        for (i, item) in items_for_slot_and_gender(slot, gender)
            .into_iter()
            .enumerate()
        {
            out.push(SweepEntry {
                item,
                slot_index: i + 1,
            });
        }
    }
    out.into_iter()
        .skip(req.start)
        .step_by(req.stride.max(1))
        .take(req.limit)
        .collect()
}

/// Whether the Creator camera should zoom on the face for this item.
pub fn wants_face_zoom(item: &WardrobeItem) -> bool {
    match item.slot {
        WardrobeSlot::Hair
        | WardrobeSlot::HairColor
        | WardrobeSlot::FacialHair
        | WardrobeSlot::Eyebrows => true,
        WardrobeSlot::Accessory => matches!(
            item.sub_category,
            "Hats & Caps" | "Glasses" | "Headphones & Earbuds" | "Necklaces & Chains"
        ),
        _ => false,
    }
}

/// `base` with the one slot of `item` set to that item.
pub fn appearance_wearing(base: &ParsedAppearance, item: &WardrobeItem) -> ParsedAppearance {
    let mut app = base.clone();
    match item.slot {
        WardrobeSlot::Hair => app.hair_item_hash = item.hash,
        WardrobeSlot::HairColor => app.hair_color_item_hash = item.hash,
        WardrobeSlot::FacialHair => app.beard_item_hash = item.hash,
        WardrobeSlot::Eyebrows => app.eyebrows_item_hash = item.hash,
        WardrobeSlot::Top => app.top_item_hash = item.hash,
        WardrobeSlot::Pants => app.pants_item_hash = item.hash,
        WardrobeSlot::Shoes => app.shoes_item_hash = item.hash,
        WardrobeSlot::Accessory => app.accessory_item_hash = item.hash,
    }
    app
}

/// Keeps only the characters a capture label may hold.
fn label_safe(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect()
}

fn csv_field(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}

#[derive(Debug)]
enum Step {
    /// Waits before the first item (a body model swap runs first).
    Delay {
        until: Instant,
    },
    Apply,
    WaitWorn {
        since: Instant,
    },
    Settle {
        since: Instant,
        worn_ms: Option<u128>,
    },
    Capture {
        since: Instant,
        label: String,
        worn_ms: Option<u128>,
    },
}

/// What the runtime should do this tick.
#[derive(Debug)]
pub enum SweepAction {
    Idle,
    Wear {
        appearance: ParsedAppearance,
        face_zoom: bool,
    },
    Finished {
        worn: usize,
        missing: usize,
    },
}

/// A running sweep.
pub struct WardrobeSweep {
    dir: PathBuf,
    gender: WardrobeGender,
    capture: bool,
    settle: Duration,
    entries: Vec<SweepEntry>,
    pos: usize,
    step: Step,
    csv: Option<std::fs::File>,
    worn: usize,
    missing: usize,
}

impl WardrobeSweep {
    /// Starts a sweep for `gender` and writes the CSV header.
    pub fn start(dir: &Path, req: &SweepRequest, gender: WardrobeGender, delay: Duration) -> Self {
        let entries = build_entries(req, gender);
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let csv_path = dir.join(format!(
            "wardrobe_sweep_{}_{stamp}.csv",
            gender_name(gender)
        ));
        let mut csv = crate::sp_isolation::guard_mp_write_path(&csv_path)
            .ok()
            .and_then(|p| std::fs::File::create(p).ok());
        if let Some(f) = csv.as_mut() {
            let _ = writeln!(
                f,
                "n,gender,slot,sub_category,slot_index,hash,name,worn,ms_to_worn,label"
            );
        }
        crate::diag_log::log(
            "wardrobe_sweep",
            &format!(
                "start gender={} items={} slots={:?} start={}",
                gender_name(gender),
                entries.len(),
                req.slots,
                req.start
            ),
        );
        Self {
            dir: dir.to_path_buf(),
            gender,
            capture: req.capture,
            settle: req.settle,
            entries,
            pos: 0,
            step: Step::Delay {
                until: Instant::now() + delay,
            },
            csv,
            worn: 0,
            missing: 0,
        }
    }

    fn record(&mut self, worn_ms: Option<u128>, label: &str) {
        let Some(e) = self.entries.get(self.pos).copied() else {
            return;
        };
        if worn_ms.is_some() {
            self.worn += 1;
        } else {
            self.missing += 1;
        }
        if let Some(f) = self.csv.as_mut() {
            let _ = writeln!(
                f,
                "{},{},{},{},{},0x{:08x},{},{},{},{}",
                self.pos,
                gender_name(self.gender),
                slot_name(e.item.slot),
                csv_field(e.item.sub_category),
                e.slot_index,
                e.item.hash,
                csv_field(e.item.display_name),
                u8::from(worn_ms.is_some()),
                worn_ms.map_or(-1, |m| m as i64),
                label
            );
            let _ = f.flush();
        }
    }

    /// Advances the sweep by one tick. `worn` reads what the Creator ped wears right now.
    pub fn tick(
        &mut self,
        base: &ParsedAppearance,
        worn: impl FnOnce() -> Vec<WornComponent>,
    ) -> SweepAction {
        if self.dir.join("wardrobe_sweep.stop").exists() {
            let _ = std::fs::remove_file(self.dir.join("wardrobe_sweep.stop"));
            self.pos = self.entries.len();
        }
        let Some(entry) = self.entries.get(self.pos).copied() else {
            crate::diag_log::log(
                "wardrobe_sweep",
                &format!("done worn={} missing={}", self.worn, self.missing),
            );
            return SweepAction::Finished {
                worn: self.worn,
                missing: self.missing,
            };
        };
        let now = Instant::now();
        match &self.step {
            Step::Delay { until } => {
                if now >= *until {
                    self.step = Step::Apply;
                }
            }
            Step::Apply => {
                self.step = Step::WaitWorn { since: now };
                return SweepAction::Wear {
                    appearance: appearance_wearing(base, entry.item),
                    face_zoom: wants_face_zoom(entry.item),
                };
            }
            Step::WaitWorn { since } => {
                let since = *since;
                if worn().iter().any(|c| c.item_hash == entry.item.hash) {
                    self.step = Step::Settle {
                        since: now,
                        worn_ms: Some(now.duration_since(since).as_millis()),
                    };
                } else if now.duration_since(since) > WORN_TIMEOUT {
                    self.step = Step::Settle {
                        since: now,
                        worn_ms: None,
                    };
                }
            }
            Step::Settle { since, worn_ms } => {
                if now.duration_since(*since) >= self.settle {
                    let worn_ms = *worn_ms;
                    let label = format!(
                        "{}_{}_{:04}_{:08x}_{}",
                        &gender_name(self.gender)[..1],
                        slot_name(entry.item.slot),
                        entry.slot_index,
                        entry.item.hash,
                        if worn_ms.is_some() { "ok" } else { "MISSING" }
                    );
                    let label = label_safe(&label);
                    if self.capture {
                        let _ = std::fs::write(self.dir.join("capture.req"), &label);
                        self.step = Step::Capture {
                            since: now,
                            label,
                            worn_ms,
                        };
                    } else {
                        self.record(worn_ms, "");
                        self.pos += 1;
                        self.step = Step::Apply;
                    }
                }
            }
            Step::Capture {
                since,
                label,
                worn_ms,
            } => {
                let written = self.dir.join(format!("{label}.bmp")).exists()
                    && !self.dir.join("capture.req").exists();
                if written || now.duration_since(*since) > CAPTURE_TIMEOUT {
                    let (label, worn_ms) = (label.clone(), *worn_ms);
                    self.record(worn_ms, &label);
                    self.pos += 1;
                    self.step = Step::Apply;
                }
            }
        }
        SweepAction::Idle
    }
}

/// The QA folder, when QA captures are on.
pub fn qa_dir() -> Option<PathBuf> {
    let raw = std::env::var_os("AMERICASM_QA_CAPTURE_DIR")?;
    if raw.is_empty() {
        return None;
    }
    let p = PathBuf::from(raw);
    let safe = crate::sp_isolation::guard_mp_write_path(&p.join("probe.txt")).ok()?;
    safe.parent().map(Path::to_path_buf)
}

/// Takes a waiting sweep request from the QA folder, if there is one.
pub fn take_request(dir: &Path) -> Option<SweepRequest> {
    let path = dir.join("wardrobe_sweep.req");
    let text = std::fs::read_to_string(&path).ok()?;
    let _ = std::fs::remove_file(&path);
    Some(parse_request(&text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_parses_slots_and_numbers() {
        let r = parse_request(
            "slots=Accessory,top\nstart=5\nlimit=10\nsettle_ms=20\ncapture=0\nmodel=0x0439_4769_D393_0D70\nstride=3",
        );
        assert_eq!(r.model, Some(0x0439_4769_D393_0D70));
        assert_eq!(r.stride, 3);
        assert_eq!(r.slots, vec![WardrobeSlot::Accessory, WardrobeSlot::Top]);
        assert_eq!((r.start, r.limit, r.capture), (5, 10, false));
        assert_eq!(r.settle, Duration::from_millis(50));
        assert_eq!(parse_request("slots=all").slots.len(), 8);
    }

    #[test]
    fn entries_cover_every_item_of_one_gender_with_creator_indices() {
        let req = SweepRequest {
            slots: vec![WardrobeSlot::Accessory],
            ..SweepRequest::default()
        };
        let female = build_entries(&req, WardrobeGender::Female);
        let expected = items_for_slot_and_gender(WardrobeSlot::Accessory, WardrobeGender::Female);
        assert_eq!(female.len(), expected.len());
        assert!(female.len() > 400);
        assert_eq!(female[0].slot_index, 1);
        assert_eq!(female.last().map(|e| e.slot_index), Some(expected.len()));
        assert!(
            female
                .iter()
                .all(|e| e.item.gender.matches(WardrobeGender::Female))
        );
    }

    #[test]
    fn wearing_sets_only_the_items_slot() {
        let base = ParsedAppearance::default();
        let hat = items_for_slot_and_gender(WardrobeSlot::Accessory, WardrobeGender::Male)
            .into_iter()
            .find(|i| i.sub_category == "Hats & Caps")
            .expect("a hat");
        let app = appearance_wearing(&base, hat);
        assert_eq!(app.accessory_item_hash, hat.hash);
        assert_eq!(app.top_item_hash, 0);
        assert!(wants_face_zoom(hat));
    }

    #[test]
    fn labels_keep_only_capture_safe_characters() {
        assert_eq!(label_safe("f_acc_0001_abc&d"), "f_acc_0001_abc_d");
    }
}
