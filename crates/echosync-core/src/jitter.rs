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
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct JitterStats {
    pub received: u64,
    pub played: u64,
    pub missing: u64,
    pub late: u64,
    pub duplicate: u64,
    pub resets: u64,
}

pub struct JitterBuffer {
    target_frames: usize,
    max_frames: usize,
    /// Keyed by sequence number; lookups are exact, so wraparound is harmless.
    packets: BTreeMap<u32, Vec<u8>>,
    next_seq: Option<u32>,
    playing: bool,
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
            stats: JitterStats::default(),
        }
    }

    /// Changes the depth to buffer before playout, e.g. when the sender's
    /// frame duration changes. Takes effect the next time playout (re)starts.
    pub fn set_target(&mut self, target_frames: usize) {
        self.target_frames = target_frames.max(1);
        self.max_frames = self.target_frames * 4 + 8;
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
            // Total underrun: go back to buffering instead of concealing forever.
            self.playing = false;
            return Playout::Buffering;
        }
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

    fn seqs(jb: &mut JitterBuffer, n: usize) -> Vec<Playout> {
        (0..n).map(|_| jb.pop()).collect()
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
    fn rebuffers_after_underrun() {
        let mut jb = JitterBuffer::new(1);
        jb.push(0, vec![0]);
        assert!(matches!(jb.pop(), Playout::Frame { .. }));
        assert_eq!(jb.pop(), Playout::Buffering);
    }
}
