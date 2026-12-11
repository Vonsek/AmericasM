//! When the loading screen may hand the player over to the game, and what it tells them meanwhile.
//!
//! The player enters the world only once the server's resources are downloaded and started and
//! the world has streamed in, so nobody lands in a half-loaded server. A resource that failed to
//! download or start, or a download that stopped moving, stops the join with an error the player
//! answers (Retry, Join anyway or Cancel) instead of being skipped without a word.
//!
//! Pure bookkeeping on plain numbers and instants, so it is unit tested without a game.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// How long the server's resource list must stay unchanged before it counts as complete: the
/// list arrives in pieces right after the handshake, and nothing marks its end.
pub const RESOURCE_LIST_SETTLE: Duration = Duration::from_millis(1500);

/// A download that has not moved for this long stops the join with an error.
pub const DOWNLOAD_STALL_LIMIT: Duration = Duration::from_secs(45);

/// From this long without movement the loading screen says it is still trying.
pub const DOWNLOAD_STALL_NOTICE: Duration = Duration::from_secs(8);

/// Window the download speed is averaged over.
const RATE_WINDOW: Duration = Duration::from_secs(4);

/// What the join is waiting for, in order.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum JoinStep {
    /// The server is still sending its resource list.
    ResourceList,
    /// Resources are downloading or starting.
    Downloading,
    /// Some resources did not download or start, or the download stopped moving; the player
    /// chooses what to do.
    ResourcesFailed,
    /// Every resource is in; the world is streaming in around the player.
    LoadingWorld,
    /// Everything is in: hand over to the game.
    Enter,
}

/// What the client knows about the join this tick.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct JoinInputs {
    /// Resources in the server's list, and files across them (a change in either means the list
    /// is still arriving).
    pub resources_total: usize,
    pub files_total: usize,
    /// Resources downloaded and started.
    pub resources_loaded: usize,
    /// A download batch is running.
    pub syncing: bool,
    /// The running batch has every byte. Its resources start on the first tick in the world
    /// (the game runs client scripts only there), so the join waits for the world next.
    pub downloaded: bool,
    /// The game world around the player has streamed in.
    pub world_ready: bool,
    /// Longest wait for the world once the resources are in.
    pub world_cap: Duration,
}

/// The running download as the loading screen shows it.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct LoadingDownload {
    pub files_done: usize,
    pub files_total: usize,
    pub bytes_done: u64,
    pub bytes_total: u64,
    /// `resource/file` being fetched now and its size; empty between files.
    pub current: String,
    pub current_bytes: u64,
    /// Average over the last few seconds; `None` until there is enough to tell.
    pub bytes_per_sec: Option<u64>,
    /// How long nothing has moved.
    pub stalled_secs: u64,
}

impl LoadingDownload {
    /// Estimated seconds left, when the speed is known and something is left.
    pub fn eta_secs(&self) -> Option<u64> {
        let rate = self.bytes_per_sec.filter(|r| *r > 0)?;
        let left = self.bytes_total.saturating_sub(self.bytes_done);
        (left > 0).then(|| left.div_ceil(rate))
    }

    /// "Downloading 12 of 48 files · 3.4 of 20.1 MB · 2.1 MB/s · about 8 s left".
    pub fn summary_line(&self) -> String {
        let mut parts = vec![format!(
            "Downloading {} of {} files",
            self.files_done.min(self.files_total),
            self.files_total
        )];
        if self.bytes_total > 0 {
            parts.push(format_progress(self.bytes_done, self.bytes_total));
        }
        if let Some(rate) = self.bytes_per_sec.filter(|r| *r > 0) {
            parts.push(format!("{}/s", format_size(rate)));
        }
        if let Some(eta) = self.eta_secs() {
            parts.push(format_eta(eta));
        }
        parts.join("  ·  ")
    }

    /// "Now: res/client/main.lua (1.2 MB)", or `None` between files.
    pub fn current_line(&self) -> Option<String> {
        (!self.current.is_empty()).then(|| {
            if self.current_bytes > 0 {
                format!(
                    "Now: {} ({})",
                    self.current,
                    format_size(self.current_bytes)
                )
            } else {
                format!("Now: {}", self.current)
            }
        })
    }

    /// The "still trying" notice once nothing has moved for a while.
    pub fn stall_line(&self) -> Option<String> {
        (self.stalled_secs >= DOWNLOAD_STALL_NOTICE.as_secs()).then(|| {
            format!(
                "No data from the server for {} s. Still trying...",
                self.stalled_secs
            )
        })
    }
}

/// "22.3 of 59.0 MB": both numbers in the total's unit.
pub fn format_progress(done: u64, total: u64) -> String {
    let total_text = format_size(total);
    let (number, unit) = total_text
        .split_once(' ')
        .unwrap_or((total_text.as_str(), ""));
    let done = done.min(total);
    let done_number = match unit {
        "GB" => format!("{:.2}", done as f64 / (1u64 << 30) as f64),
        "MB" => format!("{:.1}", done as f64 / (1u64 << 20) as f64),
        _ => done.div_ceil(1024).to_string(),
    };
    format!("{done_number} of {number} {unit}")
}

/// "640 KB", "3.4 MB", "1.20 GB".
pub fn format_size(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = 1024 * KB;
    const GB: u64 = 1024 * MB;
    if bytes >= GB {
        format!("{:.2} GB", bytes as f64 / GB as f64)
    } else if bytes >= MB {
        format!("{:.1} MB", bytes as f64 / MB as f64)
    } else {
        format!("{} KB", bytes.div_ceil(KB))
    }
}

/// "about 8 s left", "about 3 min left", "over an hour left".
pub fn format_eta(secs: u64) -> String {
    if secs < 60 {
        format!("about {} s left", secs.max(1))
    } else if secs < 3600 {
        format!("about {} min left", secs.div_ceil(60))
    } else {
        "over an hour left".to_owned()
    }
}

/// Download speed and the last time anything moved.
#[derive(Clone, Debug, Default)]
pub struct DownloadMeter {
    samples: VecDeque<(Instant, u64)>,
    last_mark: Option<(u64, usize)>,
    progressed_at: Option<Instant>,
}

impl DownloadMeter {
    /// Records this tick: `net_bytes` received from the network so far in the batch, and
    /// `bytes_done` / `files_done` (cached files count too) for "has anything moved".
    pub fn observe(&mut self, now: Instant, net_bytes: u64, bytes_done: u64, files_done: usize) {
        let mark = (bytes_done, files_done);
        let new_batch = self
            .samples
            .back()
            .is_some_and(|&(_, last_net)| net_bytes < last_net)
            || self
                .last_mark
                .is_some_and(|(b, f)| bytes_done < b || files_done < f);
        if new_batch {
            self.samples.clear();
        }
        if new_batch || self.last_mark != Some(mark) {
            self.progressed_at = Some(now);
        }
        self.last_mark = Some(mark);
        self.samples.push_back((now, net_bytes));
        while self.samples.len() > 2
            && self
                .samples
                .get(1)
                .is_some_and(|&(t, _)| now.saturating_duration_since(t) >= RATE_WINDOW)
        {
            self.samples.pop_front();
        }
    }

    /// Bytes per second over the last few seconds, once at least one second is covered.
    pub fn bytes_per_sec(&self) -> Option<u64> {
        let &(t0, b0) = self.samples.front()?;
        let &(t1, b1) = self.samples.back()?;
        let span = t1.saturating_duration_since(t0);
        (span >= Duration::from_secs(1))
            .then(|| (b1.saturating_sub(b0) as f64 / span.as_secs_f64()) as u64)
    }

    /// How long nothing has moved.
    pub fn stalled_for(&self, now: Instant) -> Duration {
        self.progressed_at
            .map_or(Duration::ZERO, |t| now.saturating_duration_since(t))
    }
}

/// Remembers one join's timing between ticks. Reset on every new connection.
#[derive(Clone, Debug, Default)]
pub struct JoinTracker {
    list_sig: (usize, usize),
    list_changed_at: Option<Instant>,
    settled_at: Option<Instant>,
    /// The player chose to join without the resources that failed.
    join_anyway: bool,
    pub meter: DownloadMeter,
}

impl JoinTracker {
    /// Starts tracking a new connection.
    pub fn reset(&mut self, now: Instant) {
        *self = Self {
            list_changed_at: Some(now),
            ..Self::default()
        };
    }

    /// The player pressed "Join anyway" on the failure panel.
    pub fn join_anyway(&mut self) {
        self.join_anyway = true;
    }

    /// The player pressed "Retry": failures are fetched again, and the panel comes back if they
    /// fail again.
    pub fn retry(&mut self, now: Instant) {
        self.join_anyway = false;
        self.settled_at = None;
        self.list_changed_at = Some(now);
        self.meter = DownloadMeter::default();
    }

    /// Resources in the list that are not running: only meaningful once nothing is downloading.
    pub fn missing(inp: &JoinInputs) -> usize {
        inp.resources_total.saturating_sub(inp.resources_loaded)
    }

    /// The running download has not moved for [`DOWNLOAD_STALL_LIMIT`].
    pub fn download_stalled(&self, now: Instant, inp: &JoinInputs) -> bool {
        inp.syncing && !inp.downloaded && self.meter.stalled_for(now) >= DOWNLOAD_STALL_LIMIT
    }

    /// Decides this tick's step.
    pub fn step(&mut self, now: Instant, inp: &JoinInputs) -> JoinStep {
        let sig = (inp.resources_total, inp.files_total);
        if sig != self.list_sig || self.list_changed_at.is_none() {
            self.list_sig = sig;
            self.list_changed_at = Some(now);
        }
        if !inp.syncing {
            self.meter = DownloadMeter::default();
        }
        let list_quiet = self
            .list_changed_at
            .is_some_and(|t| now.saturating_duration_since(t) >= RESOURCE_LIST_SETTLE);

        let step = if inp.syncing && inp.downloaded {
            // Nothing left to fetch: the resources start once the world is in, and are checked
            // on the tick after that.
            self.world_step_unstarted(now, inp)
        } else if inp.syncing {
            if !self.download_stalled(now, inp) {
                JoinStep::Downloading
            } else if self.join_anyway {
                // Joined anyway past a stuck download: whatever finishes later still starts.
                self.world_step(now, inp)
            } else {
                JoinStep::ResourcesFailed
            }
        } else if !list_quiet {
            if inp.resources_total == 0 {
                JoinStep::ResourceList
            } else {
                JoinStep::Downloading
            }
        } else if Self::missing(inp) > 0 && !self.join_anyway {
            JoinStep::ResourcesFailed
        } else {
            self.world_step(now, inp)
        };
        if !matches!(step, JoinStep::LoadingWorld | JoinStep::Enter) {
            self.settled_at = None;
        }
        step
    }

    /// Downloaded resources that have not started yet: the world comes first, and the world
    /// coming in starts them. Entering waits for that unless the world takes past its cap.
    fn world_step_unstarted(&mut self, now: Instant, inp: &JoinInputs) -> JoinStep {
        let settled_at = *self.settled_at.get_or_insert(now);
        if now.saturating_duration_since(settled_at) >= inp.world_cap {
            JoinStep::Enter
        } else {
            JoinStep::LoadingWorld
        }
    }

    fn world_step(&mut self, now: Instant, inp: &JoinInputs) -> JoinStep {
        let settled_at = *self.settled_at.get_or_insert(now);
        if inp.world_ready || now.saturating_duration_since(settled_at) >= inp.world_cap {
            JoinStep::Enter
        } else {
            JoinStep::LoadingWorld
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CAP: Duration = Duration::from_secs(30);

    fn inputs(total: usize, loaded: usize, syncing: bool, world_ready: bool) -> JoinInputs {
        JoinInputs {
            resources_total: total,
            files_total: total * 3,
            resources_loaded: loaded,
            syncing,
            downloaded: false,
            world_ready,
            world_cap: CAP,
        }
    }

    #[test]
    fn a_finished_download_waits_for_the_world_without_a_stall_notice() {
        let t0 = Instant::now();
        let mut j = JoinTracker::default();
        j.reset(t0);
        j.meter.observe(t0, 1_300_000, 1_300_000, 117);
        assert_eq!(
            j.step(t0, &inputs(26, 0, true, false)),
            JoinStep::Downloading
        );
        // Every byte is in; the resources start once the world is. Nothing counts as stuck
        // while the world loads, however long the meter has been still.
        let done = JoinInputs {
            downloaded: true,
            ..inputs(26, 0, true, false)
        };
        let t1 = t0 + Duration::from_secs(19);
        assert!(!j.download_stalled(t1 + DOWNLOAD_STALL_LIMIT, &done));
        assert_eq!(j.step(t1, &done), JoinStep::LoadingWorld);
        assert_eq!(
            j.step(t1 + Duration::from_secs(25), &done),
            JoinStep::LoadingWorld
        );
        // The world is in: the resources start this tick and are checked on the next.
        let t2 = t1 + Duration::from_secs(26);
        let world_in = JoinInputs {
            world_ready: true,
            ..done
        };
        assert_eq!(j.step(t2, &world_in), JoinStep::LoadingWorld);
        assert_eq!(j.step(t2, &inputs(26, 26, false, true)), JoinStep::Enter);
        // A resource that failed to start still stops the join.
        let mut k = JoinTracker::default();
        k.reset(t0);
        assert_eq!(k.step(t0, &done), JoinStep::LoadingWorld);
        let t3 = t0 + RESOURCE_LIST_SETTLE;
        assert_eq!(k.step(t3, &done), JoinStep::LoadingWorld);
        assert_eq!(
            k.step(t3, &inputs(26, 25, false, true)),
            JoinStep::ResourcesFailed
        );
        // A world that never comes in still lets the player in after the cap.
        let mut m = JoinTracker::default();
        m.reset(t0);
        assert_eq!(m.step(t0, &done), JoinStep::LoadingWorld);
        assert_eq!(m.step(t0 + CAP, &done), JoinStep::Enter);
    }

    #[test]
    fn waits_for_the_list_then_downloads_then_the_world() {
        let t0 = Instant::now();
        let mut j = JoinTracker::default();
        j.reset(t0);
        // Nothing yet: the list is still on its way, even if the world is already up.
        assert_eq!(
            j.step(t0, &inputs(0, 0, false, true)),
            JoinStep::ResourceList
        );
        // Downloading, world already up: still not in.
        let t1 = t0 + Duration::from_secs(1);
        assert_eq!(j.step(t1, &inputs(4, 1, true, true)), JoinStep::Downloading);
        // Done downloading but the list only just stopped changing.
        let t2 = t1 + Duration::from_millis(500);
        assert_eq!(
            j.step(t2, &inputs(4, 4, false, false)),
            JoinStep::Downloading
        );
        let t3 = t1 + RESOURCE_LIST_SETTLE;
        assert_eq!(
            j.step(t3, &inputs(4, 4, false, false)),
            JoinStep::LoadingWorld
        );
        assert_eq!(j.step(t3, &inputs(4, 4, false, true)), JoinStep::Enter);
    }

    #[test]
    fn a_server_without_resources_joins_once_the_list_is_quiet() {
        let t0 = Instant::now();
        let mut j = JoinTracker::default();
        j.reset(t0);
        assert_eq!(
            j.step(t0, &inputs(0, 0, false, true)),
            JoinStep::ResourceList
        );
        assert_eq!(
            j.step(t0 + RESOURCE_LIST_SETTLE, &inputs(0, 0, false, true)),
            JoinStep::Enter
        );
    }

    #[test]
    fn failed_resources_stop_the_join_until_the_player_chooses() {
        let t0 = Instant::now();
        let mut j = JoinTracker::default();
        j.reset(t0);
        // The list just arrived: give it time to settle before calling anything failed.
        assert_eq!(
            j.step(t0, &inputs(5, 3, false, true)),
            JoinStep::Downloading
        );
        let t1 = t0 + RESOURCE_LIST_SETTLE;
        assert_eq!(
            j.step(t1, &inputs(5, 3, false, true)),
            JoinStep::ResourcesFailed
        );
        assert_eq!(JoinTracker::missing(&inputs(5, 3, false, true)), 2);
        // Retry: downloading again, then failing again brings the panel back.
        j.retry(t1);
        assert_eq!(j.step(t1, &inputs(5, 3, true, true)), JoinStep::Downloading);
        let t2 = t1 + RESOURCE_LIST_SETTLE;
        assert_eq!(
            j.step(t2, &inputs(5, 3, false, true)),
            JoinStep::ResourcesFailed
        );
        // Join anyway goes on to the world.
        j.join_anyway();
        assert_eq!(j.step(t2, &inputs(5, 3, false, true)), JoinStep::Enter);
    }

    #[test]
    fn the_world_wait_is_capped_from_when_the_resources_were_in() {
        let t0 = Instant::now();
        let mut j = JoinTracker::default();
        j.reset(t0);
        assert_eq!(
            j.step(t0, &inputs(2, 0, true, false)),
            JoinStep::Downloading
        );
        // A long download does not eat into the world's time.
        let t1 = t0 + Duration::from_secs(120);
        j.meter.observe(t1, 1, 1, 1);
        assert_eq!(
            j.step(t1, &inputs(2, 1, true, false)),
            JoinStep::Downloading
        );
        let t3 = t1 + Duration::from_secs(1);
        assert_eq!(
            j.step(t3, &inputs(2, 2, false, false)),
            JoinStep::LoadingWorld
        );
        assert_eq!(
            j.step(
                t3 + CAP - Duration::from_secs(1),
                &inputs(2, 2, false, false)
            ),
            JoinStep::LoadingWorld
        );
        assert_eq!(
            j.step(t3 + CAP, &inputs(2, 2, false, false)),
            JoinStep::Enter
        );
    }

    #[test]
    fn a_new_resource_mid_join_restarts_the_wait() {
        let t0 = Instant::now();
        let mut j = JoinTracker::default();
        j.reset(t0);
        assert_eq!(
            j.step(t0, &inputs(2, 2, false, false)),
            JoinStep::Downloading
        );
        let t1 = t0 + RESOURCE_LIST_SETTLE;
        assert_eq!(
            j.step(t1, &inputs(2, 2, false, false)),
            JoinStep::LoadingWorld
        );
        // One more resource shows up: back to downloading it.
        assert_eq!(
            j.step(t1, &inputs(3, 2, true, false)),
            JoinStep::Downloading
        );
    }

    #[test]
    fn a_stuck_download_becomes_an_error_the_player_answers() {
        let t0 = Instant::now();
        let mut j = JoinTracker::default();
        j.reset(t0);
        j.meter.observe(t0, 100, 100, 1);
        let stuck = t0 + DOWNLOAD_STALL_LIMIT;
        j.meter.observe(stuck, 100, 100, 1);
        assert_eq!(
            j.step(stuck, &inputs(3, 1, true, false)),
            JoinStep::ResourcesFailed
        );
        // Movement clears it.
        j.meter.observe(stuck, 200, 200, 1);
        assert_eq!(
            j.step(stuck, &inputs(3, 1, true, false)),
            JoinStep::Downloading
        );
        // Join anyway past a stuck download goes on to the world.
        let later = stuck + DOWNLOAD_STALL_LIMIT;
        j.meter.observe(later, 200, 200, 1);
        j.join_anyway();
        assert_eq!(
            j.step(later, &inputs(3, 1, true, false)),
            JoinStep::LoadingWorld
        );
    }

    #[test]
    fn the_meter_reports_speed_and_stalls() {
        let t0 = Instant::now();
        let mut m = DownloadMeter::default();
        m.observe(t0, 0, 0, 0);
        assert_eq!(m.bytes_per_sec(), None);
        m.observe(t0 + Duration::from_secs(2), 4 << 20, 4 << 20, 1);
        assert_eq!(m.bytes_per_sec(), Some(2 << 20));
        assert_eq!(m.stalled_for(t0 + Duration::from_secs(2)), Duration::ZERO);
        m.observe(t0 + Duration::from_secs(12), 4 << 20, 4 << 20, 1);
        assert_eq!(
            m.stalled_for(t0 + Duration::from_secs(12)),
            Duration::from_secs(10)
        );
        // A new batch starts over.
        m.observe(t0 + Duration::from_secs(13), 0, 0, 0);
        assert_eq!(m.bytes_per_sec(), None);
        assert_eq!(m.stalled_for(t0 + Duration::from_secs(13)), Duration::ZERO);
    }

    #[test]
    fn lines_read_like_a_download_dialog() {
        let d = LoadingDownload {
            files_done: 12,
            files_total: 48,
            bytes_done: 3 << 20,
            bytes_total: 20 << 20,
            current: "garage/client/main.lua".to_owned(),
            current_bytes: 1_258_291,
            bytes_per_sec: Some(2 << 20),
            stalled_secs: 0,
        };
        assert_eq!(
            d.summary_line(),
            "Downloading 12 of 48 files  ·  3.0 of 20.0 MB  ·  2.0 MB/s  ·  about 9 s left"
        );
        assert_eq!(
            d.current_line().as_deref(),
            Some("Now: garage/client/main.lua (1.2 MB)")
        );
        assert_eq!(d.stall_line(), None);
        let stuck = LoadingDownload {
            stalled_secs: 12,
            ..d
        };
        assert_eq!(
            stuck.stall_line().as_deref(),
            Some("No data from the server for 12 s. Still trying...")
        );
        assert_eq!(format_size(640 * 1024), "640 KB");
        assert_eq!(format_progress(300 * 1024, 2 << 30), "0.00 of 2.00 GB");
        assert_eq!(format_progress(9_000, 600 * 1024), "9 of 600 KB");
        assert_eq!(format_size(0), "0 KB");
        assert_eq!(format_eta(150), "about 3 min left");
        assert_eq!(format_eta(7200), "over an hour left");
    }
}
