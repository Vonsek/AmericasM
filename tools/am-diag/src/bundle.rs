//! Loading a run bundle (`run-<uuid>/`) into memory.
//!
//! The reader is deliberately tolerant: unknown fields are kept, missing optional files are
//! skipped, and malformed lines are counted instead of aborting the whole report. See
//! `SCHEMA.md` for the layout this expects.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value};

/// One parsed JSONL record.
#[derive(Clone, Debug)]
pub struct Record {
    /// `client-A`, `client-B`, `server` or `run` for top-level files.
    pub participant: String,
    /// File stem the record came from (`locomotion`, `transport`, ...).
    pub stream: String,
    pub event: String,
    /// Monotonic time on the participant's own clock (µs).
    pub mono_us: i64,
    /// Monotonic time aligned to the server clock (µs). Equals `mono_us` when no clock-sync exists.
    pub t_us: i64,
    pub fields: Map<String, Value>,
}

impl Record {
    pub fn f64(&self, key: &str) -> Option<f64> {
        self.fields.get(key).and_then(Value::as_f64)
    }
    pub fn i64(&self, key: &str) -> Option<i64> {
        self.fields.get(key).and_then(Value::as_i64)
    }
    pub fn str(&self, key: &str) -> Option<&str> {
        self.fields.get(key).and_then(Value::as_str)
    }
    pub fn bool(&self, key: &str) -> Option<bool> {
        self.fields.get(key).and_then(Value::as_bool)
    }
    pub fn vec3(&self, key: &str) -> Option<[f64; 3]> {
        vec3(self.fields.get(key)?)
    }
    /// Entity key such as `player:2` or `vehicle:17`, if the record names one.
    pub fn entity(&self) -> Option<String> {
        entity_key(&self.fields)
    }
    pub fn utc_us(&self) -> Option<i64> {
        self.fields.get("utc_us").and_then(Value::as_i64)
    }
}

pub fn vec3(v: &Value) -> Option<[f64; 3]> {
    let a = v.as_array()?;
    if a.len() < 3 {
        return None;
    }
    Some([a[0].as_f64()?, a[1].as_f64()?, a[2].as_f64()?])
}

pub fn entity_key(fields: &Map<String, Value>) -> Option<String> {
    if let Some(e) = fields.get("entity").and_then(Value::as_str) {
        return Some(e.to_string());
    }
    let id = fields.get("net_id")?;
    let id = match id {
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        _ => return None,
    };
    let ty = fields
        .get("entity_type")
        .and_then(Value::as_str)
        .unwrap_or("player");
    Some(format!("{ty}:{id}"))
}

/// Clock offset sample for one participant.
#[derive(Clone, Debug)]
pub struct ClockSample {
    pub mono_us: i64,
    pub offset_us: i64,
    pub uncertainty_us: i64,
}

#[derive(Clone, Debug)]
pub struct Incident {
    pub detector: String,
    pub participant: String,
    pub entity: Option<String>,
    pub start_us: i64,
    pub end_us: i64,
    pub value: Option<f64>,
    pub threshold: Option<f64>,
    pub details: String,
    /// `recorder` when read from incidents.jsonl, `offline` when re-detected by am-diag.
    pub source: &'static str,
    /// What the finding rests on: `measured`, `joined` (exactly matched neighbouring rows),
    /// `estimated` (heuristic input; never confirms a failure on its own) or `recorder`.
    pub evidence: &'static str,
}

#[derive(Clone, Debug)]
pub struct Capture {
    pub participant: String,
    /// Path relative to the bundle root.
    pub rel_path: PathBuf,
    pub t_us: Option<i64>,
    pub marker: Option<String>,
    pub frame_id: Option<i64>,
}

#[derive(Debug, Default)]
pub struct Bundle {
    pub root: PathBuf,
    pub manifest: Value,
    pub summary: Value,
    pub scenario: Value,
    pub records: Vec<Record>,
    pub incidents: Vec<Incident>,
    pub captures: Vec<Capture>,
    pub crashes: Vec<PathBuf>,
    pub clock: BTreeMap<String, Vec<ClockSample>>,
    pub participants: Vec<String>,
    pub manifests: BTreeMap<String, Value>,
    pub participant_summaries: BTreeMap<String, Value>,
    /// Add to a record's `utc_us` to land on the shared basis (used when a participant has no
    /// clock samples).
    pub utc_to_basis_us: Option<i64>,
    /// Server (utc_us, basis_us) pairs, to map wall clock onto the server timeline piecewise.
    pub server_utc_pairs: Vec<(i64, i64)>,
    pub clock_uncertainty_only: BTreeMap<String, i64>,
    /// Lines that could not be parsed, per file.
    pub bad_lines: BTreeMap<String, usize>,
    pub t0_us: i64,
    pub t1_us: i64,
    /// Schema translation report (see `schema.rs`).
    pub compat: crate::schema::Compat,
}

impl Bundle {
    pub fn run_id(&self) -> String {
        self.manifest
            .get("run_id")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| {
                self.root
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default()
            })
    }

    pub fn duration_s(&self) -> f64 {
        (self.t1_us - self.t0_us).max(0) as f64 / 1e6
    }

    pub fn by_event<'a>(&'a self, event: &'a str) -> impl Iterator<Item = &'a Record> + 'a {
        self.records.iter().filter(move |r| r.event == event)
    }

    pub fn for_entity<'a>(&'a self, entity: &'a str) -> impl Iterator<Item = &'a Record> + 'a {
        self.records
            .iter()
            .filter(move |r| r.entity().as_deref() == Some(entity))
    }

    /// Converts a participant-local stamp to the shared timeline (µs).
    pub fn align_record(&self, participant: &str, mono_us: i64, utc_us: Option<i64>) -> i64 {
        if self.clock.contains_key(participant) {
            return self.align(participant, mono_us);
        }
        if let Some(u) = utc_us
            && !self.server_utc_pairs.is_empty()
        {
            let p = &self.server_utc_pairs;
            let i = p.partition_point(|(pu, _)| *pu <= u);
            let (pu, pb) = if i == 0 { p[0] } else { p[i - 1] };
            return pb + (u - pu);
        }
        match (utc_us, self.utc_to_basis_us) {
            (Some(u), Some(off)) => u + off,
            _ => mono_us,
        }
    }

    /// Converts a participant-local monotonic stamp using its clock samples.
    pub fn align(&self, participant: &str, mono_us: i64) -> i64 {
        let Some(samples) = self.clock.get(participant).filter(|s| !s.is_empty()) else {
            return mono_us;
        };
        // Use the latest sample at or before `mono_us`, or the first one.
        let idx = samples.partition_point(|s| s.mono_us <= mono_us);
        let s = if idx == 0 {
            &samples[0]
        } else {
            &samples[idx - 1]
        };
        mono_us + s.offset_us
    }

    /// Worst clock uncertainty seen for a participant (µs).
    pub fn clock_uncertainty_us(&self, participant: &str) -> Option<i64> {
        self.clock
            .get(participant)
            .and_then(|s| s.iter().map(|c| c.uncertainty_us).max())
            .or_else(|| self.clock_uncertainty_only.get(participant).copied())
    }
}

fn open_lines(path: &Path) -> Result<Box<dyn BufRead>> {
    let f = File::open(path).with_context(|| format!("open {}", path.display()))?;
    if path.extension().is_some_and(|e| e == "gz") {
        Ok(Box::new(BufReader::new(flate2::read::GzDecoder::new(f))))
    } else {
        Ok(Box::new(BufReader::new(f)))
    }
}

/// Reads a JSON file, returning `Value::Null` when it is missing.
fn read_json(path: &Path) -> Result<Value> {
    if !path.exists() {
        return Ok(Value::Null);
    }
    let mut s = String::new();
    File::open(path)?.read_to_string(&mut s)?;
    serde_json::from_str(&s).with_context(|| format!("parse {}", path.display()))
}

fn stem_of(path: &Path) -> String {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    name.trim_end_matches(".gz")
        .trim_end_matches(".jsonl")
        .to_string()
}

fn is_jsonl(path: &Path) -> bool {
    let n = path.to_string_lossy();
    n.ends_with(".jsonl") || n.ends_with(".jsonl.gz")
}

pub fn mono_of(obj: &Map<String, Value>) -> Option<i64> {
    ["mono_us", "monotonic_us", "t_us"]
        .iter()
        .find_map(|k| obj.get(*k).and_then(Value::as_i64))
}

/// Reads every object line of a JSONL file. Returns the objects and the count of bad lines.
pub fn read_jsonl(path: &Path) -> Result<(Vec<Map<String, Value>>, usize)> {
    let mut out = Vec::new();
    let mut bad = 0;
    for line in open_lines(path)?.lines() {
        let Ok(line) = line else {
            // A truncated .gz tail (crash mid-write) ends the stream; keep what we have.
            bad += 1;
            break;
        };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(line) {
            Ok(Value::Object(m)) => out.push(m),
            _ => bad += 1,
        }
    }
    Ok((out, bad))
}

const IMAGE_EXT: &[&str] = &["png", "jpg", "jpeg", "webp", "gif", "bmp"];
const VIDEO_EXT: &[&str] = &["mp4", "webm", "mkv"];

pub fn is_image(p: &Path) -> bool {
    p.extension()
        .map(|e| IMAGE_EXT.contains(&e.to_string_lossy().to_lowercase().as_str()))
        .unwrap_or(false)
}

pub fn is_video(p: &Path) -> bool {
    p.extension()
        .map(|e| VIDEO_EXT.contains(&e.to_string_lossy().to_lowercase().as_str()))
        .unwrap_or(false)
}

/// Loads a bundle directory (`<run_id>/` holding one folder per participant).
pub fn load(root: &Path) -> Result<Bundle> {
    if !root.is_dir() {
        bail!("{} is not a run bundle directory", root.display());
    }
    let mut b = Bundle {
        root: root.to_path_buf(),
        manifest: read_json(&root.join("manifest.json"))?,
        summary: read_json(&root.join("summary.json"))?,
        scenario: read_json(&root.join("scenario.json"))?,
        ..Default::default()
    };

    let mut dirs: Vec<PathBuf> = std::fs::read_dir(root)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    for dir in dirs {
        let name = dir.file_name().unwrap().to_string_lossy().into_owned();
        // Participant folders hold a manifest.json or at least one .jsonl stream.
        let files: Vec<PathBuf> = {
            let mut f: Vec<PathBuf> = std::fs::read_dir(&dir)?
                .filter_map(|e| e.ok().map(|e| e.path()))
                .collect();
            f.sort();
            f
        };
        let is_participant =
            dir.join("manifest.json").exists() || files.iter().any(|f| f.is_file() && is_jsonl(f));
        if !is_participant || name == "am-diag-report" {
            continue;
        }
        b.participants.push(name.clone());
        b.manifests
            .insert(name.clone(), read_json(&dir.join("manifest.json"))?);
        b.participant_summaries
            .insert(name.clone(), read_json(&dir.join("summary.json"))?);
        for f in &files {
            if f.is_file() && is_jsonl(f) && stem_of(f) != "files" {
                load_stream(&mut b, &name, f)?;
            }
        }
        for sub in ["captures", "crashes", "files"] {
            let d = dir.join(sub);
            if !d.is_dir() {
                continue;
            }
            let mut entries: Vec<PathBuf> = std::fs::read_dir(&d)?
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| p.is_file())
                .collect();
            entries.sort();
            for p in entries {
                let rel = p.strip_prefix(root).unwrap_or(&p).to_path_buf();
                if is_image(&p) || is_video(&p) {
                    if !b.captures.iter().any(|c| c.rel_path == rel) {
                        b.captures.push(Capture {
                            participant: name.clone(),
                            rel_path: rel,
                            t_us: None,
                            marker: None,
                            frame_id: None,
                        });
                    }
                } else if sub == "crashes"
                    || p.file_name().is_some_and(|n| {
                        let n = n.to_string_lossy().to_lowercase();
                        n.contains("crash") || n.ends_with(".dmp")
                    })
                {
                    b.crashes.push(rel);
                }
            }
        }
    }

    // Run-level incidents.jsonl (written by am-diag itself or an older recorder).
    for name in ["incidents.jsonl", "incidents.jsonl.gz"] {
        let p = root.join(name);
        if p.exists() {
            let (rows, bad) = read_jsonl(&p)?;
            if bad > 0 {
                b.bad_lines.insert(name.into(), bad);
            }
            for r in rows {
                b.incidents.push(incident_from(&r, "recorder"));
            }
        }
    }

    compute_clock(&mut b);
    let aligned: Vec<i64> = b
        .records
        .iter()
        .map(|r| b.align_record(&r.participant, r.mono_us, r.utc_us()))
        .collect();
    for (r, t) in b.records.iter_mut().zip(aligned) {
        r.t_us = t;
    }
    // Online incidents written by the game (<client>/incidents.jsonl, event = detector).
    let online: Vec<Incident> = b
        .records
        .iter()
        .filter(|r| r.stream == "incidents")
        .map(|r| {
            let mut i = incident_from(&r.fields, "recorder");
            if i.detector == "unknown" {
                i.detector = r.event.clone();
            }
            if i.participant.is_empty() {
                i.participant = r.participant.clone();
            }
            if r.fields.get("start_us").is_none() {
                i.start_us = r.t_us;
                i.end_us = r.t_us
                    + r.fields
                        .get("duration_ms")
                        .and_then(Value::as_f64)
                        .map(|d| (d * 1000.0) as i64)
                        .unwrap_or(0);
            }
            i
        })
        .collect();
    b.incidents.extend(online);

    b.records.sort_by_key(|r| r.t_us);
    b.t0_us = b.records.first().map(|r| r.t_us).unwrap_or(0);
    b.t1_us = b.records.last().map(|r| r.t_us).unwrap_or(0);
    // Capture stamps: take the aligned time of the matching `capture` record.
    for r in b.records.iter().filter(|r| r.event == "capture") {
        if let Some(file) = r.str("file") {
            let rel = Path::new(&r.participant).join(file);
            if let Some(c) = b.captures.iter_mut().find(|c| c.rel_path == rel) {
                c.t_us = Some(r.t_us);
            }
        }
    }
    b.captures.sort_by_key(|c| c.t_us.unwrap_or(i64::MAX));
    if b.manifest.is_null() {
        // Prefer a client manifest for build info (git sha, version).
        b.manifest = b
            .manifests
            .iter()
            .find(|(k, _)| k.starts_with("client"))
            .or_else(|| b.manifests.iter().next())
            .map(|(_, v)| v.clone())
            .unwrap_or(Value::Null);
    }
    let compat = crate::schema::check(&mut b);
    b.compat = compat;
    Ok(b)
}

/// Builds per-participant clock offsets onto one shared timeline.
///
/// Basis: the server's `server_time_ms` (in µs) when the server recorded `clock` samples,
/// otherwise wall-clock `utc_us`. Clients map through their `server_time_ms_est`; a participant
/// without clock samples falls back to its `utc_us` (exact on one PC, NTP-grade across PCs).
fn compute_clock(b: &mut Bundle) {
    let mut server_utc_offset: Option<i64> = None;
    let mut server_pairs: Vec<(i64, i64)> = Vec::new();
    let mut per: BTreeMap<String, Vec<ClockSample>> = BTreeMap::new();
    for r in b
        .records
        .iter()
        .filter(|r| r.stream == "clock-sync" || r.event == "clock")
    {
        let mono = r.mono_us;
        if let Some(st) = r
            .f64("server_time_ms")
            .filter(|_| r.participant.starts_with("server"))
        {
            let st_us = (st * 1000.0) as i64;
            if let Some(u) = r.utc_us() {
                server_utc_offset.get_or_insert(st_us - u);
                server_pairs.push((u, st_us));
            }
            per.entry(r.participant.clone())
                .or_default()
                .push(ClockSample {
                    mono_us: mono,
                    offset_us: st_us - mono,
                    uncertainty_us: 0,
                });
        } else if let Some(est) = r.f64("server_time_ms_est") {
            let unc = r
                .f64("uncertainty_ms")
                .or_else(|| r.f64("rtt_ms").map(|x| x / 2.0))
                .unwrap_or(0.0);
            per.entry(r.participant.clone())
                .or_default()
                .push(ClockSample {
                    mono_us: mono,
                    offset_us: (est * 1000.0) as i64 - mono,
                    uncertainty_us: (unc * 1000.0) as i64,
                });
        } else if let Some(off) = r.i64("offset_us") {
            per.entry(r.participant.clone())
                .or_default()
                .push(ClockSample {
                    mono_us: mono,
                    offset_us: off,
                    uncertainty_us: r.i64("uncertainty_us").unwrap_or(0),
                });
        }
    }
    let has_server_basis = per.keys().any(|k| k.starts_with("server"));
    if has_server_basis {
        for (k, mut v) in per {
            v.sort_by_key(|s| s.mono_us);
            b.clock.entry(k).or_insert(v);
        }
        b.utc_to_basis_us = server_utc_offset;
        server_pairs.sort();
        b.server_utc_pairs = server_pairs;
    } else {
        // No server clock: everyone on wall clock.
        b.utc_to_basis_us = Some(0);
        for (k, v) in per {
            // Keep uncertainty info, but do not use client estimates as a basis.
            b.clock_uncertainty_only
                .insert(k, v.iter().map(|s| s.uncertainty_us).max().unwrap_or(0));
        }
    }
}

fn value_str(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// Maps a `client_id` value to the participant directory name.
pub fn participant_name(client_id: &str) -> String {
    if client_id == "server" || client_id.starts_with("client-") {
        client_id.to_string()
    } else {
        format!("client-{client_id}")
    }
}

fn load_stream(b: &mut Bundle, participant: &str, path: &Path) -> Result<()> {
    let stream = stem_of(path);
    let (rows, bad) = read_jsonl(path)?;
    if bad > 0 {
        b.bad_lines.insert(format!("{participant}/{stream}"), bad);
    }
    for fields in rows {
        let event = fields
            .get("event")
            .and_then(Value::as_str)
            .unwrap_or(&stream)
            .to_string();
        let mono_us = mono_of(&fields).unwrap_or(0);
        let t_us = mono_us;
        if event == "capture"
            && let Some(file) = fields.get("file").and_then(Value::as_str)
        {
            let rel = Path::new(participant).join(file);
            let marker = fields
                .get("marker")
                .and_then(Value::as_str)
                .map(str::to_string);
            let frame_id = fields.get("frame_id").and_then(Value::as_i64);
            if let Some(c) = b.captures.iter_mut().find(|c| c.rel_path == rel) {
                c.t_us = Some(t_us);
                c.marker = marker;
                c.frame_id = frame_id;
            } else {
                b.captures.push(Capture {
                    participant: participant.to_string(),
                    rel_path: rel,
                    t_us: Some(t_us),
                    marker,
                    frame_id,
                });
            }
        }
        b.records.push(Record {
            participant: participant.to_string(),
            stream: stream.clone(),
            event,
            mono_us,
            t_us,
            fields,
        });
    }
    Ok(())
}

pub fn incident_from(r: &Map<String, Value>, source: &'static str) -> Incident {
    let start = r
        .get("start_us")
        .and_then(Value::as_i64)
        .or_else(|| mono_of(r))
        .unwrap_or(0);
    let details = match r.get("details") {
        Some(Value::String(s)) => s.clone(),
        Some(v) => v.to_string(),
        None => String::new(),
    };
    Incident {
        detector: r
            .get("detector")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string(),
        participant: r
            .get("client_id")
            .and_then(value_str)
            .map(|c| participant_name(&c))
            .unwrap_or_default(),
        entity: entity_key(r),
        start_us: start,
        end_us: r.get("end_us").and_then(Value::as_i64).unwrap_or(start),
        value: r.get("value").and_then(Value::as_f64),
        threshold: r.get("threshold").and_then(Value::as_f64),
        details,
        source,
        evidence: "recorder",
    }
}
