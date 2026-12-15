//! Sender-side adaptation to receiver reports.
//!
//! Each [`ReceiverReport`] carries cumulative counters. The difference
//! between two reports gives the loss over the last interval (frames
//! concealed ÷ frames due). [`RateAdapter`] smooths that and derives:
//!
//! - **`expected_loss_pct`**: tracks smoothed loss with 1.5× headroom, capped
//!   at 25 %. Opus then relies less on previous frames, so its concealment
//!   hides losses better.
//! - **Bitrate**: reduced by 15 % per report while smoothed loss is above 5 %
//!   (down to `min_bitrate`), raised by 10 % after 5 clean reports (< 1 %)
//!   back up to the configured bitrate. On a LAN, loss is more often radio
//!   noise than congestion, so the changes are gentle; smaller packets still
//!   help on a congested Wi‑Fi link.

use crate::codec::EncoderSettings;
use echosync_proto::ReceiverReport;

#[derive(Debug, Clone)]
pub struct RateAdapter {
    max_bitrate: u32,
    min_bitrate: u32,
    current: EncoderSettings,
    loss_ewma: Option<f64>,
    clean_reports: u32,
    last: Option<ReceiverReport>,
}

impl RateAdapter {
    /// `initial.bitrate` is also the ceiling the adapter returns to.
    pub fn new(initial: EncoderSettings, min_bitrate: u32) -> Self {
        Self {
            max_bitrate: initial.bitrate,
            min_bitrate: min_bitrate.min(initial.bitrate),
            current: initial,
            loss_ewma: None,
            clean_reports: 0,
            last: None,
        }
    }

    pub fn settings(&self) -> EncoderSettings {
        self.current
    }

    /// Smoothed loss in percent (0 until the first interval is known).
    pub fn loss_pct(&self) -> f64 {
        self.loss_ewma.unwrap_or(0.0)
    }

    /// Processes a report; returns new settings when they changed.
    pub fn on_report(&mut self, report: ReceiverReport) -> Option<EncoderSettings> {
        let prev = self.last.replace(report)?;
        // A restarted receiver resets its counters: start over from this report.
        if report.received < prev.received {
            return None;
        }
        let played = report.played.wrapping_sub(prev.played) as f64;
        let concealed = report.concealed.wrapping_sub(prev.concealed) as f64;
        if played + concealed == 0.0 {
            return None;
        }
        let loss = 100.0 * concealed / (played + concealed);
        let ewma = match self.loss_ewma {
            Some(e) => 0.7 * e + 0.3 * loss,
            None => loss,
        };
        self.loss_ewma = Some(ewma);

        let mut next = self.current;
        let wanted_loss = (ewma * 1.5).round().clamp(0.0, 25.0) as u8;
        // Avoid churn: move only on a real change, but always settle at 0.
        if wanted_loss.abs_diff(next.expected_loss_pct) >= 2 || wanted_loss == 0 {
            next.expected_loss_pct = wanted_loss;
        }
        if ewma > 5.0 {
            self.clean_reports = 0;
            next.bitrate = ((next.bitrate as f64 * 0.85) as u32).max(self.min_bitrate);
        } else if ewma < 1.0 {
            self.clean_reports += 1;
            if self.clean_reports >= 5 && next.bitrate < self.max_bitrate {
                self.clean_reports = 0;
                next.bitrate = ((next.bitrate as f64 * 1.1) as u32).min(self.max_bitrate);
            }
        } else {
            self.clean_reports = 0;
        }
        next.bitrate = next.bitrate / 1000 * 1000;

        (next != self.current).then(|| {
            self.current = next;
            next
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Feeds `n` one-second reports of 100 frames with `loss_pct` concealed.
    fn feed(a: &mut RateAdapter, state: &mut ReceiverReport, n: usize, loss_pct: u32) -> usize {
        let mut changes = 0;
        for _ in 0..n {
            state.played += 100 - loss_pct;
            state.concealed += loss_pct;
            state.received += 100 - loss_pct;
            changes += a.on_report(*state).is_some() as usize;
        }
        changes
    }

    fn adapter() -> RateAdapter {
        RateAdapter::new(
            EncoderSettings {
                bitrate: 192_000,
                expected_loss_pct: 0,
            },
            64_000,
        )
    }

    #[test]
    fn clean_link_changes_nothing() {
        let mut a = adapter();
        let mut r = ReceiverReport::default();
        assert_eq!(feed(&mut a, &mut r, 30, 0), 0);
        assert_eq!(a.settings().bitrate, 192_000);
        assert_eq!(a.settings().expected_loss_pct, 0);
    }

    #[test]
    fn sustained_loss_raises_expected_loss_and_lowers_bitrate() {
        let mut a = adapter();
        let mut r = ReceiverReport::default();
        feed(&mut a, &mut r, 10, 10);
        assert!((a.loss_pct() - 10.0).abs() < 0.5);
        assert_eq!(a.settings().expected_loss_pct, 15);
        assert!(a.settings().bitrate < 192_000);
        // Never below the floor.
        feed(&mut a, &mut r, 50, 10);
        assert_eq!(a.settings().bitrate, 64_000);
    }

    #[test]
    fn recovers_after_the_link_clears() {
        let mut a = adapter();
        let mut r = ReceiverReport::default();
        feed(&mut a, &mut r, 20, 10);
        feed(&mut a, &mut r, 200, 0);
        assert_eq!(a.settings().expected_loss_pct, 0);
        assert_eq!(a.settings().bitrate, 192_000);
    }

    #[test]
    fn mild_loss_only_sets_expected_loss() {
        let mut a = adapter();
        let mut r = ReceiverReport::default();
        feed(&mut a, &mut r, 20, 3);
        assert_eq!(a.settings().bitrate, 192_000);
        assert!((4..=5).contains(&a.settings().expected_loss_pct));
    }

    #[test]
    fn receiver_restart_is_ignored() {
        let mut a = adapter();
        let mut r = ReceiverReport::default();
        feed(&mut a, &mut r, 5, 20);
        let before = a.settings();
        assert_eq!(a.on_report(ReceiverReport::default()), None);
        assert_eq!(a.settings(), before);
    }
}
