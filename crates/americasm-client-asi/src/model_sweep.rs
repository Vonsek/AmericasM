//! QA-only ped model sweep. It turns the Creator ped into each listed ped model in turn and
//! records whether the model loads as the player, its gender and outfit presets, and which
//! Creator clothing slots really end up worn on it.
//!
//! It runs only when `AMERICASM_QA_CAPTURE_DIR` is set, while the Creator is open, after a
//! `model_sweep.req` file appears in that folder. The file holds `key=value` lines:
//! `list=<file>` (lines `0xKEY|category|name`), `start=0`, `limit=100000`, `settle_ms=1500`,
//! `capture=1` (0 none, 1 a frame of the model's own look, 2 also a frame wearing the test items).
//! A `model_sweep.stop` file ends a running sweep. One CSV row per model is flushed at once, so a
//! game crash loses at most the model it was on; a new request with `start=` resumes.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::metaped_wardrobe::{
    WardrobeGender, WardrobeSlot, WornComponent, items_for_slot_and_gender,
};
use crate::world_sync::{ParsedAppearance, PedModelProbe};

/// Longest wait for the player to become the requested model.
const SWAP_TIMEOUT: Duration = Duration::from_secs(20);
/// Longest wait for the test items to show up as worn.
const WORN_TIMEOUT: Duration = Duration::from_secs(5);
/// Longest wait for the overlay to write one frame.
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(3);

/// The clothing slots tried on every model, in CSV bit order.
pub const TEST_SLOTS: [WardrobeSlot; 6] = [
    WardrobeSlot::Top,
    WardrobeSlot::Pants,
    WardrobeSlot::Shoes,
    WardrobeSlot::Hair,
    WardrobeSlot::FacialHair,
    WardrobeSlot::Accessory,
];

/// One model to try.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelEntry {
    pub key: u64,
    pub category: String,
    pub name: String,
}

/// What the sweep was asked to cover.
#[derive(Clone, Debug, PartialEq)]
pub struct ModelSweepRequest {
    pub list: Option<PathBuf>,
    pub start: usize,
    pub limit: usize,
    pub settle: Duration,
    pub capture: u8,
    /// Skip the test clothes (only load each model and take its own look).
    pub no_wear: bool,
    /// Wait this long after the test clothes are worn before the dressed picture and the
    /// leftover check, so the clothing job's later removal passes have run.
    pub dress_wait: Duration,
}

impl Default for ModelSweepRequest {
    fn default() -> Self {
        Self {
            list: None,
            start: 0,
            limit: usize::MAX,
            settle: Duration::from_millis(1500),
            capture: 1,
            no_wear: false,
            dress_wait: Duration::ZERO,
        }
    }
}

/// Parses a `model_sweep.req` file.
pub fn parse_request(text: &str) -> ModelSweepRequest {
    let mut req = ModelSweepRequest::default();
    for line in text.lines() {
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let v = v.trim();
        match k.trim() {
            "list" if !v.is_empty() => req.list = Some(PathBuf::from(v)),
            "start" => req.start = v.parse().unwrap_or(0),
            "limit" => req.limit = v.parse().unwrap_or(usize::MAX),
            "settle_ms" => {
                req.settle = Duration::from_millis(v.parse::<u64>().unwrap_or(1500).max(100));
            }
            "capture" => req.capture = v.parse().unwrap_or(1),
            "wear" => req.no_wear = v == "0",
            "dress_wait_ms" => req.dress_wait = Duration::from_millis(v.parse().unwrap_or(0)),
            _ => {}
        }
    }
    req
}

/// Parses list lines `0xKEY|category|name` (or `category|name|0xKEY`); other lines are skipped.
pub fn parse_list(text: &str) -> Vec<ModelEntry> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let parts: Vec<&str> = line.split('|').map(str::trim).collect();
        let key_of = |s: &str| {
            let hex = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X"))?;
            u64::from_str_radix(&hex.replace('_', ""), 16).ok()
        };
        let entry = match parts.as_slice() {
            [k, cat, name, ..] if key_of(k).is_some() => ModelEntry {
                key: key_of(k).unwrap_or(0),
                category: (*cat).to_owned(),
                name: (*name).to_owned(),
            },
            [cat, name, k, ..] if key_of(k).is_some() => ModelEntry {
                key: key_of(k).unwrap_or(0),
                category: (*cat).to_owned(),
                name: (*name).to_owned(),
            },
            _ => continue,
        };
        if entry.key != 0 {
            out.push(entry);
        }
    }
    out
}

/// The test appearance for a model of `gender`: one item per [`TEST_SLOTS`] slot (no beard for
/// women), returned with the item hash of each slot (`0` = not tried).
pub fn test_appearance(
    model: u64,
    gender: WardrobeGender,
) -> (ParsedAppearance, [u32; TEST_SLOTS.len()]) {
    let mut app = ParsedAppearance {
        ped_model: model,
        ..ParsedAppearance::default()
    };
    let mut tried = [0u32; TEST_SLOTS.len()];
    for (i, slot) in TEST_SLOTS.iter().enumerate() {
        if *slot == WardrobeSlot::FacialHair && gender == WardrobeGender::Female {
            continue;
        }
        let items = items_for_slot_and_gender(*slot, gender);
        // An everyday piece, not the first oddity in the list; a plain T-shirt as the top, so a
        // top that does not show is plain to see.
        let tee = (*slot == WardrobeSlot::Top)
            .then(|| items.iter().find(|it| it.display_name.contains("T-Shirt")))
            .flatten();
        let Some(item) = tee
            .or_else(|| items.get(items.len() / 3))
            .or_else(|| items.first())
        else {
            continue;
        };
        tried[i] = item.hash;
        match slot {
            WardrobeSlot::Top => app.top_item_hash = item.hash,
            WardrobeSlot::Pants => app.pants_item_hash = item.hash,
            WardrobeSlot::Shoes => app.shoes_item_hash = item.hash,
            WardrobeSlot::Hair => app.hair_item_hash = item.hash,
            WardrobeSlot::FacialHair => app.beard_item_hash = item.hash,
            WardrobeSlot::Accessory => app.accessory_item_hash = item.hash,
            _ => {}
        }
    }
    (app, tried)
}

/// Bit `i` set when the item tried in [`TEST_SLOTS`]`[i]` is worn.
pub fn worn_mask(tried: &[u32; TEST_SLOTS.len()], worn: &[WornComponent]) -> u8 {
    let mut mask = 0u8;
    for (i, hash) in tried.iter().enumerate() {
        if *hash != 0 && worn.iter().any(|c| c.item_hash == *hash) {
            mask |= 1 << i;
        }
    }
    mask
}

fn tried_mask(tried: &[u32; TEST_SLOTS.len()]) -> u8 {
    tried
        .iter()
        .enumerate()
        .filter(|(_, h)| **h != 0)
        .fold(0u8, |m, (i, _)| m | (1 << i))
}

/// What the runtime should do this tick.
#[derive(Debug)]
pub enum ModelSweepAction {
    Idle,
    /// Make the player this model, wearing nothing from the Creator.
    Swap {
        model: u64,
        appearance: ParsedAppearance,
    },
    /// Put these items on the current model.
    Wear {
        appearance: ParsedAppearance,
    },
    Finished {
        done: usize,
    },
}

#[derive(Debug)]
enum Step {
    Probe,
    WaitSwap { since: Instant },
    Settle { since: Instant },
    CaptureLook { since: Instant, label: String },
    Wear,
    WaitWorn { since: Instant },
    DressWait { since: Instant },
    CaptureDressed { since: Instant, label: String },
}

#[derive(Debug, Default, Clone)]
struct Row {
    probe: Option<PedModelProbe>,
    swap_ms: Option<u128>,
    worn: u8,
    tried: [u32; TEST_SLOTS.len()],
    worn_ms: Option<u128>,
    labels: Vec<String>,
    /// Categories of the character's own outfit, before the test clothes.
    own_cats: Vec<u32>,
    /// Body layers under its clothes (`basetops`+`basebottoms` or `bodyuppers`+`bodylowers`).
    base_layers: bool,
    /// Categories of its own clothing still worn over or under the test clothes.
    left_cats: Vec<u32>,
}

fn cats_text(cats: &[u32]) -> String {
    cats.iter()
        .map(|c| format!("{c:08x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// A running model sweep.
pub struct ModelSweep {
    dir: PathBuf,
    entries: Vec<ModelEntry>,
    first_index: usize,
    pos: usize,
    settle: Duration,
    capture: u8,
    no_wear: bool,
    dress_wait: Duration,
    step: Step,
    row: Row,
    csv: Option<std::fs::File>,
    done: usize,
}

impl ModelSweep {
    /// Starts a sweep over `req.list` from `req.start`; `None` when the list is missing or empty.
    pub fn start(dir: &Path, req: &ModelSweepRequest) -> Option<Self> {
        let list = req.list.as_ref()?;
        let text = std::fs::read_to_string(list).ok()?;
        let all = parse_list(&text);
        let entries: Vec<ModelEntry> = all.into_iter().skip(req.start).take(req.limit).collect();
        if entries.is_empty() {
            return None;
        }
        let csv_path = dir.join("model_sweep.csv");
        let new_file = !csv_path.exists();
        let mut csv = crate::sp_isolation::guard_mp_write_path(&csv_path)
            .ok()
            .and_then(|p| {
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(p)
                    .ok()
            });
        if new_file && let Some(f) = csv.as_mut() {
            let _ = writeln!(
                f,
                "n,key,category,name,is_ped,female,outfits,loco,identity,swap_ok,swap_ms,tried,worn,worn_ms,labels,base,own_cats,left_cats"
            );
        }
        crate::diag_log::log(
            "model_sweep",
            &format!("start models={} start={}", entries.len(), req.start),
        );
        Some(Self {
            dir: dir.to_path_buf(),
            entries,
            first_index: req.start,
            pos: 0,
            settle: req.settle,
            capture: req.capture,
            no_wear: req.no_wear,
            dress_wait: req.dress_wait,
            step: Step::Probe,
            row: Row::default(),
            csv,
            done: 0,
        })
    }

    fn record(&mut self) {
        let Some(e) = self.entries.get(self.pos) else {
            return;
        };
        let n = self.first_index + self.pos;
        let p = self.row.probe.unwrap_or_default();
        if let Some(f) = self.csv.as_mut() {
            let _ = writeln!(
                f,
                "{n},0x{:016x},\"{}\",\"{}\",{},{},{},0x{:08x},0x{:08x},{},{},{},{},{},{},{},{},{}",
                e.key,
                e.category.replace('"', "'"),
                e.name.replace('"', "'"),
                u8::from(self.row.probe.is_some_and(|p| p.is_ped)),
                u8::from(p.female),
                p.outfit_presets,
                p.loco_group,
                p.identity,
                u8::from(self.row.swap_ms.is_some()),
                self.row.swap_ms.map_or(-1, |m| m as i64),
                tried_mask(&self.row.tried),
                self.row.worn,
                self.row.worn_ms.map_or(-1, |m| m as i64),
                self.row.labels.join(" "),
                u8::from(self.row.base_layers),
                cats_text(&self.row.own_cats),
                cats_text(&self.row.left_cats),
            );
            let _ = f.flush();
        }
        self.done += 1;
        self.pos += 1;
        self.row = Row::default();
        self.step = Step::Probe;
    }

    fn label(&self, kind: &str) -> String {
        let n = self.first_index + self.pos;
        let key = self.entries.get(self.pos).map_or(0, |e| e.key);
        format!("m{n:04}_{key:016x}_{kind}")
    }

    /// Advances the sweep by one tick. `current_model` is the player's model now, `probe` reads a
    /// model record, `worn` reads what the player wears now.
    pub fn tick(
        &mut self,
        current_model: u64,
        probe: impl FnOnce(u64) -> Option<PedModelProbe>,
        worn: impl FnOnce() -> Vec<WornComponent>,
    ) -> ModelSweepAction {
        if self.dir.join("model_sweep.stop").exists() {
            let _ = std::fs::remove_file(self.dir.join("model_sweep.stop"));
            self.pos = self.entries.len();
        }
        let Some(entry) = self.entries.get(self.pos).cloned() else {
            crate::diag_log::log("model_sweep", &format!("done models={}", self.done));
            return ModelSweepAction::Finished { done: self.done };
        };
        let now = Instant::now();
        match &self.step {
            Step::Probe => {
                let p = probe(entry.key);
                self.row.probe = p;
                if !p.is_some_and(|p| p.is_ped) {
                    self.record();
                    return ModelSweepAction::Idle;
                }
                self.step = Step::WaitSwap { since: now };
                return ModelSweepAction::Swap {
                    model: entry.key,
                    appearance: ParsedAppearance {
                        ped_model: entry.key,
                        ..ParsedAppearance::default()
                    },
                };
            }
            Step::WaitSwap { since } => {
                let since = *since;
                if current_model == entry.key {
                    self.row.swap_ms = Some(now.duration_since(since).as_millis());
                    self.step = Step::Settle { since: now };
                } else if now.duration_since(since) > SWAP_TIMEOUT {
                    self.record();
                }
            }
            Step::Settle { since } => {
                if now.duration_since(*since) >= self.settle {
                    let own: Vec<u32> = worn().iter().map(|c| c.category_hash).collect();
                    self.row.base_layers = crate::metaped_wardrobe::has_base_body_layers(&own);
                    let mut cats: Vec<u32> = own
                        .into_iter()
                        .filter(|&c| !crate::metaped_wardrobe::is_protected_body_category(c))
                        .collect();
                    cats.sort_unstable();
                    cats.dedup();
                    self.row.own_cats = cats;
                    if self.capture >= 1 {
                        let label = self.label("look");
                        let _ = std::fs::write(self.dir.join("capture.req"), &label);
                        self.step = Step::CaptureLook { since: now, label };
                    } else if self.no_wear {
                        self.record();
                    } else {
                        self.step = Step::Wear;
                    }
                }
            }
            Step::CaptureLook { since, label } => {
                if self.capture_done(label) || now.duration_since(*since) > CAPTURE_TIMEOUT {
                    let label = label.clone();
                    self.row.labels.push(label);
                    if self.no_wear {
                        self.record();
                    } else {
                        self.step = Step::Wear;
                    }
                }
            }
            Step::Wear => {
                let female = self.row.probe.is_some_and(|p| p.female);
                let gender = if female {
                    WardrobeGender::Female
                } else {
                    WardrobeGender::Male
                };
                let (appearance, tried) = test_appearance(entry.key, gender);
                self.row.tried = tried;
                self.step = Step::WaitWorn { since: now };
                return ModelSweepAction::Wear { appearance };
            }
            Step::WaitWorn { since } => {
                let since = *since;
                let now_worn = worn();
                let mask = worn_mask(&self.row.tried, &now_worn);
                let all = tried_mask(&self.row.tried);
                if mask == all || now.duration_since(since) > WORN_TIMEOUT {
                    self.row.worn = mask;
                    self.row.worn_ms = (mask != 0).then(|| now.duration_since(since).as_millis());
                    self.step = Step::DressWait { since: now };
                }
            }
            Step::DressWait { since } => {
                if now.duration_since(*since) >= self.dress_wait {
                    let now_worn = worn();
                    // Pieces that came off again in the later removal passes count as not worn.
                    self.row.worn = worn_mask(&self.row.tried, &now_worn);
                    let mut left: Vec<u32> = now_worn
                        .iter()
                        .filter(|c| !self.row.tried.contains(&c.item_hash))
                        .map(|c| c.category_hash)
                        .filter(|&c| !crate::metaped_wardrobe::is_protected_body_category(c))
                        .collect();
                    left.sort_unstable();
                    left.dedup();
                    self.row.left_cats = left;
                    if self.capture >= 2 {
                        let label = self.label("dressed");
                        let _ = std::fs::write(self.dir.join("capture.req"), &label);
                        self.step = Step::CaptureDressed { since: now, label };
                    } else {
                        self.record();
                    }
                }
            }
            Step::CaptureDressed { since, label } => {
                if self.capture_done(label) || now.duration_since(*since) > CAPTURE_TIMEOUT {
                    let label = label.clone();
                    self.row.labels.push(label);
                    self.record();
                }
            }
        }
        ModelSweepAction::Idle
    }

    fn capture_done(&self, label: &str) -> bool {
        self.dir.join(format!("{label}.bmp")).exists() && !self.dir.join("capture.req").exists()
    }
}

/// Takes a waiting model sweep request from the QA folder, if there is one.
pub fn take_request(dir: &Path) -> Option<ModelSweepRequest> {
    let path = dir.join("model_sweep.req");
    let text = std::fs::read_to_string(&path).ok()?;
    let _ = std::fs::remove_file(&path);
    Some(parse_request(&text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_and_list_parse() {
        let r = parse_request("list=C:\\qa\\peds.txt\nstart=40\nlimit=5\nsettle_ms=20\ncapture=2");
        assert_eq!(r.list, Some(PathBuf::from("C:\\qa\\peds.txt")));
        assert_eq!((r.start, r.limit, r.capture), (40, 5, 2));
        assert_eq!(r.settle, Duration::from_millis(100));
        let l = parse_list(
            "# peds\n0x682F75490EDA43FB|Player|ag_beu_player01_m_00\nStory|cs_abel|0x00000000000000AB\nbad line\n",
        );
        assert_eq!(l.len(), 2);
        assert_eq!(l[0].key, 0x682F_7549_0EDA_43FB);
        assert_eq!(
            (l[1].category.as_str(), l[1].name.as_str()),
            ("Story", "cs_abel")
        );
    }

    #[test]
    fn test_items_cover_each_slot_and_skip_beards_for_women() {
        let (app, tried) = test_appearance(1, WardrobeGender::Male);
        assert!(tried.iter().all(|h| *h != 0));
        assert_eq!(app.top_item_hash, tried[0]);
        assert_eq!(app.beard_item_hash, tried[4]);
        let (fem, tried_f) = test_appearance(2, WardrobeGender::Female);
        assert_eq!(tried_f[4], 0);
        assert_eq!(fem.beard_item_hash, 0);
        assert_eq!(fem.ped_model, 2);
        let worn = [WornComponent {
            item_hash: tried[1],
            category_hash: 0,
        }];
        assert_eq!(worn_mask(&tried, &worn), 0b10);
        assert_eq!(tried_mask(&tried_f), 0b10_1111);
    }
}
