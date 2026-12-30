//! Local replacement and recovery. Only the handoff layer may authorize entry; a
//! record is evidence to check, never authority to use paths or replace an image.

use std::{
    ffi::OsStr,
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, Write},
    path::{Path, PathBuf},
    ptr,
    time::{Duration, Instant},
};

use rand_core::{OsRng, RngCore};
use serde::{Deserialize, Serialize};
use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, ReplaceFileW};

#[cfg(test)]
use super::peer::Event;
use super::{
    WinUpdateError,
    bootstrap::{
        BootstrapError, CONTROL_SCHEMA, Control, Kind, Role, TrialChannels, TrialHandoff,
        TrialLaunchError, TrialProgress, read_trial_status, wait_trial_progress,
    },
    gate::Exclusive,
    image::{self, Directory, Id, Image, wide},
    peer::{Child, OldProcess},
    preflight::{PinnedImage, PreflightError},
};
use crate::infra::windows::file_move::move_file_without_replace;
#[cfg(not(test))]
use crate::{
    infra::windows::version_info::executable_product_version,
    services::app_update::{AppUpdateError, AppUpdater, VerifiedHandoff},
};

pub(super) const RECOVERY: &str = "recovery.exe";
pub(super) const BACKUP: &str = "replace-backup.exe";
pub(super) const ROLLBACK: &str = "rollback.part";
pub(super) const TRIAL_BACKUP: &str = "uncommitted.exe";
pub(super) const JOURNAL: &str = "pending.json";
pub(super) const COMMIT: &str = "committed.json";
pub(super) const RECORD_MAX: u64 = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Outcome {
    NotAuthorized,
    OldIntact(Option<i32>),
    NewInPlace(Option<i32>),
    Missing(Option<i32>),
    Restored,
    Uncertain,
    TrialExitUnproven,
    RestoreFailed(i32),
    RestoredAfterError(i32),
    #[allow(dead_code, reason = "product-only fail-closed outcome")]
    RollbackUnprotected,
}

/// Durable commit-boundary observation. A committed record or a torn commit intent always
/// forbids rollback; neither is authority to mark a commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CommitBoundary {
    None,
    Intent,
    Committed,
}

/// Read-only classification of a failed committed-record verification. Small deterministic
/// values only; never carries paths, record bytes or authorization material.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CommitRecordError {
    Missing,
    Malformed,
    Mismatch,
    Recovery,
    Directory,
}

/// Read a durable transaction record (`pending.json` or `committed.json`) from the exact
/// derived staging directory without mutating any file. The directory, staging identity,
/// target spelling, bounded canonical JSON encoding and record field invariants are checked
/// against the pinned directories only; no path from the record is used or returned.
pub(super) fn read_stored_record(
    directory: &Directory,
    staging: &Directory,
    target_name: &str,
    file_name: &str,
) -> Result<Record, CommitRecordError> {
    if !image::valid_name(target_name) || !target_name.to_ascii_lowercase().ends_with(".exe") {
        return Err(CommitRecordError::Directory);
    }
    if file_name != JOURNAL && file_name != COMMIT {
        return Err(CommitRecordError::Malformed);
    }
    let expected_stage = directory.path().join(format!(
        ".browser-harbor-update-{}",
        super::gate::Gate::key(target_name)
    ));
    if staging.path() != expected_stage
        || staging.id().volume != directory.id().volume
        || staging.id() == directory.id()
    {
        return Err(CommitRecordError::Directory);
    }
    directory
        .recheck()
        .map_err(|_| CommitRecordError::Directory)?;
    staging
        .recheck()
        .map_err(|_| CommitRecordError::Directory)?;
    let path = staging.path().join(file_name);
    let file = match image::open(&path, FILE_SHARE_READ, false) {
        Ok(file) => file,
        Err(WinUpdateError::Io { source, .. }) if source.raw_os_error() == Some(2) => {
            return Err(CommitRecordError::Missing);
        }
        Err(_) => return Err(CommitRecordError::Malformed),
    };
    if image::inspect(&file, &path, false)
        .map_err(|_| CommitRecordError::Malformed)?
        .volume
        != staging.id().volume
    {
        return Err(CommitRecordError::Mismatch);
    }
    let mut bytes = Vec::new();
    file.take(RECORD_MAX + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| CommitRecordError::Malformed)?;
    if bytes.len() as u64 > RECORD_MAX {
        return Err(CommitRecordError::Malformed);
    }
    let record: Record =
        serde_json::from_slice(&bytes).map_err(|_| CommitRecordError::Malformed)?;
    if serde_json::to_vec(&record).map_err(|_| CommitRecordError::Malformed)? != bytes {
        return Err(CommitRecordError::Malformed);
    }
    if record.schema != 1
        || record.transaction == [0u8; 16]
        || record.parent != directory.id()
        || record.directory != staging.id()
        || record.old.id == record.new.id
        || record.old.id.volume != directory.id().volume
        || record.new.id.volume != directory.id().volume
        || record.recovery.id.volume != staging.id().volume
        || record.recovery.id == record.old.id
        || record.recovery.id == record.new.id
        || record.recovery.len != record.old.len
        || record.recovery.digest != record.old.digest
    {
        return Err(CommitRecordError::Mismatch);
    }
    Ok(record)
}

/// Read-only verification that the fixed `recovery.exe` beside the record matches the
/// record's recovery image. Never follows reparse points and never modifies the file.
pub(super) fn verify_record_recovery(
    staging: &Directory,
    record: &Record,
) -> Result<(), CommitRecordError> {
    staging
        .recheck()
        .map_err(|_| CommitRecordError::Directory)?;
    let recovery = staging.path().join(RECOVERY);
    let mut recovery_file =
        image::open(&recovery, FILE_SHARE_READ, false).map_err(|_| CommitRecordError::Recovery)?;
    let observed =
        image::identify(&mut recovery_file, &recovery).map_err(|_| CommitRecordError::Recovery)?;
    if observed != record.recovery {
        return Err(CommitRecordError::Recovery);
    }
    Ok(())
}

/// Read-only verification of the durable `committed.json` in the derived staging directory
/// for the supplied pinned target directory, target name and expected transaction images.
/// Checks the record schema, transaction, target/staging directory ids, old/new images,
/// recovery copy identity and file integrity of the committed record itself. Never writes,
/// renames, deletes or exposes arbitrary paths and never advances any state. The caller is
/// responsible for checking the live target image and gate reservation.
pub(super) fn verify_committed_record(
    directory: &Directory,
    staging: &Directory,
    target_name: &str,
    transaction: [u8; 16],
    old: Image,
    new: Image,
) -> Result<(), CommitRecordError> {
    if !image::valid_name(target_name) || !target_name.to_ascii_lowercase().ends_with(".exe") {
        return Err(CommitRecordError::Directory);
    }
    let expected_stage = directory.path().join(format!(
        ".browser-harbor-update-{}",
        super::gate::Gate::key(target_name)
    ));
    if staging.path() != expected_stage
        || staging.id().volume != directory.id().volume
        || staging.id() == directory.id()
    {
        return Err(CommitRecordError::Directory);
    }
    if transaction == [0u8; 16]
        || old.id == new.id
        || old.id.volume != directory.id().volume
        || new.id.volume != directory.id().volume
    {
        return Err(CommitRecordError::Mismatch);
    }
    directory
        .recheck()
        .map_err(|_| CommitRecordError::Directory)?;
    staging
        .recheck()
        .map_err(|_| CommitRecordError::Directory)?;
    // A torn commit intent next to (or instead of) the committed record is ambiguous.
    if path_present(&staging.path().join("commit.part"))
        .map_err(|_| CommitRecordError::Directory)?
    {
        return Err(CommitRecordError::Mismatch);
    }
    let commit = staging.path().join(COMMIT);
    let file = match image::open(&commit, FILE_SHARE_READ, false) {
        Ok(file) => file,
        Err(WinUpdateError::Io { source, .. }) if source.raw_os_error() == Some(2) => {
            return Err(CommitRecordError::Missing);
        }
        Err(_) => return Err(CommitRecordError::Malformed),
    };
    if image::inspect(&file, &commit, false)
        .map_err(|_| CommitRecordError::Malformed)?
        .volume
        != staging.id().volume
    {
        return Err(CommitRecordError::Mismatch);
    }
    let mut bytes = Vec::new();
    file.take(RECORD_MAX + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| CommitRecordError::Malformed)?;
    if bytes.len() as u64 > RECORD_MAX {
        return Err(CommitRecordError::Malformed);
    }
    let record: Record =
        serde_json::from_slice(&bytes).map_err(|_| CommitRecordError::Malformed)?;
    if serde_json::to_vec(&record).map_err(|_| CommitRecordError::Malformed)? != bytes {
        return Err(CommitRecordError::Malformed);
    }
    verify_record(&commit, &record).map_err(|_| CommitRecordError::Malformed)?;
    if record.schema != 1
        || record.transaction != transaction
        || record.parent != directory.id()
        || record.directory != staging.id()
        || record.old != old
        || record.new != new
    {
        return Err(CommitRecordError::Mismatch);
    }
    if record.recovery.id.volume != staging.id().volume
        || record.recovery.id == record.old.id
        || record.recovery.id == record.new.id
        || record.recovery.len != old.len
        || record.recovery.digest != old.digest
    {
        return Err(CommitRecordError::Recovery);
    }
    let recovery = staging.path().join(RECOVERY);
    let mut recovery_file =
        image::open(&recovery, FILE_SHARE_READ, false).map_err(|_| CommitRecordError::Recovery)?;
    let observed =
        image::identify(&mut recovery_file, &recovery).map_err(|_| CommitRecordError::Recovery)?;
    if observed != record.recovery {
        return Err(CommitRecordError::Recovery);
    }
    Ok(())
}

/// State of a launched trial process relative to the transaction image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TrialLife {
    NotLaunched,
    Alive,
    Exited(u32),
}

/// Decoded result of the single trial status frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TrialReport {
    Ready,
    Rejected(u8),
    Failed(u8),
    Invalid,
    Exited(u32),
    Timeout,
}

/// Production trial ownership: the narrowed process handle, parent-side status/receipt
/// channels, the nonce bound to the child control and the immutable monotonic deadline.
struct TrialRun {
    process: Child,
    channels: TrialChannels,
    transaction: [u8; 16],
    nonce: [u8; 16],
    deadline: Instant,
    ready: bool,
}

#[cfg(test)]
struct FixtureTrial {
    process: Child,
    ready: Event,
    receipt: Option<Event>,
    started: Instant,
    limit: Duration,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Record {
    pub(super) schema: u32,
    pub(super) transaction: [u8; 16],
    pub(super) parent: Id,
    pub(super) directory: Id,
    pub(super) old: Image,
    pub(super) new: Image,
    pub(super) recovery: Image,
}

pub(super) struct Transaction<'a> {
    directory: &'a Directory,
    staging: &'a Directory,
    target: PathBuf,
    candidate: PathBuf,
    recovery: PathBuf,
    record: Record,
}

/// Owns the same checked reservation across replacement, trial launch/wait, and recovery.
/// No caller can install an unrelated process handle as the trial.
pub(super) struct Controlled<'t, 'a> {
    tx: &'t Transaction<'a>,
    gate: Exclusive,
    trial_run: Option<TrialRun>,
    #[cfg(test)]
    trial: Option<FixtureTrial>,
    replacement_result: Option<Outcome>,
    recovery_attempted: bool,
}

impl<'a> Transaction<'a> {
    // The target/candidate names and expected images come from the already verified layout and
    // the current handoff, not a journal or a command line.
    pub(super) fn prepare(
        directory: &'a Directory,
        staging: &'a Directory,
        target: &str,
        candidate: &str,
        transaction: [u8; 16],
        old: Image,
        new: Image,
    ) -> Result<Self, WinUpdateError> {
        if [target, candidate].into_iter().any(|name| {
            !image::valid_name(name)
                || !name.to_ascii_lowercase().ends_with(".exe")
                || [RECOVERY, BACKUP, TRIAL_BACKUP]
                    .iter()
                    .any(|reserved| name.eq_ignore_ascii_case(reserved))
        }) || target.eq_ignore_ascii_case(candidate)
            || old.id == new.id
            || old.id.volume != directory.id().volume
            || new.id.volume != directory.id().volume
        {
            return Err(WinUpdateError::unsafe_path(directory.path()));
        }
        let expected_stage = directory.path().join(format!(
            ".browser-harbor-update-{}",
            super::gate::Gate::key(target)
        ));
        if staging.path() != expected_stage || staging.id().volume != directory.id().volume {
            return Err(WinUpdateError::unsafe_path(staging.path()));
        }
        directory.recheck()?;
        staging.recheck()?;
        let target = directory.path().join(target);
        let candidate = staging.path().join(candidate);
        let mut old_file = require_image(&target, &old)?;
        let _candidate = require_image(&candidate, &new)?;
        let recovery = staging.path().join(RECOVERY);
        copy_to_new(&mut old_file, &target, &recovery)?;
        let recovery_image = image::identify(
            &mut image::open(&recovery, FILE_SHARE_READ, false)?,
            &recovery,
        )?;
        if recovery_image.id == old.id
            || recovery_image.id.volume != old.id.volume
            || !same_bytes(&recovery_image, &old)
        {
            return Err(WinUpdateError::unsafe_path(&recovery));
        }
        let record = Record {
            schema: 1,
            transaction,
            parent: directory.id(),
            directory: staging.id(),
            old,
            new,
            recovery: recovery_image,
        };
        let instruction = format!(
            "Browser Harbor update recovery\r\nClose all related Browser Harbor processes.\r\n\
            Original file: {}\r\nRecovery copy: {}\\{RECOVERY}\r\nRecovery SHA-256: {}\r\n\
            Verify the recovery copy's SHA-256. If the original filename is missing, copy the verified file back to the original name in this directory without overwriting another file. Do not run the backup in place. If an unrecognized file is present, stop.\r\n",
            target
                .file_name()
                .and_then(OsStr::to_str)
                .ok_or_else(|| WinUpdateError::unsafe_path(&target))?,
            staging
                .path()
                .file_name()
                .and_then(OsStr::to_str)
                .ok_or_else(|| WinUpdateError::unsafe_path(staging.path()))?,
            hex::encode(old.digest),
        );
        write_new(
            &directory.path().join(format!(
                "browser-harbor-update-recovery-{}.txt",
                super::gate::Gate::key(
                    target
                        .file_name()
                        .and_then(OsStr::to_str)
                        .ok_or_else(|| WinUpdateError::unsafe_path(&target))?
                )
            )),
            instruction.as_bytes(),
        )?;
        write_record(&staging.path().join(JOURNAL), &record)?;
        Ok(Self {
            directory,
            staging,
            target,
            candidate,
            recovery,
            record,
        })
    }

    pub(super) fn control(&self, gate: Exclusive) -> Result<Controlled<'_, 'a>, WinUpdateError> {
        self.check_gate(&gate)?;
        Ok(Controlled {
            tx: self,
            gate,
            trial_run: None,
            #[cfg(test)]
            trial: None,
            replacement_result: None,
            recovery_attempted: false,
        })
    }

    pub(super) fn target_path(&self) -> &Path {
        &self.target
    }

    pub(super) fn candidate_path(&self) -> &Path {
        &self.candidate
    }

    pub(super) fn old_image(&self) -> Image {
        self.record.old
    }

    /// Production replacement after the signed feed was reauthenticated under the state lock.
    /// The authorizing candidate must match the prepared record's asset name, size and digest;
    /// the staged path, target identity, journal and recovery copy are then verified again
    /// immediately before ReplaceFileW.
    pub(super) fn replace_authorized(
        &self,
        asset_name: &str,
        size: u64,
        digest: [u8; 32],
    ) -> Result<Outcome, WinUpdateError> {
        let Some(name) = self.candidate.file_name().and_then(OsStr::to_str) else {
            return Err(WinUpdateError::unsafe_path(&self.candidate));
        };
        if name != asset_name
            || self.record.new.len != size
            || self.record.new.digest != digest
            || !image::valid_name(asset_name)
        {
            return Err(WinUpdateError::unsafe_path(&self.candidate));
        }
        self.replace_verified()
    }

    fn target_name(&self) -> Result<&str, WinUpdateError> {
        self.target
            .file_name()
            .and_then(OsStr::to_str)
            .ok_or_else(|| WinUpdateError::unsafe_path(&self.target))
    }

    fn check_gate(&self, gate: &Exclusive) -> Result<(), WinUpdateError> {
        gate.recheck(self.directory, self.target_name()?)
    }

    fn replace_verified(&self) -> Result<Outcome, WinUpdateError> {
        let _recovery = self.pending()?;
        let _old = require_image(&self.target, &self.record.old)?;
        let candidate = require_image(&self.candidate, &self.record.new)?;
        let backup = self.staging.path().join(BACKUP);
        require_missing(&backup)?;
        // ReplaceFileW opens its replacement with write access even though it is already
        // verified. Keep the original write-denied, then release the candidate at the API
        // boundary; the private directory and exclusive gate keep other participants out.
        drop(candidate);
        // Do not ignore ACL merge errors or fall back to an overwrite move on failure.
        let result = replace_file(&self.target, &self.candidate, &backup);
        let code = result.as_ref().err().and_then(io::Error::raw_os_error);
        let outcome = self.observe(code)?;
        match (&result, &outcome) {
            (Ok(()), Outcome::NewInPlace(None)) | (Err(_), _) => Ok(outcome),
            (Ok(()), _) => Ok(Outcome::Uncertain),
        }
    }

    fn observe(&self, code: Option<i32>) -> Result<Outcome, WinUpdateError> {
        let _recovery = self.pending()?;
        let target = observe_image(&self.target)?;
        let candidate = observe_image(&self.candidate)?;
        let backup = observe_image(&self.staging.path().join(BACKUP))?;
        if candidate.is_some_and(|value| value != self.record.new)
            || backup.is_some_and(|value| value != self.record.old)
        {
            return Ok(Outcome::Uncertain);
        }
        Ok(match target {
            Some(value) if value == self.record.old && backup.is_none() => Outcome::OldIntact(code),
            Some(value) if value == self.record.new && candidate.is_none() && backup.is_some() => {
                Outcome::NewInPlace(code)
            }
            None => Outcome::Missing(code),
            _ => Outcome::Uncertain,
        })
    }

    fn restore_verified(
        &self,
        outcome: Outcome,
        before_no_replace: impl FnOnce(),
    ) -> Result<Outcome, WinUpdateError> {
        #[cfg(not(test))]
        if !matches!(outcome, Outcome::Missing(None)) {
            return Ok(Outcome::RollbackUnprotected);
        }
        let mut recovery = self.pending()?;
        let part = self.staging.path().join(ROLLBACK);
        copy_to_new(&mut recovery, &self.recovery, &part)?;
        let mut file = image::read_file(&part)?;
        let restored = image::identify(&mut file, &part)?;
        if restored.id.volume != self.record.directory.volume
            || !same_bytes(&restored, &self.record.old)
        {
            return Err(WinUpdateError::unsafe_path(&part));
        }
        if outcome == Outcome::Missing(None) {
            before_no_replace();
            if let Err(source) = move_file_without_replace(&part, &self.target) {
                // Another file may have arrived, including an unverifiable/reparse target.
                // No fallback to overwrite, even when its bytes appear to match.
                return if fs::symlink_metadata(&self.target).is_ok() {
                    Ok(Outcome::Uncertain)
                } else {
                    Err(WinUpdateError::io(&self.target, source))
                };
            }
        } else {
            #[cfg(test)]
            {
                // Synthetic fixture-only splice; product restore never enters this branch.
                let _known_new = require_image(&self.target, &self.record.new)?;
                let displaced = self.staging.path().join(TRIAL_BACKUP);
                require_missing(&displaced)?;
                drop(file);
                let result = replace_file(&self.target, &part, &displaced);
                let observed = (
                    observe_image(&self.target),
                    observe_image(&part),
                    observe_image(&displaced),
                );
                return match result {
                    Ok(()) => match observed {
                        (Ok(Some(target)), Ok(None), Ok(Some(displaced)))
                            if target == restored && displaced == self.record.new =>
                        {
                            Ok(Outcome::Restored)
                        }
                        (Ok(_), Ok(_), Ok(_)) => Ok(Outcome::Uncertain),
                        (Err(error), _, _) | (_, Err(error), _) | (_, _, Err(error)) => Err(error),
                    },
                    Err(source) => match (source.raw_os_error(), observed) {
                        (Some(code), (Ok(Some(target)), Ok(None), Ok(Some(displaced))))
                            if target == restored && displaced == self.record.new =>
                        {
                            Ok(Outcome::RestoredAfterError(code))
                        }
                        (Some(code), (Ok(_), Ok(_), Ok(_))) => Ok(Outcome::RestoreFailed(code)),
                        _ => Err(WinUpdateError::io(&self.target, source)),
                    },
                };
            }
        }
        if observe_image(&self.target)? == Some(restored) {
            Ok(Outcome::Restored)
        } else {
            Ok(Outcome::Uncertain)
        }
    }

    fn restore_known_new(&self) -> Result<Outcome, WinUpdateError> {
        let mut recovery = self.pending()?;
        let part = self.staging.path().join(ROLLBACK);
        copy_to_new(&mut recovery, &self.recovery, &part)?;
        let mut file = image::read_file(&part)?;
        let restored = image::identify(&mut file, &part)?;
        if restored.id.volume != self.record.directory.volume
            || !same_bytes(&restored, &self.record.old)
        {
            return Err(WinUpdateError::unsafe_path(&part));
        }
        drop(file);
        // Remove only the exact known new image through a handle that proves disk type, single
        // link, normalized path, file identity, length and digest. A sharing/ACL failure leaves
        // the target and the verified rollback copy untouched.
        match image::delete_verified_by_handle(&self.target, self.record.new) {
            Ok(()) => {}
            Err(WinUpdateError::Io { source, .. }) => {
                return Ok(match source.raw_os_error() {
                    Some(code) => Outcome::RestoreFailed(code),
                    None => Outcome::Uncertain,
                });
            }
            Err(WinUpdateError::UnsafePath { .. }) => return Ok(Outcome::Uncertain),
            Err(error) => return Err(error),
        }
        // The name is gone unless another delete-sharing reader defers removal. Never replace
        // or overwrite anything that arrived at the target name.
        if let Err(source) = move_file_without_replace(&part, &self.target) {
            return if fs::symlink_metadata(&self.target).is_ok() {
                Ok(Outcome::Uncertain)
            } else if let Some(code) = source.raw_os_error() {
                Ok(Outcome::RestoreFailed(code))
            } else {
                Err(WinUpdateError::io(&self.target, source))
            };
        }
        if observe_image(&self.target)? == Some(restored) {
            Ok(Outcome::Restored)
        } else {
            Ok(Outcome::Uncertain)
        }
    }

    fn commit_boundary(&self) -> Result<CommitBoundary, WinUpdateError> {
        self.directory.recheck()?;
        self.staging.recheck()?;
        if self.directory.id() != self.record.parent || self.staging.id() != self.record.directory {
            return Err(WinUpdateError::invalid_state(self.staging.path()));
        }
        let staging = self.staging.path();
        let intent = path_present(&staging.join("commit.part"))?;
        let committed = path_present(&staging.join(COMMIT))?;
        Ok(if committed {
            CommitBoundary::Committed
        } else if intent {
            CommitBoundary::Intent
        } else {
            CommitBoundary::None
        })
    }

    fn commit_record_with(
        &self,
        still_eligible: impl Fn() -> Result<bool, WinUpdateError>,
        after_sync: impl FnOnce(),
    ) -> Result<(), WinUpdateError> {
        if self.observe(None)? != Outcome::NewInPlace(None) || !still_eligible()? {
            return Err(WinUpdateError::invalid_state(&self.target));
        }
        let pending = self.staging.path().join("commit.part");
        let commit = self.staging.path().join(COMMIT);
        write_record(&pending, &self.record)?;
        after_sync();
        if !still_eligible()? {
            return Err(WinUpdateError::invalid_state(&self.target));
        }
        move_file_without_replace(&pending, &commit)
            .map_err(|source| WinUpdateError::io(&commit, source))?;
        verify_record(&commit, &self.record)
    }

    fn pending(&self) -> Result<File, WinUpdateError> {
        self.directory.recheck()?;
        self.staging.recheck()?;
        if self.directory.id() != self.record.parent || self.staging.id() != self.record.directory {
            return Err(WinUpdateError::invalid_state(self.staging.path()));
        }
        require_missing(&self.staging.path().join(COMMIT))?;
        // A torn commit intent is ambiguous. Leave both images intact.
        require_missing(&self.staging.path().join("commit.part"))?;
        verify_record(&self.staging.path().join(JOURNAL), &self.record)?;
        let mut recovery = image::open(&self.recovery, FILE_SHARE_READ, false)?;
        if image::identify(&mut recovery, &self.recovery)? != self.record.recovery {
            return Err(WinUpdateError::unsafe_path(&self.recovery));
        }
        Ok(recovery)
    }

    #[cfg(test)]
    pub(super) fn fixture(
        directory: &'a Directory,
        staging: &'a Directory,
        target: &str,
        candidate: &str,
    ) -> Result<Self, WinUpdateError> {
        Self::fixture_with_id(directory, staging, target, candidate, [1; 16])
    }

    #[cfg(test)]
    pub(super) fn fixture_with_id(
        directory: &'a Directory,
        staging: &'a Directory,
        target: &str,
        candidate: &str,
        transaction: [u8; 16],
    ) -> Result<Self, WinUpdateError> {
        let old = observe_image(&directory.path().join(target))?
            .ok_or_else(|| WinUpdateError::invalid_state(directory.path()))?;
        let new = observe_image(&staging.path().join(candidate))?
            .ok_or_else(|| WinUpdateError::invalid_state(staging.path()))?;
        Self::prepare(directory, staging, target, candidate, transaction, old, new)
    }

    #[cfg(test)]
    pub(super) fn recovery(&self) -> &Path {
        &self.recovery
    }

    #[cfg(test)]
    pub(super) fn observe_injected(&self, code: i32) -> Result<Outcome, WinUpdateError> {
        self.observe(Some(code))
    }
}

impl Controlled<'_, '_> {
    fn replace_after_exit(
        &mut self,
        old: &OldProcess,
        replace: impl FnOnce(&Transaction<'_>) -> Result<Outcome, WinUpdateError>,
    ) -> Result<Outcome, WinUpdateError> {
        self.tx.check_gate(&self.gate)?;
        if self.replacement_result.is_some() {
            return Err(WinUpdateError::invalid_state(&self.tx.target));
        }
        if !old.authorized_exit(self.tx.record.old, self.tx.record.transaction, &self.gate)? {
            return Ok(Outcome::NotAuthorized);
        }
        // Never retry an ambiguous attempt, including any I/O/observation error.
        self.replacement_result = Some(Outcome::Uncertain);
        let outcome = replace(self.tx)?;
        self.replacement_result = Some(outcome);
        Ok(outcome)
    }

    #[cfg(not(test))]
    pub(super) fn replace(
        &mut self,
        old: &OldProcess,
        updater: &AppUpdater,
        handoff: &VerifiedHandoff,
    ) -> Result<Outcome, WinUpdateError> {
        self.replace_after_exit(old, |tx| {
            if handoff.staged_path().as_os_str() != tx.candidate.as_os_str() {
                return Err(WinUpdateError::unsafe_path(&tx.candidate));
            }
            let confirmed = handoff.candidate();
            let mut pinned = image::open(&tx.target, FILE_SHARE_READ, false)?;
            if image::identify(&mut pinned, &tx.target)? != tx.record.old {
                return Err(WinUpdateError::unsafe_path(&tx.target));
            }
            let version_error = |source: Box<dyn std::error::Error + Send + Sync>| {
                WinUpdateError::InstalledVersion {
                    path: tx.target.clone(),
                    source,
                }
            };
            let version = executable_product_version(&tx.target)
                .map_err(|source| version_error(Box::new(source)))?;
            let installed = format!("v{version}")
                .parse()
                .map_err(|source| version_error(Box::new(source)))?;
            updater
                .with_post_exit_authorization(confirmed.signed_feed(), installed, |candidate| {
                    if !confirmed.same_authorized_release(candidate) {
                        return Err(WinUpdateError::Authorization(
                            AppUpdateError::AuthorizationChanged,
                        ));
                    }
                    if tx.candidate.file_name() != Some(OsStr::new(candidate.asset_name()))
                        || tx.record.new.len != candidate.size()
                        || tx.record.new.digest != *candidate.sha256()
                    {
                        return Err(WinUpdateError::unsafe_path(&tx.candidate));
                    }
                    drop(pinned);
                    tx.replace_verified()
                })
                .map_err(WinUpdateError::Authorization)?
        })
    }

    #[cfg(test)]
    pub(super) fn replace_fixture(&mut self, old: &OldProcess) -> Result<Outcome, WinUpdateError> {
        self.replace_after_exit(old, |tx| tx.replace_verified())
    }

    #[cfg(test)]
    pub(super) fn replace_partial_fixture(
        &mut self,
        old: &OldProcess,
        simulate: impl FnOnce(),
    ) -> Result<Outcome, WinUpdateError> {
        self.replace_after_exit(old, |tx| {
            simulate();
            tx.observe(Some(1177))
        })
    }

    /// Production replacement after a confirmed old-process exit. The caller supplies the
    /// already verified old-exit proof values and performs the read-only authorization recheck
    /// inside `authorize` while the updater state lock is held through `ReplaceFileW`. Any
    /// closure failure leaves the attempt marked uncertain; ambiguous attempts are never retried.
    pub(super) fn replace_confirmed<E>(
        &mut self,
        transaction: [u8; 16],
        old: Image,
        authorize: impl FnOnce(&Transaction<'_>) -> Result<Outcome, E>,
    ) -> Result<Result<Outcome, E>, WinUpdateError> {
        self.tx.check_gate(&self.gate)?;
        if self.replacement_result.is_some() {
            return Err(WinUpdateError::invalid_state(&self.tx.target));
        }
        if transaction != self.tx.record.transaction || old != self.tx.record.old {
            return Ok(Ok(Outcome::NotAuthorized));
        }
        self.replacement_result = Some(Outcome::Uncertain);
        match authorize(self.tx) {
            Ok(outcome) => {
                self.replacement_result = Some(outcome);
                Ok(Ok(outcome))
            }
            Err(error) => Ok(Err(error)),
        }
    }

    /// Launch the verified new target image as a read-only trial from its exact original path
    /// and working directory. The trial control uses a fresh nonzero nonce, zero feed length and
    /// the transaction's images; the child receives only the restricted bootstrap slots. The
    /// `limit` is a finite monotonic total budget from launch; production supplies 60 seconds.
    pub(super) fn launch_trial(&mut self, limit: Duration) -> Result<(), WinUpdateError> {
        self.launch_trial_mode(limit, false)
    }

    /// Test-only launch that forces post-spawn path validation to fail while the process is
    /// alive, proving the trial remains tracked rather than being treated as unlaunched.
    #[cfg(test)]
    pub(super) fn launch_trial_failing_validation_fixture(
        &mut self,
        limit: Duration,
    ) -> Result<(), WinUpdateError> {
        self.launch_trial_mode(limit, true)
    }

    fn launch_trial_mode(
        &mut self,
        limit: Duration,
        fail_after_spawn: bool,
    ) -> Result<(), WinUpdateError> {
        let _ = fail_after_spawn;
        if self.recovery_attempted
            || self.trial_run.is_some()
            || self.replacement_result != Some(Outcome::NewInPlace(None))
        {
            return Err(WinUpdateError::invalid_state(&self.tx.target));
        }
        #[cfg(test)]
        if self.trial.is_some() {
            return Err(WinUpdateError::invalid_state(&self.tx.target));
        }
        self.tx.check_gate(&self.gate)?;
        if self.tx.observe(None)? != Outcome::NewInPlace(None) {
            return Err(WinUpdateError::invalid_state(&self.tx.target));
        }
        let target = self
            .tx
            .target
            .to_str()
            .ok_or_else(|| WinUpdateError::unsafe_path(&self.tx.target))?
            .to_owned();
        let pinned = PinnedImage::open(
            self.tx.directory,
            self.tx.target_name()?,
            self.tx.record.new,
        )
        .map_err(map_preflight_error)?;
        let nonce = random_trial_nonce()?;
        let control = Control {
            schema: CONTROL_SCHEMA,
            role: Role::Trial,
            transaction: self.tx.record.transaction,
            nonce,
            target,
            old: self.tx.record.old,
            new: self.tx.record.new,
            feed_len: 0,
        };
        let deadline = Instant::now()
            .checked_add(limit)
            .ok_or(WinUpdateError::Unavailable("invalid trial deadline"))?;
        let channels = TrialChannels::create().map_err(map_trial_bootstrap)?;
        channels.publish(&control).map_err(map_trial_bootstrap)?;
        #[cfg(test)]
        let launched = if fail_after_spawn {
            channels.launch_trial_failing_validation(&pinned, &self.gate)
        } else {
            channels.launch_trial(&pinned, &self.gate)
        };
        #[cfg(not(test))]
        let launched = channels.launch_trial(&pinned, &self.gate);
        drop(pinned);
        let handoff = match launched {
            Ok(handoff) => handoff,
            Err(TrialLaunchError::BeforeSpawn(error)) => {
                return Err(map_trial_bootstrap(error));
            }
            Err(TrialLaunchError::Spawned { handoff, error }) => {
                // The process exists and may be running: retain it so rollback waits for
                // proven exit (or stays pending) before touching the target.
                self.install_trial_run(*handoff, control.transaction, nonce, deadline);
                return Err(map_trial_bootstrap(error));
            }
        };
        self.install_trial_run(handoff, control.transaction, nonce, deadline);
        Ok(())
    }

    fn install_trial_run(
        &mut self,
        handoff: TrialHandoff,
        transaction: [u8; 16],
        nonce: [u8; 16],
        deadline: Instant,
    ) {
        self.trial_run = Some(TrialRun {
            process: handoff.process,
            channels: handoff.channels,
            transaction,
            nonce,
            deadline,
            ready: false,
        });
    }

    /// Wait for the trial status event or process exit up to the launch budget. Process exit
    /// has priority; a status frame at or after the deadline is treated as timeout. Frames are
    /// accepted only when canonical, role Trial, matching transaction/nonce and sequence 1.
    pub(super) fn wait_trial(&mut self) -> Result<TrialReport, WinUpdateError> {
        self.tx.check_gate(&self.gate)?;
        let trial = self
            .trial_run
            .as_mut()
            .ok_or_else(|| WinUpdateError::invalid_state(&self.tx.target))?;
        if trial.ready {
            return Err(WinUpdateError::invalid_state(&self.tx.target));
        }
        let progress = wait_trial_progress(
            &trial.process,
            trial.channels.trial_status(),
            trial.deadline,
        )
        .map_err(map_trial_bootstrap)?;
        match progress {
            TrialProgress::Exited(code) => Ok(TrialReport::Exited(code)),
            TrialProgress::Timeout => Ok(TrialReport::Timeout),
            TrialProgress::Status => {
                let Ok(frame) =
                    read_trial_status(trial.channels.status(), trial.transaction, trial.nonce)
                else {
                    return Ok(TrialReport::Invalid);
                };
                match frame.kind {
                    Kind::TrialReady if frame.code == 0 => {
                        trial.ready = true;
                        Ok(TrialReport::Ready)
                    }
                    Kind::TrialRejected => Ok(TrialReport::Rejected(frame.code)),
                    Kind::TrialFailed => Ok(TrialReport::Failed(frame.code)),
                    _ => Ok(TrialReport::Invalid),
                }
            }
        }
    }

    /// Wait, bounded by the original launch deadline, for a launched trial to exit. Returns
    /// `None` when the deadline elapses while the process is still alive. Never terminates it.
    pub(super) fn wait_trial_exit(&self) -> Result<Option<u32>, WinUpdateError> {
        let Some(trial) = &self.trial_run else {
            return Ok(None);
        };
        self.tx.check_gate(&self.gate)?;
        let remaining = trial.deadline.saturating_duration_since(Instant::now());
        trial.process.wait(remaining)
    }

    pub(super) fn trial_life(&self) -> Result<TrialLife, WinUpdateError> {
        let Some(trial) = &self.trial_run else {
            return Ok(TrialLife::NotLaunched);
        };
        if trial.process.image() != self.tx.record.new {
            return Err(WinUpdateError::unsafe_path(&self.tx.target));
        }
        Ok(match trial.process.wait(Duration::ZERO)? {
            Some(code) => TrialLife::Exited(code),
            None => TrialLife::Alive,
        })
    }

    fn trial_may_commit(&self) -> Result<bool, WinUpdateError> {
        let Some(trial) = &self.trial_run else {
            return Ok(false);
        };
        if !trial.ready || trial.process.image() != self.tx.record.new {
            return Ok(false);
        }
        Ok(trial.process.wait(Duration::ZERO)?.is_none() && Instant::now() < trial.deadline)
    }

    /// Production commit: only a ready, still-running, matching trial inside its monotonic
    /// deadline, with the target still the new image, the gate still held and a valid
    /// journal/recovery copy may write `commit.part`, sync, recheck eligibility, rename without
    /// replace to `committed.json` and verify the durable record. No test callbacks are used.
    pub(super) fn record_commit(&self) -> Result<(), WinUpdateError> {
        self.tx.check_gate(&self.gate)?;
        self.tx
            .commit_record_with(|| self.trial_may_commit(), || {})
    }

    /// Signal the trial that the durable commit exists. The commit record is verified first;
    /// callers must not roll back a committed transaction when this signal fails.
    pub(super) fn acknowledge_trial(&self) -> Result<(), WinUpdateError> {
        self.tx.check_gate(&self.gate)?;
        let Some(trial) = &self.trial_run else {
            return Err(WinUpdateError::invalid_state(&self.tx.target));
        };
        self.tx.staging.recheck()?;
        require_missing(&self.tx.staging.path().join("commit.part"))?;
        verify_record(&self.tx.staging.path().join(COMMIT), &self.tx.record)?;
        trial
            .channels
            .commit_receipt()
            .signal()
            .map_err(map_trial_bootstrap)
    }

    pub(super) fn commit_boundary(&self) -> Result<CommitBoundary, WinUpdateError> {
        self.tx.commit_boundary()
    }

    pub(super) fn take_trial_process(&mut self) -> Option<Child> {
        self.trial_run.take().map(|trial| trial.process)
    }

    fn trial_exited_for_rollback(&self) -> Result<bool, WinUpdateError> {
        if let Some(trial) = &self.trial_run {
            return trial.process.exited_trial(self.tx.record.new);
        }
        #[cfg(test)]
        if let Some(trial) = &self.trial {
            return trial.process.exited_trial(self.tx.record.new);
        }
        Ok(true)
    }

    /// Safe pre-commit rollback (design §8). Only callable while the exclusive gate is held and
    /// any launched trial has definitely exited. Never rolls back across `committed.json` or a
    /// torn `commit.part`; never overwrites unknown or newly arrived target files; preserves the
    /// recovery copy and journal on every failure.
    pub(super) fn restore_uncommitted(&mut self) -> Result<Outcome, WinUpdateError> {
        self.restore_uncommitted_with(|| {})
    }

    fn restore_uncommitted_with(
        &mut self,
        before_missing_move: impl FnOnce(),
    ) -> Result<Outcome, WinUpdateError> {
        self.tx.check_gate(&self.gate)?;
        if self.recovery_attempted {
            return Ok(Outcome::Uncertain);
        }
        if self.tx.commit_boundary()? != CommitBoundary::None {
            return Ok(Outcome::Uncertain);
        }
        if !self.trial_exited_for_rollback()? {
            return Ok(Outcome::TrialExitUnproven);
        }
        let outcome = self.tx.observe(None)?;
        match outcome {
            Outcome::OldIntact(None) => Ok(Outcome::OldIntact(None)),
            Outcome::NewInPlace(None) => {
                if !matches!(self.replacement_result, Some(Outcome::NewInPlace(_))) {
                    return Ok(Outcome::Uncertain);
                }
                self.recovery_attempted = true;
                self.tx.restore_known_new()
            }
            Outcome::Missing(None) => {
                if !matches!(
                    self.replacement_result,
                    Some(Outcome::NewInPlace(_) | Outcome::Missing(_))
                ) {
                    return Ok(Outcome::Uncertain);
                }
                self.recovery_attempted = true;
                self.tx
                    .restore_verified(Outcome::Missing(None), before_missing_move)
            }
            _ => Ok(Outcome::Uncertain),
        }
    }

    #[cfg(test)]
    pub(super) fn restore_uncommitted_racing_fixture(
        &mut self,
        arrive: impl FnOnce(),
    ) -> Result<Outcome, WinUpdateError> {
        self.restore_uncommitted_with(arrive)
    }

    #[cfg(test)]
    pub(super) fn launch_fixture(
        &mut self,
        release: &Event,
        hold_for_receipt: bool,
        limit: Duration,
    ) -> Result<(), WinUpdateError> {
        if self.recovery_attempted
            || self.trial.is_some()
            || self.replacement_result != Some(Outcome::NewInPlace(None))
        {
            return Err(WinUpdateError::invalid_state(&self.tx.target));
        }
        self.tx.check_gate(&self.gate)?;
        if self.tx.observe(None)? != Outcome::NewInPlace(None) {
            return Err(WinUpdateError::invalid_state(&self.tx.target));
        }
        let mut pinned = image::open(&self.tx.target, FILE_SHARE_READ, false)?;
        if image::identify(&mut pinned, &self.tx.target)? != self.tx.record.new {
            return Err(WinUpdateError::unsafe_path(&self.tx.target));
        }
        let ready = Event::new()?;
        let receipt = hold_for_receipt.then(Event::new).transpose()?;
        let started = Instant::now();
        let process = super::peer::spawn_trial_fixture(
            self.tx.directory,
            self.tx.target_name()?,
            &self.gate,
            &ready,
            release,
            receipt.as_ref(),
        )?;
        self.trial = Some(FixtureTrial {
            process,
            ready,
            receipt,
            started,
            limit,
        });
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn wait_trial_fixture(
        &self,
        duration: Duration,
    ) -> Result<Option<u32>, WinUpdateError> {
        self.trial
            .as_ref()
            .ok_or_else(|| WinUpdateError::invalid_state(&self.tx.target))?
            .process
            .wait(duration)
    }

    #[cfg(test)]
    pub(super) fn wait_trial_ready_fixture(
        &self,
        duration: Duration,
    ) -> Result<bool, WinUpdateError> {
        self.trial
            .as_ref()
            .ok_or_else(|| WinUpdateError::invalid_state(&self.tx.target))?
            .ready
            .wait(duration)
    }

    #[cfg(test)]
    fn fixture_may_commit(&self) -> Result<bool, WinUpdateError> {
        let Some(trial) = &self.trial else {
            return Ok(false);
        };
        // Observe readiness first, then check process exit and the immutable
        // monotonic deadline so a ready-but-exited (or late) trial cannot commit.
        Ok(trial.ready.wait(Duration::ZERO)?
            && !trial.process.exited_trial(self.tx.record.new)?
            && trial.started.elapsed() < trial.limit)
    }

    pub(super) fn restore(&mut self) -> Result<Outcome, WinUpdateError> {
        self.restore_with(|| {})
    }

    fn restore_with(
        &mut self,
        before_no_replace: impl FnOnce(),
    ) -> Result<Outcome, WinUpdateError> {
        self.tx.check_gate(&self.gate)?;
        let outcome = self.tx.observe(None)?;
        if self.recovery_attempted {
            return Ok(Outcome::Uncertain);
        }
        match outcome {
            Outcome::NewInPlace(None) => {
                if !matches!(self.replacement_result, Some(Outcome::NewInPlace(_))) {
                    return Ok(Outcome::Uncertain);
                }
                // ReplaceFileW cannot condition rollback on the verified file ID.
                // Do not mutate either path in the product build, even after exit.
                #[cfg(not(test))]
                {
                    self.recovery_attempted = true;
                    return Ok(Outcome::RollbackUnprotected);
                }
                #[cfg(test)]
                if !self.trial_exited()? {
                    return Ok(Outcome::TrialExitUnproven);
                }
            }
            Outcome::Missing(None) => {
                // Only recover a missing target positively observed by this
                // authorized replacement attempt. Loss after any other state
                // (including a launched trial) is not authority to recover.
                if !matches!(self.replacement_result, Some(Outcome::Missing(_))) {
                    return Ok(Outcome::Uncertain);
                }
                #[cfg(test)]
                if self.trial.is_some() {
                    return Ok(Outcome::Uncertain);
                }
            }
            _ => return Ok(outcome),
        }
        self.recovery_attempted = true;
        self.tx.restore_verified(outcome, before_no_replace)
    }

    #[cfg(test)]
    fn trial_exited(&self) -> Result<bool, WinUpdateError> {
        match &self.trial {
            Some(trial) => trial.process.exited_trial(self.tx.record.new),
            None => Ok(false),
        }
    }

    #[cfg(test)]
    pub(super) fn restore_racing_fixture(
        &mut self,
        arrive: impl FnOnce(),
    ) -> Result<Outcome, WinUpdateError> {
        self.restore_with(arrive)
    }

    #[cfg(test)]
    pub(super) fn record_commit_fixture(
        &self,
        after_sync: impl FnOnce(),
    ) -> Result<(), WinUpdateError> {
        self.tx.check_gate(&self.gate)?;
        self.tx
            .commit_record_with(|| self.fixture_may_commit(), after_sync)
    }

    #[cfg(test)]
    pub(super) fn acknowledge_trial_fixture(&self) -> Result<(), WinUpdateError> {
        self.tx.check_gate(&self.gate)?;
        let staging = self.tx.staging.path();
        self.tx.staging.recheck()?;
        require_missing(&staging.join("commit.part"))?;
        verify_record(&staging.join(COMMIT), &self.tx.record)?;
        if !self.fixture_may_commit()? {
            return Err(WinUpdateError::invalid_state(&self.tx.target));
        }
        self.fixture_receipt()?.signal()
    }

    #[cfg(test)]
    pub(super) fn trial_received_fixture(&self) -> Result<bool, WinUpdateError> {
        self.fixture_receipt()?.wait(Duration::ZERO)
    }

    #[cfg(test)]
    fn fixture_receipt(&self) -> Result<&Event, WinUpdateError> {
        self.trial
            .as_ref()
            .and_then(|trial| trial.receipt.as_ref())
            .ok_or_else(|| WinUpdateError::invalid_state(&self.tx.target))
    }
}

fn same_bytes(a: &Image, b: &Image) -> bool {
    a.len == b.len && a.digest == b.digest
}

fn path_present(path: &Path) -> Result<bool, WinUpdateError> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(source) if source.raw_os_error() == Some(2) => Ok(false),
        Err(source) => Err(WinUpdateError::io(path, source)),
    }
}

fn random_trial_nonce() -> Result<[u8; 16], WinUpdateError> {
    for _ in 0..8 {
        let mut nonce = [0u8; 16];
        OsRng
            .try_fill_bytes(&mut nonce)
            .map_err(|_| WinUpdateError::Unavailable("cannot generate a trial nonce"))?;
        if nonce != [0u8; 16] {
            return Ok(nonce);
        }
    }
    Err(WinUpdateError::Unavailable(
        "cannot generate a nonzero trial nonce",
    ))
}

fn map_preflight_error(error: PreflightError) -> WinUpdateError {
    match error {
        PreflightError::Windows(error) => error,
        PreflightError::Timeout => WinUpdateError::HandoffTimeout,
        _ => WinUpdateError::Unavailable("trial launch validation failed"),
    }
}

fn map_trial_bootstrap(error: BootstrapError) -> WinUpdateError {
    match error {
        BootstrapError::Timeout => WinUpdateError::HandoffTimeout,
        BootstrapError::Windows(error) => error,
        BootstrapError::FrameMagic
        | BootstrapError::FrameProtocol
        | BootstrapError::FrameRole
        | BootstrapError::FrameKind
        | BootstrapError::FrameRoleKind
        | BootstrapError::FrameCode
        | BootstrapError::FrameSequence
        | BootstrapError::FrameReserved
        | BootstrapError::FrameLength
        | BootstrapError::FrameMismatch => WinUpdateError::HandshakeInvalid,
        _ => WinUpdateError::Unavailable("trial bootstrap transport failed"),
    }
}

fn require_missing(path: &Path) -> Result<(), WinUpdateError> {
    match fs::symlink_metadata(path) {
        Err(source) if source.raw_os_error() == Some(2) => Ok(()),
        Err(source) => Err(WinUpdateError::io(path, source)),
        Ok(_) => Err(WinUpdateError::invalid_state(path)),
    }
}

fn observe_image(path: &Path) -> Result<Option<Image>, WinUpdateError> {
    match image::read_file(path) {
        Ok(mut file) => image::identify(&mut file, path).map(Some),
        Err(WinUpdateError::Io { source, .. }) if source.raw_os_error() == Some(2) => Ok(None),
        Err(error) => Err(error),
    }
}

fn require_image(path: &Path, expected: &Image) -> Result<File, WinUpdateError> {
    let mut file = image::read_file(path)?;
    if image::identify(&mut file, path)? != *expected {
        return Err(WinUpdateError::unsafe_path(path));
    }
    Ok(file)
}

fn new_file(path: &Path) -> Result<File, WinUpdateError> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|source| WinUpdateError::io(path, source))
}

fn write_new(path: &Path, bytes: &[u8]) -> Result<(), WinUpdateError> {
    let mut file = new_file(path)?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|source| WinUpdateError::io(path, source))
}

fn copy_to_new(source: &mut File, from: &Path, to: &Path) -> Result<(), WinUpdateError> {
    source
        .rewind()
        .map_err(|error| WinUpdateError::io(from, error))?;
    let mut file = new_file(to)?;
    io::copy(source, &mut file)
        .and_then(|_| file.sync_all())
        .map_err(|error| WinUpdateError::io(to, error))?;
    Ok(())
}

fn write_record(path: &Path, record: &Record) -> Result<(), WinUpdateError> {
    let bytes =
        serde_json::to_vec(record).map_err(|source| WinUpdateError::record(path, source))?;
    write_new(path, &bytes)
}

fn verify_record(path: &Path, expected: &Record) -> Result<(), WinUpdateError> {
    let file = image::open(path, FILE_SHARE_READ, false)?;
    if image::inspect(&file, path, false)?.volume != expected.directory.volume {
        return Err(WinUpdateError::unsafe_path(path));
    }
    let mut bytes = Vec::new();
    file.take(RECORD_MAX + 1)
        .read_to_end(&mut bytes)
        .map_err(|source| WinUpdateError::io(path, source))?;
    if bytes.len() as u64 > RECORD_MAX {
        return Err(WinUpdateError::invalid_state(path));
    }
    let actual: Record =
        serde_json::from_slice(&bytes).map_err(|source| WinUpdateError::record(path, source))?;
    if actual != *expected {
        return Err(WinUpdateError::invalid_state(path));
    }
    Ok(())
}

fn replace_file(target: &Path, replacement: &Path, backup: &Path) -> io::Result<()> {
    let (target, replacement, backup) = (
        wide(target.as_os_str()),
        wide(replacement.as_os_str()),
        wide(backup.as_os_str()),
    );
    // SAFETY: fixed same-volume paths, with NUL-terminated buffers alive for the call;
    // reserved arguments are null. Flags zero require successful ACL merging.
    if unsafe {
        ReplaceFileW(
            target.as_ptr(),
            replacement.as_ptr(),
            backup.as_ptr(),
            0,
            ptr::null(),
            ptr::null(),
        )
    } == 0
    {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
