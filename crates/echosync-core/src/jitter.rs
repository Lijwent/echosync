//! Receiver-side jitter buffer.
//!
//! Packets go in as they arrive, in any order; the playout clock pulls exactly one
//! frame per frame period. Missing frames come out as [`Playout::Missing`], and the
//! caller conceals them with the codec.
//!
//! M0 uses a fixed target depth. M2 adds adaptive depth (from measured jitter)
//! and drift correction (see `docs/ARCHITECTURE.md` §5).

use echosync_proto::seq_diff;
use std::collections::BTreeMap;

#[derive(Debug, PartialEq, Eq)]
pub enum Playout {
    /// Still filling up to the target depth; play silence.
    Buffering,
    /// The next frame in sequence order.
    Frame { sequence: u32, payload: Vec<u8> },
    /// The next frame never arrived in time; conceal it.
    Missing { sequence: u32 },
    /// The buffer ran empty while playing (the sender stalled, or a burst is
    /// late): conceal the frame. Its sequence number is consumed, so if it
    /// arrives afterwards it is dropped as late. The playout timeline stays
    /// put: a stall costs concealed frames, not extra latency, which is
    /// better than refilling with silence (an audible gap) or stretching
    /// (latency that would then have to be removed).
    Underrun { sequence: u32 },
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct JitterStats {
    pub received: u64,
    pub played: u64,
    pub missing: u64,
    pub late: u64,
    pub duplicate: u64,
    pub resets: u64,
    /// Frames concealed because the buffer was empty.
    pub underruns: u64,
    /// Times playout stopped and went back to buffering (silence) because
    /// the buffer stayed empty for too long.
    pub rebuffers: u64,
}

pub struct JitterBuffer {
    target_frames: usize,
    max_frames: usize,
    /// Keyed by sequence number; lookups are exact, so wraparound is harmless.
    packets: BTreeMap<u32, Vec<u8>>,
    next_seq: Option<u32>,
    playing: bool,
    /// Consecutive [`Playout::Underrun`] frames.
    starved: usize,
    /// See [`Self::set_hold_on_underrun`].
    hold_on_underrun: bool,
    stats: JitterStats,
}

impl JitterBuffer {
    /// `target_frames`: frames to buffer before playout starts (latency = target × frame_ms).
    pub fn new(target_frames: usize) -> Self {
        let target_frames = target_frames.max(1);
        Self {
            target_frames,
            max_frames: target_frames * 4 + 8,
            packets: BTreeMap::new(),
            next_seq: None,
            playing: false,
            starved: 0,
            hold_on_underrun: false,
            stats: JitterStats::default(),
        }
    }

    /// Changes the depth to buffer before playout, e.g. when the sender's
    /// frame duration changes. Takes effect the next time playout (re)starts.
    /// A lower target never makes what is already buffered "far ahead": the
    /// caller trims the excess gradually instead of losing it all at once.
    pub fn set_target(&mut self, target_frames: usize) {
        self.target_frames = target_frames.max(1);
        self.max_frames = (self.target_frames * 4 + 8).max(self.packets.len() * 2 + 8);
    }

    /// What an underrun does to the timeline. Normally it moves on: the
    /// missing frame is concealed and, if it arrives later, dropped as late,
    /// so a stall costs no latency. With `hold`, the frame is still awaited:
    /// the concealed frame adds one frame of buffering, and the packet plays
    /// when it arrives. Callers hold while the buffer is short of a target
    /// that rose after playout started (jitter measured in the first moments,
    /// a delay spike): drift correction alone would take tens of seconds to
    /// add that much, with an underrun at every burst meanwhile.
    pub fn set_hold_on_underrun(&mut self, hold: bool) {
        self.hold_on_underrun = hold;
    }

    pub fn target(&self) -> usize {
        self.target_frames
    }

    pub fn stats(&self) -> JitterStats {
        self.stats
    }

    /// Frames currently held.
    pub fn depth(&self) -> usize {
        self.packets.len()
    }

    /// Clears everything, for example after a header with the marker flag.
    pub fn reset(&mut self) {
        self.packets.clear();
        self.next_seq = None;
        self.playing = false;
        self.starved = 0;
        self.stats.resets += 1;
    }

    pub fn push(&mut self, sequence: u32, payload: Vec<u8>) {
        self.stats.received += 1;
        let next = *self.next_seq.get_or_insert(sequence);
        let ahead = seq_diff(sequence, next);
        if ahead < 0 {
            self.stats.late += 1;
            return;
        }
        if ahead as usize >= self.max_frames {
            // Sender jumped far ahead (restart, long outage): resynchronize on it.
            self.reset();
            self.next_seq = Some(sequence);
            self.packets.insert(sequence, payload);
            return;
        }
        if self.packets.insert(sequence, payload).is_some() {
            self.stats.duplicate += 1;
        }
    }

    /// Consecutive empty frames concealed before giving up and rebuffering.
    fn max_starved(&self) -> usize {
        self.target_frames * 2 + 2
    }

    /// Called once per frame period by the playout clock.
    pub fn pop(&mut self) -> Playout {
        let Some(next) = self.next_seq else {
            return Playout::Buffering;
        };
        if !self.playing {
            if self.packets.len() < self.target_frames {
                return Playout::Buffering;
            }
            self.playing = true;
        }
        if self.packets.is_empty() {
            // A short underrun (a late burst, clocks drifting apart) is
            // concealed frame by frame. A long one is an outage: go back to
            // buffering instead of concealing forever.
            if self.starved < self.max_starved() {
                self.starved += 1;
                self.stats.underruns += 1;
                if !self.hold_on_underrun {
                    self.next_seq = Some(next.wrapping_add(1));
                }
                return Playout::Underrun { sequence: next };
            }
            self.playing = false;
            self.starved = 0;
            self.stats.rebuffers += 1;
            return Playout::Buffering;
        }
        self.starved = 0;
        self.next_seq = Some(next.wrapping_add(1));
        match self.packets.remove(&next) {
            Some(payload) => {
                self.stats.played += 1;
                Playout::Frame {
                    sequence: next,
                    payload,
                }
            }
            None => {
                self.stats.missing += 1;
                Playout::Missing { sequence: next }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn holding_on_underrun_keeps_the_late_frame() {
        for hold in [false, true] {
            let mut jb = JitterBuffer::new(1);
            jb.set_hold_on_underrun(hold);
            jb.push(0, vec![0]);
            assert!(matches!(jb.pop(), Playout::Frame { sequence: 0, .. }));
            assert!(matches!(jb.pop(), Playout::Underrun { sequence: 1 }));
            jb.push(1, vec![1]); // arrives late
            jb.push(2, vec![2]);
            if hold {
                // Played after all: the underrun added a frame of latency.
                assert!(matches!(jb.pop(), Playout::Frame { sequence: 1, .. }));
                assert_eq!(jb.stats().late, 0);
            } else {
                assert!(matches!(jb.pop(), Playout::Frame { sequence: 2, .. }));
                assert_eq!(jb.stats().late, 1);
            }
        }
    }

    fn seqs(jb: &mut JitterBuffer, n: usize) -> Vec<Playout> {
        (0..n).map(|_| jb.pop()).collect()
    }

    #[test]
    fn lowering_the_target_keeps_what_is_buffered() {
        let mut jb = JitterBuffer::new(60);
        for seq in 0..60 {
            jb.push(seq, vec![0]);
        }
        assert!(matches!(jb.pop(), Playout::Frame { sequence: 0, .. }));
        jb.set_target(4);
        jb.push(60, vec![0]);
        assert_eq!(jb.depth(), 60, "no resync on the next packet");
        assert_eq!(jb.stats().resets, 0);
    }

    #[test]
    fn buffers_until_target_then_plays_in_order() {
        let mut jb = JitterBuffer::new(3);
        jb.push(10, vec![10]);
        jb.push(12, vec![12]);
        assert_eq!(jb.pop(), Playout::Buffering);
        jb.push(11, vec![11]);
        let out = seqs(&mut jb, 3);
        assert_eq!(
            out,
            vec![
                Playout::Frame {
                    sequence: 10,
                    payload: vec![10]
                },
                Playout::Frame {
                    sequence: 11,
                    payload: vec![11]
                },
                Playout::Frame {
                    sequence: 12,
                    payload: vec![12]
                },
            ]
        );
    }

    #[test]
    fn reports_missing_and_drops_late() {
        let mut jb = JitterBuffer::new(2);
        jb.push(0, vec![0]);
        jb.push(2, vec![2]);
        assert!(matches!(jb.pop(), Playout::Frame { sequence: 0, .. }));
        assert_eq!(jb.pop(), Playout::Missing { sequence: 1 });
        jb.push(1, vec![1]); // arrives too late
        assert!(matches!(jb.pop(), Playout::Frame { sequence: 2, .. }));
        let s = jb.stats();
        assert_eq!((s.missing, s.late, s.played), (1, 1, 2));
    }

    #[test]
    fn handles_sequence_wraparound() {
        let mut jb = JitterBuffer::new(2);
        jb.push(u32::MAX, vec![1]);
        jb.push(0, vec![2]);
        assert!(matches!(
            jb.pop(),
            Playout::Frame {
                sequence: u32::MAX,
                ..
            }
        ));
        assert!(matches!(jb.pop(), Playout::Frame { sequence: 0, .. }));
    }

    #[test]
    fn resyncs_on_large_jump() {
        let mut jb = JitterBuffer::new(1);
        jb.push(5, vec![5]);
        jb.push(1_000_000, vec![9]);
        assert_eq!(jb.stats().resets, 1);
        assert!(matches!(
            jb.pop(),
            Playout::Frame {
                sequence: 1_000_000,
                ..
            }
        ));
    }

    #[test]
    fn short_underrun_conceals_and_keeps_the_timeline() {
        let mut jb = JitterBuffer::new(2);
        jb.push(0, vec![0]);
        jb.push(1, vec![1]);
        assert!(matches!(jb.pop(), Playout::Frame { sequence: 0, .. }));
        assert!(matches!(jb.pop(), Playout::Frame { sequence: 1, .. }));
        assert_eq!(jb.pop(), Playout::Underrun { sequence: 2 });
        // A burst after the stall: 2 is too late, 3 plays on time.
        jb.push(2, vec![2]);
        jb.push(3, vec![3]);
        assert!(matches!(jb.pop(), Playout::Frame { sequence: 3, .. }));
        let s = jb.stats();
        assert_eq!((s.underruns, s.late, s.missing, s.rebuffers), (1, 1, 0, 0));
    }

    #[test]
    fn rebuffers_after_long_underrun() {
        let mut jb = JitterBuffer::new(1);
        jb.push(0, vec![0]);
        assert!(matches!(jb.pop(), Playout::Frame { .. }));
        // max_starved = 1 * 2 + 2 = 4 concealed frames, then silence.
        for seq in 1..=4 {
            assert_eq!(jb.pop(), Playout::Underrun { sequence: seq });
        }
        assert_eq!(jb.pop(), Playout::Buffering);
        assert_eq!(jb.stats().rebuffers, 1);
        // Playout restarts once the target is reached again.
        jb.push(5, vec![5]);
        assert!(matches!(jb.pop(), Playout::Frame { sequence: 5, .. }));
        assert_eq!(jb.stats().underruns, 4);
    }
}
