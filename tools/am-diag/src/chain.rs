//! Following one update through the sync chain (`americasm_diagschema::STAGES`).
//!
//! Identities change on the way: the sender's records carry the sender `seq` (and
//! `sync.local.sample` may still have seq 0 because seq is stamped at send). The server knows
//! both the sender seq and the snapshot `server_tick` it published it in. Receiver records from
//! compact snapshots write the server tick into `sequence`. So:
//!
//! * sender stages are joined by `seq` (the sample by `frame_id` to its publish when its seq is 0),
//! * the server publish record is the bridge `seq → server_tick`,
//! * receiver stages are joined by `server_tick`, then by `frame_id` on the same process.
//!
//! Every hop carries how it was joined (`exact`, `derived`, `estimated`, `none`).

use std::collections::BTreeMap;

use americasm_diagschema::{self as ds, Stage, f};
use serde::Serialize;
use serde_json::Value;

use crate::bundle::{Bundle, Record};

/// Process role from its manifest (`role`), else from its folder name.
pub fn role(b: &Bundle, participant: &str) -> &'static str {
    match b
        .manifests
        .get(participant)
        .and_then(|m| m.get("role"))
        .and_then(Value::as_str)
    {
        Some("server") => "server",
        Some(_) => "client",
        None if participant.starts_with("server") => "server",
        None => "client",
    }
}

fn is_receiver_event(event: &str) -> bool {
    event.starts_with("sync.remote.")
        || ds::INTERP_EVENTS.contains(&event)
        || ds::VEHICLE_BODY_EVENTS.contains(&event)
        || matches!(event, "snap" | "render" | "arrival")
}

/// Sender sequence of a record, read according to who wrote it. Receiver rows never have one
/// (their `sequence` is the server tick). A sender sample's seq 0 means "not stamped yet".
pub fn sender_seq(b: &Bundle, r: &Record) -> Option<i64> {
    let seq = r.get_i64(&f::SEQUENCE)?;
    match role(b, &r.participant) {
        "server" => Some(seq),
        _ if is_receiver_event(&r.event) => None,
        _ if r.event == "sync.local.sample" && seq == 0 => None,
        _ => Some(seq),
    }
}

/// Snapshot tick of a record: the explicit `server_tick` field, or on receiver rows the
/// `sequence` field (compact snapshots write the tick there).
pub fn server_tick(b: &Bundle, r: &Record) -> Option<i64> {
    if let Some(t) = r.get_i64(&f::SERVER_TICK) {
        return Some(t);
    }
    if role(b, &r.participant) == "client" && is_receiver_event(&r.event) {
        return r.get_i64(&f::SEQUENCE);
    }
    None
}

/// Stages that have at least one recorder event today (crate table, not a copy).
pub fn observable_stages() -> impl Iterator<Item = &'static Stage> {
    ds::STAGES.iter().filter(|s| !s.events.is_empty())
}

pub fn stage_by_n(n: u8) -> &'static Stage {
    &ds::STAGES[(n - 1) as usize]
}

/// Where a stage's record is taken from on a chain.
fn primary_event(n: u8) -> &'static [&'static str] {
    match n {
        4 => &["sync.local.sample"],
        6 => &["sync.local.publish"],
        7 => &["sync.server.receive"],
        8 | 9 => &["sync.server.accept"],
        11 => &["sync.server.publish"],
        12 | 13 => &["sync.remote.receive"],
        15 | 16 => &["sync.remote.interpolate", "interp"],
        17 => &["sync.remote.correction"],
        18 => &["sync.remote.apply"],
        19..=22 => &["sync.remote.body"],
        23 => &["sync.remote.feet", "sync.remote.body"],
        _ => &[],
    }
}

/// Records of one entity, indexed for chain joins.
pub struct EntityIndex<'a> {
    by_seq: BTreeMap<(u8, i64), &'a Record>,
    by_tick: BTreeMap<(String, u8, i64), &'a Record>,
    by_frame: BTreeMap<(String, u8, i64), &'a Record>,
    /// Server publish rows, ordered by time: (server_time_ms or None, t_us, record).
    pub publishes: Vec<&'a Record>,
    /// Sender samples by frame (for seq-0 samples joined through their publish).
    sample_by_frame: BTreeMap<(String, i64), &'a Record>,
}

impl<'a> EntityIndex<'a> {
    pub fn new(b: &'a Bundle, entity: &'a str) -> Self {
        let mut ix = EntityIndex {
            by_seq: BTreeMap::new(),
            by_tick: BTreeMap::new(),
            by_frame: BTreeMap::new(),
            publishes: Vec::new(),
            sample_by_frame: BTreeMap::new(),
        };
        for r in b.for_entity(entity) {
            let frame = r.i64("frame_id");
            for st in ds::STAGES {
                if !primary_event(st.n).contains(&r.event.as_str()) {
                    continue;
                }
                let n = st.n;
                if n <= 11 {
                    if let Some(s) = sender_seq(b, r) {
                        ix.by_seq.entry((n, s)).or_insert(r);
                    }
                } else if let Some(t) = server_tick(b, r) {
                    ix.by_tick.entry((r.participant.clone(), n, t)).or_insert(r);
                }
                if let Some(fr) = frame {
                    ix.by_frame
                        .entry((r.participant.clone(), n, fr))
                        .or_insert(r);
                }
            }
            if r.event == "sync.server.publish" {
                ix.publishes.push(r);
            }
            if r.event == "sync.local.sample"
                && let Some(fr) = frame
            {
                ix.sample_by_frame.insert((r.participant.clone(), fr), r);
            }
        }
        ix
    }
}

/// How a hop's record was found.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Corr {
    Exact,
    Derived,
    Estimated,
    None,
}

impl Corr {
    pub fn weaker(self, o: Corr) -> Corr {
        fn rank(c: Corr) -> u8 {
            match c {
                Corr::Exact => 0,
                Corr::Derived => 1,
                Corr::Estimated => 2,
                Corr::None => 3,
            }
        }
        if rank(o) > rank(self) { o } else { self }
    }
}

/// One stage on one traced update.
#[derive(Clone, Debug)]
pub struct Link<'a> {
    pub n: u8,
    pub rec: Option<&'a Record>,
    pub corr: Corr,
    pub basis: &'static str,
}

/// A chain anchored on one receiver body record.
pub struct Chain<'a> {
    pub links: Vec<Link<'a>>,
    pub seq: Option<i64>,
    pub tick: Option<i64>,
}

impl<'a> Chain<'a> {
    pub fn link(&self, n: u8) -> Option<&Link<'a>> {
        self.links.iter().find(|l| l.n == n)
    }
    pub fn rec(&self, n: u8) -> Option<&'a Record> {
        self.link(n).and_then(|l| l.rec)
    }
}

/// Builds the chain for the update that the receiver body record `anchor` was showing.
pub fn chain_for<'a>(b: &'a Bundle, ix: &EntityIndex<'a>, anchor: &'a Record) -> Chain<'a> {
    let p = anchor.participant.clone();
    let frame = anchor.i64("frame_id");
    let tick = server_tick(b, anchor);
    let mut links = Vec::new();
    let mut push = |n: u8, rec: Option<&'a Record>, corr: Corr, basis: &'static str| {
        links.push(Link {
            n,
            rec,
            corr: if rec.is_some() { corr } else { Corr::None },
            basis,
        });
    };
    // Receiver side, same process: by frame, else by tick.
    for n in [12u8, 13, 15, 16, 17, 18, 19, 20, 21, 22, 23] {
        let by_frame = frame.and_then(|fr| ix.by_frame.get(&(p.clone(), n, fr)).copied());
        let by_tick = tick.and_then(|t| ix.by_tick.get(&(p.clone(), n, t)).copied());
        match (n, by_frame, by_tick) {
            (12 | 13, _, Some(r)) => push(n, Some(r), Corr::Exact, "server_tick"),
            (_, Some(r), _) => push(n, Some(r), Corr::Exact, "frame_id"),
            (_, None, Some(r)) => push(n, Some(r), Corr::Exact, "server_tick"),
            _ => push(n, None, Corr::None, "-"),
        }
    }
    // Bridge: server publish of that tick gives the sender seq.
    let publish = tick.and_then(|t| {
        ix.publishes
            .iter()
            .copied()
            .find(|r| r.get_i64(&f::SERVER_TICK) == Some(t))
    });
    let seq = publish.and_then(|r| sender_seq(b, r));
    push(11, publish, Corr::Exact, "server_tick");
    for n in [9u8, 8, 7, 6] {
        let r = seq.and_then(|s| ix.by_seq.get(&(n, s)).copied());
        push(n, r, Corr::Exact, "seq");
    }
    // Sender sample: by seq, else by the publish record's frame (seq stamped at send).
    let sample = seq
        .and_then(|s| ix.by_seq.get(&(4, s)).copied())
        .map(|r| (r, "seq"))
        .or_else(|| {
            let pubr = seq.and_then(|s| ix.by_seq.get(&(6, s)).copied())?;
            let fr = pubr.i64("frame_id")?;
            ix.sample_by_frame
                .get(&(pubr.participant.clone(), fr))
                .copied()
                .map(|r| (r, "frame_id"))
        });
    match sample {
        Some((r, basis)) => push(4, Some(r), Corr::Exact, basis),
        None => push(4, None, Corr::None, "-"),
    }
    // The anchor itself is the physical transform readback.
    if let Some(l) = links.iter_mut().find(|l| l.n == 22) {
        l.rec = Some(anchor);
        l.corr = Corr::Exact;
        l.basis = "anchor";
    }
    links.sort_by_key(|l| l.n);
    Chain { links, seq, tick }
}

/// What the sender really sent, at a server time: the server publish rows give the time axis
/// (`server_time_ms`, else aligned time) and, through their seq, the sender's own published
/// value for that update. Interpolated linearly. A publish row whose sender record is missing
/// falls back to the server's value (then a server-side fault cannot be seen here).
pub fn truth_at(b: &Bundle, ix: &EntityIndex<'_>, server_ms: f64) -> Option<([f64; 3], Corr)> {
    let pts: Vec<(f64, [f64; 3], Corr)> = ix
        .publishes
        .iter()
        .filter_map(|r| {
            let sender = sender_seq(b, r)
                .and_then(|s| ix.by_seq.get(&(6, s)).or(ix.by_seq.get(&(4, s))).copied())
                .and_then(|x| x.vec3("pos"));
            let (pos, mut corr) = match sender {
                Some(p) => (p, Corr::Derived),
                None => (r.vec3("pos")?, Corr::Estimated),
            };
            let t = match r.f64("server_time_ms") {
                Some(t) => t,
                None => {
                    corr = Corr::Estimated;
                    r.t_us as f64 / 1000.0
                }
            };
            Some((t, pos, corr))
        })
        .collect();
    let i = pts.partition_point(|p| p.0 <= server_ms);
    if i == 0 || i >= pts.len() {
        return None;
    }
    let (a, z) = (pts[i - 1], pts[i]);
    if z.0 - a.0 > 500.0 {
        return None;
    }
    let k = if z.0 > a.0 {
        (server_ms - a.0) / (z.0 - a.0)
    } else {
        0.0
    };
    let pos = [0, 1, 2].map(|j| a.1[j] + (z.1[j] - a.1[j]) * k);
    Some((pos, a.2.weaker(z.2)))
}

/// Stages shown as lanes in the report and used for latency hops (the observable ones that
/// carry a time of their own on a chain).
pub const LANES: [u8; 9] = [4, 6, 7, 9, 11, 12, 15, 18, 22];

/// One traced update per receiver body sample: (sender seq, server tick, lane times in µs).
pub fn chain_rows(b: &Bundle, entity: &str) -> Vec<(Option<i64>, Option<i64>, [Option<i64>; 9])> {
    let ix = EntityIndex::new(b, entity);
    b.for_entity(entity)
        .filter(|r| {
            ds::PED_BODY_EVENTS.contains(&r.event.as_str())
                || ds::VEHICLE_BODY_EVENTS.contains(&r.event.as_str())
        })
        .map(|anchor| {
            let c = chain_for(b, &ix, anchor);
            let mut lanes = [None; 9];
            for (i, n) in LANES.iter().enumerate() {
                lanes[i] = c.rec(*n).map(|r| r.t_us);
            }
            (c.seq, c.tick, lanes)
        })
        .collect()
}

/// Latency between consecutive recorded lanes along real chains (ms) per hop, and the
/// end-to-end time from the first recorded sender stage to the body.
pub fn hop_latencies(b: &Bundle, entity: &str) -> (Vec<(String, Vec<f64>)>, Vec<f64>) {
    let mut hops: BTreeMap<(u8, u8), Vec<f64>> = BTreeMap::new();
    let mut e2e = Vec::new();
    for (_, _, lanes) in chain_rows(b, entity) {
        let present: Vec<(u8, i64)> = LANES
            .iter()
            .zip(lanes)
            .filter_map(|(n, t)| Some((*n, t?)))
            .collect();
        for w in present.windows(2) {
            hops.entry((w[0].0, w[1].0))
                .or_default()
                .push((w[1].1 - w[0].1) as f64 / 1000.0);
        }
        if let (Some(first), Some(body)) = (present.first(), lanes[8])
            && first.0 <= 6
        {
            e2e.push((body - first.1) as f64 / 1000.0);
        }
    }
    let hops = hops
        .into_iter()
        .map(|((a, z), v)| (format!("{} -> {}", stage_by_n(a).id, stage_by_n(z).id), v))
        .collect();
    (hops, e2e)
}

/// Observable stages (crate table) with no record for this entity.
/// Stages that only log when something happens (a correction), so their absence is not a gap.
const EVENT_DRIVEN: &[u8] = &[17];

pub fn missing_stages(b: &Bundle, entity: &str) -> Vec<String> {
    let mut seen: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
    let mut feet = false;
    for r in b.for_entity(entity) {
        seen.insert(r.event.as_str());
        // The recorder may carry foot data on the body row instead of a separate feet row.
        if !feet && ds::FEET_EVENTS.contains(&r.event.as_str()) {
            feet = r.fields.keys().any(|k| k.contains("foot"));
        }
    }
    observable_stages()
        .filter(|s| !EVENT_DRIVEN.contains(&s.n))
        .filter(|s| !(s.n == 23 && feet))
        .filter(|s| !s.events.iter().any(|e| seen.contains(e)))
        .map(|s| s.id.to_string())
        .collect()
}
