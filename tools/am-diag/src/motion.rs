//! Motion detectors for the visual-sync failures seen in real two-client runs (motion chapter,
//! December 17): late or early turns, a copy that keeps moving while its target is still, a
//! low ankle that skates without contact data, and legs that do not move on the observer while
//! they do on the actor.
//!
//! Each detector says what its evidence is. Ankle positions without contact are a screen, so
//! the skating detector reports `evidence: estimated`.

use std::collections::BTreeMap;

use americasm_diagschema::f;

use crate::bundle::{Bundle, Incident, Record};
use crate::detect::Thresholds;

#[allow(clippy::too_many_arguments)]
fn incident(
    det: &str,
    r: &Record,
    e: &str,
    start: i64,
    end: i64,
    v: f64,
    th: f64,
    d: String,
) -> Incident {
    Incident {
        detector: det.into(),
        participant: r.participant.clone(),
        entity: Some(e.to_string()),
        start_us: start,
        end_us: end,
        value: Some(v),
        threshold: Some(th),
        details: d,
        source: "offline",
        evidence: "measured",
    }
}

/// Signed smallest difference a - b in degrees, in (-180, 180].
fn ddeg(a_rad: f64, b_rad: f64) -> f64 {
    let d = (a_rad - b_rad).to_degrees().rem_euclid(360.0);
    if d > 180.0 { d - 360.0 } else { d }
}

fn xy(a: [f64; 3], b: [f64; 3]) -> f64 {
    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2)).sqrt()
}

/// Remote ped body rows grouped by (observer, entity), in time order.
fn ped_series(b: &Bundle) -> BTreeMap<(String, String), Vec<&Record>> {
    let mut m: BTreeMap<(String, String), Vec<&Record>> = BTreeMap::new();
    for r in b.records.iter().filter(|r| r.event == "sync.remote.body") {
        if let Some(e) = r.entity() {
            m.entry((r.participant.clone(), e)).or_default().push(r);
        }
    }
    m
}

pub fn detect(b: &Bundle, th: &Thresholds) -> Vec<Incident> {
    let mut out = Vec::new();
    let series = ped_series(b);
    for ((_, e), rows) in &series {
        turns(rows, e, th, &mut out);
        still_target(rows, e, th, &mut out);
    }
    low_ankle_screen(b, th, &mut out);
    leg_pose(b, th, &mut out);
    action_follow(b, &series, th, &mut out);
    out
}

/// A copy that does not follow its target through an action (the vault that left the
/// observer's copy behind). Windows are the observer's own `action.started` to
/// `action.completed` for the entity, plus `action_grace_ms`. Fires when the copy's distance
/// from its target grows by `action_follow_m` inside the window, and says how far each moved.
fn action_follow(
    b: &Bundle,
    series: &BTreeMap<(String, String), Vec<&Record>>,
    th: &Thresholds,
    out: &mut Vec<Incident>,
) {
    let mut open: BTreeMap<(String, String), (String, i64)> = BTreeMap::new();
    let mut windows: Vec<((String, String), String, i64, i64)> = Vec::new();
    for r in b
        .records
        .iter()
        .filter(|r| r.event == "action.started" || r.event == "action.completed")
    {
        let Some(e) = r.entity() else { continue };
        let key = (r.participant.clone(), e);
        let kind = r.str("action").unwrap_or("action").to_string();
        if r.event == "action.started" {
            if let Some((k, s)) = open.insert(key.clone(), (kind, r.t_us)) {
                windows.push((key, k, s, r.t_us));
            }
        } else if let Some((k, s)) = open.remove(&key) {
            windows.push((key, k, s, r.t_us));
        }
    }
    for (key, kind, start, end) in windows {
        let Some(rows) = series.get(&key) else {
            continue;
        };
        let until = end + th.action_grace_ms * 1000;
        let w: Vec<(&Record, f64, [f64; 3], [f64; 3])> = rows
            .iter()
            .filter(|r| r.t_us >= start && r.t_us <= until)
            .filter_map(|r| {
                Some((
                    *r,
                    r.get_f64(&f::POSITION_ERROR)?,
                    r.get_vec3(&f::TARGET_POS)?,
                    r.vec3("body_after").or_else(|| r.vec3("body_pos"))?,
                ))
            })
            .collect();
        let (Some(first), Some(last)) = (w.first(), w.last()) else {
            continue;
        };
        let Some(peak) = w.iter().max_by(|a, b| a.1.total_cmp(&b.1)) else {
            continue;
        };
        let growth = peak.1 - first.1;
        if growth < th.action_follow_m {
            continue;
        }
        let (tt, bt) = (xy(first.2, last.2), xy(first.3, last.3));
        out.push(incident(
            "action_follow_error",
            peak.0,
            &key.1,
            start,
            until,
            peak.1,
            th.action_follow_m,
            format!(
                "{kind}: copy {:.2} m from its target (was {:.2} m at the start); target moved {tt:.2} m, copy {bt:.2} m",
                peak.1, first.1
            ),
        ));
    }
}

/// Turn timing. A target turn is a heading change of at least `turn_min_deg` within two
/// seconds after the target leaves a heading it held (with the body on it) for 300 ms. Each
/// track's heading is unwrapped and measured from its own pre-turn heading; the comparison
/// point is half the target's turn (90° of a 180° turn), with crossing times interpolated
/// between the two bracketing samples.
fn turns(rows: &[&Record], e: &str, th: &Thresholds, out: &mut Vec<Incident>) {
    // (t, unwrapped target yaw deg, unwrapped body yaw deg, record)
    let mut pts: Vec<(i64, f64, f64, &Record)> = Vec::new();
    for r in rows {
        let (Some(ty), Some(by)) = (r.f64("target_yaw_rad"), r.f64("body_yaw_rad")) else {
            continue;
        };
        let (tu, bu) = match pts.last() {
            Some(&(_, pt, pb, prev)) => (
                pt + ddeg(ty, prev.f64("target_yaw_rad").unwrap()),
                pb + ddeg(by, prev.f64("body_yaw_rad").unwrap()),
            ),
            None => (ty.to_degrees(), by.to_degrees()),
        };
        pts.push((r.t_us, tu, bu, *r));
    }
    // First time `f(sample) - base` reaches `goal` (signed), interpolated.
    let cross = |from: usize,
                 until: i64,
                 base: f64,
                 goal: f64,
                 f: &dyn Fn(&(i64, f64, f64, &Record)) -> f64|
     -> Option<i64> {
        let sign = goal.signum();
        for k in from.max(1)..pts.len() {
            if pts[k].0 > until {
                break;
            }
            let (a, b) = ((f(&pts[k - 1]) - base) * sign, (f(&pts[k]) - base) * sign);
            if b >= goal.abs() {
                if a >= goal.abs() || (b - a).abs() < 1e-9 {
                    return Some(pts[k].0);
                }
                let x = (goal.abs() - a) / (b - a);
                return Some(
                    pts[k - 1].0 + ((pts[k].0 - pts[k - 1].0) as f64 * x.clamp(0.0, 1.0)) as i64,
                );
            }
        }
        None
    };
    let mut j = 1;
    while j < pts.len() {
        let p = &pts[j - 1];
        // Pre-turn: target and body steady and aligned for 300 ms before j.
        let window: Vec<&(i64, f64, f64, &Record)> = pts[..j]
            .iter()
            .rev()
            .take_while(|q| p.0 - q.0 <= 300_000)
            .collect();
        let steady = window.len() >= 2
            && window
                .iter()
                .all(|q| (q.1 - p.1).abs() <= 15.0 && (q.2 - p.2).abs() <= 30.0)
            && (p.2 - p.1).abs() <= 30.0
            && (pts[j].0 - p.0) / 1000 <= th.max_gap_ms * 4;
        if !steady || (pts[j].1 - p.1).abs() < 10.0 {
            j += 1;
            continue;
        }
        let (t_base, b_base) = (p.1, p.2);
        let horizon = p.0 + 2_000_000;
        let mag = pts[j..]
            .iter()
            .take_while(|q| q.0 <= horizon)
            .map(|q| q.1 - t_base)
            .fold(0.0f64, |m, d| if d.abs() > m.abs() { d } else { m });
        if mag.abs() < th.turn_min_deg {
            j += 1;
            continue;
        }
        let half = mag / 2.0;
        let r = pts[j].3;
        let Some(tt) = cross(j, horizon, t_base, half, &|q| q.1) else {
            j += 1;
            continue;
        };
        let limit = tt + th.turn_window_ms * 1000;
        let tb = cross(j, limit, b_base, half, &|q| q.2);
        let desc = |what: &str, d: f64| {
            format!(
                "{:.0}° turn: body crossed {:.0}° from its pre-turn heading {d:.2} s {what} the target",
                mag.abs(),
                half.abs()
            )
        };
        match tb {
            Some(tb) if (tb - tt) / 1000 > th.turn_delay_ms => out.push(incident(
                "turn_delay",
                r,
                e,
                tt,
                tb,
                (tb - tt) as f64 / 1e6,
                th.turn_delay_ms as f64 / 1000.0,
                desc("after", (tb - tt) as f64 / 1e6),
            )),
            Some(tb) if (tt - tb) / 1000 > th.turn_early_ms => out.push(incident(
                "turn_early",
                r,
                e,
                tb,
                tt,
                (tt - tb) as f64 / 1e6,
                th.turn_early_ms as f64 / 1000.0,
                desc("before", (tt - tb) as f64 / 1e6),
            )),
            None => out.push(incident(
                "turn_delay",
                r,
                e,
                tt,
                limit,
                (limit - tt) as f64 / 1e6,
                th.turn_delay_ms as f64 / 1000.0,
                format!(
                    "{:.0}° turn: body never crossed {:.0}° within {} ms",
                    mag.abs(),
                    half.abs(),
                    th.turn_window_ms
                ),
            )),
            _ => {}
        }
        let resume = tb.unwrap_or(limit).max(tt);
        j = pts
            .iter()
            .position(|q| q.0 > resume)
            .unwrap_or(pts.len())
            .max(j + 1);
    }
}

/// The copy keeps travelling while its network target holds still (a runaway follower).
fn still_target(rows: &[&Record], e: &str, th: &Thresholds, out: &mut Vec<Incident>) {
    let pts: Vec<(i64, [f64; 3], [f64; 3], &Record)> = rows
        .iter()
        .filter_map(|r| {
            Some((
                r.t_us,
                r.get_vec3(&f::TARGET_POS)?,
                r.vec3("body_after").or_else(|| r.vec3("body_pos"))?,
                *r,
            ))
        })
        .collect();
    let mut start = 0;
    let mut path = 0.0;
    let mut away = 0.0f64;
    let flush = |s: usize, k: usize, path: f64, away: f64, out: &mut Vec<Incident>| {
        let (a, z) = (&pts[s], &pts[k]);
        let secs = (z.0 - a.0) as f64 / 1e6;
        // Sub-centimetre jitter is ignored; the copy must also leave the target by 0.5 m.
        if path >= th.still_target_body_path_m && away >= 0.5 && secs >= 1.0 {
            out.push(incident(
                "moving_while_target_still",
                a.3,
                e,
                a.0,
                z.0,
                path,
                th.still_target_body_path_m,
                format!(
                    "body travelled {:.3} m while the target moved {:.3} m over {:.1} s",
                    path,
                    xy(z.1, a.1),
                    secs
                ),
            ));
        }
    };
    for k in 1..pts.len() {
        let gap = (pts[k].0 - pts[k - 1].0) / 1000;
        let still = xy(pts[k].1, pts[start].1) <= th.still_target_m;
        if !still || gap > 1000 {
            flush(start, k - 1, path, away, out);
            start = k;
            path = 0.0;
            away = 0.0;
            continue;
        }
        let step = xy(pts[k].2, pts[k - 1].2);
        if step >= 0.01 {
            path += step;
        }
        away = away.max(xy(pts[k].2, pts[start].1));
    }
    if !pts.is_empty() {
        flush(start, pts.len() - 1, path, away, out);
    }
}

/// Without contact data: the lower ankle (at least 2.5 cm below the other) keeps its height but
/// travels horizontally. A planted foot does not do that, so it is a skating screen. Evidence is
/// `estimated`: it is reported, never a confirmed failure.
fn low_ankle_screen(b: &Bundle, th: &Thresholds, out: &mut Vec<Incident>) {
    use crate::schema::{Contact, contact, foot_pos};
    use americasm_diagschema::Side;
    // (observer, entity) -> (side, anchor, start, last, zmin, zmax, drift, first record)
    type Span<'a> = (Side, [f64; 3], i64, i64, f64, f64, f64, &'a Record);
    let mut open: BTreeMap<(String, String), Span> = BTreeMap::new();
    let close = |out: &mut Vec<Incident>, e: &str, s: &Span| {
        let (side, _, start, last, zmin, zmax, drift, r) = *s;
        if drift >= th.low_ankle_slide_m && zmax - zmin <= th.low_ankle_height_m {
            let mut i = incident(
                "foot_sliding",
                r,
                e,
                start,
                last,
                drift,
                th.low_ankle_slide_m,
                format!(
                    "low {} ankle moved {:.1} cm with {:.0} mm height change; no contact data (screen, unconfirmed)",
                    side.as_str(),
                    drift * 100.0,
                    (zmax - zmin) * 1000.0
                ),
            );
            i.evidence = "estimated";
            out.push(i);
        }
    };
    for r in b.records.iter().filter(|r| r.event == "sync.remote.feet") {
        let Some(e) = r.entity() else { continue };
        let key = (r.participant.clone(), e.clone());
        let (Some(l), Some(rt)) = (foot_pos(r, Side::Left), foot_pos(r, Side::Right)) else {
            continue;
        };
        if contact(r, Side::Left) != Contact::Unknown || contact(r, Side::Right) != Contact::Unknown
        {
            // Contact data exists: the measured detector handles it.
            continue;
        }
        let lower = if l[2] + 0.025 <= rt[2] {
            Some((Side::Left, l))
        } else if rt[2] + 0.025 <= l[2] {
            Some((Side::Right, rt))
        } else {
            None
        };
        let cont = open.get(&key).is_some_and(|s| {
            lower.is_some_and(|(side, _)| side == s.0) && (r.t_us - s.3) / 1000 <= th.max_gap_ms
        });
        if cont {
            let (_, p) = lower.unwrap();
            let s = open.get_mut(&key).unwrap();
            s.3 = r.t_us;
            s.4 = s.4.min(p[2]);
            s.5 = s.5.max(p[2]);
            s.6 = s.6.max(xy(p, s.1));
        } else {
            if let Some(s) = open.remove(&key) {
                close(out, &key.1, &s);
            }
            if let Some((side, p)) = lower {
                open.insert(key, (side, p, r.t_us, r.t_us, p[2], p[2], 0.0, r));
            }
        }
    }
    for ((_, e), s) in &open {
        close(out, e, s);
    }
}

/// Leg pose on the observer versus the actor: ankle height separation at the same moment.
/// The actor's own feet (`sync.local.feet`) are the truth; an observer copy that keeps both
/// feet level while the actor's are 15+ cm apart (a jump tuck, a stride) is not animating legs.
fn leg_pose(b: &Bundle, th: &Thresholds, out: &mut Vec<Incident>) {
    use crate::schema::foot_pos;
    use americasm_diagschema::Side;
    let sep = |r: &Record| -> Option<f64> {
        Some((foot_pos(r, Side::Left)?[2] - foot_pos(r, Side::Right)?[2]).abs())
    };
    let mut local: BTreeMap<String, Vec<(i64, f64)>> = BTreeMap::new();
    for r in b.records.iter().filter(|r| r.event == "sync.local.feet") {
        if let (Some(e), Some(s)) = (r.entity(), sep(r)) {
            local.entry(e).or_default().push((r.t_us, s));
        }
    }
    // (observer, entity) -> (start, last, peak, local sep, remote sep, record)
    let mut open: BTreeMap<(String, String), (i64, i64, f64, f64, f64, &Record)> = BTreeMap::new();
    let close = |out: &mut Vec<Incident>, e: &str, s: (i64, i64, f64, f64, f64, &Record)| {
        out.push(incident(
            "leg_pose_mismatch",
            s.5,
            e,
            s.0,
            s.1,
            s.2,
            th.leg_sep_actor_m - th.leg_sep_observer_m,
            format!(
                "actor ankles {:.1} cm apart in height, observer copy {:.1} cm (legs not animated on the observer)",
                s.3 * 100.0,
                s.4 * 100.0
            ),
        ));
    };
    for r in b.records.iter().filter(|r| r.event == "sync.remote.feet") {
        let (Some(e), Some(rs)) = (r.entity(), sep(r)) else {
            continue;
        };
        let Some(ls) = local.get(&e).and_then(|v| {
            let i = v.partition_point(|(t, _)| *t < r.t_us);
            [i.checked_sub(1), Some(i)]
                .into_iter()
                .flatten()
                .filter_map(|k| v.get(k))
                .filter(|(t, _)| (t - r.t_us).abs() / 1000 <= th.leg_pair_ms)
                .min_by_key(|(t, _)| (t - r.t_us).abs())
                .map(|(_, s)| *s)
        }) else {
            continue;
        };
        let key = (r.participant.clone(), e.clone());
        let hit = ls >= th.leg_sep_actor_m && rs <= th.leg_sep_observer_m;
        if hit {
            let gap = ls - rs;
            let s = open.entry(key).or_insert((r.t_us, r.t_us, gap, ls, rs, r));
            s.1 = r.t_us;
            if gap > s.2 {
                s.2 = gap;
                s.3 = ls;
                s.4 = rs;
            }
        } else if let Some(s) = open.remove(&key) {
            close(out, &e, s);
        }
    }
    for ((_, e), s) in open {
        close(out, &e, s);
    }
}
