//! Effective network time, excluding synchronous coordinator work.
use std::time::{Duration, Instant};

/// Width of one low-speed judgement window.
const WINDOW: Duration = Duration::from_secs(5);
/// Warm-up before the first judgement window counts toward evidence.
const WARMUP: Duration = Duration::from_secs(10);

pub(super) struct SpeedWindow {
    started: Instant,
    excluded: Duration,
    boundary: Duration,
    warmup: Duration,
    bytes: u64,
    peak_bps: f64,
    consecutive: u8,
    previous: Option<(u64, Duration)>,
    evidence: Option<f64>,
}
pub(super) struct SlowEvidence {
    pub current_bps: f64,
    pub remaining: u64,
}
impl SpeedWindow {
    pub fn new(now: Instant) -> Self {
        Self {
            started: now,
            excluded: Duration::ZERO,
            boundary: Duration::ZERO,
            warmup: WARMUP,
            bytes: 0,
            peak_bps: 0.0,
            consecutive: 0,
            previous: None,
            evidence: None,
        }
    }
    /// Constructor used by every measured profile; the experimental combination uses a
    /// 5s warm-up while the baseline policies keep the default 10s.
    pub(super) fn with_warmup(now: Instant, warmup: Duration) -> Self {
        Self {
            warmup,
            ..Self::new(now)
        }
    }
    pub fn observe(&mut self, bytes: u64, now: Instant) {
        self.bytes = self.bytes.saturating_add(bytes);
        self.advance(now);
    }
    pub fn exclude(&mut self, duration: Duration) {
        self.excluded = self.excluded.saturating_add(duration);
    }
    fn advance(&mut self, now: Instant) {
        let effective = now
            .saturating_duration_since(self.started)
            .saturating_sub(self.excluded);
        let elapsed = effective.saturating_sub(self.boundary);
        if elapsed < WINDOW {
            return;
        }
        let bps = self.bytes as f64 / elapsed.as_secs_f64();
        self.peak_bps = self.peak_bps.max(bps);
        if self.boundary >= self.warmup {
            if bps <= 128.0 * 1024.0 || bps <= self.peak_bps * 0.25 {
                self.consecutive = self.consecutive.saturating_add(1);
            } else {
                self.consecutive = 0;
            }
            self.evidence =
                self.previous
                    .filter(|_| self.consecutive >= 2)
                    .map(|(bytes, duration)| {
                        self.bytes.saturating_add(bytes) as f64 / (elapsed + duration).as_secs_f64()
                    });
        }
        self.previous = Some((self.bytes, elapsed));
        self.bytes = 0;
        self.boundary = effective;
    }
    pub fn slow(&mut self, now: Instant) -> Option<SlowEvidence> {
        self.advance(now);
        self.evidence.map(|current_bps| SlowEvidence {
            current_bps,
            remaining: 0,
        })
    }
}
/// Outcome of one switch decision. The trigger layer records the last decision as the
/// local-diagnostics reason; only `Switch` actually changes routes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SwitchDecision {
    Switch,
    RateTooClose,
    NetSavingTooSmall,
    BelowByteGateShortEta,
    EtaNotReached,
    InvalidEvidence,
}
impl SwitchDecision {
    pub(super) fn is_switch(self) -> bool {
        matches!(self, Self::Switch)
    }
}

pub(super) fn should_switch(
    evidence: &SlowEvidence,
    bytes: u64,
    elapsed: Duration,
    reprobe: Duration,
    eta: Option<Duration>,
) -> SwitchDecision {
    // The byte gate keeps the >32MiB rule, but an active eta gate also admits a
    // smaller remainder when the current slow rate still needs at least that long.
    let eta_reached = eta.is_some_and(|eta| {
        evidence.current_bps <= 0.0
            || evidence.remaining as f64 / evidence.current_bps >= eta.as_secs_f64()
    });
    if evidence.remaining < 32 * 1024 * 1024 && !eta_reached {
        return if eta.is_some() {
            SwitchDecision::EtaNotReached
        } else {
            SwitchDecision::BelowByteGateShortEta
        };
    }
    if bytes == 0
        || elapsed.is_zero()
        || !evidence.current_bps.is_finite()
        || evidence.current_bps < 0.0
    {
        return SwitchDecision::InvalidEvidence;
    }
    let measured = bytes as f64 / elapsed.as_secs_f64();
    let current = evidence.current_bps.max(1.0);
    if measured < current * 1.5 {
        return SwitchDecision::RateTooClose;
    }
    let saving = evidence.remaining as f64 / current
        - evidence.remaining as f64 / measured
        - reprobe.as_secs_f64()
        - 2.0;
    if saving >= 5.0 && saving >= 2.0 * reprobe.as_secs_f64() {
        SwitchDecision::Switch
    } else {
        SwitchDecision::NetSavingTooSmall
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn slow_requires_warmup_and_two_complete_windows() {
        let t = Instant::now();
        let mut window = SpeedWindow::new(t);
        for second in 1..=20 {
            window.observe(64 * 1024, t + Duration::from_secs(second));
            let slow = window.slow(t + Duration::from_secs(second));
            assert_eq!(slow.is_some(), second == 20, "second {second}");
        }
        let mut window = SpeedWindow::new(t);
        window.exclude(Duration::from_secs(2));
        for second in 3..=22 {
            window.observe(64 * 1024, t + Duration::from_secs(second));
            assert_eq!(
                window.slow(t + Duration::from_secs(second)).is_some(),
                second == 22
            );
        }
        let mut window = SpeedWindow::new(t);
        for second in 1..=20 {
            // More than the absolute cutoff, but <=25% of a healthy session window.
            window.observe(
                if second <= 10 {
                    1024 * 1024
                } else {
                    200 * 1024
                },
                t + Duration::from_secs(second),
            );
            assert_eq!(
                window.slow(t + Duration::from_secs(second)).is_some(),
                second == 20
            );
        }
        let mut window = SpeedWindow::new(t);
        for second in 1..=25 {
            let bytes = if (11..=15).contains(&second) {
                32 * 1024
            } else {
                512 * 1024
            };
            window.observe(bytes, t + Duration::from_secs(second));
            assert!(window.slow(t + Duration::from_secs(second)).is_none());
        }
    }
    #[test]
    fn tight_warmup_needs_one_baseline_window() {
        let t = Instant::now();
        let mut window = SpeedWindow::with_warmup(t, Duration::from_secs(5));
        for second in 1..=15 {
            window.observe(64 * 1024, t + Duration::from_secs(second));
            let slow = window.slow(t + Duration::from_secs(second));
            match second {
                10 | 14 => {
                    assert!(slow.is_none(), "second {second}");
                }
                15 => {
                    let evidence = slow.expect("second 15");
                    assert!((evidence.current_bps - 64.0 * 1024.0).abs() < 1.0);
                }
                _ => {}
            }
        }
    }

    #[test]
    fn evidence_averages_both_slow_windows_and_zero_rate_keeps_saving_gate() {
        let t = Instant::now();
        let mut window = SpeedWindow::new(t);
        for second in 1..=20 {
            window.observe(
                if second <= 15 { 64 * 1024 } else { 128 * 1024 },
                t + Duration::from_secs(second),
            );
        }
        assert_eq!(
            window
                .slow(t + Duration::from_secs(20))
                .unwrap()
                .current_bps,
            96.0 * 1024.0
        );
        assert!(
            !should_switch(
                &SlowEvidence {
                    current_bps: 0.0,
                    remaining: 32 * 1024 * 1024
                },
                1,
                Duration::from_secs(2),
                Duration::from_secs(3),
                None
            )
            .is_switch()
        );
    }

    #[test]
    fn switch_requires_rate_and_net_saving() {
        let slow = SlowEvidence {
            current_bps: 64.0 * 1024.0,
            remaining: 32 * 1024 * 1024,
        };
        assert!(
            !should_switch(
                &slow,
                64 * 1024,
                Duration::from_secs_f64(1.0 / 1.4),
                Duration::from_secs(3),
                None
            )
            .is_switch()
        );
        assert!(
            should_switch(
                &slow,
                96 * 1024,
                Duration::from_secs(1),
                Duration::from_secs(3),
                None
            )
            .is_switch()
        );
        assert!(
            !should_switch(
                &SlowEvidence {
                    remaining: 1024,
                    ..slow
                },
                64 * 1024,
                Duration::from_millis(1),
                Duration::ZERO,
                None
            )
            .is_switch()
        );
        assert!(!should_switch(&slow, 0, Duration::ZERO, Duration::ZERO, None).is_switch());
        assert!(
            should_switch(
                &SlowEvidence {
                    current_bps: 0.0,
                    ..slow
                },
                64 * 1024,
                Duration::from_secs(1),
                Duration::from_secs(3),
                None
            )
            .is_switch()
        );
        assert!(
            !should_switch(
                &SlowEvidence {
                    current_bps: f64::NAN,
                    ..slow
                },
                64 * 1024,
                Duration::from_secs(1),
                Duration::ZERO,
                None
            )
            .is_switch()
        );
    }

    #[test]
    fn eta_gate_rejects_below_byte_threshold_when_eta_is_short() {
        // (a) 20MiB at ~600KiB/s leaves only ~34s, under a 60s eta gate: both reject.
        let evidence = SlowEvidence {
            current_bps: 600.0 * 1024.0,
            remaining: 20 * 1024 * 1024,
        };
        assert!(
            !should_switch(
                &evidence,
                10 * 1024 * 1024,
                Duration::from_secs(1),
                Duration::from_secs(3),
                None
            )
            .is_switch()
        );
        assert!(
            !should_switch(
                &evidence,
                10 * 1024 * 1024,
                Duration::from_secs(1),
                Duration::from_secs(3),
                Some(Duration::from_secs(60))
            )
            .is_switch()
        );
    }

    #[test]
    fn eta_gate_admits_long_eta_below_byte_threshold() {
        // (b) 20MiB at 64KiB/s leaves ~320s, over a 60s eta gate: only eta admits.
        let evidence = SlowEvidence {
            current_bps: 64.0 * 1024.0,
            remaining: 20 * 1024 * 1024,
        };
        assert!(
            !should_switch(
                &evidence,
                96 * 1024,
                Duration::from_secs(1),
                Duration::from_secs(3),
                None
            )
            .is_switch()
        );
        assert!(
            should_switch(
                &evidence,
                96 * 1024,
                Duration::from_secs(1),
                Duration::from_secs(3),
                Some(Duration::from_secs(60))
            )
            .is_switch()
        );
    }

    #[test]
    fn eta_gate_admits_byte_threshold_regardless_of_eta() {
        // (c) 40MiB already clears the 32MiB byte gate; eta cannot block it.
        let evidence = SlowEvidence {
            current_bps: 1024.0 * 1024.0,
            remaining: 40 * 1024 * 1024,
        };
        assert!(
            should_switch(
                &evidence,
                10 * 1024 * 1024,
                Duration::from_secs(1),
                Duration::from_secs(3),
                Some(Duration::from_secs(60))
            )
            .is_switch()
        );
    }

    #[test]
    fn eta_gate_treats_zero_rate_as_infinite_eta() {
        // (d) A zero current rate has no finite ETA, so any eta gate is met.
        let evidence = SlowEvidence {
            current_bps: 0.0,
            remaining: 20 * 1024 * 1024,
        };
        assert!(
            !should_switch(
                &evidence,
                1024 * 1024,
                Duration::from_secs(1),
                Duration::from_secs(3),
                None
            )
            .is_switch()
        );
        assert!(
            should_switch(
                &evidence,
                1024 * 1024,
                Duration::from_secs(1),
                Duration::from_secs(3),
                Some(Duration::from_secs(60))
            )
            .is_switch()
        );
    }

    #[test]
    fn switch_decision_reports_the_first_failed_rule() {
        let basis = SlowEvidence {
            current_bps: 64.0 * 1024.0,
            remaining: 32 * 1024 * 1024,
        };
        assert_eq!(
            should_switch(
                &basis,
                96 * 1024,
                Duration::from_secs(1),
                Duration::from_secs(3),
                None
            ),
            SwitchDecision::Switch
        );
        assert!(
            should_switch(
                &basis,
                96 * 1024,
                Duration::from_secs(1),
                Duration::from_secs(3),
                None
            )
            .is_switch()
        );

        // Candidate rate is below 1.5x the current slow rate.
        assert_eq!(
            should_switch(
                &basis,
                64 * 1024,
                Duration::from_secs_f64(1.0 / 1.4),
                Duration::from_secs(3),
                None
            ),
            SwitchDecision::RateTooClose
        );

        // At or above 1.5x, but the remaining-time saving is too small.
        let fast = SlowEvidence {
            current_bps: 10.0 * 1024.0 * 1024.0,
            remaining: 32 * 1024 * 1024,
        };
        assert_eq!(
            should_switch(
                &fast,
                15 * 1024 * 1024,
                Duration::from_secs(1),
                Duration::ZERO,
                None
            ),
            SwitchDecision::NetSavingTooSmall
        );

        // The byte gate is evaluated before invalid evidence is considered.
        assert_eq!(
            should_switch(
                &SlowEvidence {
                    remaining: 20 * 1024 * 1024,
                    ..basis
                },
                0,
                Duration::from_secs(1),
                Duration::from_secs(3),
                None
            ),
            SwitchDecision::BelowByteGateShortEta
        );

        // An active eta gate that the current rate does not reach.
        assert_eq!(
            should_switch(
                &SlowEvidence {
                    current_bps: 600.0 * 1024.0,
                    remaining: 20 * 1024 * 1024,
                },
                10 * 1024 * 1024,
                Duration::from_secs(1),
                Duration::from_secs(3),
                Some(Duration::from_secs(60))
            ),
            SwitchDecision::EtaNotReached
        );

        assert_eq!(
            should_switch(
                &basis,
                0,
                Duration::from_secs(1),
                Duration::from_secs(3),
                None
            ),
            SwitchDecision::InvalidEvidence
        );
        assert_eq!(
            should_switch(
                &basis,
                96 * 1024,
                Duration::ZERO,
                Duration::from_secs(3),
                None
            ),
            SwitchDecision::InvalidEvidence
        );
    }
}
