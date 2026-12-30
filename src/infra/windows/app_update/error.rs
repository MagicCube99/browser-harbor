use std::{
    io,
    path::{Path, PathBuf},
};

use thiserror::Error;

/// Gate reservation currently held by a [`StartupOccupancy`](super::StartupOccupancy).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(
    dead_code,
    reason = "reported by the handoff layer; the integration target omits that caller"
)]
pub enum OccupancyState {
    /// Normal startup shared reservation.
    Shared,
    /// Exclusive update gate retained after a failed handoff.
    Exclusive,
    /// No reservation is held by the occupancy (handed to a controller or lost).
    Released,
}

#[derive(Debug, Error)]
pub enum WinUpdateError {
    #[error("application update path or identity is unverifiable: {path}")]
    UnsafePath { path: PathBuf },
    #[error("application update state is unresolved at {path}")]
    InvalidState { path: PathBuf },
    #[error("application update file operation failed at {path}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("application update record is invalid at {path}")]
    Record {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
    #[cfg(not(test))]
    #[error("post-exit application update authorization failed")]
    Authorization(#[source] crate::services::app_update::AppUpdateError),
    #[cfg(not(test))]
    #[error("installed application version is unverifiable at {path}")]
    InstalledVersion {
        path: PathBuf,
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },
    #[error("application update handoff is unavailable: {0}")]
    Unavailable(&'static str),
    #[allow(
        dead_code,
        reason = "produced by the handoff layer; the integration target omits that caller"
    )]
    #[error("application update helper handshake timed out")]
    HandoffTimeout,
    #[allow(
        dead_code,
        reason = "produced by the handoff layer; the integration target omits that caller"
    )]
    #[error("application update helper exited before accepting the handoff (exit code {code})")]
    HelperExited { code: u32 },
    #[allow(
        dead_code,
        reason = "produced by the handoff layer; the integration target omits that caller"
    )]
    #[error("application update helper rejected the handoff (code {code})")]
    HandoffRejected { code: u8 },
    #[allow(
        dead_code,
        reason = "produced by the handoff layer; the integration target omits that caller"
    )]
    #[error("application update handshake message or control is invalid")]
    HandshakeInvalid,
    #[allow(
        dead_code,
        reason = "produced by the handoff layer; the integration target omits that caller"
    )]
    #[error("application update handoff failed: {0}")]
    Handoff(&'static str),
    #[allow(
        dead_code,
        reason = "produced by the handoff layer; the integration target omits that caller"
    )]
    #[error("application update handoff state error: {0}")]
    HandoffState(&'static str),
    #[error("application update bootstrap arguments are invalid")]
    #[allow(
        dead_code,
        reason = "produced by startup routing outside the fixture integration target"
    )]
    InvalidBootstrap,
    #[allow(
        dead_code,
        reason = "produced by the handoff layer; the integration target omits that caller"
    )]
    #[error("application update gate is busy; startup occupancy is {state:?}")]
    GateBusy { state: OccupancyState },
    #[error("application update Win32 operation failed: {operation}")]
    Win32 {
        operation: &'static str,
        #[source]
        source: io::Error,
    },
}

impl WinUpdateError {
    pub(super) fn win32(operation: &'static str) -> Self {
        Self::win32_source(operation, io::Error::last_os_error())
    }

    pub(super) fn win32_source(operation: &'static str, source: io::Error) -> Self {
        Self::Win32 { operation, source }
    }

    pub(super) fn unsafe_path(path: &Path) -> Self {
        Self::UnsafePath {
            path: path.to_owned(),
        }
    }

    pub(super) fn invalid_state(path: &Path) -> Self {
        Self::InvalidState {
            path: path.to_owned(),
        }
    }

    pub(super) fn io(path: &Path, source: io::Error) -> Self {
        Self::Io {
            path: path.to_owned(),
            source,
        }
    }

    pub(super) fn record(path: &Path, source: serde_json::Error) -> Self {
        Self::Record {
            path: path.to_owned(),
            source,
        }
    }
}
