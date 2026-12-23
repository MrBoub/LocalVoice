//! Jitter buffer: puts received frames back in sequence order and tells the
//! playout side what to do for each frame slot (play, conceal a loss, or wait).
//!
//! Fixed-size, allocation-free after construction, so it can live inside the
//! realtime render thread.

use crate::protocol::{Frame, FRAME_MS, FRAME_SAMPLES};

/// Slots in the reorder window: 320 ms. Far more than any LAN needs.
pub const SLOTS: usize = 320 / FRAME_MS as usize;
/// A sender that restarts its sound skips this many sequence numbers. More
/// than the window, so the receiver starts over instead of taking the
/// silence and the uneven start for jitter (also older versions do).
pub const RESTART_SKIP: u64 = 2 * SLOTS as u64;
/// This many late packets in a row (100 ms) means the sender restarted its counter.
const LATE_STREAK_RESET: u32 = 100 / FRAME_MS;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct JitterStats {
    pub received: u64,
    pub late: u64,
    pub duplicate: u64,
    pub resets: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pop {
    /// The expected frame was there; it has been copied out.
    Audio,
    /// The expected frame is missing but later ones arrived: it was lost.
    /// The slot is skipped; the caller should conceal it.
    Lost,
    /// Nothing to play yet (buffer ran dry). Nothing was consumed.
    Empty,
}

pub struct JitterBuffer {
    frames: Box<[Frame; SLOTS]>,
    seqs: [Option<u64>; SLOTS],
    next: Option<u64>,
    highest: u64,
    late_streak: u32,
    pub stats: JitterStats,
}

impl Default for JitterBuffer {
    fn default() -> Self {
        Self::new()
    }
}

impl JitterBuffer {
    pub fn new() -> Self {
        JitterBuffer {
            frames: Box::new([[0; FRAME_SAMPLES]; SLOTS]),
            seqs: [None; SLOTS],
            next: None,
            highest: 0,
            late_streak: 0,
            stats: JitterStats::default(),
        }
    }

    fn reset_to(&mut self, seq: u64) {
        self.seqs = [None; SLOTS];
        self.next = Some(seq);
        self.highest = seq;
        self.late_streak = 0;
    }

    pub fn push(&mut self, seq: u64, frame: &Frame) {
        self.stats.received += 1;
        match self.next {
            None => self.reset_to(seq),
            Some(next) if seq < next => {
                self.stats.late += 1;
                self.late_streak += 1;
                if self.late_streak < LATE_STREAK_RESET {
                    return;
                }
                self.stats.resets += 1;
                self.reset_to(seq);
            }
            Some(next) if seq >= next + SLOTS as u64 => {
                // Way ahead (long stall or sender jumped): start over from here.
                self.stats.resets += 1;
                self.reset_to(seq);
            }
            Some(_) => {}
        }
        self.late_streak = 0;
        let idx = (seq % SLOTS as u64) as usize;
        if self.seqs[idx] == Some(seq) {
            self.stats.duplicate += 1;
            return;
        }
        self.frames[idx] = *frame;
        self.seqs[idx] = Some(seq);
        self.highest = self.highest.max(seq);
    }

    pub fn pop(&mut self, out: &mut Frame) -> Pop {
        let Some(next) = self.next else {
            return Pop::Empty;
        };
        if self.highest < next {
            return Pop::Empty;
        }
        let idx = (next % SLOTS as u64) as usize;
        self.next = Some(next + 1);
        if self.seqs[idx] == Some(next) {
            *out = self.frames[idx];
            self.seqs[idx] = None;
            Pop::Audio
        } else {
            Pop::Lost
        }
    }

    /// Frames between the play position and the newest received frame
    /// (including holes that may still be filled by reordered packets).
    pub fn queued_frames(&self) -> usize {
        match self.next {
            Some(next) if self.highest >= next => (self.highest + 1 - next) as usize,
            _ => 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(v: i16) -> Frame {
        [v; FRAME_SAMPLES]
    }

    fn pop(jb: &mut JitterBuffer) -> (Pop, i16) {
        let mut f = frame(-1);
        let r = jb.pop(&mut f);
        (r, f[0])
    }

    #[test]
    fn in_order() {
        let mut jb = JitterBuffer::new();
        assert_eq!(pop(&mut jb).0, Pop::Empty);
        for s in 10..13 {
            jb.push(s, &frame(s as i16));
        }
        assert_eq!(jb.queued_frames(), 3);
        assert_eq!(pop(&mut jb), (Pop::Audio, 10));
        assert_eq!(pop(&mut jb), (Pop::Audio, 11));
        assert_eq!(pop(&mut jb), (Pop::Audio, 12));
        assert_eq!(pop(&mut jb).0, Pop::Empty);
    }

    #[test]
    fn reorder_is_fixed() {
        let mut jb = JitterBuffer::new();
        jb.push(0, &frame(0));
        jb.push(2, &frame(2));
        jb.push(1, &frame(1));
        assert_eq!(pop(&mut jb), (Pop::Audio, 0));
        assert_eq!(pop(&mut jb), (Pop::Audio, 1));
        assert_eq!(pop(&mut jb), (Pop::Audio, 2));
    }

    #[test]
    fn loss_is_reported_and_skipped() {
        let mut jb = JitterBuffer::new();
        jb.push(0, &frame(0));
        jb.push(2, &frame(2));
        assert_eq!(pop(&mut jb), (Pop::Audio, 0));
        assert_eq!(pop(&mut jb).0, Pop::Lost);
        assert_eq!(pop(&mut jb), (Pop::Audio, 2));
    }

    #[test]
    fn late_and_duplicate_are_dropped() {
        let mut jb = JitterBuffer::new();
        jb.push(5, &frame(5));
        jb.push(6, &frame(6));
        jb.push(6, &frame(99));
        assert_eq!(pop(&mut jb), (Pop::Audio, 5));
        jb.push(5, &frame(55));
        assert_eq!(jb.stats.late, 1);
        assert_eq!(jb.stats.duplicate, 1);
        assert_eq!(pop(&mut jb), (Pop::Audio, 6));
    }

    #[test]
    fn far_ahead_resets() {
        let mut jb = JitterBuffer::new();
        jb.push(0, &frame(0));
        jb.push(1000, &frame(7));
        assert_eq!(jb.stats.resets, 1);
        assert_eq!(pop(&mut jb), (Pop::Audio, 7));
    }

    #[test]
    fn sender_restart_recovers() {
        let mut jb = JitterBuffer::new();
        for s in 500..510 {
            jb.push(s, &frame(1));
            pop(&mut jb);
        }
        for s in 0..LATE_STREAK_RESET as u64 {
            jb.push(s, &frame(2));
        }
        assert_eq!(jb.stats.resets, 1);
        assert_eq!(pop(&mut jb), (Pop::Audio, 2));
    }
}
