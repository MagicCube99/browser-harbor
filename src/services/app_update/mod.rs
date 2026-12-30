//! Dormant self-update core: query and record trust, stage confirmed bytes, then refresh trust.

mod download;
pub mod protocol;
mod state;
#[cfg(test)]
mod transport_tests;
mod trust;

pub(crate) use trust::product_keys;

use std::{
    io,
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
    time::{SystemTime, UNIX_EPOCH},
};

use thiserror::Error;

use self::{
    download::Transport,
    protocol::{
        FeedBlock, FeedError, StableVersion, UpdateKeys, VerifiedCandidate, authenticate_feed,
        evaluate,
    },
    state::StateStore,
};
use super::ServiceError;

#[derive(Debug, Error)]
pub enum AppUpdateError {
    #[error("application update protocol failed")]
    Protocol(#[from] FeedError),
    #[error("no authenticated update feed was available")]
    NoAuthenticatedFeed {
        #[source]
        source: Option<Box<AppUpdateError>>,
    },
    #[error("application update authorization is no longer available")]
    AuthorizationUnavailable,
    #[error("application update authorization changed; confirm the update again")]
    AuthorizationChanged,
    #[error("current-user application data directory could not be resolved")]
    UserData(#[source] io::Error),
    #[error("current UTC is unavailable")]
    Clock(#[source] std::time::SystemTimeError),
    #[error("application update state at {path} is invalid or incomplete")]
    InvalidState { path: PathBuf },
    #[error("application update state at {path} could not be decoded")]
    StateDecode {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
    #[error("application update state could not be encoded")]
    StateEncode(#[source] serde_json::Error),
    #[error("application update state is in use at {path}")]
    StateBusy { path: PathBuf },
    #[error("application update state worker did not complete")]
    StateWorker(#[source] tokio::task::JoinError),
    #[error("application update file operation failed at {path}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("application update route is invalid")]
    Route,
    #[error(transparent)]
    Transport(#[from] ServiceError),
    #[error("application update endpoint returned HTTP {status}")]
    Http { status: u16 },
    #[error("application update response encoding or range is unsupported")]
    ResponseFormat,
    #[error("application update feed exceeded the byte limit")]
    FeedTooLarge,
    #[error("application update request timed out")]
    TimedOut,
    #[error(
        "application update artifact size did not match (expected {expected}, received {actual})"
    )]
    Size { expected: u64, actual: u64 },
    #[error("application update artifact digest did not match")]
    Digest,
    #[error("application update download was cancelled")]
    Cancelled,
    #[error("application update partial file is closed")]
    StagingClosed,
    #[error("application update runtime could not start")]
    Runtime(#[source] io::Error),
}

impl AppUpdateError {
    fn io(path: &Path, source: io::Error) -> Self {
        Self::Io {
            path: path.to_owned(),
            source,
        }
    }
}

/// Fixed-source service. A production trust root is not provisioned by this increment.
#[derive(Debug)]
pub struct AppUpdater {
    keys: UpdateKeys,
    store: StateStore,
    transport: Transport,
}

impl AppUpdater {
    /// Internal only; a future product integration must supply approved embedded verification keys.
    #[allow(
        dead_code,
        reason = "the product entry is deliberately not connected in Task 2"
    )]
    pub(crate) fn new(keys: UpdateKeys) -> Result<Self, AppUpdateError> {
        Ok(Self {
            keys,
            store: StateStore::current_user()?,
            transport: Transport::official(),
        })
    }

    #[cfg(test)]
    fn fixture(
        keys: UpdateKeys,
        root: &Path,
        feeds: [reqwest::Url; 2],
        assets: Vec<reqwest::Url>,
        budget: std::time::Duration,
    ) -> Result<Self, AppUpdateError> {
        Ok(Self {
            keys,
            store: StateStore::fixture(root),
            transport: Transport::fixture(feeds, assets, budget)?,
        })
    }

    /// Test-only updater bound to an isolated current-user state root and the official
    /// transport configuration. It performs no network access unless a transport method is
    /// called. Never compiled into production builds.
    #[cfg(test)]
    pub(crate) fn fixture_state(keys: UpdateKeys, root: &Path) -> Self {
        Self {
            keys,
            store: StateStore::fixture(root),
            transport: Transport::official(),
        }
    }

    /// Test-only helper that persists a feed observation through the same store path as
    /// `check`. It exists so unit tests can create an initialized isolated watermark without
    /// any network or real per-user data.
    #[cfg(test)]
    pub(crate) fn record_fixture_observation(
        &self,
        signed_feeds: &[&[u8]],
        installed: StableVersion,
        now_utc: u64,
    ) -> Result<Option<VerifiedCandidate>, AppUpdateError> {
        let feeds = signed_feeds
            .iter()
            .map(|bytes| authenticate_feed(bytes, &self.keys))
            .collect::<Result<Vec<_>, _>>()?;
        self.store.update(true, |prior| {
            let decision = evaluate(&feeds, prior, installed, now_utc)?;
            Ok((decision.watermark, decision.candidate))
        })
    }

    /// Internal post-exit check; `installed` comes from the bound old image, not the handoff.
    #[allow(
        dead_code,
        reason = "the authenticated Windows helper is not connected"
    )]
    pub(crate) fn with_post_exit_authorization<T>(
        &self,
        signed_feed: &[u8],
        installed: StableVersion,
        replace: impl FnOnce(&VerifiedCandidate) -> T,
    ) -> Result<T, AppUpdateError> {
        self.check_retained(signed_feed, installed, unix_utc, replace)
    }

    fn check_retained<T>(
        &self,
        signed_feed: &[u8],
        installed: StableVersion,
        utc: impl FnOnce() -> Result<u64, AppUpdateError>,
        replace: impl FnOnce(&VerifiedCandidate) -> T,
    ) -> Result<T, AppUpdateError> {
        let feed = authenticate_feed(signed_feed, &self.keys)?;
        self.store.with_initialized(|prior| {
            let decision = evaluate(&[feed], prior, installed, utc()?)?;
            let candidate = decision
                .candidate
                .ok_or(AppUpdateError::AuthorizationUnavailable)?;
            // No replay, conflict or newly inferred authorization/lease/artifact is
            // allowed to change durable trust here. Transient blocks not represented
            // in the watermark (e.g. an unranked signed control) cannot be recovered
            // from it; this is not a substitute for authenticated product handoff.
            if !prior.same_signed_state(&decision.watermark) {
                return Err(AppUpdateError::AuthorizationChanged);
            }
            Ok(replace(&candidate))
        })
    }

    pub async fn check(
        &self,
        installed: StableVersion,
    ) -> Result<Option<VerifiedCandidate>, AppUpdateError> {
        let mut first_error = None;
        let feeds = self
            .transport
            .feeds()
            .await?
            .into_iter()
            .filter_map(|response| {
                match response
                    .and_then(|bytes| authenticate_feed(&bytes, &self.keys).map_err(Into::into))
                {
                    Ok(feed) => Some(feed),
                    Err(error) => {
                        first_error.get_or_insert(error);
                        None
                    }
                }
            })
            .collect::<Vec<_>>();
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || {
            let decision = store.update(!feeds.is_empty(), |prior| {
                let decision = evaluate(&feeds, prior, installed, unix_utc()?)?;
                Ok((decision.watermark, (decision.candidate, decision.block)))
            })?;
            if decision.1 == Some(FeedBlock::NoAuthenticatedFeed) {
                Err(AppUpdateError::NoAuthenticatedFeed {
                    source: first_error.map(Box::new),
                })
            } else {
                Ok(decision.0)
            }
        })
        .await
        .map_err(AppUpdateError::StateWorker)?
    }

    pub async fn prepare(
        &self,
        confirmed: &VerifiedCandidate,
        staging: &StagingArea,
        cancel: &AtomicBool,
    ) -> Result<PreparedUpdate, AppUpdateError> {
        // Reauthenticate with both of this service's keys. An opaque protocol
        // candidate could have been selected using a different verification root.
        let feed = authenticate_feed(confirmed.signed_feed(), &self.keys)?;
        let trusted = evaluate(
            &[feed],
            &protocol::UpdateWatermark::default(),
            confirmed.installed(),
            unix_utc()?,
        )?
        .candidate
        .ok_or(AppUpdateError::AuthorizationUnavailable)?;
        if !confirmed.same_authorized_release(&trusted) {
            return Err(AppUpdateError::AuthorizationChanged);
        }
        let staged_path = self.transport.download(confirmed, staging, cancel).await?;
        Ok(PreparedUpdate {
            staged_path,
            confirmed: confirmed.clone(),
        })
    }

    pub async fn refresh_authorization(
        &self,
        prepared: &PreparedUpdate,
    ) -> Result<VerifiedHandoff, AppUpdateError> {
        let current = self
            .check(prepared.confirmed.installed())
            .await?
            .ok_or(AppUpdateError::AuthorizationUnavailable)?;
        if !prepared.confirmed.same_authorized_release(&current) {
            return Err(AppUpdateError::AuthorizationChanged);
        }
        Ok(VerifiedHandoff {
            staged_path: prepared.staged_path.clone(),
            candidate: current,
        })
    }
}

/// Directory supplied by Task 3's verified same-volume layout, never an install destination.
#[derive(Debug)]
pub struct StagingArea {
    directory: PathBuf,
    // The verified layout pins the staging directory and its ancestors for as long as
    // downloads can borrow this capability. No public path-based constructor.
    _directory_guard: Option<crate::infra::windows::app_update::StagingDirectory>,
}

impl StagingArea {
    pub(crate) fn from_windows_layout(
        directory: crate::infra::windows::app_update::StagingDirectory,
    ) -> Self {
        Self {
            directory: directory.path().to_owned(),
            _directory_guard: Some(directory),
        }
    }

    #[cfg(test)]
    fn fixture(path: &Path) -> Self {
        Self {
            directory: path.to_owned(),
            _directory_guard: None,
        }
    }
}

#[derive(Debug)]
pub struct PreparedUpdate {
    staged_path: PathBuf,
    confirmed: VerifiedCandidate,
}

impl PreparedUpdate {
    pub fn staged_path(&self) -> &Path {
        &self.staged_path
    }
}

/// Reads the installed stable version from an executable's PE ProductVersion, matching the
/// helper's post-exit reinterpretation of the old image. Returns `None` when the version
/// resource is missing or is not a stable `vX.Y.Z` version.
pub(crate) fn installed_version_from_path(path: &Path) -> Option<StableVersion> {
    let version = crate::infra::windows::version_info::executable_product_version(path).ok()?;
    format!("v{version}").parse().ok()
}

/// Test-only constructors for the signed self-update UI fixtures. They never create keys,
/// and are excluded from production builds.
#[cfg(test)]
pub(crate) fn fixture_candidate(version: &str, installed: &str) -> VerifiedCandidate {
    protocol::fixture_candidate(version, installed)
}

#[cfg(test)]
pub(crate) fn fixture_prepared(
    candidate: &VerifiedCandidate,
    staged_path: &Path,
) -> PreparedUpdate {
    PreparedUpdate {
        staged_path: staged_path.to_path_buf(),
        confirmed: candidate.clone(),
    }
}

#[cfg(test)]
pub(crate) fn fixture_handoff(prepared: &PreparedUpdate) -> VerifiedHandoff {
    VerifiedHandoff {
        staged_path: prepared.staged_path.clone(),
        candidate: prepared.confirmed.clone(),
    }
}

/// Freshly verified authorization for the confirmed bytes, not a replacement capability.
/// Task 3 must bind it to its layout and recheck trust and file identity at commit.
#[derive(Debug)]
pub struct VerifiedHandoff {
    staged_path: PathBuf,
    candidate: VerifiedCandidate,
}

impl VerifiedHandoff {
    pub fn staged_path(&self) -> &Path {
        &self.staged_path
    }

    pub fn candidate(&self) -> &VerifiedCandidate {
        &self.candidate
    }
}

fn unix_utc() -> Result<u64, AppUpdateError> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .map_err(AppUpdateError::Clock)
}
