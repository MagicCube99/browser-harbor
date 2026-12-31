//! Operator CLI for signing, disabling and verifying the app-update feed.
//!
//! A single private key is accepted only from a fixed environment variable and is never
//! printed. No network access is performed.

use std::{
    env,
    ffi::OsString,
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process::ExitCode,
    time::{SystemTime, UNIX_EPOCH},
};

use base64::{Engine, engine::general_purpose::STANDARD};
use browser_harbor::services::app_update::protocol::{
    AUTHORIZATION_DOMAIN, ISSUANCE_TOLERANCE, MAX_ARTIFACT_BYTES, MAX_AUTHORIZATION_LIFETIME,
    MAX_FEED_BYTES, MAX_UTC, OperatorFeedError, OperatorStatus, StableVersion, UpdateKeys,
    verify_authorization_strict, verify_feed_strict,
};
use ed25519_dalek::{Signer, SigningKey, VerifyingKey};
use serde::Serialize;
use sha2::{Digest, Sha256};
use thiserror::Error;

const SIGNING_KEY_ENV: &str = "BROWSER_HARBOR_APP_UPDATE_SIGNING_KEY";
const PRODUCT: &str = "browser-harbor";
const CHANNEL: &str = "stable";
const PLATFORM: &str = "windows-x64";
const SCHEMA: u64 = 1;

#[derive(Debug, Error)]
enum CliError {
    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("invalid public key")]
    PublicKey,
    #[error("missing signing key environment variable {0}")]
    MissingKey(&'static str),
    #[error("invalid signing key in environment variable {0}")]
    InvalidKey(&'static str),
    #[error("invalid public key argument")]
    PublicKeyInput,
    #[error("invalid feed: {0}")]
    Feed(#[from] OperatorFeedError),
    #[error("invalid version: expected stable vX.Y.Z")]
    Version,
    #[error("artifact file name must be {0}")]
    ArtifactName(String),
    #[error("artifact path must be a regular file")]
    ArtifactType,
    #[error("artifact size must be between 1 and {MAX_ARTIFACT_BYTES} bytes")]
    ArtifactSize,
    #[error("artifact SHA-256 does not match the expected digest")]
    DigestMismatch,
    #[error("revision must be a positive integer")]
    RevisionZero,
    #[error("revision must be at least {0}")]
    RevisionFloor(u64),
    #[error("revision must not be lower than the previous authorization revision {0}")]
    RevisionBelowPrevious(u64),
    #[error("revision must be higher than the authorization revision {0}")]
    RevisionNotHigher(u64),
    #[error("authorization revision overflow")]
    RevisionOverflow,
    #[error("revision {0} conflicts with the existing authorization payload")]
    RevisionConflict(u64),
    #[error("version or artifact conflicts with the previous authorization")]
    VersionPolicy,
    #[error("timestamp is out of range")]
    Timestamp,
    #[error("maxNotAfter must be after issuedAt and no later than issuedAt + 365 days")]
    MaxNotAfter,
    #[error("system clock is unavailable")]
    Clock,
    #[error("authorization is not yet valid")]
    NotYetValid,
    #[error("authorization has expired")]
    Expired,
    #[error("output feed exceeds 32 KiB")]
    OutputTooLarge,
    #[error("invalid digest argument: expected 64 lowercase hex characters")]
    InvalidDigestArgument,
    #[error("unsupported command; usage: app_update_feed verify|authorize|disable [options]")]
    UnknownCommand,
    #[error("missing required option {0}")]
    MissingOption(&'static str),
    #[error("duplicate option {0}")]
    DuplicateOption(&'static str),
    #[error("unknown option")]
    UnknownOption,
    #[error("missing value for option")]
    MissingValue,
    #[error("invalid value for option {0}")]
    InvalidValue(&'static str),
    #[error("feed encoding failed")]
    Encode,
    #[error("output write failed")]
    Output,
}

struct AuthorizeRequest<'a> {
    artifact_path: &'a Path,
    version: StableVersion,
    revision: u64,
    issued_at: u64,
    max_not_after: u64,
    expected_sha256: Option<[u8; 32]>,
    minimum_revision: Option<u64>,
    previous_feed: Option<&'a [u8]>,
}

struct DisableRequest<'a> {
    current_feed: &'a [u8],
    revision: Option<u64>,
    issued_at: u64,
    floor: Option<StableVersion>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AuthorizationPayloadOut {
    schema: u64,
    product: &'static str,
    channel: &'static str,
    platform: &'static str,
    revision: u64,
    issued_at: u64,
    status: &'static str,
    max_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_not_after: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    artifact: Option<ArtifactOut>,
}

#[derive(Serialize)]
struct ArtifactOut {
    version: String,
    name: String,
    size: u64,
    sha256: String,
}

#[derive(Serialize)]
struct WireEnvelopeOut {
    payload: String,
    signature: String,
}

#[derive(Serialize)]
struct FeedEnvelopeOut {
    authorization: WireEnvelopeOut,
}

fn current_utc() -> Result<u64, CliError> {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| CliError::Clock)?
        .as_secs();
    validate_utc(seconds)?;
    Ok(seconds)
}

fn validate_utc(seconds: u64) -> Result<(), CliError> {
    if seconds > MAX_UTC {
        Err(CliError::Timestamp)
    } else {
        Ok(())
    }
}

fn serialize_json<T: Serialize>(value: &T) -> Result<Vec<u8>, CliError> {
    serde_json::to_vec(value).map_err(|_| CliError::Encode)
}

fn make_wire(payload: &[u8], signature: &[u8]) -> WireEnvelopeOut {
    WireEnvelopeOut {
        payload: STANDARD.encode(payload),
        signature: STANDARD.encode(signature),
    }
}

fn sign_payload(key: &SigningKey, domain: &[u8], payload: &[u8]) -> Vec<u8> {
    let mut message = Vec::with_capacity(domain.len() + payload.len());
    message.extend_from_slice(domain);
    message.extend_from_slice(payload);
    key.sign(&message).to_bytes().to_vec()
}

fn serialize_feed(authorization: WireEnvelopeOut) -> Result<Vec<u8>, CliError> {
    let bytes =
        serde_json::to_vec(&FeedEnvelopeOut { authorization }).map_err(|_| CliError::Encode)?;
    if bytes.len() > MAX_FEED_BYTES {
        return Err(CliError::OutputTooLarge);
    }
    Ok(bytes)
}

fn authorize_feed(
    request: &AuthorizeRequest<'_>,
    signing_key: &SigningKey,
) -> Result<Vec<u8>, CliError> {
    if request.revision == 0 {
        return Err(CliError::RevisionZero);
    }
    if let Some(minimum) = request.minimum_revision
        && request.revision < minimum
    {
        return Err(CliError::RevisionFloor(minimum));
    }
    validate_utc(request.issued_at)?;
    validate_utc(request.max_not_after)?;
    let max_lifetime_ok = request
        .issued_at
        .checked_add(MAX_AUTHORIZATION_LIFETIME)
        .is_some_and(|limit| request.max_not_after <= limit);
    if request.max_not_after <= request.issued_at || !max_lifetime_ok {
        return Err(CliError::MaxNotAfter);
    }
    let version_text = request.version.to_string();
    let bare = version_text.strip_prefix('v').ok_or(CliError::Version)?;
    let asset_name = format!("BrowserHarbor-{bare}-x64.exe");
    if request
        .artifact_path
        .file_name()
        .and_then(|name| name.to_str())
        != Some(asset_name.as_str())
    {
        return Err(CliError::ArtifactName(asset_name));
    }
    let metadata = fs::symlink_metadata(request.artifact_path).map_err(|source| CliError::Io {
        path: request.artifact_path.to_owned(),
        source,
    })?;
    if !metadata.file_type().is_file() {
        return Err(CliError::ArtifactType);
    }
    let expected_size = metadata.len();
    if expected_size == 0 || expected_size > MAX_ARTIFACT_BYTES {
        return Err(CliError::ArtifactSize);
    }
    let mut file = File::open(request.artifact_path).map_err(|source| CliError::Io {
        path: request.artifact_path.to_owned(),
        source,
    })?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let read = file.read(&mut buffer).map_err(|source| CliError::Io {
            path: request.artifact_path.to_owned(),
            source,
        })?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        total = total
            .checked_add(read as u64)
            .ok_or(CliError::ArtifactSize)?;
    }
    if total != expected_size || total == 0 || total > MAX_ARTIFACT_BYTES {
        return Err(CliError::ArtifactSize);
    }
    let digest: [u8; 32] = hasher.finalize().into();
    if let Some(expected) = request.expected_sha256
        && expected != digest
    {
        return Err(CliError::DigestMismatch);
    }
    let payload = serialize_json(&AuthorizationPayloadOut {
        schema: SCHEMA,
        product: PRODUCT,
        channel: CHANNEL,
        platform: PLATFORM,
        revision: request.revision,
        issued_at: request.issued_at,
        status: "enabled",
        max_version: Some(version_text.clone()),
        max_not_after: Some(request.max_not_after),
        artifact: Some(ArtifactOut {
            version: version_text,
            name: asset_name,
            size: total,
            sha256: hex::encode(digest),
        }),
    })?;
    if let Some(previous_feed) = request.previous_feed {
        let previous = verify_authorization_strict(previous_feed, &signing_key.verifying_key())?;
        if request.revision < previous.revision() {
            return Err(CliError::RevisionBelowPrevious(previous.revision()));
        }
        let payload_digest: [u8; 32] = Sha256::digest(&payload).into();
        if request.revision == previous.revision() && payload_digest != *previous.digest() {
            return Err(CliError::RevisionConflict(request.revision));
        }
        match previous.status() {
            OperatorStatus::Disabled => {
                if previous
                    .max_version()
                    .is_some_and(|floor| request.version <= floor)
                {
                    return Err(CliError::VersionPolicy);
                }
            }
            OperatorStatus::Enabled {
                artifact: previous_artifact,
                ..
            } => {
                if request.version < previous_artifact.version()
                    || (request.version == previous_artifact.version()
                        && (total != previous_artifact.size()
                            || digest != *previous_artifact.sha256()))
                {
                    return Err(CliError::VersionPolicy);
                }
            }
        }
    }
    let signature = sign_payload(signing_key, AUTHORIZATION_DOMAIN, &payload);
    let feed = serialize_feed(make_wire(&payload, &signature))?;
    verify_authorization_strict(&feed, &signing_key.verifying_key())?;
    Ok(feed)
}

fn disable_feed(
    request: &DisableRequest<'_>,
    signing_key: &SigningKey,
) -> Result<Vec<u8>, CliError> {
    validate_utc(request.issued_at)?;
    let verifying_key = signing_key.verifying_key();
    let previous = verify_authorization_strict(request.current_feed, &verifying_key)?;
    let previous_revision = previous.revision();
    let revision = match request.revision {
        Some(revision) => {
            if revision == 0 {
                return Err(CliError::RevisionZero);
            }
            if revision <= previous_revision {
                return Err(CliError::RevisionNotHigher(previous_revision));
            }
            revision
        }
        None => previous_revision
            .checked_add(1)
            .ok_or(CliError::RevisionOverflow)?,
    };
    let mut floor = previous.max_version();
    if let OperatorStatus::Enabled { artifact, .. } = previous.status() {
        floor = Some(floor.map_or(artifact.version(), |value| value.max(artifact.version())));
    }
    if let Some(requested) = request.floor {
        floor = Some(floor.map_or(requested, |value| value.max(requested)));
    }
    let payload = serialize_json(&AuthorizationPayloadOut {
        schema: SCHEMA,
        product: PRODUCT,
        channel: CHANNEL,
        platform: PLATFORM,
        revision,
        issued_at: request.issued_at,
        status: "disabled",
        max_version: floor.map(|version| version.to_string()),
        max_not_after: None,
        artifact: None,
    })?;
    let signature = sign_payload(signing_key, AUTHORIZATION_DOMAIN, &payload);
    let feed = serialize_feed(make_wire(&payload, &signature))?;
    verify_authorization_strict(&feed, &verifying_key)?;
    Ok(feed)
}

fn format_optional_version(version: Option<StableVersion>) -> String {
    version.map_or_else(|| "none".to_owned(), |version| version.to_string())
}

fn verify_and_summarize(bytes: &[u8], keys: &UpdateKeys, now: u64) -> Result<String, CliError> {
    validate_utc(now)?;
    let feed = verify_feed_strict(bytes, keys)?;
    let authorization = feed.authorization();
    let latest_valid_issue = now
        .checked_add(ISSUANCE_TOLERANCE)
        .ok_or(CliError::Timestamp)?;
    if authorization.issued_at() > latest_valid_issue {
        return Err(CliError::NotYetValid);
    }
    let mut summary = format!(
        "verified authorization revision={} issuedAt={} ",
        authorization.revision(),
        authorization.issued_at()
    );
    match authorization.status() {
        OperatorStatus::Disabled => {
            summary.push_str(&format!(
                "status=disabled maxVersion={}",
                format_optional_version(authorization.max_version())
            ));
        }
        OperatorStatus::Enabled {
            artifact,
            max_not_after,
        } => {
            let hard_limit = authorization
                .issued_at()
                .checked_add(MAX_AUTHORIZATION_LIFETIME)
                .ok_or(CliError::Timestamp)?;
            if now >= *max_not_after || now >= hard_limit {
                return Err(CliError::Expired);
            }
            summary.push_str(&format!(
                "status=enabled maxVersion={} maxNotAfter={} artifact={} size={} sha256={}",
                format_optional_version(authorization.max_version()),
                max_not_after,
                artifact.name(),
                artifact.size(),
                hex::encode(artifact.sha256())
            ));
        }
    }
    summary.push('\n');
    Ok(summary)
}

fn parse_hex32(text: &str) -> Option<[u8; 32]> {
    let trimmed = text.trim();
    if trimmed.len() != 64 || !trimmed.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    hex::decode(trimmed).ok()?.try_into().ok()
}

fn parse_signing_key_text(name: &'static str, text: &str) -> Result<SigningKey, CliError> {
    let bytes = parse_hex32(text).ok_or(CliError::InvalidKey(name))?;
    Ok(SigningKey::from_bytes(&bytes))
}

fn parse_public_key_text(text: &str) -> Result<VerifyingKey, CliError> {
    let bytes = parse_hex32(text).ok_or(CliError::PublicKey)?;
    VerifyingKey::from_bytes(&bytes).map_err(|_| CliError::PublicKey)
}

fn parse_digest_argument(text: &str) -> Result<[u8; 32], CliError> {
    let trimmed = text.trim();
    if trimmed.len() != 64
        || !trimmed
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(CliError::InvalidDigestArgument);
    }
    let mut digest = [0u8; 32];
    hex::decode_to_slice(trimmed, &mut digest).map_err(|_| CliError::InvalidDigestArgument)?;
    Ok(digest)
}

fn signing_key_from_env(name: &'static str) -> Result<SigningKey, CliError> {
    let value = env::var(name).map_err(|_| CliError::MissingKey(name))?;
    parse_signing_key_text(name, &value)
}

fn read_feed(path: &Path) -> Result<Vec<u8>, CliError> {
    let metadata = fs::metadata(path).map_err(|source| CliError::Io {
        path: path.to_owned(),
        source,
    })?;
    if metadata.len() > MAX_FEED_BYTES as u64 {
        return Err(CliError::Feed(OperatorFeedError::TooLarge));
    }
    fs::read(path).map_err(|source| CliError::Io {
        path: path.to_owned(),
        source,
    })
}

fn load_public_key(
    inline: Option<String>,
    file: Option<PathBuf>,
) -> Result<VerifyingKey, CliError> {
    match (inline, file) {
        (Some(text), None) => parse_public_key_text(&text),
        (None, Some(path)) => {
            let metadata = fs::metadata(&path).map_err(|source| CliError::Io {
                path: path.clone(),
                source,
            })?;
            if metadata.len() > 4096 {
                return Err(CliError::PublicKey);
            }
            let text = fs::read_to_string(&path).map_err(|source| CliError::Io {
                path: path.clone(),
                source,
            })?;
            parse_public_key_text(&text)
        }
        _ => Err(CliError::PublicKeyInput),
    }
}

fn update_keys(public_key: VerifyingKey) -> Result<UpdateKeys, CliError> {
    UpdateKeys::new(public_key).map_err(|_| CliError::Feed(OperatorFeedError::InvalidKey))
}

fn take_string(name: &'static str, value: OsString) -> Result<String, CliError> {
    value
        .into_string()
        .map_err(|_| CliError::InvalidValue(name))
}

fn set_once<T>(slot: &mut Option<T>, name: &'static str, value: T) -> Result<(), CliError> {
    if slot.is_some() {
        return Err(CliError::DuplicateOption(name));
    }
    *slot = Some(value);
    Ok(())
}

fn parse_u64_option(name: &'static str, value: OsString) -> Result<u64, CliError> {
    take_string(name, value)?
        .parse::<u64>()
        .map_err(|_| CliError::InvalidValue(name))
}

fn parse_version_option(name: &'static str, value: OsString) -> Result<StableVersion, CliError> {
    take_string(name, value)?
        .parse::<StableVersion>()
        .map_err(|_| CliError::InvalidValue(name))
}

fn write_bytes(bytes: &[u8], trailing_newline: bool) -> Result<(), CliError> {
    let mut stdout = io::stdout().lock();
    stdout.write_all(bytes).map_err(|_| CliError::Output)?;
    if trailing_newline {
        stdout.write_all(b"\n").map_err(|_| CliError::Output)?;
    }
    stdout.flush().map_err(|_| CliError::Output)
}

fn run_verify(args: impl Iterator<Item = OsString>) -> Result<(), CliError> {
    let mut args = args;
    let mut feed_path = None;
    let mut public_key = None;
    let mut public_key_file = None;
    let mut now = None;
    while let Some(argument) = args.next() {
        let name = argument.to_str().ok_or(CliError::UnknownOption)?;
        let value = args.next().ok_or(CliError::MissingValue)?;
        match name {
            "--feed" => set_once(&mut feed_path, "--feed", PathBuf::from(value))?,
            "--public-key" => set_once(
                &mut public_key,
                "--public-key",
                take_string("--public-key", value)?,
            )?,
            "--public-key-file" => set_once(
                &mut public_key_file,
                "--public-key-file",
                PathBuf::from(value),
            )?,
            "--now" => set_once(&mut now, "--now", parse_u64_option("--now", value)?)?,
            _ => return Err(CliError::UnknownOption),
        }
    }
    let feed_path = feed_path.ok_or(CliError::MissingOption("--feed"))?;
    let key = load_public_key(public_key, public_key_file)?;
    let keys = update_keys(key)?;
    let now = match now {
        Some(now) => {
            validate_utc(now)?;
            now
        }
        None => current_utc()?,
    };
    let bytes = read_feed(&feed_path)?;
    let summary = verify_and_summarize(&bytes, &keys, now)?;
    write_bytes(summary.as_bytes(), false)
}

fn run_authorize(args: impl Iterator<Item = OsString>) -> Result<(), CliError> {
    let mut args = args;
    let mut artifact_path = None;
    let mut version = None;
    let mut revision = None;
    let mut issued_at = None;
    let mut max_not_after = None;
    let mut expected_sha256 = None;
    let mut minimum_revision = None;
    let mut previous_feed_path = None;
    while let Some(argument) = args.next() {
        let name = argument.to_str().ok_or(CliError::UnknownOption)?;
        let value = args.next().ok_or(CliError::MissingValue)?;
        match name {
            "--artifact" => set_once(&mut artifact_path, "--artifact", PathBuf::from(value))?,
            "--version" => set_once(
                &mut version,
                "--version",
                parse_version_option("--version", value)?,
            )?,
            "--revision" => set_once(
                &mut revision,
                "--revision",
                parse_u64_option("--revision", value)?,
            )?,
            "--issued-at" => set_once(
                &mut issued_at,
                "--issued-at",
                parse_u64_option("--issued-at", value)?,
            )?,
            "--max-not-after" => set_once(
                &mut max_not_after,
                "--max-not-after",
                parse_u64_option("--max-not-after", value)?,
            )?,
            "--sha256" => set_once(
                &mut expected_sha256,
                "--sha256",
                parse_digest_argument(&take_string("--sha256", value)?)?,
            )?,
            "--minimum-revision" => set_once(
                &mut minimum_revision,
                "--minimum-revision",
                parse_u64_option("--minimum-revision", value)?,
            )?,
            "--previous-feed" => set_once(
                &mut previous_feed_path,
                "--previous-feed",
                PathBuf::from(value),
            )?,
            _ => return Err(CliError::UnknownOption),
        }
    }
    let artifact_path = artifact_path.ok_or(CliError::MissingOption("--artifact"))?;
    let version = version.ok_or(CliError::MissingOption("--version"))?;
    let revision = revision.ok_or(CliError::MissingOption("--revision"))?;
    let max_not_after = max_not_after.ok_or(CliError::MissingOption("--max-not-after"))?;
    let issued_at = match issued_at {
        Some(issued_at) => {
            validate_utc(issued_at)?;
            issued_at
        }
        None => current_utc()?,
    };
    let previous_feed = match previous_feed_path {
        Some(path) => Some(read_feed(&path)?),
        None => None,
    };
    let signing_key = signing_key_from_env(SIGNING_KEY_ENV)?;
    let request = AuthorizeRequest {
        artifact_path: &artifact_path,
        version,
        revision,
        issued_at,
        max_not_after,
        expected_sha256,
        minimum_revision,
        previous_feed: previous_feed.as_deref(),
    };
    let feed = authorize_feed(&request, &signing_key)?;
    write_bytes(&feed, true)
}

fn run_disable(args: impl Iterator<Item = OsString>) -> Result<(), CliError> {
    let mut args = args;
    let mut feed_path = None;
    let mut revision = None;
    let mut issued_at = None;
    let mut floor = None;
    while let Some(argument) = args.next() {
        let name = argument.to_str().ok_or(CliError::UnknownOption)?;
        let value = args.next().ok_or(CliError::MissingValue)?;
        match name {
            "--feed" => set_once(&mut feed_path, "--feed", PathBuf::from(value))?,
            "--revision" => set_once(
                &mut revision,
                "--revision",
                parse_u64_option("--revision", value)?,
            )?,
            "--issued-at" => set_once(
                &mut issued_at,
                "--issued-at",
                parse_u64_option("--issued-at", value)?,
            )?,
            "--floor" => set_once(
                &mut floor,
                "--floor",
                parse_version_option("--floor", value)?,
            )?,
            _ => return Err(CliError::UnknownOption),
        }
    }
    let feed_path = feed_path.ok_or(CliError::MissingOption("--feed"))?;
    let issued_at = match issued_at {
        Some(issued_at) => {
            validate_utc(issued_at)?;
            issued_at
        }
        None => current_utc()?,
    };
    let current_feed = read_feed(&feed_path)?;
    let signing_key = signing_key_from_env(SIGNING_KEY_ENV)?;
    let feed = disable_feed(
        &DisableRequest {
            current_feed: &current_feed,
            revision,
            issued_at,
            floor,
        },
        &signing_key,
    )?;
    write_bytes(&feed, true)
}

fn run(args: impl Iterator<Item = OsString>) -> Result<(), CliError> {
    let mut args = args;
    let command = args.next().ok_or(CliError::UnknownCommand)?;
    let command = command
        .into_string()
        .map_err(|_| CliError::UnknownCommand)?;
    match command.as_str() {
        "verify" => run_verify(args),
        "authorize" => run_authorize(args),
        "disable" => run_disable(args),
        _ => Err(CliError::UnknownCommand),
    }
}

fn main() -> ExitCode {
    match run(env::args_os().skip(1)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            let _ = writeln!(io::stderr().lock(), "error: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand_core::OsRng;
    use serde_json::Value;

    const NOW: u64 = 1_798_156_800;
    const DAY: u64 = 86_400;

    struct Fixture {
        _root: tempfile::TempDir,
        artifact: PathBuf,
        bytes: Vec<u8>,
        key: SigningKey,
        keys: UpdateKeys,
    }

    fn fixture() -> Fixture {
        let root = tempfile::tempdir().unwrap();
        let artifact = root.path().join("BrowserHarbor-0.9.13-x64.exe");
        let bytes = b"deterministic test artifact bytes".to_vec();
        fs::write(&artifact, &bytes).unwrap();
        let key = SigningKey::generate(&mut OsRng);
        let keys = UpdateKeys::new(key.verifying_key()).unwrap();
        Fixture {
            _root: root,
            artifact,
            bytes,
            key,
            keys,
        }
    }

    fn authorized(fixture: &Fixture, revision: u64, version: StableVersion) -> Vec<u8> {
        authorize_feed(
            &AuthorizeRequest {
                artifact_path: &fixture.artifact,
                version,
                revision,
                issued_at: NOW,
                max_not_after: NOW + 365 * DAY,
                expected_sha256: None,
                minimum_revision: None,
                previous_feed: None,
            },
            &fixture.key,
        )
        .unwrap()
    }

    #[test]
    fn authorize_verify_and_disable_roundtrip() {
        let fixture = fixture();
        let feed = authorized(&fixture, 1, "v0.9.13".parse().unwrap());
        let value: Value = serde_json::from_slice(&feed).unwrap();
        assert!(value.get("lease").is_none());
        assert!(value["authorization"]["payload"].is_string());
        let verified = verify_feed_strict(&feed, &fixture.keys).unwrap();
        assert_eq!(verified.authorization().revision(), 1);
        let OperatorStatus::Enabled {
            artifact,
            max_not_after,
        } = verified.authorization().status()
        else {
            panic!("expected enabled authorization");
        };
        assert_eq!(artifact.name(), "BrowserHarbor-0.9.13-x64.exe");
        assert_eq!(artifact.size(), fixture.bytes.len() as u64);
        assert_eq!(*max_not_after, NOW + 365 * DAY);
        let summary = verify_and_summarize(&feed, &fixture.keys, NOW + DAY).unwrap();
        assert!(summary.contains("revision=1"));
        assert!(summary.contains("status=enabled"));

        let disabled = disable_feed(
            &DisableRequest {
                current_feed: &feed,
                revision: None,
                issued_at: NOW + DAY,
                floor: None,
            },
            &fixture.key,
        )
        .unwrap();
        let verified = verify_feed_strict(&disabled, &fixture.keys).unwrap();
        assert_eq!(verified.authorization().revision(), 2);
        assert!(matches!(
            verified.authorization().status(),
            OperatorStatus::Disabled
        ));
        let summary = verify_and_summarize(&disabled, &fixture.keys, NOW + 10 * 365 * DAY).unwrap();
        assert!(summary.contains("status=disabled maxVersion=v0.9.13"));
    }

    #[test]
    fn same_revision_conflict_and_downgrade_are_rejected() {
        let fixture = fixture();
        let feed = authorized(&fixture, 1, "v0.9.13".parse().unwrap());
        let conflict = authorize_feed(
            &AuthorizeRequest {
                artifact_path: &fixture.artifact,
                version: "v0.9.13".parse().unwrap(),
                revision: 1,
                issued_at: NOW,
                max_not_after: NOW + 180 * DAY,
                expected_sha256: None,
                minimum_revision: None,
                previous_feed: Some(&feed),
            },
            &fixture.key,
        )
        .unwrap_err();
        assert!(matches!(conflict, CliError::RevisionConflict(1)));
        let old_artifact = fixture._root.path().join("BrowserHarbor-0.9.12-x64.exe");
        fs::write(&old_artifact, &fixture.bytes).unwrap();
        let downgrade = authorize_feed(
            &AuthorizeRequest {
                artifact_path: &old_artifact,
                version: "v0.9.12".parse().unwrap(),
                revision: 2,
                issued_at: NOW,
                max_not_after: NOW + 365 * DAY,
                expected_sha256: None,
                minimum_revision: None,
                previous_feed: Some(&feed),
            },
            &fixture.key,
        )
        .unwrap_err();
        assert!(matches!(downgrade, CliError::VersionPolicy));
    }

    #[test]
    fn disable_requires_higher_revision_and_floor_blocks_reenable() {
        let fixture = fixture();
        let feed = authorized(&fixture, 1, "v0.9.13".parse().unwrap());
        let disabled = disable_feed(
            &DisableRequest {
                current_feed: &feed,
                revision: Some(2),
                issued_at: NOW + DAY,
                floor: None,
            },
            &fixture.key,
        )
        .unwrap();
        let reenable = authorize_feed(
            &AuthorizeRequest {
                artifact_path: &fixture.artifact,
                version: "v0.9.13".parse().unwrap(),
                revision: 3,
                issued_at: NOW + 2 * DAY,
                max_not_after: NOW + 367 * DAY,
                expected_sha256: None,
                minimum_revision: None,
                previous_feed: Some(&disabled),
            },
            &fixture.key,
        )
        .unwrap_err();
        assert!(matches!(reenable, CliError::VersionPolicy));
        let lower = disable_feed(
            &DisableRequest {
                current_feed: &disabled,
                revision: Some(2),
                issued_at: NOW + 2 * DAY,
                floor: None,
            },
            &fixture.key,
        )
        .unwrap_err();
        assert!(matches!(lower, CliError::RevisionNotHigher(2)));
    }

    #[test]
    fn expiry_not_yet_valid_and_limits_are_enforced() {
        let fixture = fixture();
        let feed = authorized(&fixture, 1, "v0.9.13".parse().unwrap());
        assert!(matches!(
            verify_and_summarize(&feed, &fixture.keys, NOW + 365 * DAY),
            Err(CliError::Expired)
        ));
        assert!(matches!(
            verify_and_summarize(
                &feed,
                &fixture.keys,
                NOW.saturating_sub(ISSUANCE_TOLERANCE + 1)
            ),
            Err(CliError::NotYetValid)
        ));
        let too_long = authorize_feed(
            &AuthorizeRequest {
                artifact_path: &fixture.artifact,
                version: "v0.9.13".parse().unwrap(),
                revision: 1,
                issued_at: NOW,
                max_not_after: NOW + 365 * DAY + 1,
                expected_sha256: None,
                minimum_revision: None,
                previous_feed: None,
            },
            &fixture.key,
        )
        .unwrap_err();
        assert!(matches!(too_long, CliError::MaxNotAfter));
        let wrong_name = authorize_feed(
            &AuthorizeRequest {
                artifact_path: Path::new("wrong.exe"),
                version: "v0.9.13".parse().unwrap(),
                revision: 1,
                issued_at: NOW,
                max_not_after: NOW + DAY,
                expected_sha256: None,
                minimum_revision: None,
                previous_feed: None,
            },
            &fixture.key,
        )
        .unwrap_err();
        assert!(matches!(wrong_name, CliError::ArtifactName(_)));
        assert!(matches!(
            authorize_feed(
                &AuthorizeRequest {
                    artifact_path: &fixture.artifact,
                    version: "v0.9.13".parse().unwrap(),
                    revision: 1,
                    issued_at: NOW,
                    max_not_after: NOW + DAY,
                    expected_sha256: Some([0u8; 32]),
                    minimum_revision: None,
                    previous_feed: None,
                },
                &fixture.key,
            ),
            Err(CliError::DigestMismatch)
        ));
    }

    #[test]
    fn strict_verification_rejects_extra_fields_wrong_key_and_tampering() {
        let fixture = fixture();
        let feed = authorized(&fixture, 1, "v0.9.13".parse().unwrap());
        let text = String::from_utf8(feed.clone()).unwrap();
        let with_lease = text.replacen("}}", "},\"lease\":null}", 1);
        assert!(verify_feed_strict(with_lease.as_bytes(), &fixture.keys).is_err());
        let other = SigningKey::generate(&mut OsRng);
        let other_keys = UpdateKeys::new(other.verifying_key()).unwrap();
        assert!(verify_feed_strict(&feed, &other_keys).is_err());
        let mut tampered = feed;
        let payload_at = String::from_utf8(tampered.clone())
            .unwrap()
            .find("\"payload\":\"")
            .unwrap()
            + 11;
        tampered[payload_at] = if tampered[payload_at] == b'A' {
            b'B'
        } else {
            b'A'
        };
        assert!(verify_feed_strict(&tampered, &fixture.keys).is_err());
    }

    #[test]
    fn secrets_are_never_accepted_as_arguments_or_echoed() {
        let secret = "must-not-be-echoed-secret".to_owned();
        let error = run([
            OsString::from("authorize"),
            OsString::from("--private-key"),
            OsString::from(secret.clone()),
        ]
        .into_iter())
        .unwrap_err();
        assert!(matches!(error, CliError::UnknownOption));
        assert!(!error.to_string().contains(&secret));
        let malformed_hex = "11".repeat(31);
        let error = parse_signing_key_text(SIGNING_KEY_ENV, &malformed_hex).unwrap_err();
        assert!(matches!(error, CliError::InvalidKey(_)));
        assert!(!error.to_string().contains(&malformed_hex));
    }
}
