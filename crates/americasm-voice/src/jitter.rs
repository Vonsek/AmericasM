//! 60 ms adaptive-playout voice jitter buffer with out-of-order reassembly and PLC concealment.
//!
//! Backed by a fixed inline power-of-2 circular sorted ring (`MAX_JITTER_FRAMES = 16`), achieving
//! O(1) steady-state in-order push/pop with **zero** internal heap allocations.

use americasm_proto::VoiceFrame;

/// Default playout buffer target depth (`3 × 20 ms = 60 ms`).
pub const DEFAULT_JITTER_TARGET_FRAMES: usize = 3;

/// Hard cap on buffered frames per remote speaker to bound latency & memory.
pub const MAX_JITTER_FRAMES: usize = 16;

const RING_MASK: usize = MAX_JITTER_FRAMES - 1;
const _: () = assert!(MAX_JITTER_FRAMES.is_power_of_two());

/// How far behind the playout clock (in frames) a frame may arrive and still count as plain
/// reordering. Anything further away is only treated as a stream restart once confirmed.
const LATE_WINDOW: i32 = 32;

/// Consecutive out-of-window frames required to confirm a genuine stream restart / re-entry.
const RESTART_CONFIRM_FRAMES: usize = 3;

/// Wrap-aware signed distance `a - b` between two `u32` sequence numbers.
#[inline]
fn seq_diff(a: u32, b: u32) -> i32 {
    a.wrapping_sub(b) as i32
}

/// Output of [`JitterBuffer::pop_next_frame`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum JitterPlayout {
    /// Still filling initial 60 ms playout buffer (output silence).
    Buffering,
    /// Ordered voice frame ready for codec decode.
    Frame(VoiceFrame),
    /// Missing sequence number detected -> invoke `VoiceCodec::decode_plc()`!
    PacketLossConcealment { missing_seq: u32 },
}

/// Per-speaker ordered 60 ms jitter buffer (zero-allocation fixed-capacity sorted ring).
#[derive(Clone, Debug)]
pub struct JitterBuffer {
    target_frames: usize,
    slots: [Option<VoiceFrame>; MAX_JITTER_FRAMES],
    head: usize,
    len: usize,
    next_playout_seq: Option<u32>,
    primed: bool,
    consecutive_plc: u32,
    /// Out-of-window frames held until a restart is confirmed by consecutive sequence numbers.
    restart_cand: [Option<VoiceFrame>; RESTART_CONFIRM_FRAMES],
    restart_cand_len: usize,
}

impl Default for JitterBuffer {
    fn default() -> Self {
        Self::new(DEFAULT_JITTER_TARGET_FRAMES)
    }
}

impl JitterBuffer {
    pub fn new(target_frames: usize) -> Self {
        Self {
            target_frames: target_frames.clamp(1, MAX_JITTER_FRAMES),
            slots: std::array::from_fn(|_| None),
            head: 0,
            len: 0,
            next_playout_seq: None,
            primed: false,
            consecutive_plc: 0,
            restart_cand: std::array::from_fn(|_| None),
            restart_cand_len: 0,
        }
    }

    pub fn buffered_frames(&self) -> usize {
        self.len
    }

    /// Peeks at the next buffered frame without removing it (enables Opus in-band FEC lookup
    /// when a sequence gap immediately precedes an already-buffered frame).
    pub fn peek_front(&self) -> Option<&VoiceFrame> {
        if self.len == 0 {
            None
        } else {
            self.slots[self.head].as_ref()
        }
    }

    #[inline]
    fn evict_oldest(&mut self) {
        if self.len > 0 {
            if let Some(oldest) = self.slots[self.head].take()
                && self
                    .next_playout_seq
                    .is_some_and(|n| seq_diff(n, oldest.seq) <= 0)
            {
                self.next_playout_seq = Some(oldest.seq.wrapping_add(1));
            }
            self.head = (self.head + 1) & RING_MASK;
            self.len -= 1;
        }
    }

    /// Inserts an incoming [`VoiceFrame`], dropping late/duplicate sequence numbers cleanly.
    ///
    /// Sequence numbers are compared with wrap-around. A frame far outside the playout window
    /// is **not** trusted on its own (it may just be badly reordered): it is held aside and the
    /// buffer only resynchronizes once [`RESTART_CONFIRM_FRAMES`] consecutive sequence numbers
    /// arrive (speaker reconnect or voice-range re-entry). Any in-window frame discards the
    /// held candidates, so active playout is never reset by a stray frame.
    ///
    /// Returns `true` when the frame was accepted into the buffer (or confirmed a restart).
    pub fn push(&mut self, frame: VoiceFrame) -> bool {
        if let Some(next_seq) = self.next_playout_seq {
            let d = seq_diff(frame.seq, next_seq);
            if (-LATE_WINDOW..0).contains(&d) {
                // Late packet already played out or concealed -> drop cleanly.
                return false;
            }
            if d < -LATE_WINDOW || d > MAX_JITTER_FRAMES as i32 {
                return self.consider_restart(frame);
            }
            self.restart_cand_len = 0;
            self.restart_cand.fill(None);
        }
        self.insert_in_window(frame);
        true
    }

    fn consider_restart(&mut self, frame: VoiceFrame) -> bool {
        let n = self.restart_cand_len;
        let consecutive = n == 0
            || self.restart_cand[n - 1]
                .as_ref()
                .is_some_and(|prev| frame.seq == prev.seq.wrapping_add(1));
        if !consecutive {
            self.restart_cand.fill(None);
            self.restart_cand_len = 0;
        }
        let n = self.restart_cand_len;
        self.restart_cand[n] = Some(frame);
        self.restart_cand_len = n + 1;
        if self.restart_cand_len < RESTART_CONFIRM_FRAMES {
            return false;
        }
        let held: Vec<VoiceFrame> = self
            .restart_cand
            .iter_mut()
            .filter_map(Option::take)
            .collect();
        self.reset();
        for f in held {
            self.insert_in_window(f);
        }
        true
    }

    fn insert_in_window(&mut self, frame: VoiceFrame) {
        if self.len == 0 {
            self.head = 0;
            self.slots[0] = Some(frame);
            self.len = 1;
        } else {
            let tail_idx = (self.head + self.len - 1) & RING_MASK;
            let tail_seq = self.slots[tail_idx].as_ref().expect("tail slot").seq;

            if seq_diff(frame.seq, tail_seq) > 0 {
                // O(1) steady-state in-order append!
                if self.len == MAX_JITTER_FRAMES {
                    self.evict_oldest();
                }
                let write_idx = (self.head + self.len) & RING_MASK;
                self.slots[write_idx] = Some(frame);
                self.len += 1;
            } else if frame.seq == tail_seq {
                self.slots[tail_idx] = Some(frame);
            } else {
                // Rare out-of-order arrival: scan backwards from tail (typically 1-2 steps).
                let mut pos = 0usize;
                let mut dup_idx = None;
                for off in (0..self.len).rev() {
                    let idx = (self.head + off) & RING_MASK;
                    let cur_seq = self.slots[idx].as_ref().expect("occupied slot").seq;
                    if cur_seq == frame.seq {
                        dup_idx = Some(idx);
                        break;
                    }
                    if seq_diff(cur_seq, frame.seq) < 0 {
                        pos = off + 1;
                        break;
                    }
                }
                if let Some(idx) = dup_idx {
                    self.slots[idx] = Some(frame);
                } else {
                    if self.len == MAX_JITTER_FRAMES {
                        if pos == 0 {
                            if self
                                .next_playout_seq
                                .is_some_and(|n| seq_diff(n, frame.seq) <= 0)
                            {
                                self.next_playout_seq = Some(frame.seq.wrapping_add(1));
                            }
                            return;
                        }
                        self.evict_oldest();
                        pos -= 1;
                    }
                    for off in (pos..self.len).rev() {
                        let src = (self.head + off) & RING_MASK;
                        let dst = (self.head + off + 1) & RING_MASK;
                        self.slots[dst] = self.slots[src].take();
                    }
                    let ins = (self.head + pos) & RING_MASK;
                    self.slots[ins] = Some(frame);
                    self.len += 1;
                }
            }
        }

        if !self.primed && self.len >= self.target_frames {
            self.primed = true;
            self.next_playout_seq = self.slots[self.head].as_ref().map(|f| f.seq);
        }
    }

    /// Pops the next 20 ms playout frame (or signals PLC when a sequence gap occurred).
    pub fn pop_next_frame(&mut self) -> JitterPlayout {
        if !self.primed {
            return JitterPlayout::Buffering;
        }
        let Some(expected) = self.next_playout_seq else {
            self.primed = false;
            return JitterPlayout::Buffering;
        };

        if self.len > 0
            && self.slots[self.head]
                .as_ref()
                .is_some_and(|f| f.seq == expected)
        {
            let frame = self.slots[self.head].take().expect("front frame");
            self.head = (self.head + 1) & RING_MASK;
            self.len -= 1;
            self.next_playout_seq = Some(expected.wrapping_add(1));
            self.consecutive_plc = 0;
            return JitterPlayout::Frame(frame);
        }

        // Sequence gap or temporary underrun -> trigger PLC up to 5 consecutive frames, then
        // fast-forward to earliest buffered slot (if any) or re-buffer cleanly.
        self.consecutive_plc = self.consecutive_plc.saturating_add(1);
        if self.consecutive_plc > 5 {
            if self.len > 0 {
                let frame = self.slots[self.head].take().expect("front frame");
                self.head = (self.head + 1) & RING_MASK;
                self.len -= 1;
                self.next_playout_seq = Some(frame.seq.wrapping_add(1));
                self.consecutive_plc = 0;
                return JitterPlayout::Frame(frame);
            }
            self.primed = false;
            self.next_playout_seq = None;
            return JitterPlayout::Buffering;
        }
        self.next_playout_seq = Some(expected.wrapping_add(1));
        JitterPlayout::PacketLossConcealment {
            missing_seq: expected,
        }
    }

    pub fn reset(&mut self) {
        self.slots.fill(None);
        self.head = 0;
        self.len = 0;
        self.next_playout_seq = None;
        self.primed = false;
        self.consecutive_plc = 0;
        self.restart_cand.fill(None);
        self.restart_cand_len = 0;
    }
}
