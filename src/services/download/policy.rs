//! Per-call candidate budget; transport observations never alter artifact identity.
use crate::services::ServiceError;
use reqwest::Url;
use std::{
    collections::HashSet,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum DownloadPolicy {
    Legacy,
    // Constructed only by private acceptance tests until independently admitted.
    #[allow(dead_code)]
    MeasuredSequential,
    #[cfg(test)]
    MeasuredSequentialOldStartup,
    // Test-only single-variable ablation: identical to MeasuredSequential except the
    // low-speed baseline warm-up is one 5s window instead of two.
    #[cfg(test)]
    MeasuredSequentialTightWindow,
    // Test-only single-variable ablation: identical to MeasuredSequential except a switch
    // is also admitted below 32MiB when the current slow rate needs at least 60s more.
    #[cfg(test)]
    MeasuredSequentialEtaGate,
    // Production default: the tight one-window (15s) baseline warm-up together with the
    // 60s eta switch gate.
    #[default]
    MeasuredSequentialTightEtaGate,
    MeasuredPairs,
}

/// Canonical diagnostics name for the production combination policy.
pub(super) const COMBINATION_POLICY_NAME: &str = "measured_sequential_tight_eta";

/// Byte floor for entering the measured path. The experimental combination uses a 16 MiB
/// floor so a 20 MiB remainder still runs; every other policy keeps the 32 MiB rule.
pub(super) fn should_use_measured(policy: DownloadPolicy, remaining: Option<u64>) -> bool {
    let Some(remaining) = remaining else {
        return false;
    };
    match policy {
        DownloadPolicy::Legacy => false,
        DownloadPolicy::MeasuredSequentialTightEtaGate => remaining >= 16 * 1024 * 1024,
        _ => remaining >= 32 * 1024 * 1024,
    }
}

impl DownloadPolicy {
    /// Whether cold startup uses the Legacy one-byte ordering probes.
    pub(super) fn legacy_startup(self) -> bool {
        match self {
            Self::MeasuredSequential | Self::MeasuredSequentialTightEtaGate => true,
            #[cfg(test)]
            Self::MeasuredSequentialTightWindow | Self::MeasuredSequentialEtaGate => true,
            _ => false,
        }
    }

    /// Warm-up before the first judgement window counts toward evidence.
    pub(super) fn warmup(self) -> Duration {
        match self {
            Self::MeasuredSequentialTightEtaGate => Duration::from_secs(5),
            #[cfg(test)]
            Self::MeasuredSequentialTightWindow => Duration::from_secs(5),
            _ => Duration::from_secs(10),
        }
    }

    /// Optional eta switch gate admitted below the 32 MiB byte gate.
    pub(super) fn eta_gate(self) -> Option<Duration> {
        match self {
            Self::MeasuredSequentialTightEtaGate => Some(Duration::from_secs(60)),
            #[cfg(test)]
            Self::MeasuredSequentialEtaGate => Some(Duration::from_secs(60)),
            _ => None,
        }
    }

    /// Canonical literal written to local diagnostics; never the raw environment value.
    pub(super) fn canonical_name(self) -> &'static str {
        match self {
            Self::Legacy => "legacy",
            Self::MeasuredSequential => "measured_sequential",
            #[cfg(test)]
            Self::MeasuredSequentialOldStartup => "measured_sequential_old_startup",
            #[cfg(test)]
            Self::MeasuredSequentialTightWindow => "measured_sequential_tight_window",
            #[cfg(test)]
            Self::MeasuredSequentialEtaGate => "measured_sequential_eta_gate",
            Self::MeasuredSequentialTightEtaGate => COMBINATION_POLICY_NAME,
            Self::MeasuredPairs => "measured_pairs",
        }
    }
}
#[derive(Default)]
struct CandidateState {
    failures: u8,
    retired: bool,
    downgraded: bool,
    full_retry: bool,
    aliases: HashSet<String>,
}
pub(super) struct CandidateLedger {
    pub urls: Vec<Url>,
    states: Vec<CandidateState>,
    cooldowns: std::collections::HashMap<String, Instant>,
}
impl CandidateLedger {
    pub fn new(urls: Vec<Url>, _direct_hosts: &HashSet<String>) -> Self {
        let states = urls
            .iter()
            .map(|url| CandidateState {
                aliases: HashSet::from([url.origin().ascii_serialization()]),
                ..CandidateState::default()
            })
            .collect();
        Self {
            urls,
            states,
            cooldowns: Default::default(),
        }
    }
    pub fn failed(&mut self, index: usize, now: Instant, error: &ServiceError) {
        if matches!(error, ServiceError::Cancelled) {
            return;
        }
        let state = &mut self.states[index];
        state.failures = state.failures.saturating_add(1);
        if !matches!(
            error,
            ServiceError::Network(_)
                | ServiceError::Transport { .. }
                | ServiceError::Status {
                    status: 429 | 500..=599,
                    ..
                }
        ) {
            state.retired = true;
        }
        let delay = super::backoff_delay(u32::from(state.failures));
        self.cool_origin(index, now, delay);
    }
    pub fn cool_origin(&mut self, index: usize, now: Instant, duration: Duration) {
        let deadline = now
            .checked_add(duration)
            .or_else(|| now.checked_add(Duration::from_secs(365 * 86400)));
        if let Some(deadline) = deadline {
            let aliases = self.known_aliases(index);
            let deadline = aliases
                .iter()
                .filter_map(|alias| self.cooldowns.get(alias))
                .copied()
                .fold(deadline, Instant::max);
            for origin in aliases {
                self.cooldowns.insert(origin, deadline);
            }
        }
    }
    fn known_aliases(&self, index: usize) -> HashSet<String> {
        let mut aliases = self.states[index].aliases.clone();
        loop {
            let previous = aliases.len();
            for state in &self.states {
                if !state.aliases.is_disjoint(&aliases) {
                    aliases.extend(state.aliases.iter().cloned());
                }
            }
            if aliases.len() == previous {
                return aliases;
            }
        }
    }
    pub fn bind_response_origin(&mut self, index: usize, origin: String) {
        self.states[index].aliases.insert(origin);
        // A newly observed alias can connect two previously separate cooldown groups.
        let aliases = self.known_aliases(index);
        let until = aliases
            .iter()
            .filter_map(|origin| self.cooldowns.get(origin))
            .copied()
            .max();
        if let Some(until) = until {
            for alias in aliases {
                self.cooldowns.insert(alias, until);
            }
        }
    }
    pub fn retry_wait(&self, index: usize, now: Instant) -> Option<Duration> {
        let state = &self.states[index];
        if state.retired || state.failures >= 3 {
            return None;
        }
        Some(
            state
                .aliases
                .iter()
                .filter_map(|origin| self.cooldowns.get(origin))
                .map(|until| until.saturating_duration_since(now))
                .max()
                .unwrap_or_default(),
        )
    }
    pub fn can_attempt(&self, index: usize, now: Instant) -> bool {
        let state = &self.states[index];
        !state.retired
            && state.failures < 3
            && state
                .aliases
                .iter()
                .all(|origin| self.cooldowns.get(origin).is_none_or(|until| now >= *until))
    }
    pub fn mark_downgraded(&mut self, index: usize) -> bool {
        let state = &mut self.states[index];
        if state.downgraded {
            return false;
        }
        state.downgraded = true;
        true
    }
    pub fn mark_full_retry(&mut self, index: usize) -> bool {
        let state = &mut self.states[index];
        if state.full_retry || state.retired || state.failures >= 3 {
            return false;
        }
        state.full_retry = true;
        true
    }
    pub fn retire(&mut self, index: usize) {
        self.states[index].retired = true;
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn combination_is_the_only_production_default() {
        assert_eq!(
            DownloadPolicy::default(),
            DownloadPolicy::MeasuredSequentialTightEtaGate
        );
        assert_eq!(
            DownloadPolicy::MeasuredSequentialTightEtaGate.canonical_name(),
            "measured_sequential_tight_eta"
        );
    }

    #[test]
    fn measured_entry_floors_are_sixteen_for_combination_and_thirty_two_otherwise() {
        const MIB: u64 = 1024 * 1024;
        let combo = DownloadPolicy::MeasuredSequentialTightEtaGate;
        assert!(!should_use_measured(
            DownloadPolicy::Legacy,
            Some(100 * MIB)
        ));
        assert!(!should_use_measured(combo, None));
        assert!(!should_use_measured(combo, Some(16 * MIB - 1)));
        assert!(should_use_measured(combo, Some(16 * MIB)));
        assert!(should_use_measured(combo, Some(20 * MIB)));
        assert!(!should_use_measured(
            DownloadPolicy::MeasuredSequential,
            Some(20 * MIB)
        ));
        assert!(should_use_measured(
            DownloadPolicy::MeasuredSequential,
            Some(32 * MIB)
        ));
        assert!(!should_use_measured(
            DownloadPolicy::MeasuredPairs,
            Some(20 * MIB)
        ));
        assert!(should_use_measured(
            DownloadPolicy::MeasuredPairs,
            Some(32 * MIB)
        ));
    }

    #[test]
    fn combination_profile_is_tight_startup_and_tight_eta() {
        let combo = DownloadPolicy::MeasuredSequentialTightEtaGate;
        assert!(combo.legacy_startup());
        assert_eq!(combo.warmup(), Duration::from_secs(5));
        assert_eq!(combo.eta_gate(), Some(Duration::from_secs(60)));

        let plain = DownloadPolicy::MeasuredSequential;
        assert!(plain.legacy_startup());
        assert_eq!(plain.warmup(), Duration::from_secs(10));
        assert_eq!(plain.eta_gate(), None);

        let old = DownloadPolicy::MeasuredSequentialOldStartup;
        assert!(!old.legacy_startup());
        assert_eq!(old.warmup(), Duration::from_secs(10));
        assert_eq!(old.eta_gate(), None);

        let pairs = DownloadPolicy::MeasuredPairs;
        assert!(!pairs.legacy_startup());
        assert_eq!(pairs.eta_gate(), None);

        let tight = DownloadPolicy::MeasuredSequentialTightWindow;
        assert!(tight.legacy_startup());
        assert_eq!(tight.warmup(), Duration::from_secs(5));
        assert_eq!(tight.eta_gate(), None);

        let eta = DownloadPolicy::MeasuredSequentialEtaGate;
        assert!(eta.legacy_startup());
        assert_eq!(eta.warmup(), Duration::from_secs(10));
        assert_eq!(eta.eta_gate(), Some(Duration::from_secs(60)));
    }

    fn ledger() -> CandidateLedger {
        CandidateLedger::new(
            vec![
                Url::parse("https://one.example/a").unwrap(),
                Url::parse("https://one.example/b").unwrap(),
                Url::parse("https://two.example/c").unwrap(),
            ],
            &HashSet::new(),
        )
    }
    #[test]
    fn ledger_does_not_reset_on_reprobe_or_downgrade() {
        let t = Instant::now();
        let mut ledger = ledger();
        ledger.failed(0, t, &ServiceError::Cancelled);
        assert!(ledger.can_attempt(0, t));
        assert!(ledger.mark_downgraded(0));
        assert!(!ledger.mark_downgraded(0));
        for failure in 0..3 {
            assert!(ledger.can_attempt(0, t + Duration::from_secs(10 * failure)));
            ledger.failed(
                0,
                t + Duration::from_secs(10 * failure),
                &ServiceError::Status {
                    status: 503,
                    host: "one.example".into(),
                },
            );
        }
        assert!(!ledger.can_attempt(0, t + Duration::from_secs(100)));
        assert!(ledger.can_attempt(1, t + Duration::from_secs(100)));
        assert!(!ledger.mark_full_retry(0));
        assert!(ledger.mark_full_retry(1));
        assert!(!ledger.mark_full_retry(1));
        ledger.failed(2, t, &ServiceError::InvalidRange);
        assert!(!ledger.can_attempt(2, t + Duration::from_secs(100)));
    }
    #[test]
    fn retry_wait_tracks_failure_backoff_and_shared_cooldown() {
        let t = Instant::now();
        let mut ledger = ledger();
        ledger.failed(
            0,
            t,
            &ServiceError::Status {
                status: 503,
                host: "one.example".into(),
            },
        );
        assert_eq!(ledger.retry_wait(0, t), Some(Duration::from_millis(400)));
        assert_eq!(
            ledger.retry_wait(1, t + Duration::from_millis(100)),
            Some(Duration::from_millis(300))
        );
        ledger.failed(
            0,
            t + Duration::from_secs(1),
            &ServiceError::Status {
                status: 503,
                host: "one.example".into(),
            },
        );
        assert_eq!(
            ledger.retry_wait(0, t + Duration::from_secs(1)),
            Some(Duration::from_millis(800))
        );
        ledger.failed(
            0,
            t + Duration::from_secs(3),
            &ServiceError::Status {
                status: 503,
                host: "one.example".into(),
            },
        );
        assert_eq!(ledger.retry_wait(0, t + Duration::from_secs(3)), None);
    }

    #[test]
    fn cooldown_reaches_transitive_known_aliases_and_new_bindings() {
        let t = Instant::now();
        let mut ledger = CandidateLedger::new(
            vec![
                Url::parse("https://a.example/one").unwrap(),
                Url::parse("https://b.example/two").unwrap(),
                Url::parse("https://b.example/three").unwrap(),
                Url::parse("https://d.example/four").unwrap(),
            ],
            &HashSet::new(),
        );
        ledger.bind_response_origin(0, "https://c.example".into());
        ledger.bind_response_origin(1, "https://c.example".into());
        ledger.cool_origin(0, t, Duration::from_secs(60));
        assert!(!ledger.can_attempt(2, t + Duration::from_secs(59)));
        assert_eq!(ledger.retry_wait(2, t), Some(Duration::from_secs(60)));
        assert!(ledger.can_attempt(3, t));
        ledger.bind_response_origin(3, "https://b.example".into());
        assert!(!ledger.can_attempt(3, t + Duration::from_secs(59)));
        for index in 0..4 {
            assert!(ledger.can_attempt(index, t + Duration::from_secs(60)));
        }
    }

    #[test]
    fn retry_after_is_shared_by_origin() {
        let t = Instant::now();
        let mut ledger = ledger();
        ledger.cool_origin(0, t, Duration::from_secs(60));
        assert!(!ledger.can_attempt(0, t));
        assert!(!ledger.can_attempt(1, t + Duration::from_secs(59)));
        assert!(ledger.can_attempt(2, t));
        assert!(ledger.can_attempt(1, t + Duration::from_secs(60)));
        ledger.bind_response_origin(2, "https://one.example".into());
        ledger.cool_origin(2, t, Duration::from_secs(90));
        assert!(!ledger.can_attempt(0, t + Duration::from_secs(80)));
        assert!(!ledger.can_attempt(2, t + Duration::from_secs(80)));
    }
}
