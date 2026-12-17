//! Reading records through the shared vocabulary (`americasm-diagschema`).
//!
//! Every measurement the detectors use is read by [`Field`], which tries each registered
//! spelling. That is what lets one analyser read 3.3.1 recordings, current recordings and
//! synthetic bundles without a second, drifting list of names. [`check`] also reports what it
//! had to translate, what it could not read and which record schema the bundle declares.

use std::collections::BTreeMap;

use americasm_diagschema::{self as ds, Field, Side, f};
use serde::Serialize;
use serde_json::Value;

use crate::bundle::{Bundle, Record};

/// Events whose fields the shared schema covers; unknown keys on them are drift.
const COVERED_PREFIXES: &[&str] = &[
    "sync.",
    "entity.",
    "vehicle.body",
    "interp",
    "ownership.",
    "seat.",
    "action.",
];

impl Record {
    pub fn get_f64(&self, field: &Field) -> Option<f64> {
        field
            .spellings
            .iter()
            .find_map(|k| self.f64(k).filter(|v| v.is_finite()))
    }
    pub fn get_i64(&self, field: &Field) -> Option<i64> {
        field.spellings.iter().find_map(|k| self.i64(k))
    }
    /// Only a JSON boolean counts: `null`, strings and numbers are "not measured".
    pub fn get_bool(&self, field: &Field) -> Option<bool> {
        field.spellings.iter().find_map(|k| self.bool(k))
    }
    /// Three finite numbers or nothing.
    pub fn get_vec3(&self, field: &Field) -> Option<[f64; 3]> {
        field
            .spellings
            .iter()
            .find_map(|k| self.vec3(k).filter(|v| v.iter().all(|c| c.is_finite())))
    }
    /// Engine instance id: positive integers only (0 or negative is "not known").
    pub fn instance(&self) -> Option<i64> {
        self.get_i64(&f::INSTANCE).filter(|i| *i > 0)
    }
}

/// Foot contact for one side on one record, with how it is known.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Contact {
    /// Native engine contact flag.
    Native(bool),
    /// Recorder heuristic (estimate with confidence) or a legacy contact probability.
    Estimated(bool),
    /// No contact information on this record. Positions alone never establish contact.
    Unknown,
}

impl Contact {
    pub fn planted(self) -> Option<bool> {
        match self {
            Self::Native(c) | Self::Estimated(c) => Some(c),
            Self::Unknown => None,
        }
    }
}

/// Minimum confidence for a heuristic contact estimate to be used at all.
pub const MIN_ESTIMATE_CONFIDENCE: f64 = 0.5;

pub fn contact(r: &Record, side: Side) -> Contact {
    let (_, native, est, conf, prob) = ds::feet(side);
    if let Some(c) = r.get_bool(&native) {
        return Contact::Native(c);
    }
    if let Some(c) = r.get_bool(&est) {
        // Confidence is in the estimate either way; a low-confidence estimate is no evidence.
        return match r.get_f64(&conf) {
            Some(k) if k < MIN_ESTIMATE_CONFIDENCE => Contact::Unknown,
            _ => Contact::Estimated(c),
        };
    }
    if let Some(p) = r.get_f64(&prob) {
        return Contact::Estimated(p >= 0.5);
    }
    Contact::Unknown
}

pub fn foot_pos(r: &Record, side: Side) -> Option<[f64; 3]> {
    r.get_vec3(&ds::feet(side).0)
}

/// What the reader had to do to understand the bundle.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Compat {
    /// Record schema the bundle declares (1 when a recorder predates the key).
    pub record_schema: u32,
    /// Newest record schema this analyser reads.
    pub reader_schema: u32,
    /// Set when the bundle cannot be read correctly; the run result is then UNSUPPORTED.
    pub unsupported: Option<String>,
    /// `spelling → field id` translations used, with counts (old or other-tool spellings).
    pub translated: BTreeMap<String, usize>,
    /// Fields on covered events that are in no registry: recorder drift. Each is unread data.
    pub unknown_fields: usize,
    /// Up to 20 `event: key` examples of unknown fields.
    pub unknown_examples: Vec<String>,
    /// Body rows that got `target_vel` from an exactly matching interpolation row.
    pub joined_target_vel: usize,
    /// Body rows where a join candidate existed but was not unique; left without `target_vel`.
    pub ambiguous_joins: usize,
}

/// Reads the declared schema, counts translations and unknown fields, and joins `target_vel`.
pub fn check(b: &mut Bundle) -> Compat {
    let mut c = Compat {
        record_schema: 1,
        reader_schema: ds::RECORD_SCHEMA_VERSION,
        ..Compat::default()
    };
    for (p, m) in b
        .manifests
        .iter()
        .chain([(&String::from("run"), &b.manifest)])
    {
        let Some(raw) = m.get("record_schema") else {
            continue;
        };
        let v = match raw {
            Value::String(s) => ds::parse_record_schema(s),
            Value::Number(n) => n.as_u64().and_then(|n| u32::try_from(n).ok()),
            _ => None,
        };
        match v {
            Some(v) if v > ds::RECORD_SCHEMA_VERSION => {
                c.record_schema = c.record_schema.max(v);
                c.unsupported = Some(format!(
                    "{p} declares record schema {v}; this am-diag reads up to {}. Update am-diag.",
                    ds::RECORD_SCHEMA_VERSION
                ));
            }
            Some(v) if v < ds::OLDEST_READABLE_VERSION => {
                c.unsupported = Some(format!("{p} declares record schema {v}, too old to read"));
            }
            Some(v) => c.record_schema = c.record_schema.max(v),
            None => {
                c.unsupported = Some(format!("{p} declares an unreadable record schema {raw}"));
            }
        }
    }

    for r in &b.records {
        if !COVERED_PREFIXES.iter().any(|p| r.event.starts_with(p)) {
            continue;
        }
        for key in r.fields.keys() {
            if let Some(field) = ds::lookup(&r.event, key) {
                if field.name() != key {
                    *c.translated
                        .entry(format!("{key} -> {}", field.id))
                        .or_insert(0) += 1;
                }
            } else if !ds::known(&r.event, key) {
                c.unknown_fields += 1;
                let ex = format!("{}: {key}", r.event);
                if c.unknown_examples.len() < 20 && !c.unknown_examples.contains(&ex) {
                    c.unknown_examples.push(ex);
                }
            }
        }
    }
    join_target_vel(b, &mut c);
    c
}

/// Identity of a state sample, for joining rows written by the same participant and tick.
fn join_key(r: &Record) -> Option<(String, String, Option<i64>, Option<i64>, i64, i64, i64)> {
    Some((
        r.participant.clone(),
        r.entity()?,
        r.get_i64(&f::GENERATION),
        r.instance(),
        r.i64("frame_id")?,
        r.get_i64(&f::SEQUENCE)?,
        r.get_i64(&f::SOURCE_TICK)?,
    ))
}

/// Copies the measured network target velocity from the interpolation row of the same
/// participant, entity, generation, instance, frame, sequence and source tick onto a body row
/// that lacks it. Only an exactly matching, unique row with the same measured target position
/// counts; anything else leaves the vector unknown. Marks the row `_joined: ["target_vel"]`.
fn join_target_vel(b: &mut Bundle, c: &mut Compat) {
    type Key = (String, String, Option<i64>, Option<i64>, i64, i64, i64);
    let mut interps: BTreeMap<Key, Vec<([f64; 3], Option<[f64; 3]>)>> = BTreeMap::new();
    for r in &b.records {
        if !ds::INTERP_EVENTS.contains(&r.event.as_str()) {
            continue;
        }
        if let (Some(k), Some(v)) = (join_key(r), r.get_vec3(&f::INTERP_VEL)) {
            let pos = r.vec3("pos").or_else(|| r.vec3("target_pos"));
            interps.entry(k).or_default().push((v, pos));
        }
    }
    if interps.is_empty() {
        return;
    }
    for r in &mut b.records {
        if !ds::PED_BODY_EVENTS.contains(&r.event.as_str()) || r.get_vec3(&f::TARGET_VEL).is_some()
        {
            continue;
        }
        let Some(k) = join_key(r) else { continue };
        let Some(cands) = interps.get(&k) else {
            continue;
        };
        let target = r.get_vec3(&f::TARGET_POS);
        let matching: Vec<&([f64; 3], Option<[f64; 3]>)> = cands
            .iter()
            .filter(|(_, p)| match (p, target) {
                (Some(p), Some(t)) => p.iter().zip(t).all(|(a, b)| (a - b).abs() < 1e-6),
                _ => false,
            })
            .collect();
        if matching.len() != 1 {
            c.ambiguous_joins += 1;
            continue;
        }
        let v = matching[0].0;
        r.fields.insert(
            "target_vel".into(),
            Value::Array(v.iter().map(|x| Value::from(*x)).collect()),
        );
        r.fields
            .insert("_joined".into(), Value::Array(vec!["target_vel".into()]));
        c.joined_target_vel += 1;
    }
}
