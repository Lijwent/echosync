//! How late the audio is heard on the receiver, and when to tell the
//! players here about it.

use echosync_proto::{Codec, ReceiverReport};
use std::collections::VecDeque;
use std::time::Duration;

/// Opus's lookahead at 48 kHz (`Application::Audio`): 312 samples.
const OPUS_DELAY: Duration = Duration::from_micros(6500);

/// Reports looked at: seconds, as there is one per second.
const WINDOW: usize = 10;
/// Reports that must agree for a new latency to count as settled.
const SETTLED: usize = 3;
/// A player adjusts for a moment at each change: smaller moves are not
/// worth it, and 20 ms between picture and sound is not noticeable.
const STEP: Duration = Duration::from_millis(20);

/// From a sample being captured here to its being heard there.
pub(crate) fn end_to_end(
    codec: Codec,
    frame: Duration,
    capture_buffered: Duration,
    rtt: Duration,
    report: &ReceiverReport,
) -> Option<Duration> {
    if report.playout_ms == 0 {
        return None; // Nothing plays yet.
    }
    let codec = match codec {
        Codec::Opus => OPUS_DELAY,
        Codec::PcmS16 | Codec::PcmF32 => Duration::ZERO,
    };
    Some(capture_buffered + frame + codec + rtt / 2 + ms(report.playout_ms))
}

fn ms(v: u16) -> Duration {
    Duration::from_millis(v as u64)
}

/// Follows the measured latency and picks the moments to report it.
#[derive(Debug, Default)]
pub(crate) struct LatencyTracker {
    recent: VecDeque<Duration>,
    told: Option<Duration>,
}

impl LatencyTracker {
    /// A new stream: what was measured before no longer counts. What the
    /// players were told stays until the new latency settles.
    pub fn restart(&mut self) {
        self.recent.clear();
    }

    /// Adds a measurement; returns the latency to tell the players, when it
    /// moved. A jump (another mode) is told once, when it has settled; one
    /// that never settles is told as a median every [`WINDOW`] reports.
    pub fn add(&mut self, latency: Duration) -> Option<Duration> {
        if self.recent.len() == WINDOW {
            self.recent.pop_front();
        }
        self.recent.push_back(latency);
        let last: Vec<Duration> = self.recent.iter().rev().take(SETTLED).copied().collect();
        let spread = last.iter().max()?.saturating_sub(*last.iter().min()?);
        let settled = last.len() == SETTLED && spread <= STEP;
        let now = if settled {
            last.iter().sum::<Duration>() / SETTLED as u32
        } else if self.recent.len() == WINDOW {
            self.median()?
        } else {
            return None;
        };
        if self.told.is_some_and(|t| t.abs_diff(now) <= STEP) {
            return None;
        }
        self.told = Some(now);
        Some(now)
    }

    /// The latency to show: the median of the last few reports.
    pub fn current(&self) -> Option<Duration> {
        let n = self.recent.len();
        median(self.recent.iter().skip(n.saturating_sub(SETTLED)).copied())
    }

    fn median(&self) -> Option<Duration> {
        median(self.recent.iter().copied())
    }
}

fn median(values: impl Iterator<Item = Duration>) -> Option<Duration> {
    let mut v: Vec<Duration> = values.collect();
    v.sort();
    v.get(v.len() / 2).copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn told(t: &mut LatencyTracker, ms: &[u64]) -> Vec<u64> {
        ms.iter()
            .filter_map(|&m| t.add(Duration::from_millis(m)))
            .map(|d| d.as_millis() as u64)
            .collect()
    }

    #[test]
    fn small_moves_are_not_told() {
        let mut t = LatencyTracker::default();
        assert_eq!(told(&mut t, &[100, 104, 99]), [101]);
        assert_eq!(told(&mut t, &[110, 115, 118, 110, 95, 90]), [] as [u64; 0]);
        assert_eq!(t.current(), Some(Duration::from_millis(95)));
    }

    #[test]
    fn a_jump_is_told_once_when_settled() {
        let mut t = LatencyTracker::default();
        told(&mut t, &[60, 60, 60]);
        assert_eq!(told(&mut t, &[150, 260, 350, 360, 355, 352]), [355]);
    }

    #[test]
    fn an_unsettled_latency_is_told_as_a_median() {
        let mut t = LatencyTracker::default();
        let swings: Vec<u64> = (0..10).map(|i| [300, 350, 400][i % 3]).collect();
        assert_eq!(told(&mut t, &swings), [350]);
    }

    #[test]
    fn adds_up_the_parts() {
        let frame = Duration::from_millis(10);
        let report = |playout_ms| ReceiverReport {
            playout_ms,
            ..Default::default()
        };
        let total = |r: &ReceiverReport| {
            end_to_end(
                Codec::Opus,
                frame,
                Duration::from_millis(4),
                Duration::from_millis(5),
                r,
            )
        };
        assert_eq!(total(&report(80)), Some(Duration::from_millis(103)));
        assert_eq!(total(&report(0)), None);
    }
}
