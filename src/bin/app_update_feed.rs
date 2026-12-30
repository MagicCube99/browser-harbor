//! Operator CLI for signing, renewing, disabling and verifying the app-update feed.
//!
//! Private keys are accepted only from role-specific environment variables and are
//! never printed. No network access is performed.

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
    AUTHORIZATION_DOMAIN, ISSUANCE_TOLERANCE, LEASE_DOMAIN, MAX_ARTIFACT_BYTES,
    MAX_AUTHORIZATION_LIFETIME, MAX_FEED_BYTES, MAX_LEASE_LIFETIME, MAX_UTC, OperatorFeedError,
    OperatorStatus, StableVersion, UpdateKeys, verify_authorization_strict, verify_feed_strict,
};
use ed25519_dalek::{Signer, SigningKey, VerifyingKey};
use serde::Serialize;
use sha2::{Digest, Sha256};
use thiserror::Error;

const AUTHORIZATION_KEY_ENV: &str = "BROWSER_HARBOR_APP_UPDATE_AUTHORIZATION_SIGNING_KEY";
const LEASE_KEY_ENV: &str = "BROWSER_HARBOR_APP_UPDATE_LEASE_SIGNING_KEY";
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
    #[error("invalid {0} public key")]
    PublicKey(&'static str),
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
    #[error("renewal requires an enabled authorization")]
    NotEnabled,
    #[error("authorization is not yet valid")]
    NotYetValid,
    #[error("authorization or lease has expired")]
    Expired,
    #[error("lease signing key does not match the configured lease public key")]
    LeaseKeyMismatch,
    #[error("lease sequence overflow")]
    SequenceOverflow,
    #[error("output feed exceeds 32 KiB")]
    OutputTooLarge,
    #[error("invalid digest argument: expected 64 lowercase hex characters")]
    InvalidDigestArgument,
    #[error("unsupported command; usage: app_update_feed verify|authorize|disable|renew [options]")]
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

struct RenewRequest<'a> {
    current_feed: &'a [u8],
    authorization_key: &'a VerifyingKey,
    lease_key: &'a VerifyingKey,
    now: u64,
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
#[serde(rename_all = "camelCase")]
struct LeasePayloadOut {
    schema: u64,
    authorization_revision: u64,
    authorization_sha256: String,
    sequence: u64,
    issued_at: u64,
    expires_at: u64,
}

#[derive(Serialize)]
struct WireEnvelopeOut {
    payload: String,
    signature: String,
}

#[derive(Serialize)]
struct FeedEnvelopeOut {
    authorization: WireEnvelopeOut,
    lease: Option<WireEnvelopeOut>,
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

fn serialize_feed(
    authorization: WireEnvelopeOut,
    lease: Option<WireEnvelopeOut>,
) -> Result<Vec<u8>, CliError> {
    let bytes = serde_json::to_vec(&FeedEnvelopeOut {
        authorization,
        lease,
    })
    .map_err(|_| CliError::Encode)?;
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
        let verifying_key = signing_key.verifying_key();
        let previous = verify_authorization_strict(previous_feed, &verifying_key)?;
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
    let feed = serialize_feed(make_wire(&payload, &signature), None)?;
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
    let feed = serialize_feed(make_wire(&payload, &signature), None)?;
    verify_authorization_strict(&feed, &signing_key.verifying_key())?;
    Ok(feed)
}

fn renew_feed(
    request: &RenewRequest<'_>,
    lease_signing_key: &SigningKey,
) -> Result<Vec<u8>, CliError> {
    validate_utc(request.now)?;
    if lease_signing_key.verifying_key() != *request.lease_key {
        return Err(CliError::LeaseKeyMismatch);
    }
    let keys = UpdateKeys::new(*request.authorization_key, *request.lease_key)
        .map_err(|_| CliError::Feed(OperatorFeedError::InvalidKey))?;
    let feed = verify_feed_strict(request.current_feed, &keys)?;
    let authorization = feed.authorization();
    let max_not_after = match authorization.status() {
        OperatorStatus::Disabled => return Err(CliError::NotEnabled),
        OperatorStatus::Enabled { max_not_after, .. } => *max_not_after,
    };
    let issued_at = authorization.issued_at();
    if request.now < issued_at {
        return Err(CliError::NotYetValid);
    }
    let hard_limit = issued_at
        .checked_add(MAX_AUTHORIZATION_LIFETIME)
        .ok_or(CliError::Timestamp)?;
    if request.now >= max_not_after || request.now >= hard_limit {
        return Err(CliError::Expired);
    }
    let lease_limit = request
        .now
        .checked_add(MAX_LEASE_LIFETIME)
        .ok_or(CliError::Timestamp)?;
    let expires_at = lease_limit.min(max_not_after);
    if expires_at <= request.now {
        return Err(CliError::Expired);
    }
    let sequence = match feed.lease() {
        Some(lease) => lease
            .sequence()
            .checked_add(1)
            .ok_or(CliError::SequenceOverflow)?,
        None => 1,
    };
    let payload = serialize_json(&LeasePayloadOut {
        schema: SCHEMA,
        authorization_revision: authorization.revision(),
        authorization_sha256: hex::encode(authorization.digest()),
        sequence,
        issued_at: request.now,
        expires_at,
    })?;
    let signature = sign_payload(lease_signing_key, LEASE_DOMAIN, &payload);
    let lease_wire = make_wire(&payload, &signature);
    let lease_json = serialize_json(&lease_wire)?;
    let mut output =
        Vec::with_capacity(feed.authorization_envelope().len() + lease_json.len() + 32);
    output.extend_from_slice(b"{\"authorization\":");
    output.extend_from_slice(feed.authorization_envelope());
    output.extend_from_slice(b",\"lease\":");
    output.extend_from_slice(&lease_json);
    output.push(b'}');
    if output.len() > MAX_FEED_BYTES {
        return Err(CliError::OutputTooLarge);
    }
    verify_feed_strict(&output, &keys)?;
    Ok(output)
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
                "status=disabled maxVersion={} lease=none",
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
                "status=enabled maxVersion={} maxNotAfter={} artifact={} size={} sha256={} ",
                format_optional_version(authorization.max_version()),
                max_not_after,
                artifact.name(),
                artifact.size(),
                hex::encode(artifact.sha256())
            ));
            match feed.lease() {
                Some(lease) => {
                    if lease.issued_at() > latest_valid_issue {
                        return Err(CliError::NotYetValid);
                    }
                    if now >= lease.expires_at() {
                        return Err(CliError::Expired);
                    }
                    summary.push_str(&format!(
                        "leaseSequence={} leaseIssuedAt={} leaseExpiresAt={}",
                        lease.sequence(),
                        lease.issued_at(),
                        lease.expires_at()
                    ));
                }
                None => summary.push_str("lease=none"),
            }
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

fn parse_public_key_text(role: &'static str, text: &str) -> Result<VerifyingKey, CliError> {
    let bytes = parse_hex32(text).ok_or(CliError::PublicKey(role))?;
    VerifyingKey::from_bytes(&bytes).map_err(|_| CliError::PublicKey(role))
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
    role: &'static str,
    inline: Option<String>,
    file: Option<PathBuf>,
) -> Result<VerifyingKey, CliError> {
    match (inline, file) {
        (Some(text), None) => parse_public_key_text(role, &text),
        (None, Some(path)) => {
            let metadata = fs::metadata(&path).map_err(|source| CliError::Io {
                path: path.clone(),
                source,
            })?;
            if metadata.len() > 4096 {
                return Err(CliError::PublicKey(role));
            }
            let text = fs::read_to_string(&path).map_err(|source| CliError::Io {
                path: path.clone(),
                source,
            })?;
            parse_public_key_text(role, &text)
        }
        _ => Err(CliError::PublicKeyInput),
    }
}

fn update_keys(authorization: VerifyingKey, lease: VerifyingKey) -> Result<UpdateKeys, CliError> {
    UpdateKeys::new(authorization, lease).map_err(|_| CliError::Feed(OperatorFeedError::InvalidKey))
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
    let mut authorization_key = None;
    let mut authorization_key_file = None;
    let mut lease_key = None;
    let mut lease_key_file = None;
    let mut now = None;
    while let Some(argument) = args.next() {
        let name = argument.to_str().ok_or(CliError::UnknownOption)?;
        let value = args.next().ok_or(CliError::MissingValue)?;
        match name {
            "--feed" => set_once(&mut feed_path, "--feed", PathBuf::from(value))?,
            "--authorization-public-key" => set_once(
                &mut authorization_key,
                "--authorization-public-key",
                take_string("--authorization-public-key", value)?,
            )?,
            "--authorization-public-key-file" => set_once(
                &mut authorization_key_file,
                "--authorization-public-key-file",
                PathBuf::from(value),
            )?,
            "--lease-public-key" => set_once(
                &mut lease_key,
                "--lease-public-key",
                take_string("--lease-public-key", value)?,
            )?,
            "--lease-public-key-file" => set_once(
                &mut lease_key_file,
                "--lease-public-key-file",
                PathBuf::from(value),
            )?,
            "--now" => set_once(&mut now, "--now", parse_u64_option("--now", value)?)?,
            _ => return Err(CliError::UnknownOption),
        }
    }
    let feed_path = feed_path.ok_or(CliError::MissingOption("--feed"))?;
    let authorization =
        load_public_key("authorization", authorization_key, authorization_key_file)?;
    let lease = load_public_key("lease", lease_key, lease_key_file)?;
    let keys = update_keys(authorization, lease)?;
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
    let signing_key = signing_key_from_env(AUTHORIZATION_KEY_ENV)?;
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
    let signing_key = signing_key_from_env(AUTHORIZATION_KEY_ENV)?;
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

fn run_renew(args: impl Iterator<Item = OsString>) -> Result<(), CliError> {
    let mut args = args;
    let mut feed_path = None;
    let mut authorization_key = None;
    let mut authorization_key_file = None;
    let mut lease_key = None;
    let mut lease_key_file = None;
    let mut now = None;
    while let Some(argument) = args.next() {
        let name = argument.to_str().ok_or(CliError::UnknownOption)?;
        let value = args.next().ok_or(CliError::MissingValue)?;
        match name {
            "--feed" => set_once(&mut feed_path, "--feed", PathBuf::from(value))?,
            "--authorization-public-key" => set_once(
                &mut authorization_key,
                "--authorization-public-key",
                take_string("--authorization-public-key", value)?,
            )?,
            "--authorization-public-key-file" => set_once(
                &mut authorization_key_file,
                "--authorization-public-key-file",
                PathBuf::from(value),
            )?,
            "--lease-public-key" => set_once(
                &mut lease_key,
                "--lease-public-key",
                take_string("--lease-public-key", value)?,
            )?,
            "--lease-public-key-file" => set_once(
                &mut lease_key_file,
                "--lease-public-key-file",
                PathBuf::from(value),
            )?,
            "--now" => set_once(&mut now, "--now", parse_u64_option("--now", value)?)?,
            _ => return Err(CliError::UnknownOption),
        }
    }
    let feed_path = feed_path.ok_or(CliError::MissingOption("--feed"))?;
    let authorization =
        load_public_key("authorization", authorization_key, authorization_key_file)?;
    let lease = load_public_key("lease", lease_key, lease_key_file)?;
    let now = match now {
        Some(now) => {
            validate_utc(now)?;
            now
        }
        None => current_utc()?,
    };
    let current_feed = read_feed(&feed_path)?;
    let lease_signing_key = signing_key_from_env(LEASE_KEY_ENV)?;
    let feed = renew_feed(
        &RenewRequest {
            current_feed: &current_feed,
            authorization_key: &authorization,
            lease_key: &lease,
            now,
        },
        &lease_signing_key,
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
        "renew" => run_renew(args),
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
    use serde_json::{Value, json};
    use std::fs;

    const NOW: u64 = 1_798_156_800;
    const DAY: u64 = 86_400;
    const ARTIFACT_BYTES: &[u8] = b"deterministic test artifact bytes";

    struct TestKeys {
        authorization: SigningKey,
        lease: SigningKey,
        public_auth: VerifyingKey,
        public_lease: VerifyingKey,
        update_keys: UpdateKeys,
    }

    fn test_keys() -> TestKeys {
        let authorization = SigningKey::from_bytes(&[0x11; 32]);
        let lease = SigningKey::from_bytes(&[0x22; 32]);
        let public_auth = authorization.verifying_key();
        let public_lease = lease.verifying_key();
        let update_keys = UpdateKeys::new(public_auth, public_lease).unwrap();
        TestKeys {
            authorization,
            lease,
            public_auth,
            public_lease,
            update_keys,
        }
    }

    fn artifact_path(version: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let bare = version.strip_prefix('v').unwrap();
        let path = dir.path().join(format!("BrowserHarbor-{bare}-x64.exe"));
        fs::write(&path, ARTIFACT_BYTES).unwrap();
        (dir, path)
    }

    fn authorized_feed(
        keys: &TestKeys,
        revision: u64,
        version: &str,
        issued_at: u64,
        max_not_after: u64,
    ) -> (tempfile::TempDir, Vec<u8>) {
        let (dir, path) = artifact_path(version);
        let request = AuthorizeRequest {
            artifact_path: &path,
            version: version.parse().unwrap(),
            revision,
            issued_at,
            max_not_after,
            expected_sha256: None,
            minimum_revision: None,
            previous_feed: None,
        };
        let feed = authorize_feed(&request, &keys.authorization).unwrap();
        (dir, feed)
    }

    fn renew<'a>(keys: &'a TestKeys, feed: &'a [u8], now: u64) -> Result<Vec<u8>, CliError> {
        renew_feed(
            &RenewRequest {
                current_feed: feed,
                authorization_key: &keys.public_auth,
                lease_key: &keys.public_lease,
                now,
            },
            &keys.lease,
        )
    }

    fn decode_payload(envelope: &Value) -> Vec<u8> {
        STANDARD
            .decode(envelope["payload"].as_str().unwrap())
            .unwrap()
    }

    fn sign_wire(key: &SigningKey, domain: &[u8], payload: &[u8]) -> Value {
        let signature = key.sign(&[domain, payload].concat());
        json!({
            "payload": STANDARD.encode(payload),
            "signature": STANDARD.encode(signature.to_bytes()),
        })
    }

    fn feed_json(authorization: &Value, lease: Option<&Value>) -> Vec<u8> {
        serde_json::to_vec(&json!({
            "authorization": authorization,
            "lease": lease,
        }))
        .unwrap()
    }

    fn base_request<'a>(artifact_path: &'a Path, version: StableVersion) -> AuthorizeRequest<'a> {
        AuthorizeRequest {
            artifact_path,
            version,
            revision: 1,
            issued_at: NOW,
            max_not_after: NOW + 30 * DAY,
            expected_sha256: None,
            minimum_revision: None,
            previous_feed: None,
        }
    }

    #[test]
    fn renewal_preserves_authorization_artifact_and_max_not_after() {
        let keys = test_keys();
        let issued_at = NOW - DAY;
        let max_not_after = NOW + 30 * DAY;
        let (_dir, original) = authorized_feed(&keys, 7, "v0.9.13", issued_at, max_not_after);
        let before = verify_feed_strict(&original, &keys.update_keys).unwrap();

        let renewed = renew(&keys, &original, NOW).unwrap();
        let after = verify_feed_strict(&renewed, &keys.update_keys).unwrap();

        assert_eq!(
            after.authorization_envelope(),
            before.authorization_envelope(),
            "renewal must preserve the exact authorization envelope bytes"
        );
        assert_eq!(after.authorization(), before.authorization());
        let OperatorStatus::Enabled {
            artifact,
            max_not_after: renewed_max_not_after,
        } = after.authorization().status()
        else {
            panic!("expected enabled authorization");
        };
        assert_eq!(artifact.version(), "v0.9.13".parse().unwrap());
        assert_eq!(artifact.name(), "BrowserHarbor-0.9.13-x64.exe");
        assert_eq!(artifact.size(), ARTIFACT_BYTES.len() as u64);
        assert_eq!(
            artifact.sha256(),
            &<[u8; 32]>::from(Sha256::digest(ARTIFACT_BYTES))
        );
        assert_eq!(*renewed_max_not_after, max_not_after);
        let lease = after.lease().unwrap();
        assert_eq!(lease.sequence(), 1);
        assert_eq!(lease.issued_at(), NOW);
        assert_eq!(lease.expires_at(), NOW + MAX_LEASE_LIFETIME);
    }

    #[test]
    fn disabled_and_hard_expired_authorizations_are_not_renewed() {
        let keys = test_keys();
        let issued_at = NOW - DAY;
        let max_not_after = issued_at + MAX_AUTHORIZATION_LIFETIME;
        let (_dir, enabled) = authorized_feed(&keys, 1, "v0.9.13", issued_at, max_not_after);

        let error = renew(&keys, &enabled, issued_at + MAX_AUTHORIZATION_LIFETIME).unwrap_err();
        assert!(matches!(error, CliError::Expired));

        let (_short_dir, short) =
            authorized_feed(&keys, 1, "v0.9.13", issued_at, issued_at + 10 * DAY);
        let error = renew(&keys, &short, issued_at + 10 * DAY).unwrap_err();
        assert!(matches!(error, CliError::Expired));

        let disabled = disable_feed(
            &DisableRequest {
                current_feed: &enabled,
                revision: Some(2),
                issued_at: NOW,
                floor: None,
            },
            &keys.authorization,
        )
        .unwrap();
        let error = renew(&keys, &disabled, NOW).unwrap_err();
        assert!(matches!(error, CliError::NotEnabled));
    }

    #[test]
    fn renewal_sequence_strictly_increases_and_expiry_is_capped() {
        let keys = test_keys();
        let issued_at = NOW - DAY;
        let max_not_after = NOW + 20 * DAY;
        let (_dir, original) = authorized_feed(&keys, 3, "v0.9.13", issued_at, max_not_after);
        let original_envelope = verify_feed_strict(&original, &keys.update_keys)
            .unwrap()
            .authorization_envelope()
            .to_vec();

        let first = renew(&keys, &original, NOW).unwrap();
        let first_view = verify_feed_strict(&first, &keys.update_keys).unwrap();
        let first_lease = first_view.lease().unwrap();
        assert_eq!(first_lease.sequence(), 1);
        assert_eq!(first_lease.issued_at(), NOW);
        assert_eq!(first_lease.expires_at(), NOW + MAX_LEASE_LIFETIME);
        assert_eq!(
            first_view.authorization_envelope(),
            original_envelope.as_slice()
        );

        let second_now = NOW + 10 * DAY;
        let second = renew(&keys, &first, second_now).unwrap();
        let second_view = verify_feed_strict(&second, &keys.update_keys).unwrap();
        let second_lease = second_view.lease().unwrap();
        assert!(second_lease.sequence() > first_lease.sequence());
        assert_eq!(second_lease.issued_at(), second_now);
        assert_eq!(second_lease.expires_at(), max_not_after);
        assert!(second_lease.expires_at() > second_lease.issued_at());
        assert!(second_lease.expires_at() <= second_lease.issued_at() + MAX_LEASE_LIFETIME);
        assert_eq!(
            second_view.authorization_envelope(),
            original_envelope.as_slice()
        );

        let error = renew(&keys, &second, max_not_after).unwrap_err();
        assert!(matches!(error, CliError::Expired));
    }

    #[test]
    fn authorize_rejects_wrong_asset_name_oversize_digest_and_date_policy() {
        let keys = test_keys();
        let version: StableVersion = "v0.9.13".parse().unwrap();
        let good_name = "BrowserHarbor-0.9.13-x64.exe";

        let good_dir = tempfile::tempdir().unwrap();
        let good_path = good_dir.path().join(good_name);
        fs::write(&good_path, ARTIFACT_BYTES).unwrap();
        let feed = authorize_feed(&base_request(&good_path, version), &keys.authorization).unwrap();
        let verified = verify_feed_strict(&feed, &keys.update_keys).unwrap();
        assert!(verified.lease().is_none());
        let OperatorStatus::Enabled {
            artifact,
            max_not_after,
        } = verified.authorization().status()
        else {
            panic!("expected enabled authorization");
        };
        assert_eq!(artifact.name(), good_name);
        assert_eq!(artifact.size(), ARTIFACT_BYTES.len() as u64);
        assert_eq!(
            artifact.sha256(),
            &<[u8; 32]>::from(Sha256::digest(ARTIFACT_BYTES))
        );
        assert_eq!(*max_not_after, NOW + 30 * DAY);

        let wrong_dir = tempfile::tempdir().unwrap();
        let wrong_name_path = wrong_dir.path().join("BrowserHarbor-v0.9.13-x64.exe");
        fs::write(&wrong_name_path, ARTIFACT_BYTES).unwrap();
        let error = authorize_feed(
            &base_request(&wrong_name_path, version),
            &keys.authorization,
        )
        .unwrap_err();
        assert!(matches!(error, CliError::ArtifactName(_)));

        let empty_dir = tempfile::tempdir().unwrap();
        let empty_path = empty_dir.path().join(good_name);
        fs::write(&empty_path, b"").unwrap();
        let error =
            authorize_feed(&base_request(&empty_path, version), &keys.authorization).unwrap_err();
        assert!(matches!(error, CliError::ArtifactSize));

        let large_dir = tempfile::tempdir().unwrap();
        let large_path = large_dir.path().join(good_name);
        File::create(&large_path)
            .unwrap()
            .set_len(MAX_ARTIFACT_BYTES + 1)
            .unwrap();
        let error =
            authorize_feed(&base_request(&large_path, version), &keys.authorization).unwrap_err();
        assert!(matches!(error, CliError::ArtifactSize));

        let mut wrong_digest = base_request(&good_path, version);
        wrong_digest.expected_sha256 = Some([0; 32]);
        let error = authorize_feed(&wrong_digest, &keys.authorization).unwrap_err();
        assert!(matches!(error, CliError::DigestMismatch));

        let mut matching_digest = base_request(&good_path, version);
        matching_digest.expected_sha256 = Some(Sha256::digest(ARTIFACT_BYTES).into());
        assert!(authorize_feed(&matching_digest, &keys.authorization).is_ok());

        let mut equal_dates = base_request(&good_path, version);
        equal_dates.max_not_after = NOW;
        let error = authorize_feed(&equal_dates, &keys.authorization).unwrap_err();
        assert!(matches!(error, CliError::MaxNotAfter));

        let mut too_long = base_request(&good_path, version);
        too_long.max_not_after = NOW + MAX_AUTHORIZATION_LIFETIME + 1;
        let error = authorize_feed(&too_long, &keys.authorization).unwrap_err();
        assert!(matches!(error, CliError::MaxNotAfter));

        let mut bad_issued = base_request(&good_path, version);
        bad_issued.issued_at = MAX_UTC + 1;
        let error = authorize_feed(&bad_issued, &keys.authorization).unwrap_err();
        assert!(matches!(error, CliError::Timestamp));

        let mut bad_deadline = base_request(&good_path, version);
        bad_deadline.max_not_after = MAX_UTC + 1;
        let error = authorize_feed(&bad_deadline, &keys.authorization).unwrap_err();
        assert!(matches!(error, CliError::Timestamp));

        let mut zero_revision = base_request(&good_path, version);
        zero_revision.revision = 0;
        let error = authorize_feed(&zero_revision, &keys.authorization).unwrap_err();
        assert!(matches!(error, CliError::RevisionZero));
    }

    #[test]
    fn disable_requires_higher_revision_and_preserves_version_floor() {
        let keys = test_keys();
        let (_dir, enabled) = authorized_feed(&keys, 3, "v0.9.13", NOW - DAY, NOW + 30 * DAY);

        for revision in [1, 3] {
            let error = disable_feed(
                &DisableRequest {
                    current_feed: &enabled,
                    revision: Some(revision),
                    issued_at: NOW,
                    floor: None,
                },
                &keys.authorization,
            )
            .unwrap_err();
            assert!(matches!(error, CliError::RevisionNotHigher(3)));
        }

        let disabled = disable_feed(
            &DisableRequest {
                current_feed: &enabled,
                revision: None,
                issued_at: NOW,
                floor: None,
            },
            &keys.authorization,
        )
        .unwrap();
        let view = verify_feed_strict(&disabled, &keys.update_keys).unwrap();
        assert_eq!(view.authorization().revision(), 4);
        assert_eq!(
            view.authorization().max_version(),
            Some("v0.9.13".parse().unwrap())
        );
        assert!(matches!(
            view.authorization().status(),
            OperatorStatus::Disabled
        ));
        assert!(view.lease().is_none());

        let value: Value = serde_json::from_slice(&disabled).unwrap();
        assert!(value["lease"].is_null());
        let payload: Value =
            serde_json::from_slice(&decode_payload(&value["authorization"])).unwrap();
        assert_eq!(payload["status"], "disabled");
        assert_eq!(payload["maxVersion"], "v0.9.13");
        assert!(payload.get("artifact").is_none());
        assert!(payload.get("maxNotAfter").is_none());

        let lower_floor = disable_feed(
            &DisableRequest {
                current_feed: &disabled,
                revision: None,
                issued_at: NOW + 1,
                floor: Some("v0.9.12".parse().unwrap()),
            },
            &keys.authorization,
        )
        .unwrap();
        let lower_view = verify_feed_strict(&lower_floor, &keys.update_keys).unwrap();
        assert_eq!(lower_view.authorization().revision(), 5);
        assert_eq!(
            lower_view.authorization().max_version(),
            Some("v0.9.13".parse().unwrap()),
            "a disable must not lower the withdrawn version floor"
        );

        let raised_floor = disable_feed(
            &DisableRequest {
                current_feed: &disabled,
                revision: Some(6),
                issued_at: NOW + 1,
                floor: Some("v0.9.14".parse().unwrap()),
            },
            &keys.authorization,
        )
        .unwrap();
        let raised_view = verify_feed_strict(&raised_floor, &keys.update_keys).unwrap();
        assert_eq!(raised_view.authorization().revision(), 6);
        assert_eq!(
            raised_view.authorization().max_version(),
            Some("v0.9.14".parse().unwrap())
        );

        // Re-authorizing the withdrawn version is refused; a higher version is allowed.
        let (old_dir, old_path) = artifact_path("v0.9.13");
        let error = authorize_feed(
            &AuthorizeRequest {
                artifact_path: &old_path,
                version: "v0.9.13".parse().unwrap(),
                revision: 7,
                issued_at: NOW + 2,
                max_not_after: NOW + 20 * DAY,
                expected_sha256: None,
                minimum_revision: None,
                previous_feed: Some(&disabled),
            },
            &keys.authorization,
        )
        .unwrap_err();
        assert!(matches!(error, CliError::VersionPolicy));
        drop(old_dir);

        let (_new_dir, new_path) = artifact_path("v0.9.14");
        let allowed = authorize_feed(
            &AuthorizeRequest {
                artifact_path: &new_path,
                version: "v0.9.14".parse().unwrap(),
                revision: 7,
                issued_at: NOW + 2,
                max_not_after: NOW + 20 * DAY,
                expected_sha256: None,
                minimum_revision: None,
                previous_feed: Some(&disabled),
            },
            &keys.authorization,
        )
        .unwrap();
        assert!(verify_feed_strict(&allowed, &keys.update_keys).is_ok());
    }

    #[test]
    fn verify_rejects_wrong_role_key_and_tampered_envelope() {
        let keys = test_keys();
        let (_dir, original) = authorized_feed(&keys, 2, "v0.9.13", NOW - DAY, NOW + 30 * DAY);
        let leased = renew(&keys, &original, NOW).unwrap();
        let valid = verify_feed_strict(&leased, &keys.update_keys).unwrap();
        assert!(valid.lease().is_some());

        let swapped = UpdateKeys::new(keys.public_lease, keys.public_auth).unwrap();
        assert_eq!(
            verify_feed_strict(&leased, &swapped).unwrap_err(),
            OperatorFeedError::AuthorizationSignature
        );

        let value: Value = serde_json::from_slice(&leased).unwrap();
        let auth_payload = decode_payload(&value["authorization"]);
        let lease_payload = decode_payload(&value["lease"]);

        let lease_signed_auth = feed_json(
            &sign_wire(&keys.lease, AUTHORIZATION_DOMAIN, &auth_payload),
            Some(&value["lease"]),
        );
        assert_eq!(
            verify_feed_strict(&lease_signed_auth, &keys.update_keys).unwrap_err(),
            OperatorFeedError::AuthorizationSignature
        );

        let auth_signed_lease = feed_json(
            &value["authorization"],
            Some(&sign_wire(
                &keys.authorization,
                LEASE_DOMAIN,
                &lease_payload,
            )),
        );
        assert_eq!(
            verify_feed_strict(&auth_signed_lease, &keys.update_keys).unwrap_err(),
            OperatorFeedError::LeaseSignature
        );

        let wrong_key = SigningKey::from_bytes(&[0x33; 32]).verifying_key();
        assert_eq!(
            verify_authorization_strict(&leased, &wrong_key).unwrap_err(),
            OperatorFeedError::AuthorizationSignature
        );

        let mut modified_payload: Value = serde_json::from_slice(&auth_payload).unwrap();
        modified_payload["revision"] = json!(99);
        let modified_payload = serde_json::to_vec(&modified_payload).unwrap();
        let mut tampered = value.clone();
        tampered["authorization"]["payload"] = json!(STANDARD.encode(&modified_payload));
        assert_eq!(
            verify_feed_strict(&serde_json::to_vec(&tampered).unwrap(), &keys.update_keys)
                .unwrap_err(),
            OperatorFeedError::AuthorizationSignature
        );

        let mut bad_signature = value.clone();
        let mut signature_bytes = STANDARD
            .decode(
                bad_signature["authorization"]["signature"]
                    .as_str()
                    .unwrap(),
            )
            .unwrap();
        signature_bytes[0] ^= 1;
        bad_signature["authorization"]["signature"] = json!(STANDARD.encode(signature_bytes));
        assert_eq!(
            verify_feed_strict(
                &serde_json::to_vec(&bad_signature).unwrap(),
                &keys.update_keys
            )
            .unwrap_err(),
            OperatorFeedError::AuthorizationSignature
        );

        let mut unknown_envelope_field = value.clone();
        unknown_envelope_field["authorization"]["extra"] = json!(true);
        assert_eq!(
            verify_feed_strict(
                &serde_json::to_vec(&unknown_envelope_field).unwrap(),
                &keys.update_keys
            )
            .unwrap_err(),
            OperatorFeedError::AuthorizationEnvelope
        );

        let mut unknown_payload_field: Value = serde_json::from_slice(&auth_payload).unwrap();
        unknown_payload_field["injected"] = json!(true);
        let unknown_payload = serde_json::to_vec(&unknown_payload_field).unwrap();
        let unknown_field_feed = feed_json(
            &sign_wire(&keys.authorization, AUTHORIZATION_DOMAIN, &unknown_payload),
            None,
        );
        assert_eq!(
            verify_feed_strict(&unknown_field_feed, &keys.update_keys).unwrap_err(),
            OperatorFeedError::AuthorizationPayload
        );

        let auth = value["authorization"].clone();
        let anonymous =
            format!("{{\"authorization\":{auth},\"authorization\":{auth},\"lease\":null}}");
        assert_eq!(
            verify_feed_strict(anonymous.as_bytes(), &keys.update_keys).unwrap_err(),
            OperatorFeedError::EnvelopeShape
        );
        let extra_top = format!("{{\"authorization\":{auth},\"lease\":null,\"extra\":1}}");
        assert_eq!(
            verify_feed_strict(extra_top.as_bytes(), &keys.update_keys).unwrap_err(),
            OperatorFeedError::EnvelopeShape
        );
    }

    #[test]
    fn renewal_rejects_wrong_binding_and_wrong_signing_key() {
        let keys = test_keys();
        let (_dir, original) = authorized_feed(&keys, 2, "v0.9.13", NOW - DAY, NOW + 30 * DAY);
        let view = verify_feed_strict(&original, &keys.update_keys).unwrap();
        let authorization = view.authorization();
        let max_not_after = match authorization.status() {
            OperatorStatus::Enabled { max_not_after, .. } => *max_not_after,
            OperatorStatus::Disabled => panic!("expected enabled"),
        };

        let bound_lease = |revision: u64, digest: String| {
            serde_json::to_vec(&json!({
                "schema": 1,
                "authorizationRevision": revision,
                "authorizationSha256": digest,
                "sequence": 1,
                "issuedAt": NOW,
                "expiresAt": NOW + DAY,
            }))
            .unwrap()
        };
        let mut forged = serde_json::from_slice::<Value>(&original).unwrap();
        let good_digest = hex::encode(authorization.digest());
        let wrong_digest = "0".repeat(64);
        forged["lease"] = sign_wire(
            &keys.lease,
            LEASE_DOMAIN,
            &bound_lease(authorization.revision() + 1, good_digest.clone()),
        );
        let error = renew(&keys, &serde_json::to_vec(&forged).unwrap(), NOW).unwrap_err();
        assert!(matches!(
            error,
            CliError::Feed(OperatorFeedError::LeaseBinding)
        ));

        forged["lease"] = sign_wire(
            &keys.lease,
            LEASE_DOMAIN,
            &bound_lease(authorization.revision(), wrong_digest),
        );
        let error = renew(&keys, &serde_json::to_vec(&forged).unwrap(), NOW).unwrap_err();
        assert!(matches!(
            error,
            CliError::Feed(OperatorFeedError::LeaseBinding)
        ));

        let _ = max_not_after;

        let error = renew_feed(
            &RenewRequest {
                current_feed: &original,
                authorization_key: &keys.public_auth,
                lease_key: &keys.public_lease,
                now: NOW,
            },
            &keys.authorization,
        )
        .unwrap_err();
        assert!(matches!(error, CliError::LeaseKeyMismatch));

        let (_lease_signed_dir, lease_signed) = {
            let (dir, path) = artifact_path("v0.9.14");
            let payload = serde_json::to_vec(&json!({
                "schema": 1, "product": PRODUCT, "channel": CHANNEL, "platform": PLATFORM,
                "revision": 1, "issuedAt": NOW - DAY, "status": "enabled",
                "maxVersion": "v0.9.14", "maxNotAfter": NOW + 30 * DAY,
                "artifact": {
                    "version": "v0.9.14", "name": "BrowserHarbor-0.9.14-x64.exe",
                    "size": ARTIFACT_BYTES.len(), "sha256": hex::encode(Sha256::digest(ARTIFACT_BYTES)),
                },
            }))
            .unwrap();
            let feed = feed_json(
                &sign_wire(&keys.lease, AUTHORIZATION_DOMAIN, &payload),
                None,
            );
            let _ = path;
            (dir, feed)
        };
        let error = renew(&keys, &lease_signed, NOW).unwrap_err();
        assert!(matches!(
            error,
            CliError::Feed(OperatorFeedError::AuthorizationSignature)
        ));
    }

    #[test]
    fn authorize_enforces_revision_floor_and_previous_policy() {
        let keys = test_keys();
        let (_dir, previous) = authorized_feed(&keys, 2, "v0.9.13", NOW - DAY, NOW + 30 * DAY);
        let (_artifact_dir, path) = artifact_path("v0.9.13");

        let mut request = AuthorizeRequest {
            artifact_path: &path,
            version: "v0.9.13".parse().unwrap(),
            revision: 1,
            issued_at: NOW,
            max_not_after: NOW + 10 * DAY,
            expected_sha256: None,
            minimum_revision: Some(3),
            previous_feed: Some(&previous),
        };
        let error = authorize_feed(&request, &keys.authorization).unwrap_err();
        assert!(matches!(error, CliError::RevisionFloor(3)));

        request.minimum_revision = None;
        let error = authorize_feed(&request, &keys.authorization).unwrap_err();
        assert!(matches!(error, CliError::RevisionBelowPrevious(2)));

        request.revision = 2;
        let error = authorize_feed(&request, &keys.authorization).unwrap_err();
        assert!(matches!(error, CliError::RevisionConflict(2)));

        let (_newer_dir, newer_path) = artifact_path("v0.9.12");
        let downgrade = AuthorizeRequest {
            artifact_path: &newer_path,
            version: "v0.9.12".parse().unwrap(),
            revision: 3,
            issued_at: NOW,
            max_not_after: NOW + 10 * DAY,
            expected_sha256: None,
            minimum_revision: None,
            previous_feed: Some(&previous),
        };
        let error = authorize_feed(&downgrade, &keys.authorization).unwrap_err();
        assert!(matches!(error, CliError::VersionPolicy));

        let same = authorize_feed(&request, &keys.authorization);
        // Same version and identity at a higher revision is allowed after fixing revision.
        request.revision = 4;
        let allowed = authorize_feed(&request, &keys.authorization).unwrap();
        assert!(verify_feed_strict(&allowed, &keys.update_keys).is_ok());
        let _ = same;
    }

    #[test]
    fn invalid_key_errors_do_not_echo_secret_material() {
        let secret = "super-secret-key-material-that-must-not-appear";
        let error = parse_signing_key_text(AUTHORIZATION_KEY_ENV, secret).unwrap_err();
        let message = error.to_string();
        assert!(!message.contains(secret));
        assert!(message.contains(AUTHORIZATION_KEY_ENV));

        let error = parse_public_key_text("authorization", secret).unwrap_err();
        let message = error.to_string();
        assert!(!message.contains(secret));

        let valid_hex = "11".repeat(32);
        let key = parse_signing_key_text(LEASE_KEY_ENV, &valid_hex).unwrap();
        assert_eq!(key.to_bytes(), [0x11; 32]);
    }

    #[test]
    fn cli_verify_handles_keys_and_never_accepts_or_echoes_secret_flags() {
        let keys = test_keys();
        let (_dir, feed) = authorized_feed(&keys, 2, "v0.9.13", NOW - DAY, NOW + 30 * DAY);
        let feed_dir = tempfile::tempdir().unwrap();
        let feed_path = feed_dir.path().join("app-update.json");
        fs::write(&feed_path, &feed).unwrap();

        let args = [
            OsString::from("verify"),
            OsString::from("--feed"),
            feed_path.clone().into_os_string(),
            OsString::from("--authorization-public-key"),
            OsString::from(hex::encode(keys.public_auth.to_bytes())),
            OsString::from("--lease-public-key-file"),
            {
                let path = feed_dir.path().join("lease.pub");
                fs::write(&path, hex::encode(keys.public_lease.to_bytes())).unwrap();
                path.into_os_string()
            },
            OsString::from("--now"),
            OsString::from(NOW.to_string()),
        ];
        run(args.into_iter()).unwrap();

        let swapped = [
            OsString::from("verify"),
            OsString::from("--feed"),
            feed_path.into_os_string(),
            OsString::from("--authorization-public-key"),
            OsString::from(hex::encode(keys.public_lease.to_bytes())),
            OsString::from("--lease-public-key"),
            OsString::from(hex::encode(keys.public_auth.to_bytes())),
            OsString::from("--now"),
            OsString::from(NOW.to_string()),
        ];
        let error = run(swapped.into_iter()).unwrap_err();
        assert!(matches!(
            error,
            CliError::Feed(OperatorFeedError::AuthorizationSignature)
        ));

        let secret = "must-not-be-echoed-secret";
        let error = run([
            OsString::from("authorize"),
            OsString::from("--private-key"),
            OsString::from(secret),
        ]
        .into_iter())
        .unwrap_err();
        assert!(matches!(error, CliError::UnknownOption));
        assert!(!error.to_string().contains(secret));
    }
}
