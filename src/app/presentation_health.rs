//! Bounded, pure trial-presentation readiness state machine.
//!
//! This module implements the readiness criterion from
//! `.superpowers/sdd/2026-12-24-app-self-update/task-4-product-handoff-design.md`
//! §5.2 without
//! performing any clock, OS, ETW, or graphics calls. Callers pass monotonic
//! [`Duration`] timestamps and window visibility observations.
//!
//! # Readiness criterion
//!
//! After [`PresentationHealth::content_ready`] records the first complete UI
//! display, a contiguous run must satisfy all of the following:
//!
//! - at least 1000 ms elapsed since the run's first qualified pending frame;
//! - at least 10 completed good frames;
//! - every frame in the run started while the window was visible and not
//!   minimized;
//! - no surface status (not even `Suboptimal`), device loss, or uncaptured
//!   error occurred during the run.
//!
//! A frame starts at [`PresentationHealth::observe_frame`] and is completed
//! only when the *next* `observe_frame` arrives. Any non-`Success` surface
//! status or a hidden/minimized frame observation clears the pending run and
//! invalidates a frame that is still in flight. [`PresentationHealth::poll`]
//! and [`PresentationHealth::observe_frame`] enforce the caller-supplied
//! deadline (`content_ready + max_wait`). Once `Ready`, the state stays
//! `Ready` except that device loss and uncaptured errors still fail closed.
//! The first failure is never downgraded to another failure.
//!
//! # Residual risk
//!
//! Passing this state machine only proves that the real window path ran
//! continuously without a surface, device, or uncaptured error while the
//! window was visible. It does **not** prove that pixels reached the screen
//! via DWM, that the frame is not black, that the monitor is on, or that the
//! user saw or understood any text. A surface that keeps reporting success
//! while presenting black pixels will still become `Ready`.
//!
//! The state machine does not run a timer of its own: callers must invoke
//! [`PresentationHealth::poll`] or [`PresentationHealth::observe_frame`] at
//! or after the deadline to observe [`HealthFailure::Deadline`].

use std::time::Duration;

/// Minimum contiguous run duration required before becoming `Ready`.
const MIN_RUN_DURATION: Duration = Duration::from_secs(1);

/// Minimum number of completed good frames required before becoming `Ready`.
const MIN_COMPLETED_FRAMES: u32 = 10;

/// Non-`Success` surface statuses reported by the wgpu root surface path.
///
/// Every variant, including `Suboptimal`, invalidates the strict readiness
/// run even when eframe would still acquire that frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SurfaceStatus {
    Suboptimal,
    Timeout,
    Occluded,
    Outdated,
    Lost,
    Validation,
}

/// Terminal failure reasons for trial presentation readiness.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HealthFailure {
    /// The caller's `content_ready + max_wait` deadline was reached.
    Deadline,
    /// The wgpu device reported device loss.
    DeviceLost,
    /// wgpu reported an uncaptured error.
    UncapturedError,
}

/// Observable readiness state returned by [`PresentationHealth`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HealthState {
    /// Content has not been reported ready yet; frame observations are ignored.
    Waiting,
    /// Content is ready and the state machine is tracking a contiguous run.
    Observing {
        /// Number of completed good frames in the current run.
        completed_frames: u32,
        /// Time elapsed since the current run's first qualified frame, or zero
        /// when no qualified frame is currently pending.
        run_elapsed: Duration,
        /// Absolute monotonic deadline (`content_ready + max_wait`).
        deadline: Duration,
    },
    /// The readiness criterion has been satisfied. Idempotent until a device
    /// loss or uncaptured error occurs.
    Ready,
    /// Terminal failure. The first recorded failure is never downgraded.
    Failed(HealthFailure),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Run {
    started_at: Duration,
    completed_frames: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Observation {
    deadline: Duration,
    run: Option<Run>,
}

/// Pure readiness state machine for the read-only trial window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PresentationHealth {
    max_wait: Duration,
    observation: Option<Observation>,
    ready: bool,
    failure: Option<HealthFailure>,
}

impl PresentationHealth {
    /// Creates a state machine that fails with [`HealthFailure::Deadline`] at
    /// `content_ready + max_wait`.
    pub fn new(max_wait: Duration) -> Self {
        Self {
            max_wait,
            observation: None,
            ready: false,
            failure: None,
        }
    }

    /// Records the first complete UI display of the trial notice/configuration.
    ///
    /// Only the first call while no failure is recorded takes effect. Calls
    /// before this method has been called are ignored for readiness.
    pub fn content_ready(&mut self, now: Duration) {
        if self.failure.is_some() || self.observation.is_some() {
            return;
        }
        self.observation = Some(Observation {
            deadline: now.saturating_add(self.max_wait),
            run: None,
        });
    }

    /// Reports a non-`Success` root surface status observed since the last
    /// frame. Every status clears the contiguous run and invalidates any
    /// pending frame in flight.
    ///
    /// Returns the resulting state after enforcing the deadline.
    pub fn observe_surface_status(&mut self, now: Duration, _status: SurfaceStatus) -> HealthState {
        if self.failure.is_some() || self.ready || self.observation.is_none() {
            return self.state(now);
        }
        self.expire_if_needed(now);
        if self.failure.is_some() {
            return self.state(now);
        }
        self.reset_observation();
        self.state(now)
    }

    /// Reports a real window frame at `now`.
    ///
    /// A frame is completed only when the next `observe_frame` call arrives.
    /// A frame starts a qualified run or extends the current one only when
    /// `window_visible && !minimized`; otherwise the pending run is cleared
    /// without counting any frame in flight.
    pub fn observe_frame(
        &mut self,
        now: Duration,
        window_visible: bool,
        minimized: bool,
    ) -> HealthState {
        if self.failure.is_some() || self.ready {
            return self.state(now);
        }
        if self.observation.is_none() {
            return HealthState::Waiting;
        }
        self.expire_if_needed(now);
        if self.failure.is_some() {
            return self.state(now);
        }
        if !window_visible || minimized {
            self.reset_observation();
            return self.state(now);
        }

        let mut became_ready = false;
        if let Some(observation) = self.observation.as_mut() {
            match observation.run {
                Some(run) => {
                    let completed_frames = run.completed_frames.saturating_add(1);
                    observation.run = Some(Run {
                        started_at: run.started_at,
                        completed_frames,
                    });
                    if completed_frames >= MIN_COMPLETED_FRAMES
                        && now.saturating_sub(run.started_at) >= MIN_RUN_DURATION
                    {
                        became_ready = true;
                    }
                }
                None => {
                    observation.run = Some(Run {
                        started_at: now,
                        completed_frames: 0,
                    });
                }
            }
        }
        if became_ready {
            self.ready = true;
            return HealthState::Ready;
        }
        self.state(now)
    }

    /// Reports wgpu device loss. Terminal even after `Ready`.
    pub fn device_lost(&mut self, now: Duration) -> HealthState {
        self.fail_terminal(HealthFailure::DeviceLost, now)
    }

    /// Reports a wgpu uncaptured error. Terminal even after `Ready`.
    pub fn uncaptured_error(&mut self, now: Duration) -> HealthState {
        self.fail_terminal(HealthFailure::UncapturedError, now)
    }

    /// Returns the current state after enforcing the deadline.
    pub fn poll(&mut self, now: Duration) -> HealthState {
        self.expire_if_needed(now);
        self.state(now)
    }

    fn fail_terminal(&mut self, reason: HealthFailure, now: Duration) -> HealthState {
        if self.failure.is_none() {
            self.failure = Some(reason);
            self.ready = false;
            self.reset_observation();
        }
        self.state(now)
    }

    fn expire_if_needed(&mut self, now: Duration) {
        if self.failure.is_some() || self.ready {
            return;
        }
        let expired = self
            .observation
            .as_ref()
            .is_some_and(|observation| now >= observation.deadline);
        if expired {
            self.failure = Some(HealthFailure::Deadline);
            self.reset_observation();
        }
    }

    fn reset_observation(&mut self) {
        if let Some(observation) = self.observation.as_mut() {
            observation.run = None;
        }
    }

    fn state(&self, now: Duration) -> HealthState {
        if let Some(reason) = self.failure {
            return HealthState::Failed(reason);
        }
        if self.ready {
            return HealthState::Ready;
        }
        let Some(observation) = self.observation.as_ref() else {
            return HealthState::Waiting;
        };
        let run_elapsed = observation
            .run
            .map(|run| now.saturating_sub(run.started_at))
            .unwrap_or(Duration::ZERO);
        HealthState::Observing {
            completed_frames: observation.run.map(|run| run.completed_frames).unwrap_or(0),
            run_elapsed,
            deadline: observation.deadline,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAX_WAIT_MS: u64 = 55_000;

    fn ms(value: u64) -> Duration {
        Duration::from_millis(value)
    }

    fn ready_health() -> PresentationHealth {
        let mut health = PresentationHealth::new(ms(MAX_WAIT_MS));
        health.content_ready(ms(0));
        health
    }

    fn observing(completed_frames: u32, run_elapsed_ms: u64, deadline_ms: u64) -> HealthState {
        HealthState::Observing {
            completed_frames,
            run_elapsed: ms(run_elapsed_ms),
            deadline: ms(deadline_ms),
        }
    }

    fn visible(health: &mut PresentationHealth, t_ms: u64) -> HealthState {
        health.observe_frame(ms(t_ms), true, false)
    }

    fn drive_ready(health: &mut PresentationHealth, start_ms: u64, step_ms: u64) {
        for index in 0..11u64 {
            let state = health.observe_frame(ms(start_ms + index * step_ms), true, false);
            if index == 10 {
                assert_eq!(state, HealthState::Ready);
            } else {
                assert!(matches!(state, HealthState::Observing { .. }));
            }
        }
    }

    #[test]
    fn not_ready_before_content_ready() {
        let mut health = PresentationHealth::new(ms(MAX_WAIT_MS));
        for index in 0..20u64 {
            let state = health.observe_frame(ms(index * 100), true, false);
            assert_eq!(state, HealthState::Waiting);
        }
        assert_eq!(health.poll(ms(5_000)), HealthState::Waiting);

        health.content_ready(ms(5_000));
        assert_eq!(health.poll(ms(5_000)), observing(0, 0, 5_000 + MAX_WAIT_MS));
        // Frames before content_ready must not seed a run or frame count.
        let state = visible(&mut health, 5_100);
        assert_eq!(state, observing(0, 0, 5_000 + MAX_WAIT_MS));
        for index in 2..12u64 {
            let state = visible(&mut health, 5_000 + index * 100);
            if index == 11 {
                assert_eq!(state, HealthState::Ready);
            } else {
                assert!(matches!(state, HealthState::Observing { .. }));
            }
        }
    }

    #[test]
    fn fewer_than_ten_completed_frames_never_ready() {
        let mut health = ready_health();
        // 10 calls = 9 completed frames, spanning 900 ms (< 1 s).
        for index in 0..10u64 {
            let state = visible(&mut health, index * 100);
            if index == 0 {
                assert_eq!(state, observing(0, 0, MAX_WAIT_MS));
            } else {
                assert_eq!(state, observing(index as u32, index * 100, MAX_WAIT_MS));
            }
        }
        assert_eq!(health.poll(ms(900)), observing(9, 900, MAX_WAIT_MS));
        // The 11th call completes the 10th frame and reaches 1 s.
        assert_eq!(visible(&mut health, 1_000), HealthState::Ready);
    }

    #[test]
    fn nine_completed_frames_over_one_second_not_ready() {
        let mut health = ready_health();
        // 10 calls = 9 completed frames, spanning 1800 ms.
        for index in 0..10u64 {
            let state = visible(&mut health, index * 200);
            assert!(matches!(state, HealthState::Observing { .. }));
        }
        assert_eq!(health.poll(ms(1_800)), observing(9, 1_800, MAX_WAIT_MS));
        assert_eq!(visible(&mut health, 2_000), HealthState::Ready);
    }

    #[test]
    fn ten_completed_frames_before_one_second_not_ready() {
        let mut health = ready_health();
        // 11 calls = 10 completed frames, but only 500 ms elapsed.
        for index in 0..11u64 {
            let state = visible(&mut health, index * 50);
            if index == 10 {
                assert_eq!(state, observing(10, 500, MAX_WAIT_MS));
            } else {
                assert!(matches!(state, HealthState::Observing { .. }));
            }
        }
        assert_eq!(health.poll(ms(500)), observing(10, 500, MAX_WAIT_MS));
        assert_eq!(visible(&mut health, 999), observing(11, 999, MAX_WAIT_MS));
        assert_eq!(visible(&mut health, 1_000), HealthState::Ready);
    }

    #[test]
    fn exactly_ten_frames_and_one_second_ready() {
        let mut health = ready_health();
        for index in 0..11u64 {
            let state = visible(&mut health, index * 100);
            if index == 10 {
                assert_eq!(state, HealthState::Ready);
            } else if index == 9 {
                assert_eq!(state, observing(9, 900, MAX_WAIT_MS));
            } else {
                assert_eq!(state, observing(index as u32, index * 100, MAX_WAIT_MS));
            }
        }
        assert_eq!(health.poll(ms(1_000)), HealthState::Ready);
    }

    #[test]
    fn hidden_frame_resets_and_does_not_count_frame_in_flight() {
        let mut health = ready_health();
        // 9 calls = 8 completed frames, with a frame pending since 800 ms.
        for index in 0..9u64 {
            assert!(matches!(
                visible(&mut health, index * 100),
                HealthState::Observing { .. }
            ));
        }
        assert_eq!(health.poll(ms(800)), observing(8, 800, MAX_WAIT_MS));

        // Hidden frame at 900 ms discards the pending frame and resets.
        let state = health.observe_frame(ms(900), false, false);
        assert_eq!(state, observing(0, 0, MAX_WAIT_MS));
        assert_eq!(health.poll(ms(900)), observing(0, 0, MAX_WAIT_MS));

        // The next visible frame starts a fresh pending run.
        assert_eq!(visible(&mut health, 1_000), observing(0, 0, MAX_WAIT_MS));
        // 9 more calls (t = 1100..1900) complete 9 frames, elapsed 900 ms.
        for index in 1..10u64 {
            let state = visible(&mut health, 1_000 + index * 100);
            if index == 9 {
                assert_eq!(state, observing(9, 900, MAX_WAIT_MS));
            } else {
                assert!(matches!(state, HealthState::Observing { .. }));
            }
        }
        assert_eq!(visible(&mut health, 2_000), HealthState::Ready);
    }

    #[test]
    fn minimized_frame_resets_and_starts_no_run() {
        let mut health = ready_health();
        for index in 0..6u64 {
            assert!(matches!(
                visible(&mut health, index * 100),
                HealthState::Observing { .. }
            ));
        }
        assert_eq!(health.poll(ms(500)), observing(5, 500, MAX_WAIT_MS));

        let state = health.observe_frame(ms(600), true, true);
        assert_eq!(state, observing(0, 0, MAX_WAIT_MS));
        assert_eq!(health.poll(ms(600)), observing(0, 0, MAX_WAIT_MS));

        assert_eq!(visible(&mut health, 700), observing(0, 0, MAX_WAIT_MS));
        drive_ready(&mut health, 700, 100);
    }

    #[test]
    fn every_surface_status_resets_the_consecutive_run() {
        let statuses = [
            SurfaceStatus::Suboptimal,
            SurfaceStatus::Timeout,
            SurfaceStatus::Occluded,
            SurfaceStatus::Outdated,
            SurfaceStatus::Lost,
            SurfaceStatus::Validation,
        ];
        for status in statuses {
            let mut health = ready_health();
            for index in 0..7u64 {
                assert!(matches!(
                    visible(&mut health, index * 100),
                    HealthState::Observing { .. }
                ));
            }
            assert_eq!(health.poll(ms(600)), observing(6, 600, MAX_WAIT_MS));

            // Observed while a frame is in flight: resets and drops it.
            let state = health.observe_surface_status(ms(650), status);
            assert_eq!(state, observing(0, 0, MAX_WAIT_MS));
            assert_eq!(health.poll(ms(650)), observing(0, 0, MAX_WAIT_MS));

            // Next visible frame starts a fresh run; prior pending frame is
            // not counted.
            assert_eq!(visible(&mut health, 700), observing(0, 0, MAX_WAIT_MS));
            for index in 1..10u64 {
                let state = visible(&mut health, 700 + index * 100);
                if index == 9 {
                    assert_eq!(state, observing(9, 900, MAX_WAIT_MS));
                } else {
                    assert!(matches!(state, HealthState::Observing { .. }));
                }
            }
            assert_eq!(visible(&mut health, 1_700), HealthState::Ready);
        }
    }

    #[test]
    fn surface_status_before_content_ready_is_ignored() {
        let mut health = PresentationHealth::new(ms(MAX_WAIT_MS));
        assert_eq!(
            health.observe_surface_status(ms(10), SurfaceStatus::Suboptimal),
            HealthState::Waiting
        );
        assert_eq!(health.poll(ms(10)), HealthState::Waiting);
        health.content_ready(ms(20));
        drive_ready(&mut health, 20, 100);
    }

    #[test]
    fn surface_status_between_frames_blocks_frame_completion() {
        let mut health = ready_health();
        assert_eq!(visible(&mut health, 0), observing(0, 0, MAX_WAIT_MS));
        assert_eq!(
            health.observe_surface_status(ms(50), SurfaceStatus::Timeout),
            observing(0, 0, MAX_WAIT_MS)
        );
        // Completes nothing from the invalidated pending frame.
        assert_eq!(visible(&mut health, 100), observing(0, 0, MAX_WAIT_MS));
    }

    #[test]
    fn device_lost_and_uncaptured_error_are_terminal() {
        let cases = [
            (true, HealthFailure::DeviceLost),
            (false, HealthFailure::UncapturedError),
        ];
        for (is_device_lost, expected) in cases {
            let fail = |health: &mut PresentationHealth, t_ms: u64| {
                if is_device_lost {
                    health.device_lost(ms(t_ms))
                } else {
                    health.uncaptured_error(ms(t_ms))
                }
            };

            // Before content_ready.
            let mut health = PresentationHealth::new(ms(MAX_WAIT_MS));
            assert_eq!(fail(&mut health, 10), HealthState::Failed(expected));
            health.content_ready(ms(20));
            assert_eq!(health.poll(ms(20)), HealthState::Failed(expected));
            assert_eq!(
                health.observe_frame(ms(100), true, false),
                HealthState::Failed(expected)
            );
            assert_eq!(health.poll(ms(5_000)), HealthState::Failed(expected));

            // Between a pending frame start and the next frame.
            let mut health = ready_health();
            assert_eq!(visible(&mut health, 0), observing(0, 0, MAX_WAIT_MS));
            assert_eq!(fail(&mut health, 50), HealthState::Failed(expected));
            for index in 1..20u64 {
                assert_eq!(
                    health.observe_frame(ms(index * 100), true, false),
                    HealthState::Failed(expected)
                );
            }
            assert_eq!(health.poll(ms(5_000)), HealthState::Failed(expected));

            // Failure right before the 10th frame would have completed.
            let mut health = ready_health();
            for index in 0..10u64 {
                assert!(matches!(
                    visible(&mut health, index * 100),
                    HealthState::Observing { .. }
                ));
            }
            assert_eq!(fail(&mut health, 950), HealthState::Failed(expected));
            assert_eq!(visible(&mut health, 1_000), HealthState::Failed(expected));

            // After Ready: must fail closed.
            let mut health = ready_health();
            drive_ready(&mut health, 0, 100);
            assert_eq!(health.poll(ms(1_500)), HealthState::Ready);
            assert_eq!(fail(&mut health, 2_000), HealthState::Failed(expected));
            assert_eq!(health.poll(ms(2_000)), HealthState::Failed(expected));
            assert_eq!(visible(&mut health, 2_100), HealthState::Failed(expected));
            assert_eq!(
                health.observe_surface_status(ms(2_200), SurfaceStatus::Suboptimal),
                HealthState::Failed(expected)
            );
        }
    }

    #[test]
    fn first_failure_is_never_downgraded() {
        let mut health = ready_health();
        assert_eq!(
            health.device_lost(ms(10)),
            HealthState::Failed(HealthFailure::DeviceLost)
        );
        assert_eq!(
            health.uncaptured_error(ms(20)),
            HealthState::Failed(HealthFailure::DeviceLost)
        );
        assert_eq!(
            health.poll(ms(30)),
            HealthState::Failed(HealthFailure::DeviceLost)
        );

        let mut health = ready_health();
        assert_eq!(
            health.uncaptured_error(ms(10)),
            HealthState::Failed(HealthFailure::UncapturedError)
        );
        assert_eq!(
            health.device_lost(ms(20)),
            HealthState::Failed(HealthFailure::UncapturedError)
        );

        let mut health = PresentationHealth::new(ms(1_000));
        health.content_ready(ms(0));
        assert_eq!(
            health.poll(ms(1_000)),
            HealthState::Failed(HealthFailure::Deadline)
        );
        assert_eq!(
            health.device_lost(ms(1_001)),
            HealthState::Failed(HealthFailure::Deadline)
        );
        assert_eq!(
            health.uncaptured_error(ms(1_002)),
            HealthState::Failed(HealthFailure::Deadline)
        );
    }

    #[test]
    fn deadline_is_anchored_to_first_content_ready() {
        let mut health = PresentationHealth::new(ms(MAX_WAIT_MS));
        // Time passing before content_ready does not expire anything.
        assert_eq!(health.poll(ms(100_000)), HealthState::Waiting);
        health.content_ready(ms(10_000));
        // A repeated content_ready must not extend the deadline.
        health.content_ready(ms(20_000));
        assert_eq!(
            health.poll(ms(64_999)),
            observing(0, 0, 10_000 + MAX_WAIT_MS)
        );
        assert_eq!(
            health.poll(ms(65_000)),
            HealthState::Failed(HealthFailure::Deadline)
        );
    }

    #[test]
    fn deadline_fails_on_poll_and_observe_frame() {
        let mut health = ready_health();
        // 6 s spacing: 10th call at 54 s has only 9 completed frames.
        for index in 0..10u64 {
            let state = visible(&mut health, index * 6_000);
            assert!(matches!(state, HealthState::Observing { .. }));
        }
        assert_eq!(health.poll(ms(54_000)), observing(9, 54_000, MAX_WAIT_MS));
        assert_eq!(
            visible(&mut health, 60_000),
            HealthState::Failed(HealthFailure::Deadline)
        );
        assert_eq!(
            health.poll(ms(60_000)),
            HealthState::Failed(HealthFailure::Deadline)
        );

        // Deadline at the exact boundary is terminal.
        let mut health = ready_health();
        assert_eq!(
            visible(&mut health, MAX_WAIT_MS),
            HealthState::Failed(HealthFailure::Deadline)
        );

        // Zero max_wait fails at content_ready time.
        let mut health = PresentationHealth::new(Duration::ZERO);
        health.content_ready(ms(5));
        assert_eq!(
            health.poll(ms(5)),
            HealthState::Failed(HealthFailure::Deadline)
        );
    }

    #[test]
    fn late_frame_after_deadline_cannot_revive() {
        let mut health = ready_health();
        // 9 completed frames by 900 ms, then a would-be qualifying 10th frame
        // arrives only at the deadline.
        for index in 0..10u64 {
            assert!(matches!(
                visible(&mut health, index * 100),
                HealthState::Observing { .. }
            ));
        }
        assert_eq!(
            visible(&mut health, MAX_WAIT_MS),
            HealthState::Failed(HealthFailure::Deadline)
        );
        for index in 0..20u64 {
            assert_eq!(
                visible(&mut health, MAX_WAIT_MS + index * 100),
                HealthState::Failed(HealthFailure::Deadline)
            );
        }
        assert_eq!(
            health.poll(ms(70_000)),
            HealthState::Failed(HealthFailure::Deadline)
        );
    }

    #[test]
    fn ready_and_poll_are_idempotent() {
        let mut health = ready_health();
        drive_ready(&mut health, 0, 100);
        assert_eq!(health.poll(ms(1_000)), HealthState::Ready);
        assert_eq!(health.poll(ms(1_000)), HealthState::Ready);
        assert_eq!(health.poll(ms(100_000)), HealthState::Ready);
        assert_eq!(visible(&mut health, 1_100), HealthState::Ready);
        assert_eq!(
            health.observe_frame(ms(1_200), false, true),
            HealthState::Ready
        );
        assert_eq!(
            health.observe_surface_status(ms(1_300), SurfaceStatus::Lost),
            HealthState::Ready
        );
        health.content_ready(ms(2_000));
        assert_eq!(health.poll(ms(100_000)), HealthState::Ready);
    }
}
