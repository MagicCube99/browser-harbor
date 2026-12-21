//! Local, redacted JSONL diagnostics for the production download policy.
//!
//! The combination writes one line per measured attempt with counters and the final
//! decision reason; no URL, host, path, hash, version, or error text is ever written.
//! Write failures are swallowed so diagnostics can never affect a download. Retention is
//! checked on every append: a log at or over 1 MiB, or 30 days old, is removed and
//! recreated, so no scheduler or background thread is needed. The app passes the
//! `logs` directory next to the config file. The process-local lock serialises appends;
//! two processes sharing one config directory may interleave bytes, which is acceptable
//! and carries no security consequence.

use super::{ServiceError, policy::DownloadPolicy, speed::SwitchDecision};
use serde::Serialize;
use std::{
    fs::OpenOptions,
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

static WRITE_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
const FILE_NAME: &str = "download-policy.jsonl";
/// Bounds the log without a scheduler; checked before every append.
const MAX_LOG_BYTES: u64 = 1024 * 1024;
const MAX_LOG_AGE: Duration = Duration::from_secs(30 * 24 * 60 * 60);

fn remove_if_stale(path: &Path) {
    let Ok(metadata) = std::fs::metadata(path) else {
        return;
    };
    let too_large = metadata.len() >= MAX_LOG_BYTES;
    let too_old = metadata
        .modified()
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|age| age >= MAX_LOG_AGE);
    if too_large || too_old {
        let _ = std::fs::remove_file(path);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Reason {
    None,
    Switch,
    RateTooClose,
    NetSavingTooSmall,
    BelowByteGateShortEta,
    EtaNotReached,
    InvalidEvidence,
    NoAlternative,
    ProbeFailed,
}
impl Reason {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Switch => "switch",
            Self::RateTooClose => "rate_too_close",
            Self::NetSavingTooSmall => "net_saving_too_small",
            Self::BelowByteGateShortEta => "below_byte_gate_short_eta",
            Self::EtaNotReached => "eta_not_reached",
            Self::InvalidEvidence => "invalid_evidence",
            Self::NoAlternative => "no_alternative",
            Self::ProbeFailed => "probe_failed",
        }
    }
}
impl From<SwitchDecision> for Reason {
    fn from(decision: SwitchDecision) -> Self {
        match decision {
            SwitchDecision::Switch => Self::Switch,
            SwitchDecision::RateTooClose => Self::RateTooClose,
            SwitchDecision::NetSavingTooSmall => Self::NetSavingTooSmall,
            SwitchDecision::BelowByteGateShortEta => Self::BelowByteGateShortEta,
            SwitchDecision::EtaNotReached => Self::EtaNotReached,
            SwitchDecision::InvalidEvidence => Self::InvalidEvidence,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Status {
    Completed,
    Switched,
    Failed,
    Cancelled,
}
impl Status {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Switched => "switched",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Clone, Debug, Serialize)]
struct FailureRecord {
    kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    expected_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    actual_sha256: Option<String>,
}

#[derive(Serialize)]
struct Record<'a> {
    ts: u64,
    policy: &'a str,
    elapsed_ms: u64,
    http_requests: u64,
    reprobes: u64,
    switches: u64,
    status: &'a str,
    reason: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    failure: Option<FailureRecord>,
}

/// Per-attempt diagnostics. A fresh instance is created for each measured attempt so
/// counters are never shared or reset between downloads.
pub(super) struct DownloadDiagnostics {
    directory: PathBuf,
    policy: &'static str,
    started: Instant,
    http_requests: AtomicU64,
    reprobes: AtomicU64,
    switches: AtomicU64,
    reason: Mutex<Reason>,
    failure: Mutex<Option<FailureRecord>>,
}
impl DownloadDiagnostics {
    pub(super) fn new(directory: PathBuf, policy: DownloadPolicy) -> Self {
        Self::with_policy(directory, policy.canonical_name())
    }

    pub(super) fn for_artifact(directory: PathBuf) -> Self {
        Self::with_policy(directory, "artifact_failure")
    }

    fn with_policy(directory: PathBuf, policy: &'static str) -> Self {
        Self {
            directory,
            policy,
            started: Instant::now(),
            http_requests: AtomicU64::new(0),
            reprobes: AtomicU64::new(0),
            switches: AtomicU64::new(0),
            reason: Mutex::new(Reason::None),
            failure: Mutex::new(None),
        }
    }
    /// One application-layer request send; redirects followed inside reqwest are not
    /// separately visible and are therefore not counted.
    pub(super) fn request(&self) {
        self.http_requests.fetch_add(1, Ordering::Relaxed);
    }
    /// One reevaluation sampling round started.
    pub(super) fn reprobe(&self) {
        self.reprobes.fetch_add(1, Ordering::Relaxed);
    }
    /// One actual route switch.
    pub(super) fn switch(&self) {
        self.switches.fetch_add(1, Ordering::Relaxed);
    }
    pub(super) fn switch_count(&self) -> u64 {
        self.switches.load(Ordering::Relaxed)
    }
    /// The last decision reason wins.
    pub(super) fn reason(&self, reason: Reason) {
        if let Ok(mut last) = self.reason.lock() {
            *last = reason;
        }
    }
    pub(super) fn failure(&self, error: &ServiceError, host: Option<&str>, bytes: Option<u64>) {
        let (kind, expected_sha256, actual_sha256) = match error {
            ServiceError::HashMismatch { expected, actual } => (
                "hash_mismatch".to_owned(),
                Some(expected.clone()),
                Some(actual.clone()),
            ),
            ServiceError::SizeMismatch { .. } => ("size_mismatch".to_owned(), None, None),
            ServiceError::Status { .. } => ("http_status".to_owned(), None, None),
            ServiceError::Transport { .. } | ServiceError::Network(_) => {
                ("transport".to_owned(), None, None)
            }
            ServiceError::InvalidRange => ("invalid_range".to_owned(), None, None),
            _ => return,
        };
        if let Ok(mut failure) = self.failure.lock() {
            *failure = Some(FailureRecord {
                kind,
                host: host.map(|value| value.to_owned()),
                bytes,
                expected_sha256,
                actual_sha256,
            });
        }
    }

    pub(super) fn has_failure(&self) -> bool {
        self.failure.lock().is_ok_and(|failure| failure.is_some())
    }

    /// Appends one line. Every failure is ignored: diagnostics never change the outcome.
    pub(super) fn finish(&self, status: Status) {
        let record = Record {
            ts: unix_millis(),
            policy: self.policy,
            elapsed_ms: u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX),
            http_requests: self.http_requests.load(Ordering::Relaxed),
            reprobes: self.reprobes.load(Ordering::Relaxed),
            switches: self.switches.load(Ordering::Relaxed),
            status: status.as_str(),
            reason: self
                .reason
                .lock()
                .map_or(Reason::None, |reason| *reason)
                .as_str(),
            failure: self.failure.lock().ok().and_then(|failure| failure.clone()),
        };
        let Ok(mut line) = serde_json::to_string(&record) else {
            return;
        };
        line.push('\n');
        let Ok(_guard) = WRITE_LOCK.get_or_init(Mutex::default).lock() else {
            return;
        };
        let path = self.directory.join(FILE_NAME);
        let _ = std::fs::create_dir_all(&self.directory);
        remove_if_stale(&path);
        let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) else {
            return;
        };
        let _ = file.write_all(line.as_bytes());
    }
}

fn unix_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| u64::try_from(elapsed.as_millis()).ok())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::super::policy::DownloadPolicy;
    use super::*;

    fn diagnostics(directory: &std::path::Path) -> DownloadDiagnostics {
        DownloadDiagnostics::new(
            directory.to_path_buf(),
            DownloadPolicy::MeasuredSequentialTightEtaGate,
        )
    }

    #[test]
    fn writes_one_redacted_jsonl_line_with_minimal_fields() {
        let directory = tempfile::tempdir().unwrap();
        let diagnostics = diagnostics(directory.path());
        diagnostics.request();
        diagnostics.request();
        diagnostics.reprobe();
        diagnostics.switch();
        diagnostics.reason(Reason::Switch);
        diagnostics.finish(Status::Switched);

        let path = directory.path().join("download-policy.jsonl");
        let content = std::fs::read_to_string(&path).unwrap();
        assert_eq!(content.lines().count(), 1);
        let value: serde_json::Value = serde_json::from_str(content.trim_end()).unwrap();
        assert_eq!(value["policy"], "measured_sequential_tight_eta");
        assert_eq!(value["http_requests"], 2);
        assert_eq!(value["reprobes"], 1);
        assert_eq!(value["switches"], 1);
        assert_eq!(value["status"], "switched");
        assert_eq!(value["reason"], "switch");
        assert!(value["ts"].as_u64().is_some());
        assert!(value["elapsed_ms"].as_u64().is_some());
        for forbidden in ["http://", "https://", "/", "\\", "127.0.0.1", "example"] {
            assert!(!content.contains(forbidden), "{forbidden} in {content}");
        }
    }

    #[test]
    fn reason_keeps_the_last_decision() {
        let directory = tempfile::tempdir().unwrap();
        let diagnostics = diagnostics(directory.path());
        diagnostics.reason(Reason::RateTooClose);
        diagnostics.reason(Reason::NetSavingTooSmall);
        diagnostics.finish(Status::Failed);

        let content =
            std::fs::read_to_string(directory.path().join("download-policy.jsonl")).unwrap();
        let value: serde_json::Value = serde_json::from_str(content.trim_end()).unwrap();
        assert_eq!(value["reason"], "net_saving_too_small");
        assert_eq!(value["status"], "failed");
        assert_eq!(value["http_requests"], 0);
    }

    #[test]
    fn finish_creates_a_missing_log_directory() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("logs");
        let diagnostics = diagnostics(&directory);
        diagnostics.finish(Status::Completed);

        let content = std::fs::read_to_string(directory.join("download-policy.jsonl")).unwrap();
        assert_eq!(content.lines().count(), 1);
    }

    #[test]
    fn finish_starts_a_new_log_when_the_file_reaches_the_cap() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("download-policy.jsonl");
        std::fs::write(&path, vec![b'x'; usize::try_from(MAX_LOG_BYTES).unwrap()]).unwrap();
        let diagnostics = diagnostics(directory.path());
        diagnostics.finish(Status::Completed);

        let content = std::fs::read_to_string(&path).unwrap();
        assert_eq!(content.lines().count(), 1);
        assert!(content.len() < usize::try_from(MAX_LOG_BYTES).unwrap());
    }

    #[test]
    fn finish_starts_a_new_log_when_the_file_is_older_than_retention() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("download-policy.jsonl");
        std::fs::write(&path, "old\n").unwrap();
        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        let old = SystemTime::now() - MAX_LOG_AGE - Duration::from_secs(60);
        file.set_modified(old).unwrap();
        drop(file);

        let diagnostics = diagnostics(directory.path());
        diagnostics.finish(Status::Completed);

        let content = std::fs::read_to_string(&path).unwrap();
        assert_eq!(content.lines().count(), 1);
        assert!(!content.contains("old"));
    }

    #[test]
    fn finish_ignores_a_path_that_cannot_be_opened() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("download-policy.jsonl");
        std::fs::create_dir(&path).unwrap();
        let diagnostics = diagnostics(directory.path());
        diagnostics.request();
        // Must not panic and must not replace the directory.
        diagnostics.finish(Status::Completed);
        assert!(path.is_dir());
    }

    #[test]
    fn every_status_and_reason_has_a_stable_literal() {
        assert_eq!(Status::Completed.as_str(), "completed");
        assert_eq!(Status::Switched.as_str(), "switched");
        assert_eq!(Status::Failed.as_str(), "failed");
        assert_eq!(Status::Cancelled.as_str(), "cancelled");
        for (reason, literal) in [
            (Reason::None, "none"),
            (Reason::Switch, "switch"),
            (Reason::RateTooClose, "rate_too_close"),
            (Reason::NetSavingTooSmall, "net_saving_too_small"),
            (Reason::BelowByteGateShortEta, "below_byte_gate_short_eta"),
            (Reason::EtaNotReached, "eta_not_reached"),
            (Reason::InvalidEvidence, "invalid_evidence"),
            (Reason::NoAlternative, "no_alternative"),
            (Reason::ProbeFailed, "probe_failed"),
        ] {
            assert_eq!(reason.as_str(), literal);
        }
    }
}
