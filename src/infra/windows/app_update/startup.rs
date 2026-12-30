//! Normal-startup transaction classification, native recovery notices and restricted cleanup.
//!
//! Every path is derived from the current executable name and pinned target directory. Records
//! are read through the fixed staging directory and never supply paths or authority. Unknown
//! files, directories and reparse points are always preserved.

use std::{
    fs,
    path::{Path, PathBuf},
};

use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;

use super::{
    HELPER_NAME, WinUpdateError,
    access::User,
    gate::Gate,
    image::{self, Directory, Image, MAX_IMAGE},
    transaction::{self, Record},
};

const COMMIT_PART: &str = "commit.part";
const CANDIDATE_PART: &str = "candidate.part";
const INSTRUCTION_PREFIX: &str = "browser-harbor-update-recovery-";

/// Pinned target context handed from normal startup. All staging and instruction paths are
/// derived from `directory` and `name`, never from a record or command line.
pub(super) struct StartupContext<'a> {
    pub(super) path: &'a Path,
    pub(super) name: &'a str,
    pub(super) directory: &'a Directory,
    pub(super) user: &'a User,
}

impl StartupContext<'_> {
    fn staging_path(&self) -> PathBuf {
        self.directory
            .path()
            .join(format!(".browser-harbor-update-{}", Gate::key(self.name)))
    }

    fn recovery_path(&self) -> PathBuf {
        self.staging_path().join(transaction::RECOVERY)
    }

    fn instruction_path(&self) -> PathBuf {
        self.directory
            .path()
            .join(format!("{INSTRUCTION_PREFIX}{}.txt", Gate::key(self.name)))
    }
}

/// Outcome after the shared startup gate was acquired.
pub(super) enum SharedGateOutcome {
    Normal { notice: Option<String> },
    RecoveryRequired(RecoveryNotice),
}

/// Outcome when the exclusive update gate is held by a helper, trial or handoff.
pub(super) enum BusyGateOutcome {
    ExistingInstance,
    UpdateInProgress(UpdateInProgressNotice),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RecoveryNoticeReason {
    UnresolvedState,
    InvalidRecord,
    CommitIntentPresent,
    RecoveryMismatch,
    CommittedTargetMismatch,
    PendingRecoveryMismatch,
    PendingTargetNewUnconfirmed,
    PendingTargetMissing,
    PendingTargetUnknown,
    TargetUnsafe,
    UnexpectedStagingContent,
    UnsafeStagingState,
}

impl RecoveryNoticeReason {
    fn chinese(self) -> &'static str {
        match self {
            Self::UnresolvedState => "检测到上次更新遗留的未完成状态或无法识别的状态。",
            Self::InvalidRecord => "更新记录无法解码、校验失败或无效。",
            Self::CommitIntentPresent => "更新提交尚未完成（存在 commit.part）。",
            Self::RecoveryMismatch => "恢复副本缺失或与更新记录不一致。",
            Self::CommittedTargetMismatch => "已提交记录与原程序文件不一致，或原程序文件缺失。",
            Self::PendingRecoveryMismatch => "待确认更新的恢复副本缺失或与更新记录不一致。",
            Self::PendingTargetNewUnconfirmed => "新版本尚未确认。",
            Self::PendingTargetMissing => "上次更新未完成，且原程序文件缺失。",
            Self::PendingTargetUnknown => {
                "上次更新未完成，原程序文件不是已知的旧版或新版；字节或文件身份无法识别。"
            }
            Self::TargetUnsafe => {
                "原程序文件无法安全识别（可能是重解析点、硬链接或文件身份已变化）。"
            }
            Self::UnexpectedStagingContent => "暂存目录中存在无法识别或未验证的文件。",
            Self::UnsafeStagingState => {
                "无法安全地固定或验证暂存目录（路径、权限、卷或重解析点检查失败）。"
            }
        }
    }

    fn english(self) -> &'static str {
        match self {
            Self::UnresolvedState => {
                "Found an unresolved state or unrecognized state from a previous update."
            }
            Self::InvalidRecord => "The update record is invalid or could not be verified.",
            Self::CommitIntentPresent => {
                "An update commit was interrupted (commit.part is present)."
            }
            Self::RecoveryMismatch => {
                "The recovery copy is missing or does not match the update record."
            }
            Self::CommittedTargetMismatch => {
                "The committed record does not match the current executable, or the executable is missing."
            }
            Self::PendingRecoveryMismatch => {
                "The pending update's recovery copy is missing or does not match the update record."
            }
            Self::PendingTargetNewUnconfirmed => "The new version has not been confirmed.",
            Self::PendingTargetMissing => {
                "The previous update was not completed and the original executable file is missing."
            }
            Self::PendingTargetUnknown => {
                "The previous update was not completed and the executable is neither the known old nor new image; its bytes or file identity are unrecognized."
            }
            Self::TargetUnsafe => {
                "The current executable cannot be safely identified (possible reparse point, hard link or identity change)."
            }
            Self::UnexpectedStagingContent => {
                "The staging directory contains unrecognized or unverified files."
            }
            Self::UnsafeStagingState => {
                "The staging directory could not be safely pinned or verified (path, permissions, volume or reparse check failed)."
            }
        }
    }
}

/// Native recovery notice shown before configuration or graphics initialization. It contains
/// only derived paths, the target name, the fixed recovery copy path and (when a record is
/// valid) the expected recovery SHA-256. It never carries feed bytes, signatures or keys.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryNotice {
    reason: RecoveryNoticeReason,
    target_name: Option<String>,
    target_path: Option<PathBuf>,
    staging_path: Option<PathBuf>,
    recovery_path: Option<PathBuf>,
    recovery_sha256: Option<String>,
    instruction_path: Option<PathBuf>,
}

impl RecoveryNotice {
    fn full(
        context: &StartupContext<'_>,
        reason: RecoveryNoticeReason,
        recovery_digest: Option<[u8; 32]>,
    ) -> Self {
        Self {
            reason,
            target_name: Some(context.name.to_owned()),
            target_path: Some(context.path.to_path_buf()),
            staging_path: Some(context.staging_path()),
            recovery_path: Some(context.recovery_path()),
            recovery_sha256: recovery_digest.map(hex::encode),
            instruction_path: Some(context.instruction_path()),
        }
    }

    pub(super) fn unresolved_path(path: &Path) -> Self {
        Self {
            reason: RecoveryNoticeReason::UnresolvedState,
            target_name: None,
            target_path: None,
            staging_path: Some(path.to_path_buf()),
            recovery_path: None,
            recovery_sha256: None,
            instruction_path: None,
        }
    }

    pub fn target_path(&self) -> Option<&Path> {
        self.target_path.as_deref()
    }

    pub fn target_name(&self) -> Option<&str> {
        self.target_name.as_deref()
    }

    pub fn staging_path(&self) -> Option<&Path> {
        self.staging_path.as_deref()
    }

    pub fn recovery_path(&self) -> Option<&Path> {
        self.recovery_path.as_deref()
    }

    pub fn recovery_sha256(&self) -> Option<&str> {
        self.recovery_sha256.as_deref()
    }

    pub fn instruction_path(&self) -> Option<&Path> {
        self.instruction_path.as_deref()
    }

    /// Bilingual native notice text. Paths are derived from the pinned target and fixed file
    /// names only; no secret, feed, signature or transaction identifier is rendered.
    pub fn message(&self) -> String {
        let target = match (&self.target_path, &self.target_name) {
            (Some(path), Some(name)) => {
                format!("{}（文件名 / file name: {name}）", path.display())
            }
            (Some(path), None) => path.display().to_string(),
            (None, Some(name)) => format!("（文件名 / file name: {name}）"),
            (None, None) => "（未知 / unknown）".to_owned(),
        };
        let staging = self
            .staging_path
            .as_deref()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "（未知 / unknown）".to_owned());
        let recovery = self
            .recovery_path
            .as_deref()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "（未知 / unknown）".to_owned());
        let sha = self
            .recovery_sha256
            .as_deref()
            .unwrap_or("无有效记录 / not available (no valid record)");
        let instruction = self
            .instruction_path
            .as_deref()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "（未知 / unknown）".to_owned());
        format!(
            "Browser Harbor 检测到上次自更新处于未确认或无法验证的状态，为避免覆盖或改写任何文件，程序不会启动。\n\
原因：{zh}\n\
原程序：{target}\n\
暂存目录：{staging}\n\
恢复副本：{recovery}\n\
恢复副本 SHA-256：{sha}\n\
恢复指引：{instruction}\n\n\
请先关闭所有相关 Browser Harbor 进程。\n\
请核对恢复副本的 SHA-256 与上述值一致。\n\
仅在恢复副本校验通过后，将恢复副本复制回原程序名称和原目录；如果原目录中已存在不认识的同名文件，请停止，不要覆盖。\n\
不要在暂存目录中直接运行恢复副本或备份文件。\n\n\
Browser Harbor found an unconfirmed or unverifiable self-update state and will not start to avoid overwriting or modifying any file.\n\
Reason: {en}\n\
Original executable: {target}\n\
Staging directory: {staging}\n\
Recovery copy: {recovery}\n\
Recovery SHA-256: {sha}\n\
Recovery instructions: {instruction}\n\n\
Close all related Browser Harbor processes first.\n\
Verify that the recovery copy SHA-256 matches the value above.\n\
Only copy the verified recovery copy back to the original filename in the original directory without overwriting any unrecognized file. Stop if an unrecognized file already exists at that name.\n\
Do not run the recovery copy or backup file in place.",
            zh = self.reason.chinese(),
            en = self.reason.english(),
        )
    }
}

impl std::fmt::Display for RecoveryNotice {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message())
    }
}

/// Native notice shown when the exclusive update gate is held by an unfinished helper/trial.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UpdateInProgressNotice;

impl UpdateInProgressNotice {
    pub fn message(&self) -> String {
        "Browser Harbor 更新正在验证或未完成。请先关闭未响应的 Browser Harbor 进程，等待相关窗口退出后再启动。\n\nBrowser Harbor update verification or an unfinished update is in progress. Close any unresponsive Browser Harbor process, wait for related windows to exit, then start again.".to_owned()
    }
}

impl std::fmt::Display for UpdateInProgressNotice {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message())
    }
}

/// Read-only classification when the shared gate cannot be opened. Only an absent or empty
/// staging directory is treated as a normal existing instance; any transaction or unknown
/// content shows the in-progress notice instead of loading configuration.
pub(super) fn classify_busy_gate(context: &StartupContext<'_>) -> BusyGateOutcome {
    let staging = match open_staging(context) {
        Ok(Some(staging)) => staging,
        Ok(None) => return BusyGateOutcome::ExistingInstance,
        Err(_) => return BusyGateOutcome::UpdateInProgress(UpdateInProgressNotice),
    };
    match fs::read_dir(staging.path()) {
        Ok(mut entries) => match entries.next() {
            None => BusyGateOutcome::ExistingInstance,
            Some(_) => BusyGateOutcome::UpdateInProgress(UpdateInProgressNotice),
        },
        Err(_) => BusyGateOutcome::UpdateInProgress(UpdateInProgressNotice),
    }
}

/// Classify the derived staging directory while the shared startup gate is held.
pub(super) fn classify_with_shared_gate(context: &StartupContext<'_>) -> SharedGateOutcome {
    let staging = match open_staging(context) {
        Ok(Some(staging)) => staging,
        Ok(None) => {
            return SharedGateOutcome::Normal { notice: None };
        }
        Err(_) => {
            return SharedGateOutcome::RecoveryRequired(RecoveryNotice::full(
                context,
                RecoveryNoticeReason::UnsafeStagingState,
                None,
            ));
        }
    };
    let committed_present = match path_present(&staging.path().join(transaction::COMMIT)) {
        Ok(present) => present,
        Err(_) => {
            return SharedGateOutcome::RecoveryRequired(RecoveryNotice::full(
                context,
                RecoveryNoticeReason::UnsafeStagingState,
                None,
            ));
        }
    };
    let pending_present = match path_present(&staging.path().join(transaction::JOURNAL)) {
        Ok(present) => present,
        Err(_) => {
            return SharedGateOutcome::RecoveryRequired(RecoveryNotice::full(
                context,
                RecoveryNoticeReason::UnsafeStagingState,
                None,
            ));
        }
    };
    let commit_part_present = match path_present(&staging.path().join(COMMIT_PART)) {
        Ok(present) => present,
        Err(_) => {
            return SharedGateOutcome::RecoveryRequired(RecoveryNotice::full(
                context,
                RecoveryNoticeReason::UnsafeStagingState,
                None,
            ));
        }
    };

    if committed_present {
        let record = match transaction::read_stored_record(
            context.directory,
            &staging,
            context.name,
            transaction::COMMIT,
        ) {
            Ok(record) => record,
            Err(_) => {
                return SharedGateOutcome::RecoveryRequired(RecoveryNotice::full(
                    context,
                    RecoveryNoticeReason::InvalidRecord,
                    None,
                ));
            }
        };
        let digest = record.recovery.digest;
        if commit_part_present {
            return SharedGateOutcome::RecoveryRequired(RecoveryNotice::full(
                context,
                RecoveryNoticeReason::CommitIntentPresent,
                Some(digest),
            ));
        }
        // A committed startup may have already deleted the recovery copy before failing to
        // delete the final committed record. Only a truly absent copy is tolerated; any
        // present but mismatched copy still requires manual recovery.
        let recovery_missing = match path_present(&staging.path().join(transaction::RECOVERY)) {
            Ok(present) => !present,
            Err(_) => {
                return SharedGateOutcome::RecoveryRequired(RecoveryNotice::full(
                    context,
                    RecoveryNoticeReason::UnsafeStagingState,
                    Some(digest),
                ));
            }
        };
        if !recovery_missing && transaction::verify_record_recovery(&staging, &record).is_err() {
            return SharedGateOutcome::RecoveryRequired(RecoveryNotice::full(
                context,
                RecoveryNoticeReason::RecoveryMismatch,
                Some(digest),
            ));
        }
        let pending_valid = if pending_present {
            match transaction::read_stored_record(
                context.directory,
                &staging,
                context.name,
                transaction::JOURNAL,
            ) {
                Ok(pending) => pending == record,
                Err(_) => false,
            }
        } else {
            true
        };
        if !pending_valid {
            return SharedGateOutcome::RecoveryRequired(RecoveryNotice::full(
                context,
                RecoveryNoticeReason::InvalidRecord,
                Some(digest),
            ));
        }
        return match observe_target(context) {
            TargetState::Image(image) if image == record.new => {
                let cleanup = cleanup_record_artifacts(
                    context,
                    &staging,
                    CleanupMode::Committed {
                        record: &record,
                        pending_present,
                    },
                );
                let notice = (!cleanup.complete)
                    .then(|| "更新已提交，但部分暂存文件未能清理，已保留以便下次重试".to_owned());
                SharedGateOutcome::Normal { notice }
            }
            TargetState::Image(_) | TargetState::Missing => {
                SharedGateOutcome::RecoveryRequired(RecoveryNotice::full(
                    context,
                    RecoveryNoticeReason::CommittedTargetMismatch,
                    Some(digest),
                ))
            }
            TargetState::Unusable => SharedGateOutcome::RecoveryRequired(RecoveryNotice::full(
                context,
                RecoveryNoticeReason::TargetUnsafe,
                Some(digest),
            )),
        };
    }

    if commit_part_present {
        let digest = if pending_present {
            transaction::read_stored_record(
                context.directory,
                &staging,
                context.name,
                transaction::JOURNAL,
            )
            .ok()
            .map(|record| record.recovery.digest)
        } else {
            None
        };
        return SharedGateOutcome::RecoveryRequired(RecoveryNotice::full(
            context,
            RecoveryNoticeReason::CommitIntentPresent,
            digest,
        ));
    }

    if pending_present {
        let record = match transaction::read_stored_record(
            context.directory,
            &staging,
            context.name,
            transaction::JOURNAL,
        ) {
            Ok(record) => record,
            Err(_) => {
                return SharedGateOutcome::RecoveryRequired(RecoveryNotice::full(
                    context,
                    RecoveryNoticeReason::InvalidRecord,
                    None,
                ));
            }
        };
        let digest = record.recovery.digest;
        // Restricted pending-old cleanup deletes the recovery copy before the final journal.
        // If that final delete failed, the next startup may finish only when the recovery copy
        // is truly absent and the target is the verified old image. A present mismatch, a
        // missing target, or an unconfirmed new target still requires manual recovery.
        let recovery_missing = match path_present(&staging.path().join(transaction::RECOVERY)) {
            Ok(present) => !present,
            Err(_) => {
                return SharedGateOutcome::RecoveryRequired(RecoveryNotice::full(
                    context,
                    RecoveryNoticeReason::UnsafeStagingState,
                    Some(digest),
                ));
            }
        };
        if !recovery_missing && transaction::verify_record_recovery(&staging, &record).is_err() {
            return SharedGateOutcome::RecoveryRequired(RecoveryNotice::full(
                context,
                RecoveryNoticeReason::PendingRecoveryMismatch,
                Some(digest),
            ));
        }
        return match observe_target(context) {
            TargetState::Image(image) if image == record.old => {
                let cleanup = cleanup_record_artifacts(
                    context,
                    &staging,
                    CleanupMode::PendingOld { record: &record },
                );
                let mut notice = "上次更新未完成，已使用原版本".to_owned();
                if !cleanup.complete {
                    notice.push_str("；部分临时文件未能清理，已保留以便下次重试");
                }
                SharedGateOutcome::Normal {
                    notice: Some(notice),
                }
            }
            TargetState::Image(image) if image == record.new => {
                SharedGateOutcome::RecoveryRequired(RecoveryNotice::full(
                    context,
                    RecoveryNoticeReason::PendingTargetNewUnconfirmed,
                    Some(digest),
                ))
            }
            TargetState::Image(_) => SharedGateOutcome::RecoveryRequired(RecoveryNotice::full(
                context,
                RecoveryNoticeReason::PendingTargetUnknown,
                Some(digest),
            )),
            TargetState::Missing => SharedGateOutcome::RecoveryRequired(RecoveryNotice::full(
                context,
                RecoveryNoticeReason::PendingTargetMissing,
                Some(digest),
            )),
            TargetState::Unusable => SharedGateOutcome::RecoveryRequired(RecoveryNotice::full(
                context,
                RecoveryNoticeReason::TargetUnsafe,
                Some(digest),
            )),
        };
    }

    match cleanup_no_record_artifacts(context, &staging) {
        NoRecordCleanup::Complete => SharedGateOutcome::Normal { notice: None },
        NoRecordCleanup::Incomplete => SharedGateOutcome::Normal {
            notice: Some("上次更新遗留的临时文件未能清理，已保留以便下次重试".to_owned()),
        },
        NoRecordCleanup::RecoveryRequired => {
            SharedGateOutcome::RecoveryRequired(RecoveryNotice::full(
                context,
                RecoveryNoticeReason::UnexpectedStagingContent,
                None,
            ))
        }
    }
}

fn open_staging(context: &StartupContext<'_>) -> Result<Option<Directory>, WinUpdateError> {
    let path = context.staging_path();
    match fs::symlink_metadata(&path) {
        Ok(_) => {}
        Err(source) if source.raw_os_error() == Some(2) => return Ok(None),
        Err(source) => return Err(WinUpdateError::io(&path, source)),
    }
    context.directory.recheck()?;
    let staging = Directory::open(&path)?;
    if staging.path() != path
        || staging.id().volume != context.directory.id().volume
        || staging.id() == context.directory.id()
    {
        return Err(WinUpdateError::unsafe_path(&path));
    }
    staging.recheck()?;
    context.user.check_directory(&staging, true)?;
    Ok(Some(staging))
}

fn path_present(path: &Path) -> Result<bool, WinUpdateError> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(source) if source.raw_os_error() == Some(2) => Ok(false),
        Err(source) => Err(WinUpdateError::io(path, source)),
    }
}

enum TargetState {
    Image(Image),
    Missing,
    Unusable,
}

fn observe_target(context: &StartupContext<'_>) -> TargetState {
    if context.directory.recheck().is_err() {
        return TargetState::Unusable;
    }
    let mut file = match image::open(context.path, FILE_SHARE_READ, false) {
        Ok(file) => file,
        Err(WinUpdateError::Io { source, .. }) if source.raw_os_error() == Some(2) => {
            return TargetState::Missing;
        }
        Err(_) => return TargetState::Unusable,
    };
    if context.user.check_file(&file, context.path).is_err() {
        return TargetState::Unusable;
    }
    let image = match image::identify(&mut file, context.path) {
        Ok(image) => image,
        Err(_) => return TargetState::Unusable,
    };
    if context.directory.recheck().is_err() {
        return TargetState::Unusable;
    }
    TargetState::Image(image)
}

struct CleanupResult {
    complete: bool,
}

enum CleanupMode<'a> {
    Committed {
        record: &'a Record,
        pending_present: bool,
    },
    PendingOld {
        record: &'a Record,
    },
}

enum DeleteKind {
    Image(Image),
    Regular { max_len: u64 },
}

struct DeleteItem {
    path: PathBuf,
    kind: DeleteKind,
}

enum Preflight {
    Ready(Vec<DeleteItem>),
    Incomplete,
    Unexpected,
}

enum NoRecordCleanup {
    Complete,
    Incomplete,
    RecoveryRequired,
}

fn cleanup_record_artifacts(
    context: &StartupContext<'_>,
    staging: &Directory,
    mode: CleanupMode<'_>,
) -> CleanupResult {
    let plan = match preflight_record_artifacts(context, staging, &mode) {
        Preflight::Ready(items) => items,
        Preflight::Incomplete | Preflight::Unexpected => return CleanupResult { complete: false },
    };
    CleanupResult {
        complete: execute_plan(plan),
    }
}

fn cleanup_no_record_artifacts(
    context: &StartupContext<'_>,
    staging: &Directory,
) -> NoRecordCleanup {
    let plan = match preflight_no_record_artifacts(context, staging) {
        Preflight::Ready(items) => items,
        Preflight::Incomplete => return NoRecordCleanup::Incomplete,
        Preflight::Unexpected => return NoRecordCleanup::RecoveryRequired,
    };
    if execute_plan(plan) {
        NoRecordCleanup::Complete
    } else {
        NoRecordCleanup::Incomplete
    }
}

fn preflight_record_artifacts(
    context: &StartupContext<'_>,
    staging: &Directory,
    mode: &CleanupMode<'_>,
) -> Preflight {
    let record = match mode {
        CleanupMode::Committed { record, .. } | CleanupMode::PendingOld { record } => *record,
    };
    if staging.recheck().is_err() {
        return Preflight::Incomplete;
    }
    let mut entries = match fs::read_dir(staging.path()) {
        Ok(entries) => match entries.collect::<Result<Vec<_>, _>>() {
            Ok(entries) => entries,
            Err(_) => return Preflight::Incomplete,
        },
        Err(_) => return Preflight::Incomplete,
    };
    entries.sort_by_key(|entry| entry.file_name());

    let mut helper = None;
    let mut backup = None;
    let mut rollback = None;
    let mut uncommitted = None;
    let mut candidate_part = None;
    let mut other_images = Vec::new();
    let mut pending = None;
    let mut committed = None;
    let mut recovery = None;

    for entry in entries {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            return Preflight::Incomplete;
        };
        if !image::valid_name(&name) {
            return Preflight::Incomplete;
        }
        let path = staging.path().join(&name);
        if name == transaction::JOURNAL {
            let allowed = match mode {
                CleanupMode::Committed {
                    pending_present, ..
                } => *pending_present,
                CleanupMode::PendingOld { .. } => true,
            };
            if !allowed || verify_small_file(&path, transaction::RECORD_MAX).is_err() {
                return Preflight::Incomplete;
            }
            pending = Some(DeleteItem {
                path,
                kind: DeleteKind::Regular {
                    max_len: transaction::RECORD_MAX,
                },
            });
        } else if name == transaction::COMMIT {
            if !matches!(mode, CleanupMode::Committed { .. })
                || verify_small_file(&path, transaction::RECORD_MAX).is_err()
            {
                return Preflight::Incomplete;
            }
            committed = Some(DeleteItem {
                path,
                kind: DeleteKind::Regular {
                    max_len: transaction::RECORD_MAX,
                },
            });
        } else if name == COMMIT_PART {
            return Preflight::Incomplete;
        } else if name == transaction::RECOVERY {
            match observe_staged_image(context, staging, &path) {
                Observed::Image(image) if image == record.recovery => {
                    recovery = Some(DeleteItem {
                        path,
                        kind: DeleteKind::Image(image),
                    });
                }
                Observed::Missing => {}
                _ => return Preflight::Incomplete,
            }
        } else if name == HELPER_NAME {
            match observe_staged_image(context, staging, &path) {
                Observed::Image(image)
                    if same_bytes(&image, &record.old)
                        && image.id.volume == record.old.id.volume
                        && image.id != record.old.id
                        && image.id != record.new.id
                        && image.id != record.recovery.id =>
                {
                    helper = Some(DeleteItem {
                        path,
                        kind: DeleteKind::Image(image),
                    });
                }
                Observed::Missing => {}
                _ => return Preflight::Incomplete,
            }
        } else if name == transaction::BACKUP {
            match observe_staged_image(context, staging, &path) {
                Observed::Image(image)
                    if same_bytes(&image, &record.old)
                        && image.id.volume == record.old.id.volume
                        && image.id != record.new.id
                        && image.id != record.recovery.id =>
                {
                    backup = Some(DeleteItem {
                        path,
                        kind: DeleteKind::Image(image),
                    });
                }
                Observed::Missing => {}
                _ => return Preflight::Incomplete,
            }
        } else if name == transaction::ROLLBACK {
            match observe_staged_image(context, staging, &path) {
                Observed::Image(image)
                    if same_bytes(&image, &record.old)
                        && image.id.volume == record.old.id.volume
                        && image.id != record.old.id
                        && image.id != record.new.id
                        && image.id != record.recovery.id =>
                {
                    rollback = Some(DeleteItem {
                        path,
                        kind: DeleteKind::Image(image),
                    });
                }
                Observed::Missing => {}
                _ => return Preflight::Incomplete,
            }
        } else if name == transaction::TRIAL_BACKUP {
            match observe_staged_image(context, staging, &path) {
                Observed::Image(image)
                    if same_bytes(&image, &record.new)
                        && image.id.volume == record.new.id.volume
                        && image.id != record.old.id
                        && image.id != record.recovery.id =>
                {
                    uncommitted = Some(DeleteItem {
                        path,
                        kind: DeleteKind::Image(image),
                    });
                }
                Observed::Missing => {}
                _ => return Preflight::Incomplete,
            }
        } else if name == CANDIDATE_PART {
            match verify_small_file(&path, MAX_IMAGE) {
                Ok(()) => {
                    candidate_part = Some(DeleteItem {
                        path,
                        kind: DeleteKind::Regular { max_len: MAX_IMAGE },
                    });
                }
                Err(SmallError::Missing) => {}
                Err(_) => return Preflight::Incomplete,
            }
        } else {
            match observe_staged_image(context, staging, &path) {
                Observed::Image(image)
                    if image == record.old || image == record.new || image == record.recovery =>
                {
                    other_images.push(DeleteItem {
                        path,
                        kind: DeleteKind::Image(image),
                    });
                }
                Observed::Missing => {}
                _ => return Preflight::Incomplete,
            }
        }
    }

    let instruction = match verify_small_file(&context.instruction_path(), transaction::RECORD_MAX)
    {
        Ok(()) => Some(DeleteItem {
            path: context.instruction_path(),
            kind: DeleteKind::Regular {
                max_len: transaction::RECORD_MAX,
            },
        }),
        Err(SmallError::Missing) => None,
        Err(_) => return Preflight::Incomplete,
    };

    let mut plan = Vec::new();
    plan.extend(helper);
    plan.extend(backup);
    plan.extend(rollback);
    plan.extend(uncommitted);
    plan.extend(candidate_part);
    plan.extend(other_images);
    match mode {
        CleanupMode::Committed { .. } => {
            plan.extend(pending);
            plan.extend(instruction);
            plan.extend(recovery);
            plan.extend(committed);
        }
        CleanupMode::PendingOld { .. } => {
            plan.extend(instruction);
            plan.extend(recovery);
            plan.extend(pending);
        }
    }
    probe_all(plan)
}

fn preflight_no_record_artifacts(context: &StartupContext<'_>, staging: &Directory) -> Preflight {
    if staging.recheck().is_err() {
        return Preflight::Incomplete;
    }
    let mut entries = match fs::read_dir(staging.path()) {
        Ok(entries) => match entries.collect::<Result<Vec<_>, _>>() {
            Ok(entries) => entries,
            Err(_) => return Preflight::Incomplete,
        },
        Err(_) => return Preflight::Incomplete,
    };
    entries.sort_by_key(|entry| entry.file_name());

    let mut helper = None;
    let mut candidate_part = None;
    let mut candidate_images = Vec::new();
    let mut observed_target: Option<Image> = None;

    for entry in entries {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            return Preflight::Unexpected;
        };
        if !image::valid_name(&name) {
            return Preflight::Unexpected;
        }
        let path = staging.path().join(&name);
        if name == HELPER_NAME {
            let target = match observed_target {
                Some(image) => Some(image),
                None => match observe_target(context) {
                    TargetState::Image(image) => {
                        observed_target = Some(image);
                        Some(image)
                    }
                    _ => None,
                },
            };
            let Some(target) = target else {
                return Preflight::Unexpected;
            };
            match observe_staged_image(context, staging, &path) {
                Observed::Image(image)
                    if same_bytes(&image, &target)
                        && image.id.volume == target.id.volume
                        && image.id != target.id =>
                {
                    helper = Some(DeleteItem {
                        path,
                        kind: DeleteKind::Image(image),
                    });
                }
                Observed::Image(_) => return Preflight::Unexpected,
                Observed::Missing => {}
                Observed::Unreadable => return Preflight::Incomplete,
                Observed::Unexpected => return Preflight::Unexpected,
            }
        } else if name == CANDIDATE_PART {
            match verify_small_file(&path, MAX_IMAGE) {
                Ok(()) => {
                    candidate_part = Some(DeleteItem {
                        path,
                        kind: DeleteKind::Regular { max_len: MAX_IMAGE },
                    });
                }
                Err(SmallError::Missing) => {}
                Err(SmallError::Unreadable) => return Preflight::Incomplete,
                Err(SmallError::Unexpected) => return Preflight::Unexpected,
            }
        } else if is_canonical_candidate_name(&name) {
            match observe_staged_image(context, staging, &path) {
                Observed::Image(image) => {
                    candidate_images.push(DeleteItem {
                        path,
                        kind: DeleteKind::Image(image),
                    });
                }
                Observed::Missing => {}
                Observed::Unreadable => return Preflight::Incomplete,
                Observed::Unexpected => return Preflight::Unexpected,
            }
        } else {
            return Preflight::Unexpected;
        }
    }

    let instruction = match verify_small_file(&context.instruction_path(), transaction::RECORD_MAX)
    {
        Ok(()) => Some(DeleteItem {
            path: context.instruction_path(),
            kind: DeleteKind::Regular {
                max_len: transaction::RECORD_MAX,
            },
        }),
        Err(SmallError::Missing) => None,
        Err(SmallError::Unreadable) => return Preflight::Incomplete,
        Err(SmallError::Unexpected) => return Preflight::Unexpected,
    };

    let mut plan = Vec::new();
    plan.extend(helper);
    plan.extend(candidate_part);
    plan.extend(candidate_images);
    plan.extend(instruction);
    probe_all(plan)
}

fn probe_all(plan: Vec<DeleteItem>) -> Preflight {
    let mut ready = Vec::with_capacity(plan.len());
    for item in plan {
        let max_len = match item.kind {
            DeleteKind::Image(_) => None,
            DeleteKind::Regular { max_len } => Some(max_len),
        };
        match image::check_deletable_regular(&item.path, max_len) {
            Ok(()) => ready.push(item),
            Err(WinUpdateError::Io { source, .. }) if source.raw_os_error() == Some(2) => {}
            Err(_) => return Preflight::Incomplete,
        }
    }
    Preflight::Ready(ready)
}

fn execute_plan(plan: Vec<DeleteItem>) -> bool {
    for item in plan {
        let result = match item.kind {
            DeleteKind::Image(image) => image::delete_verified_by_handle(&item.path, image),
            DeleteKind::Regular { max_len } => image::delete_regular_by_handle(&item.path, max_len),
        };
        match result {
            Ok(()) => {}
            Err(WinUpdateError::Io { source, .. }) if source.raw_os_error() == Some(2) => {}
            Err(_) => return false,
        }
    }
    true
}

enum SmallError {
    Missing,
    Unreadable,
    Unexpected,
}

fn verify_small_file(path: &Path, max_len: u64) -> Result<(), SmallError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || metadata.file_type().is_dir() {
                return Err(SmallError::Unexpected);
            }
        }
        Err(source) if source.raw_os_error() == Some(2) => return Err(SmallError::Missing),
        Err(_) => return Err(SmallError::Unreadable),
    }
    let file = match image::open(path, FILE_SHARE_READ, false) {
        Ok(file) => file,
        Err(WinUpdateError::Io { source, .. }) if source.raw_os_error() == Some(2) => {
            return Err(SmallError::Missing);
        }
        Err(WinUpdateError::Io { .. }) => return Err(SmallError::Unreadable),
        Err(_) => return Err(SmallError::Unexpected),
    };
    if image::inspect(&file, path, false).is_err() {
        return Err(SmallError::Unexpected);
    }
    match file.metadata() {
        Ok(metadata) if metadata.len() <= max_len => Ok(()),
        Ok(_) => Err(SmallError::Unexpected),
        Err(_) => Err(SmallError::Unreadable),
    }
}

enum Observed {
    Image(Image),
    Missing,
    Unreadable,
    Unexpected,
}

fn observe_staged_image(
    context: &StartupContext<'_>,
    staging: &Directory,
    path: &Path,
) -> Observed {
    if staging.recheck().is_err() {
        return Observed::Unexpected;
    }
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || metadata.file_type().is_dir() {
                return Observed::Unexpected;
            }
        }
        Err(source) if source.raw_os_error() == Some(2) => return Observed::Missing,
        Err(_) => return Observed::Unreadable,
    }
    let mut file = match image::open(path, FILE_SHARE_READ, false) {
        Ok(file) => file,
        Err(WinUpdateError::Io { source, .. }) if source.raw_os_error() == Some(2) => {
            return Observed::Missing;
        }
        Err(WinUpdateError::Io { .. }) => return Observed::Unreadable,
        Err(_) => return Observed::Unexpected,
    };
    if context.user.check_file(&file, path).is_err() {
        return Observed::Unexpected;
    }
    match image::identify(&mut file, path) {
        Ok(image) => {
            if staging.recheck().is_err() {
                Observed::Unexpected
            } else {
                Observed::Image(image)
            }
        }
        Err(WinUpdateError::Io { .. }) => Observed::Unreadable,
        Err(_) => Observed::Unexpected,
    }
}

fn same_bytes(a: &Image, b: &Image) -> bool {
    a.id.volume == b.id.volume && a.len == b.len && a.digest == b.digest
}

fn is_canonical_candidate_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("BrowserHarbor-") else {
        return false;
    };
    let Some(version) = rest.strip_suffix("-x64.exe") else {
        return false;
    };
    let mut parts = version.split('.');
    let (Some(major), Some(minor), Some(patch), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    [major, minor, patch].into_iter().all(|part| {
        !part.is_empty()
            && part.len() <= 5
            && part.bytes().all(|byte| byte.is_ascii_digit())
            && (part.len() == 1 || !part.starts_with('0'))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infra::windows::app_update::{
        access::User,
        gate::{Exclusive, Gate},
        image::{self, Directory},
        transaction::{self, Transaction},
    };
    use std::{
        fs::OpenOptions,
        os::windows::fs::OpenOptionsExt,
        process::Command,
        time::{Duration, Instant},
    };
    use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};

    const TARGET_NAME: &str = "Browser Harbor 空格.exe";
    const CANDIDATE_NAME: &str = "BrowserHarbor-0.9.13-x64.exe";
    const OLD_IMAGE: &[u8] = b"MZ synthetic old startup image";
    const NEW_IMAGE: &[u8] = b"MZ synthetic new startup image";
    const UNKNOWN_IMAGE: &[u8] = b"MZ unknown file must be preserved";
    const TRANSACTION: [u8; 16] = [0x41; 16];

    fn user_tmpdir(prefix: &str) -> tempfile::TempDir {
        let base = std::env::var_os("USERPROFILE")
            .map(PathBuf::from)
            .filter(|path| path.is_dir())
            .unwrap_or_else(std::env::temp_dir);
        let canonical = std::fs::canonicalize(&base).unwrap_or(base);
        let text = canonical.to_string_lossy();
        let base = PathBuf::from(text.strip_prefix(r"\\?\").unwrap_or(&text));
        tempfile::Builder::new()
            .prefix(prefix)
            .tempdir_in(base)
            .unwrap()
    }

    fn identify_at(path: &Path) -> Image {
        let mut file = image::open(path, FILE_SHARE_READ, false).unwrap();
        image::identify(&mut file, path).unwrap()
    }

    struct Fixture {
        root: tempfile::TempDir,
        directory: Directory,
        staging: Directory,
        user: User,
        target_path: PathBuf,
        staging_path: PathBuf,
        instruction_path: PathBuf,
        old: Image,
        new: Image,
        record: Record,
    }

    impl Fixture {
        fn new() -> Self {
            let user = User::fixture_current().unwrap();
            let root = user_tmpdir("harbor startup fixture ");
            let directory = Directory::open(root.path()).unwrap();
            let target_path = directory.path().join(TARGET_NAME);
            fs::write(&target_path, OLD_IMAGE).unwrap();
            let old = identify_at(&target_path);
            let staging_path = directory
                .path()
                .join(format!(".browser-harbor-update-{}", Gate::key(TARGET_NAME)));
            user.create_private_directory(&staging_path).unwrap();
            let staging = Directory::open(&staging_path).unwrap();
            let candidate_path = staging.path().join(CANDIDATE_NAME);
            fs::write(&candidate_path, NEW_IMAGE).unwrap();
            let new = identify_at(&candidate_path);
            let tx = Transaction::prepare(
                &directory,
                &staging,
                TARGET_NAME,
                CANDIDATE_NAME,
                TRANSACTION,
                old,
                new,
            )
            .unwrap();
            let record = transaction::read_stored_record(
                &directory,
                &staging,
                TARGET_NAME,
                transaction::JOURNAL,
            )
            .unwrap();
            let instruction_path = directory.path().join(format!(
                "browser-harbor-update-recovery-{}.txt",
                Gate::key(TARGET_NAME)
            ));
            drop(tx);
            Self {
                root,
                directory,
                staging,
                user,
                target_path,
                staging_path,
                instruction_path,
                old,
                new,
                record,
            }
        }

        fn context(&self) -> StartupContext<'_> {
            StartupContext {
                path: &self.target_path,
                name: TARGET_NAME,
                directory: &self.directory,
                user: &self.user,
            }
        }

        fn write_committed(&self) {
            let bytes = serde_json::to_vec(&self.record).unwrap();
            fs::write(self.staging.path().join(transaction::COMMIT), bytes).unwrap();
        }

        fn make_target_new(&self) {
            let candidate = self.staging.path().join(CANDIDATE_NAME);
            fs::remove_file(&self.target_path).unwrap();
            fs::rename(candidate, &self.target_path).unwrap();
            assert_eq!(identify_at(&self.target_path), self.new);
        }

        fn snapshot(&self) -> Vec<(PathBuf, Option<Vec<u8>>)> {
            fn walk(base: &Path, dir: &Path, out: &mut Vec<(PathBuf, Option<Vec<u8>>)>) {
                let Ok(entries) = fs::read_dir(dir) else {
                    return;
                };
                for entry in entries {
                    let entry = entry.unwrap();
                    let path = entry.path();
                    if path.extension().and_then(|ext| ext.to_str()) == Some("lock") {
                        continue;
                    }
                    let rel = path.strip_prefix(base).unwrap().to_path_buf();
                    let metadata = fs::symlink_metadata(&path).unwrap();
                    if metadata.file_type().is_symlink() {
                        out.push((rel, None));
                    } else if metadata.file_type().is_dir() {
                        out.push((rel, None));
                        walk(base, &path, out);
                    } else {
                        out.push((rel, Some(fs::read(&path).unwrap())));
                    }
                }
            }
            let mut out = Vec::new();
            walk(self.root.path(), self.root.path(), &mut out);
            out.sort();
            out
        }

        fn recovery_sha(&self) -> String {
            hex::encode(self.record.recovery.digest)
        }
    }

    fn recovery_notice(result: SharedGateOutcome) -> RecoveryNotice {
        match result {
            SharedGateOutcome::RecoveryRequired(notice) => notice,
            SharedGateOutcome::Normal { notice } => {
                panic!("expected recovery required, got normal {notice:?}")
            }
        }
    }

    fn normal(result: SharedGateOutcome) -> Option<String> {
        match result {
            SharedGateOutcome::Normal { notice } => notice,
            SharedGateOutcome::RecoveryRequired(notice) => {
                panic!(
                    "expected normal startup, got recovery notice: {}",
                    notice.message()
                )
            }
        }
    }

    #[test]
    fn committed_valid_cleans_known_files_and_is_idempotent() {
        let fixture = Fixture::new();
        fixture.make_target_new();
        fixture.write_committed();
        fs::write(fixture.staging.path().join(HELPER_NAME), OLD_IMAGE).unwrap();
        fs::write(fixture.staging.path().join(transaction::BACKUP), OLD_IMAGE).unwrap();
        fs::write(
            fixture.staging.path().join(transaction::ROLLBACK),
            OLD_IMAGE,
        )
        .unwrap();
        fs::write(fixture.staging.path().join(CANDIDATE_PART), b"partial").unwrap();
        let target_before = fs::read(&fixture.target_path).unwrap();

        let result = classify_with_shared_gate(&fixture.context());
        assert_eq!(normal(result), None);
        assert_eq!(fs::read(&fixture.target_path).unwrap(), target_before);
        assert_eq!(identify_at(&fixture.target_path), fixture.new);
        assert!(!fixture.instruction_path.exists());
        assert_eq!(fs::read_dir(&fixture.staging_path).unwrap().count(), 0);

        // Second startup sees an empty staging directory and stays normal without a notice.
        let second = classify_with_shared_gate(&fixture.context());
        assert_eq!(normal(second), None);
        assert_eq!(fs::read(&fixture.target_path).unwrap(), target_before);
    }

    #[test]
    fn interrupted_final_cleanup_with_missing_recovery_finishes_known_state() {
        // Committed new target, recovery already deleted, final record still present.
        let fixture = Fixture::new();
        fixture.make_target_new();
        fixture.write_committed();
        fs::remove_file(fixture.staging.path().join(transaction::RECOVERY)).unwrap();
        let target_before = fs::read(&fixture.target_path).unwrap();
        assert_eq!(normal(classify_with_shared_gate(&fixture.context())), None);
        assert_eq!(fs::read(&fixture.target_path).unwrap(), target_before);
        assert_eq!(identify_at(&fixture.target_path), fixture.new);
        assert_eq!(fs::read_dir(&fixture.staging_path).unwrap().count(), 0);
        assert!(!fixture.instruction_path.exists());

        // Pending old target intact, recovery already deleted, final journal still present.
        let fixture = Fixture::new();
        fs::remove_file(fixture.staging.path().join(transaction::RECOVERY)).unwrap();
        let notice = normal(classify_with_shared_gate(&fixture.context()))
            .expect("fallback to the intact old version must be reported");
        assert!(notice.contains("上次更新未完成，已使用原版本"));
        assert_eq!(identify_at(&fixture.target_path), fixture.old);
        assert_eq!(fs::read_dir(&fixture.staging_path).unwrap().count(), 0);
        assert!(!fixture.instruction_path.exists());

        // Missing recovery with an unconfirmed new target still requires manual recovery.
        let fixture = Fixture::new();
        fixture.make_target_new();
        fs::remove_file(fixture.staging.path().join(transaction::RECOVERY)).unwrap();
        let before = fixture.snapshot();
        let notice = recovery_notice(classify_with_shared_gate(&fixture.context()));
        assert!(notice.message().contains("新版本尚未确认"));
        assert_eq!(fixture.snapshot(), before);
    }

    #[test]
    fn committed_locked_file_keeps_record_and_recovery_for_retry() {
        let fixture = Fixture::new();
        fixture.make_target_new();
        fixture.write_committed();
        let helper = fixture.staging.path().join(HELPER_NAME);
        fs::write(&helper, OLD_IMAGE).unwrap();
        let target_before = fs::read(&fixture.target_path).unwrap();

        // A reader without delete sharing blocks deletion of the fixed helper copy.
        let lock = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .open(&helper)
            .unwrap();
        let result = classify_with_shared_gate(&fixture.context());
        let notice = normal(result).expect("cleanup failure must produce a notice");
        assert!(notice.contains("未能清理"));
        assert!(helper.is_file());
        assert!(fixture.staging.path().join(transaction::RECOVERY).is_file());
        assert!(fixture.staging.path().join(transaction::COMMIT).is_file());
        assert_eq!(fs::read(&fixture.target_path).unwrap(), target_before);
        drop(lock);

        // The retained committed record allows the next startup to retry and finish cleanup.
        let retry = classify_with_shared_gate(&fixture.context());
        assert_eq!(normal(retry), None);
        assert!(!fixture.staging.path().join(transaction::COMMIT).exists());
        assert!(!fixture.staging.path().join(transaction::RECOVERY).exists());
        assert!(!helper.exists());
        assert_eq!(fs::read(&fixture.target_path).unwrap(), target_before);
    }

    #[test]
    fn pending_old_cleans_known_staging_and_reports_old_version_notice() {
        let fixture = Fixture::new();
        fs::write(fixture.staging.path().join(HELPER_NAME), OLD_IMAGE).unwrap();
        fs::write(fixture.staging.path().join(transaction::BACKUP), OLD_IMAGE).unwrap();
        let target_before = fs::read(&fixture.target_path).unwrap();
        let result = classify_with_shared_gate(&fixture.context());
        let notice = normal(result).expect("pending old startup must report a notice");
        assert!(notice.contains("上次更新未完成，已使用原版本"));
        assert!(!fixture.instruction_path.exists());
        assert_eq!(fs::read_dir(&fixture.staging_path).unwrap().count(), 0);
        assert_eq!(identify_at(&fixture.target_path), fixture.old);
        assert_eq!(fs::read(&fixture.target_path).unwrap(), target_before);
    }

    #[test]
    fn pending_new_missing_or_unknown_target_requires_recovery_without_cleaning() {
        let fixture = Fixture::new();
        fixture.make_target_new();
        fixture.write_committed(); // not present for pending new; remove below
        fs::remove_file(fixture.staging.path().join(transaction::COMMIT)).unwrap();
        let before = fixture.snapshot();
        let notice = recovery_notice(classify_with_shared_gate(&fixture.context()));
        let message = notice.message();
        assert!(message.contains("新版本尚未确认"));
        assert!(message.contains(TARGET_NAME));
        assert!(message.contains(&fixture.target_path.display().to_string()));
        assert!(message.contains(&fixture.staging_path.display().to_string()));
        assert!(
            message.contains(
                &fixture
                    .staging
                    .path()
                    .join(transaction::RECOVERY)
                    .display()
                    .to_string()
            )
        );
        assert!(message.contains(&fixture.recovery_sha()));
        assert!(message.contains(&fixture.instruction_path.display().to_string()));
        assert!(message.contains("关闭"));
        assert!(message.contains("SHA-256"));
        assert!(message.contains("复制回"));
        assert!(message.contains("不要覆盖"));
        assert!(message.contains("Close"));
        assert!(message.contains("copy"));
        assert!(message.contains("without overwriting"));
        assert!(!message.contains(&hex::encode(TRANSACTION)));
        assert_eq!(fixture.snapshot(), before);

        // Missing target is also recovery-required and untouched.
        let fixture = Fixture::new();
        fs::remove_file(&fixture.target_path).unwrap();
        let before = fixture.snapshot();
        let notice = recovery_notice(classify_with_shared_gate(&fixture.context()));
        assert!(notice.message().contains("原程序文件缺失"));
        assert!(notice.message().contains(&fixture.recovery_sha()));
        assert_eq!(fixture.snapshot(), before);

        // Third/unknown target bytes are recovery-required and never cleaned.
        let fixture = Fixture::new();
        fs::write(&fixture.target_path, UNKNOWN_IMAGE).unwrap();
        let before = fixture.snapshot();
        let notice = recovery_notice(classify_with_shared_gate(&fixture.context()));
        assert!(notice.message().contains("无法识别"));
        assert_eq!(fixture.snapshot(), before);
    }

    #[test]
    fn committed_mismatch_missing_target_and_commit_part_require_recovery() {
        // Target still old while committed.json exists.
        let fixture = Fixture::new();
        fixture.write_committed();
        let before = fixture.snapshot();
        let notice = recovery_notice(classify_with_shared_gate(&fixture.context()));
        assert!(notice.message().contains("已提交记录与原程序文件不一致"));
        assert!(notice.message().contains(&fixture.recovery_sha()));
        assert_eq!(fixture.snapshot(), before);

        // Target missing with a committed record.
        let fixture = Fixture::new();
        fixture.write_committed();
        fs::remove_file(&fixture.target_path).unwrap();
        let before = fixture.snapshot();
        let notice = recovery_notice(classify_with_shared_gate(&fixture.context()));
        assert!(notice.message().contains("缺失"));
        assert_eq!(fixture.snapshot(), before);

        // Torn commit intent alone is recovery-required and untouched.
        let fixture = Fixture::new();
        fs::remove_file(fixture.staging.path().join(transaction::JOURNAL)).unwrap();
        fs::write(fixture.staging.path().join(COMMIT_PART), b"torn").unwrap();
        let before = fixture.snapshot();
        let notice = recovery_notice(classify_with_shared_gate(&fixture.context()));
        assert!(notice.message().contains("commit.part"));
        assert_eq!(fixture.snapshot(), before);

        // Torn commit intent alongside a completed record is ambiguous.
        let fixture = Fixture::new();
        fixture.make_target_new();
        fixture.write_committed();
        fs::write(fixture.staging.path().join(COMMIT_PART), b"torn").unwrap();
        let before = fixture.snapshot();
        let notice = recovery_notice(classify_with_shared_gate(&fixture.context()));
        assert!(notice.message().contains("commit.part"));
        assert_eq!(fixture.snapshot(), before);

        // Malformed committed record fails closed and is preserved.
        let fixture = Fixture::new();
        fixture.make_target_new();
        fs::write(fixture.staging.path().join(transaction::COMMIT), b"{bad").unwrap();
        let before = fixture.snapshot();
        let notice = recovery_notice(classify_with_shared_gate(&fixture.context()));
        assert!(notice.message().contains("无法解码"));
        assert_eq!(fixture.snapshot(), before);
    }

    #[test]
    fn unknown_entries_symlinks_and_junctions_are_preserved() {
        // Committed startup: unknown file is preserved and cleanup is reported incomplete,
        // but the verified new version still starts normally.
        let fixture = Fixture::new();
        fixture.make_target_new();
        fixture.write_committed();
        let extra = fixture.staging.path().join("extra.bin");
        fs::write(&extra, b"keep me").unwrap();
        let before = fixture.snapshot();
        let notice = normal(classify_with_shared_gate(&fixture.context()))
            .expect("unexpected entry must mark cleanup incomplete");
        assert!(notice.contains("未能清理"));
        assert_eq!(fixture.snapshot(), before);
        assert_eq!(fs::read(&extra).unwrap(), b"keep me");

        // Pending old startup: unknown file is preserved, old version still starts with notice.
        let fixture = Fixture::new();
        let extra = fixture.staging.path().join("extra.bin");
        fs::write(&extra, b"keep me").unwrap();
        let before = fixture.snapshot();
        let notice = normal(classify_with_shared_gate(&fixture.context()))
            .expect("pending old must report the unfinished update");
        assert!(notice.contains("上次更新未完成，已使用原版本"));
        assert_eq!(fixture.snapshot(), before);

        // No record: unknown file without any record fails closed without cleanup.
        let fixture = Fixture::new();
        fs::remove_file(fixture.staging.path().join(CANDIDATE_NAME)).unwrap();
        fs::remove_file(fixture.staging.path().join(transaction::JOURNAL)).unwrap();
        fs::remove_file(fixture.staging.path().join(transaction::RECOVERY)).unwrap();
        fs::remove_file(&fixture.instruction_path).unwrap();
        fs::write(fixture.staging.path().join("extra.bin"), b"unknown").unwrap();
        let before = fixture.snapshot();
        let notice = recovery_notice(classify_with_shared_gate(&fixture.context()));
        assert!(notice.message().contains("无法识别或未验证的文件"));
        assert_eq!(fixture.snapshot(), before);

        // A junction inside staging is never traversed or deleted; its outside target stays.
        let fixture = Fixture::new();
        fixture.make_target_new();
        fixture.write_committed();
        let outside = fixture.root.path().join("outside");
        fs::create_dir(&outside).unwrap();
        let sentinel = outside.join("sentinel.txt");
        fs::write(&sentinel, b"outside").unwrap();
        let junction = fixture.staging.path().join("junction");
        let status = Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&junction)
            .arg(&outside)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        if status.is_ok_and(|status| status.success()) {
            let before = fixture.snapshot();
            let notice = normal(classify_with_shared_gate(&fixture.context()))
                .expect("junction must mark cleanup incomplete");
            assert!(notice.contains("未能清理"));
            assert_eq!(fixture.snapshot(), before);
            assert_eq!(fs::read(&sentinel).unwrap(), b"outside");
            assert!(junction.exists());
        }
    }

    #[test]
    fn no_record_known_temp_files_are_cleaned_and_unknown_helper_is_fail_closed() {
        let fixture = Fixture::new();
        // Remove the journal and recovery while keeping the pre-download candidate and
        // instruction; add a verified helper copy of the current old target.
        fs::remove_file(fixture.staging.path().join(transaction::JOURNAL)).unwrap();
        fs::remove_file(fixture.staging.path().join(transaction::RECOVERY)).unwrap();
        fs::write(fixture.staging.path().join(CANDIDATE_PART), b"partial").unwrap();
        fs::write(fixture.staging.path().join(HELPER_NAME), OLD_IMAGE).unwrap();
        let target_before = fs::read(&fixture.target_path).unwrap();
        let result = classify_with_shared_gate(&fixture.context());
        assert_eq!(normal(result), None);
        assert_eq!(fs::read_dir(&fixture.staging_path).unwrap().count(), 0);
        assert!(!fixture.instruction_path.exists());
        assert_eq!(fs::read(&fixture.target_path).unwrap(), target_before);

        // A fixed helper name with unrecognized bytes without any valid record fails closed.
        let fixture = Fixture::new();
        fs::remove_file(fixture.staging.path().join(transaction::JOURNAL)).unwrap();
        fs::remove_file(fixture.staging.path().join(transaction::RECOVERY)).unwrap();
        fs::remove_file(fixture.staging.path().join(CANDIDATE_NAME)).unwrap();
        fs::remove_file(&fixture.instruction_path).unwrap();
        fs::write(fixture.staging.path().join(HELPER_NAME), UNKNOWN_IMAGE).unwrap();
        let before = fixture.snapshot();
        let notice = recovery_notice(classify_with_shared_gate(&fixture.context()));
        assert!(notice.message().contains("无法识别或未验证的文件"));
        assert_eq!(fixture.snapshot(), before);
    }

    #[test]
    fn pending_invalid_record_or_recovery_mismatch_requires_recovery_without_cleaning() {
        // Malformed pending record is preserved and never cleaned.
        let fixture = Fixture::new();
        fs::write(
            fixture.staging.path().join(transaction::JOURNAL),
            b"{malformed",
        )
        .unwrap();
        let before = fixture.snapshot();
        let notice = recovery_notice(classify_with_shared_gate(&fixture.context()));
        assert!(notice.message().contains("无法解码"));
        assert_eq!(fixture.snapshot(), before);

        // Recovery copy modified after the record was written.
        let fixture = Fixture::new();
        fs::write(
            fixture.staging.path().join(transaction::RECOVERY),
            UNKNOWN_IMAGE,
        )
        .unwrap();
        let before = fixture.snapshot();
        let notice = recovery_notice(classify_with_shared_gate(&fixture.context()));
        assert!(notice.message().contains("恢复副本"));
        assert!(notice.message().contains(&fixture.recovery_sha()));
        assert_eq!(fixture.snapshot(), before);

        // Pending record with a mismatched directory identity is an invalid record.
        let fixture = Fixture::new();
        let mut wrong = fixture.record.clone();
        wrong.directory.file[0] ^= 1;
        fs::write(
            fixture.staging.path().join(transaction::JOURNAL),
            serde_json::to_vec(&wrong).unwrap(),
        )
        .unwrap();
        let before = fixture.snapshot();
        let notice = recovery_notice(classify_with_shared_gate(&fixture.context()));
        assert!(notice.message().contains("无法解码"));
        assert_eq!(fixture.snapshot(), before);
    }

    #[test]
    fn symlinked_known_staging_file_is_preserved_without_touching_target() {
        let fixture = Fixture::new();
        fixture.make_target_new();
        fixture.write_committed();
        let target_before = fs::read(&fixture.target_path).unwrap();
        let link = fixture.staging.path().join(HELPER_NAME);
        match std::os::windows::fs::symlink_file(&fixture.target_path, &link) {
            Ok(()) => {
                let before = fixture.snapshot();
                let notice = normal(classify_with_shared_gate(&fixture.context()))
                    .expect("symlink must mark cleanup incomplete");
                assert!(notice.contains("未能清理"));
                assert_eq!(fixture.snapshot(), before);
                assert!(
                    fs::symlink_metadata(&link)
                        .unwrap()
                        .file_type()
                        .is_symlink()
                );
                assert_eq!(fs::read(&fixture.target_path).unwrap(), target_before);
            }
            // ERROR_PRIVILEGE_NOT_HELD: without a privilege the fixture is skipped cleanly.
            Err(error) if error.raw_os_error() == Some(1314) => {}
            Err(error) => panic!("unexpected symlink creation error: {error:?}"),
        }
    }

    #[test]
    fn recovery_notice_does_not_render_staged_file_contents_or_transaction() {
        let fixture = Fixture::new();
        fixture.make_target_new();
        fs::write(
            fixture.staging.path().join("secret-token"),
            b"SECRET-SENTINEL",
        )
        .unwrap();
        let notice = recovery_notice(classify_with_shared_gate(&fixture.context()));
        let message = notice.message();
        assert!(!message.contains("SECRET-SENTINEL"));
        assert!(!message.contains(&hex::encode(TRANSACTION)));
        let expected_recovery = fixture.staging.path().join(transaction::RECOVERY);
        assert_eq!(notice.recovery_path(), Some(expected_recovery.as_path()));
        assert_eq!(
            notice.recovery_sha256(),
            Some(fixture.recovery_sha().as_str())
        );
        assert_eq!(
            notice.instruction_path(),
            Some(fixture.instruction_path.as_path())
        );
    }

    #[test]
    fn busy_gate_and_shared_occupancy_semantics() {
        // Absent staging means no pending transaction: have normal startup focus existing.
        let absent_root = user_tmpdir("harbor startup absent ");
        let absent_target = absent_root.path().join(TARGET_NAME);
        fs::write(&absent_target, OLD_IMAGE).unwrap();
        let absent_directory = Directory::open(absent_root.path()).unwrap();
        let absent_user = User::fixture_current().unwrap();
        let absent_context = StartupContext {
            path: &absent_target,
            name: TARGET_NAME,
            directory: &absent_directory,
            user: &absent_user,
        };
        assert!(matches!(
            classify_busy_gate(&absent_context),
            BusyGateOutcome::ExistingInstance
        ));

        // Empty staging also has no pending record.
        let empty_root = user_tmpdir("harbor startup empty ");
        let empty_target = empty_root.path().join(TARGET_NAME);
        fs::write(&empty_target, OLD_IMAGE).unwrap();
        let empty_directory = Directory::open(empty_root.path()).unwrap();
        let empty_user = User::fixture_current().unwrap();
        let empty_staging = empty_directory
            .path()
            .join(format!(".browser-harbor-update-{}", Gate::key(TARGET_NAME)));
        empty_user.create_private_directory(&empty_staging).unwrap();
        let empty_context = StartupContext {
            path: &empty_target,
            name: TARGET_NAME,
            directory: &empty_directory,
            user: &empty_user,
        };
        assert!(matches!(
            classify_busy_gate(&empty_context),
            BusyGateOutcome::ExistingInstance
        ));

        // Pending/uncommitted state with an exclusive update holder shows the native notice.
        let fixture = Fixture::new();
        let busy = Fixture::new();
        let gate = Gate::new(&fixture.directory, TARGET_NAME);
        let shared = gate.shared().unwrap().expect("shared gate");
        let exclusive: Exclusive = gate.upgrade(shared).unwrap().expect("exclusive gate");
        assert!(matches!(
            classify_busy_gate(&busy.context()),
            BusyGateOutcome::UpdateInProgress(_)
        ));
        let notice = match classify_busy_gate(&busy.context()) {
            BusyGateOutcome::UpdateInProgress(notice) => notice.message(),
            BusyGateOutcome::ExistingInstance => panic!("expected update in progress notice"),
        };
        assert!(notice.contains("更新正在验证或未完成"));
        assert!(notice.contains("请先关闭未响应的 Browser Harbor"));
        assert!(notice.contains("update verification or an unfinished update"));
        // An exclusive holder does not stop read-only classification from seeing state.
        drop(exclusive);
        let until = Instant::now() + Duration::from_secs(2);
        loop {
            if gate.shared().unwrap().is_some() {
                break;
            }
            assert!(Instant::now() < until, "gate did not release");
            std::thread::sleep(Duration::from_millis(10));
        }

        // With the shared reservation acquired, classification and cleanup are allowed.
        let shared = gate.shared().unwrap().expect("shared gate");
        let result = classify_with_shared_gate(&fixture.context());
        assert!(normal(result).is_some());
        assert!(gate.shared().unwrap().is_some(), "shared gate stays held");
        drop(shared);
    }

    #[test]
    fn canonical_candidate_names_match_only_expected_versions() {
        assert!(is_canonical_candidate_name("BrowserHarbor-0.9.13-x64.exe"));
        assert!(is_canonical_candidate_name("BrowserHarbor-12.0.0-x64.exe"));
        for bad in [
            "BrowserHarbor-v0.9.13-x64.exe",
            "BrowserHarbor-0.09.13-x64.exe",
            "BrowserHarbor-0.9-x64.exe",
            "BrowserHarbor-0.9.13-x86.exe",
            "BrowserHarbor-0.9.13-x64.exe.tmp",
            "BrowserHarbor-0.9.13.1-x64.exe",
            "candidate.exe",
            "BrowserHarbor-0.9.13-x64.EXE",
        ] {
            assert!(!is_canonical_candidate_name(bad), "{bad} must not match");
        }
    }
}
