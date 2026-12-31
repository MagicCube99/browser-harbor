//! Pure protocol for signed authorization of stable Windows x64 updates.

use std::{collections::BTreeMap, fmt, num::NonZeroU64, str::FromStr};

use base64::{Engine, engine::general_purpose::STANDARD};
use ed25519_dalek::{Signature, VerifyingKey};
use serde::{Deserialize, Deserializer, Serialize, de};
use sha2::{Digest, Sha256};
use thiserror::Error;

pub const MAX_FEED_BYTES: usize = 32 * 1024;
pub const MAX_ARTIFACT_BYTES: u64 = 10 * 1024 * 1024;

pub const AUTHORIZATION_DOMAIN: &[u8] = b"BrowserHarbor.app-update.authorization.v1\0";
const DAY: u64 = 86_400;
pub const MAX_AUTHORIZATION_LIFETIME: u64 = 365 * DAY;
pub const ISSUANCE_TOLERANCE: u64 = 300;
// UTC Unix seconds through 9999-12-31 23:59:59.
pub const MAX_UTC: u64 = 253_402_300_799;

type Sha256Bytes = [u8; 32];

#[derive(Debug, Error)]
pub enum FeedError {
    #[error("feed exceeds 32 KiB")]
    TooLarge,
    #[error("invalid feed envelope")]
    Envelope(#[source] serde_json::Error),
    #[error("invalid authorization encoding")]
    AuthorizationEncoding,
    #[error("authorization signature failed verification")]
    AuthorizationSignature,
    #[error("update key must be a non-weak Ed25519 key")]
    InvalidKeys,
    #[error("local UTC seconds are out of range")]
    InvalidClock,
    #[error("stored update watermark is inconsistent")]
    InvalidWatermark,
}

#[derive(Debug, Error, PartialEq, Eq)]
#[error("expected a stable vX.Y.Z version")]
pub struct VersionError;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct StableVersion([u64; 3]);

impl FromStr for StableVersion {
    type Err = VersionError;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        let mut parts = input.strip_prefix('v').ok_or(VersionError)?.split('.');
        let mut version = [0; 3];
        for component in &mut version {
            let part = parts.next().ok_or(VersionError)?;
            if part.is_empty()
                || (part.len() > 1 && part.starts_with('0'))
                || !part.bytes().all(|byte| byte.is_ascii_digit())
            {
                return Err(VersionError);
            }
            *component = part.parse().map_err(|_| VersionError)?;
        }
        if parts.next().is_some() {
            return Err(VersionError);
        }
        Ok(Self(version))
    }
}

impl fmt::Display for StableVersion {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [major, minor, patch] = self.0;
        write!(formatter, "v{major}.{minor}.{patch}")
    }
}

impl Serialize for StableVersion {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for StableVersion {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(de::Error::custom)
    }
}

/// Public verification key provisioned by the integration, not by a feed.
#[derive(Debug)]
pub struct UpdateKeys {
    authorization: VerifyingKey,
}

impl UpdateKeys {
    pub fn new(authorization: VerifyingKey) -> Result<Self, FeedError> {
        if authorization.is_weak() {
            return Err(FeedError::InvalidKeys);
        }
        Ok(Self { authorization })
    }
}

/// A source with a verified authorization signature, not necessarily installable.
#[derive(Debug)]
pub struct AuthenticatedFeed {
    revision: Option<NonZeroU64>,
    digest: Sha256Bytes,
    signed_authorization: Option<Authorization>,
    supported_envelope: bool,
    source: Box<[u8]>,
}

impl AuthenticatedFeed {
    fn supported_authorization(&self) -> Option<&Authorization> {
        self.signed_authorization
            .as_ref()
            .filter(|_| self.supported_envelope)
    }
}

/// Per-user state; use the returned state even when the decision has no candidate.
/// Loading, integrity checks and atomic persistence are the integration's responsibility.
#[derive(Debug, Default, PartialEq, Eq, Clone, Serialize, Deserialize)]
#[serde(try_from = "Object<WatermarkFields>")]
pub struct UpdateWatermark {
    authorization: Option<CounterMark>,
    approved: Option<ApprovedVersion>,
    withdrawn_through: Option<StableVersion>,
    latest_utc: Option<Utc>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WatermarkFields {
    #[serde(deserialize_with = "required_nullable")]
    authorization: Option<Object<CounterMark>>,
    #[serde(deserialize_with = "required_nullable")]
    approved: Option<Object<ApprovedVersion>>,
    #[serde(deserialize_with = "required_nullable")]
    withdrawn_through: Option<StableVersion>,
    #[serde(deserialize_with = "required_nullable")]
    latest_utc: Option<Utc>,
}

impl TryFrom<Object<WatermarkFields>> for UpdateWatermark {
    type Error = FeedError;

    fn try_from(Object(fields): Object<WatermarkFields>) -> Result<Self, Self::Error> {
        let watermark = Self {
            authorization: fields.authorization.map(|mark| mark.0),
            approved: fields.approved.map(|mark| mark.0),
            withdrawn_through: fields.withdrawn_through,
            latest_utc: fields.latest_utc,
        };
        let auth = watermark.authorization;
        let approved = watermark.approved;
        if ((approved.is_some() || auth.is_some()) && watermark.latest_utc.is_none())
            || approved
                .is_some_and(|version| auth.is_none_or(|mark| version.revision > mark.counter))
            || watermark
                .withdrawn_through
                .is_some_and(|floor| approved.is_none_or(|mark| mark.version < floor))
            || approved.is_some_and(|mark| match mark.identity {
                Some(identity) => {
                    mark.ambiguous || !(1..=MAX_ARTIFACT_BYTES).contains(&identity.size)
                }
                None => !mark.ambiguous && watermark.withdrawn_through != Some(mark.version),
            })
        {
            return Err(FeedError::InvalidWatermark);
        }
        Ok(watermark)
    }
}

impl UpdateWatermark {
    // The evaluator may advance its UTC observation without advancing any signed
    // control. Its caller still requires a candidate, so clock rollback fails.
    pub(super) fn same_signed_state(&self, other: &Self) -> bool {
        self.authorization == other.authorization
            && self.approved == other.approved
            && self.withdrawn_through == other.withdrawn_through
    }

    pub fn authorization_revision(&self) -> Option<u64> {
        self.authorization.map(|mark| mark.counter.get())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CounterMark {
    counter: NonZeroU64,
    #[serde(deserialize_with = "required_nullable")]
    digest: Option<Sha256Bytes>, // None means equivocation at this counter, never reset by a tie.
}

impl CounterMark {
    fn observe(slot: &mut Option<Self>, counter: NonZeroU64, digest: Sha256Bytes) {
        match slot {
            Some(mark) if counter < mark.counter => {}
            Some(mark) if counter == mark.counter => {
                if mark.digest != Some(digest) {
                    mark.digest = None;
                }
            }
            _ => {
                *slot = Some(Self {
                    counter,
                    digest: Some(digest),
                })
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ApprovedVersion {
    version: StableVersion,
    #[serde(deserialize_with = "nullable_object")]
    identity: Option<ArtifactIdentity>,
    ambiguous: bool,
    revision: NonZeroU64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ArtifactIdentity {
    size: u64,
    sha256: Sha256Bytes,
}

#[cfg(test)]
pub(crate) fn fixture_candidate(version: &str, installed: &str) -> VerifiedCandidate {
    let version: StableVersion = version
        .parse()
        .expect("fixture target version must be a stable version");
    let installed: StableVersion = installed
        .parse()
        .expect("fixture installed version must be a stable version");
    let [major, minor, patch] = version.0;
    let artifact = Artifact {
        version,
        name: format!("BrowserHarbor-{major}.{minor}.{patch}-x64.exe"),
        identity: ArtifactIdentity {
            size: 64,
            sha256: [0x5a; 32],
        },
    };
    VerifiedCandidate {
        artifact,
        signed_feed: vec![0x7b; 64].into_boxed_slice(),
        authorization: (
            NonZeroU64::new(1).expect("nonzero fixture revision"),
            [0x11; 32],
        ),
        installed,
    }
}

#[derive(Debug, Clone)]
pub struct VerifiedCandidate {
    artifact: Artifact,
    signed_feed: Box<[u8]>,
    authorization: (NonZeroU64, Sha256Bytes),
    installed: StableVersion,
}

impl VerifiedCandidate {
    pub(super) fn installed(&self) -> StableVersion {
        self.installed
    }

    pub(crate) fn same_authorized_release(&self, other: &Self) -> bool {
        self.authorization == other.authorization && self.artifact == other.artifact
    }

    pub fn version(&self) -> StableVersion {
        self.artifact.version
    }

    pub fn asset_name(&self) -> &str {
        &self.artifact.name
    }

    pub fn size(&self) -> u64 {
        self.artifact.identity.size
    }

    pub fn sha256(&self) -> &[u8; 32] {
        &self.artifact.identity.sha256
    }

    /// Exact feed containing both signatures. Reauthenticate and reevaluate it before use.
    pub fn signed_feed(&self) -> &[u8] {
        &self.signed_feed
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeedBlock {
    NoAuthenticatedFeed,
    UnsupportedAuthorization,
    AuthorizationConflict,
    AuthorizationReplay,
    AuthorizationNotYetValid,
    AuthorizationExpired,
    Disabled,
    VersionRegressed,
    ArtifactConflict,
    NotNewer,
    ClockRollback,
}

#[derive(Debug)]
pub struct FeedDecision {
    pub watermark: UpdateWatermark,
    pub candidate: Option<VerifiedCandidate>,
    pub block: Option<FeedBlock>,
}

/// Discard an individual host's size, envelope, encoding or signature error.
/// A verified but unsupported authorization is `Ok`: keep it in the batch so it
/// cannot be hidden by another host with an older usable authorization.
pub fn authenticate_feed(bytes: &[u8], keys: &UpdateKeys) -> Result<AuthenticatedFeed, FeedError> {
    if bytes.len() > MAX_FEED_BYTES {
        return Err(FeedError::TooLarge);
    }
    let outer: AuthorizationEnvelope =
        serde_json::from_slice(bytes).map_err(FeedError::Envelope)?;
    let wire = outer.authorization.0;
    let (payload, signature) = wire.decode().ok_or(FeedError::AuthorizationEncoding)?;
    verify(
        &keys.authorization,
        AUTHORIZATION_DOMAIN,
        &payload,
        &signature,
    )
    .map_err(|_| FeedError::AuthorizationSignature)?;
    let signed_authorization = Authorization::parse(&payload);
    let revision = signed_authorization
        .as_ref()
        .map(|auth| auth.revision)
        .or_else(|| parse_object::<RevisionHint>(&payload).map(|hint| hint.revision));
    let digest = Sha256::digest(&payload).into();
    Ok(AuthenticatedFeed {
        revision,
        digest,
        signed_authorization,
        supported_envelope: wire.is_supported(),
        source: bytes.into(),
    })
}

/// Decide from all authenticated hosts, independently of response order. Persist
/// the returned watermark before allowing a candidate to proceed to preparation.
pub fn evaluate(
    feeds: &[AuthenticatedFeed],
    prior: &UpdateWatermark,
    installed: StableVersion,
    now_utc: u64,
) -> Result<FeedDecision, FeedError> {
    let now = Utc::new(now_utc).ok_or(FeedError::InvalidClock)?;
    let mut watermark = prior.clone();
    // Only establish a clock floor from an authenticated observation, not outages.
    let rollback = prior.latest_utc.is_some_and(|last| now < last);
    if !feeds.is_empty() && !rollback {
        watermark.latest_utc = Some(now);
    }
    let decision = select(feeds, prior, &mut watermark, installed, now);
    let (candidate, block) = if rollback {
        (None, Some(FeedBlock::ClockRollback))
    } else {
        match decision {
            Ok(candidate) => (Some(candidate), None),
            Err(block) => (None, Some(block)),
        }
    };
    Ok(FeedDecision {
        watermark,
        candidate,
        block,
    })
}

fn select(
    feeds: &[AuthenticatedFeed],
    prior: &UpdateWatermark,
    watermark: &mut UpdateWatermark,
    installed: StableVersion,
    now: Utc,
) -> Result<VerifiedCandidate, FeedBlock> {
    if feeds.is_empty() {
        return Err(FeedBlock::NoAuthenticatedFeed);
    }
    let mut revisions = BTreeMap::<_, Vec<_>>::new();
    let mut unranked = false;
    for feed in feeds {
        if let Some(revision) = feed.revision {
            CounterMark::observe(&mut watermark.authorization, revision, feed.digest);
            revisions.entry(revision).or_default().push(feed);
        } else {
            unranked = true;
        }
    }
    let Some((revision, latest)) = revisions.pop_last() else {
        return Err(FeedBlock::UnsupportedAuthorization);
    };
    let Some(mark) = watermark.authorization else {
        return Err(FeedBlock::UnsupportedAuthorization);
    };
    if revision < mark.counter {
        return Err(if unranked {
            FeedBlock::UnsupportedAuthorization
        } else {
            FeedBlock::AuthorizationReplay
        });
    }
    // Use uniquely signed lower revisions in the same observation to protect the
    // release history (e.g. changed bytes at the same version on another mirror).
    // A replay below prior state must not rewrite historical identities.
    for (revision, records) in revisions {
        let previous = prior.authorization;
        if previous.is_some_and(|mark| revision < mark.counter) {
            continue;
        }
        let Some(first) = records.first() else {
            continue;
        };
        let prior_mark = previous.filter(|mark| mark.counter == revision);
        let agrees = records.iter().all(|record| record.digest == first.digest)
            && prior_mark.is_none_or(|mark| mark.digest == Some(first.digest));
        if agrees {
            if let Some(auth) = records
                .iter()
                .find_map(|record| record.supported_authorization())
            {
                let _ = observe_version(watermark, auth, now);
            }
        } else {
            observe_artifact_conflict(watermark, &records, revision, now);
        }
    }
    let Some(digest) = mark.digest else {
        observe_artifact_conflict(watermark, &latest, revision, now);
        return Err(FeedBlock::AuthorizationConflict);
    };
    let Some((authorization, authorized_feed)) = latest
        .iter()
        .filter(|record| record.digest == digest)
        .find_map(|record| {
            record
                .supported_authorization()
                .map(|authorization| (authorization, *record))
        })
    else {
        return Err(FeedBlock::UnsupportedAuthorization);
    };
    let version_status = observe_version(watermark, authorization, now);
    let selection = match &authorization.status {
        Status::Disabled => {
            version_status?;
            Err(FeedBlock::Disabled)
        }
        Status::Enabled {
            artifact,
            max_not_after,
        } => {
            version_status?;
            if now >= *max_not_after {
                Err(FeedBlock::AuthorizationExpired)
            } else if artifact.version <= installed {
                Err(FeedBlock::NotNewer)
            } else {
                Ok(VerifiedCandidate {
                    artifact: artifact.clone(),
                    signed_feed: authorized_feed.source.clone(),
                    authorization: (revision, digest),
                    installed,
                })
            }
        }
    };
    if unranked {
        Err(FeedBlock::UnsupportedAuthorization)
    } else {
        selection
    }
}

fn observe_artifact_conflict(
    watermark: &mut UpdateWatermark,
    records: &[&AuthenticatedFeed],
    revision: NonZeroU64,
    now: Utc,
) {
    let mut identities = BTreeMap::<StableVersion, Option<ArtifactIdentity>>::new();
    for auth in records
        .iter()
        .filter_map(|record| record.signed_authorization.as_ref())
    {
        if auth.issued_at.0 > now.0 + ISSUANCE_TOLERANCE {
            continue;
        }
        if let Status::Enabled { artifact, .. } = &auth.status {
            identities
                .entry(artifact.version)
                .and_modify(|identity| {
                    if *identity != Some(artifact.identity) {
                        *identity = None;
                    }
                })
                .or_insert(Some(artifact.identity));
        }
    }
    if let Some(mark) = watermark.approved
        && mark.revision == revision
        && let Some(established) = mark.identity
        && let Some(observed) = identities.get_mut(&mark.version)
        && *observed != Some(established)
    {
        *observed = None;
    }
    // A conflicted revision cannot establish a new identity, even if only one
    // of its records names the highest version. Keep that version as a floor;
    // at an established version, only ambiguity within its original revision
    // can invalidate its identity.
    if let Some((version, identity)) = identities.pop_last()
        && watermark
            .withdrawn_through
            .is_none_or(|floor| version > floor)
        && watermark.approved.is_none_or(|mark| {
            version > mark.version
                || (version == mark.version && mark.revision == revision && identity.is_none())
        })
    {
        watermark.approved = Some(ApprovedVersion {
            version,
            identity: None,
            ambiguous: true,
            revision,
        });
    }
}

fn observe_version(
    watermark: &mut UpdateWatermark,
    authorization: &Authorization,
    now: Utc,
) -> Result<(), FeedBlock> {
    if authorization.issued_at.0 > now.0 + ISSUANCE_TOLERANCE {
        return Err(FeedBlock::AuthorizationNotYetValid);
    }
    let Status::Enabled { artifact, .. } = &authorization.status else {
        let floor = authorization
            .max_version
            .max(watermark.approved.map(|mark| mark.version));
        watermark.withdrawn_through = watermark.withdrawn_through.max(floor);
        if let Some(version) = floor
            && watermark.approved.is_none_or(|mark| mark.version < version)
        {
            watermark.approved = Some(ApprovedVersion {
                version,
                identity: None,
                ambiguous: false,
                revision: authorization.revision,
            });
        }
        return Ok(());
    };
    let version = artifact.version;
    if watermark
        .withdrawn_through
        .is_some_and(|floor| version <= floor)
    {
        return Err(FeedBlock::VersionRegressed);
    }
    if let Some(mark) = watermark.approved {
        if version < mark.version {
            return Err(FeedBlock::VersionRegressed);
        }
        if version == mark.version {
            return if mark.ambiguous || mark.identity != Some(artifact.identity) {
                Err(FeedBlock::ArtifactConflict)
            } else {
                Ok(()) // Keep the revision that first established this identity.
            };
        }
    }
    watermark.approved = Some(ApprovedVersion {
        version,
        identity: Some(artifact.identity),
        ambiguous: false,
        revision: authorization.revision,
    });
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "u64", into = "u64")]
struct Utc(u64);

impl Utc {
    fn new(seconds: u64) -> Option<Self> {
        (seconds <= MAX_UTC).then_some(Self(seconds))
    }
}

impl TryFrom<u64> for Utc {
    type Error = FeedError;

    fn try_from(seconds: u64) -> Result<Self, Self::Error> {
        Self::new(seconds).ok_or(FeedError::InvalidClock)
    }
}

impl From<Utc> for u64 {
    fn from(time: Utc) -> Self {
        time.0
    }
}

#[derive(Deserialize)]
struct WireEnvelope {
    payload: String,
    signature: String,
    // Prevent duplicate signed fields (checked by the derive) without letting
    // irrelevant unsigned fields conceal an otherwise identifiable control.
    #[serde(flatten)]
    extensions: BTreeMap<String, de::IgnoredAny>,
}

impl WireEnvelope {
    fn is_supported(&self) -> bool {
        self.extensions.is_empty()
    }

    fn decode(&self) -> Option<(Vec<u8>, Signature)> {
        let payload = STANDARD.decode(&self.payload).ok()?;
        let signature = STANDARD.decode(&self.signature).ok()?;
        Some((payload, Signature::from_slice(&signature).ok()?))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AuthorizationEnvelope {
    authorization: Object<WireEnvelope>,
}

// Serde's derived structs also accept positional arrays by default. Feed
// objects must use named fields; forward only maps so field/duplicate checks
// remain in the derives rather than parsing via a lossy JSON Value.
#[derive(Debug)]
struct Object<T>(T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Object<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor<T>(std::marker::PhantomData<T>);

        impl<'de, T: Deserialize<'de>> de::Visitor<'de> for Visitor<T> {
            type Value = Object<T>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a JSON object")
            }

            fn visit_map<A: de::MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                T::deserialize(de::value::MapAccessDeserializer::new(map)).map(Object)
            }
        }

        deserializer.deserialize_map(Visitor(std::marker::PhantomData))
    }
}

fn parse_object<'de, T: Deserialize<'de>>(payload: &'de [u8]) -> Option<T> {
    serde_json::from_slice::<Object<T>>(payload)
        .ok()
        .map(|object| object.0)
}

fn verify(
    key: &VerifyingKey,
    domain: &[u8],
    payload: &[u8],
    signature: &Signature,
) -> Result<(), ed25519_dalek::SignatureError> {
    key.verify_strict(&[domain, payload].concat(), signature)
}

#[derive(Deserialize)]
struct RevisionHint {
    revision: NonZeroU64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AuthorizationPayload {
    schema: u64,
    product: String,
    channel: String,
    platform: String,
    revision: NonZeroU64,
    issued_at: Utc,
    status: WireStatus,
    #[serde(deserialize_with = "required_nullable")]
    max_version: Option<StableVersion>,
    #[serde(default, deserialize_with = "non_null_if_present")]
    max_not_after: Option<Utc>,
    #[serde(default, deserialize_with = "non_null_if_present")]
    artifact: Option<Object<ArtifactPayload>>,
}

fn required_nullable<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    Option::deserialize(deserializer)
}

fn nullable_object<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    Option::<Object<T>>::deserialize(deserializer).map(|object| object.map(|object| object.0))
}

fn non_null_if_present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(deserializer).map(Some)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
enum WireStatus {
    Enabled,
    Disabled,
}

#[derive(Debug, Clone)]
struct Authorization {
    revision: NonZeroU64,
    issued_at: Utc,
    status: Status,
    max_version: Option<StableVersion>,
}

#[derive(Debug, Clone)]
enum Status {
    Disabled,
    Enabled {
        artifact: Artifact,
        max_not_after: Utc,
    },
}

impl Authorization {
    fn parse(payload: &[u8]) -> Option<Self> {
        let wire: AuthorizationPayload = parse_object(payload)?;
        if wire.schema != 1
            || wire.product != "browser-harbor"
            || wire.channel != "stable"
            || wire.platform != "windows-x64"
        {
            return None;
        }
        let status = match (wire.status, wire.max_not_after, wire.artifact) {
            (WireStatus::Disabled, None, None) => Status::Disabled,
            (WireStatus::Enabled, Some(max_not_after), Some(Object(artifact)))
                if max_not_after > wire.issued_at
                    && max_not_after.0 <= wire.issued_at.0 + MAX_AUTHORIZATION_LIFETIME
                    && wire.max_version == Some(artifact.version) =>
            {
                Status::Enabled {
                    artifact: Artifact::validate(artifact)?,
                    max_not_after,
                }
            }
            _ => return None,
        };
        Some(Self {
            revision: wire.revision,
            issued_at: wire.issued_at,
            status,
            max_version: wire.max_version,
        })
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ArtifactPayload {
    version: StableVersion,
    name: String,
    size: u64,
    sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Artifact {
    version: StableVersion,
    name: String,
    identity: ArtifactIdentity,
}

impl Artifact {
    fn validate(wire: ArtifactPayload) -> Option<Self> {
        // Release packaging strips the `v` tag prefix from the filename.
        let [major, minor, patch] = wire.version.0;
        if wire.name != format!("BrowserHarbor-{major}.{minor}.{patch}-x64.exe")
            || !(1..=MAX_ARTIFACT_BYTES).contains(&wire.size)
        {
            return None;
        }
        let sha256 = parse_digest(&wire.sha256)?;
        Some(Self {
            version: wire.version,
            name: wire.name,
            identity: ArtifactIdentity {
                size: wire.size,
                sha256,
            },
        })
    }
}

fn parse_digest(text: &str) -> Option<Sha256Bytes> {
    if text.len() != 64
        || !text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return None;
    }
    let mut digest = [0; 32];
    hex::decode_to_slice(text, &mut digest).ok()?;
    Some(digest)
}

/// Errors from the strict, read-only operator view. Unlike host authentication,
/// this view rejects every unsupported or ambiguous envelope instead of keeping it
/// as a blocking control record.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum OperatorFeedError {
    #[error("feed exceeds 32 KiB")]
    TooLarge,
    #[error("feed is not valid JSON")]
    Json,
    #[error("feed envelope must contain exactly one authorization")]
    EnvelopeShape,
    #[error("authorization envelope is malformed or has unknown fields")]
    AuthorizationEnvelope,
    #[error("authorization signature failed verification")]
    AuthorizationSignature,
    #[error("authorization payload is unsupported or malformed")]
    AuthorizationPayload,
    #[error("verification key is weak or invalid")]
    InvalidKey,
    #[error("base64 payload or signature is not canonical")]
    NonCanonicalEncoding,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperatorArtifact {
    version: StableVersion,
    name: String,
    size: u64,
    sha256: Sha256Bytes,
}

impl OperatorArtifact {
    pub fn version(&self) -> StableVersion {
        self.version
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    pub fn sha256(&self) -> &[u8; 32] {
        &self.sha256
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OperatorStatus {
    Disabled,
    Enabled {
        artifact: OperatorArtifact,
        max_not_after: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperatorAuthorization {
    revision: u64,
    issued_at: u64,
    max_version: Option<StableVersion>,
    status: OperatorStatus,
    digest: Sha256Bytes,
}

impl OperatorAuthorization {
    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn issued_at(&self) -> u64 {
        self.issued_at
    }

    pub fn max_version(&self) -> Option<StableVersion> {
        self.max_version
    }

    pub fn status(&self) -> &OperatorStatus {
        &self.status
    }

    /// SHA-256 of the exact signed authorization payload bytes.
    pub fn digest(&self) -> &[u8; 32] {
        &self.digest
    }
}

#[derive(Debug, Clone)]
pub struct OperatorFeed {
    authorization: OperatorAuthorization,
    authorization_envelope: Box<[u8]>,
}

impl OperatorFeed {
    pub fn authorization(&self) -> &OperatorAuthorization {
        &self.authorization
    }

    /// Exact raw JSON object bytes of the `authorization` envelope from the input
    /// feed, preserving its signed payload and signature unchanged.
    pub fn authorization_envelope(&self) -> &[u8] {
        &self.authorization_envelope
    }
}

struct TopLevelSpans<'a> {
    authorization: &'a [u8],
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StrictWireEnvelope {
    payload: String,
    signature: String,
}

enum StrictEnvelopeError {
    Shape,
    Encoding,
}

/// Verify every signature and structural rule for a single feed without private
/// keys. Policy range checks are included; current-time expiry is the caller's
/// responsibility and is applied by the operator CLI.
pub fn verify_feed_strict(
    bytes: &[u8],
    keys: &UpdateKeys,
) -> Result<OperatorFeed, OperatorFeedError> {
    if bytes.len() > MAX_FEED_BYTES {
        return Err(OperatorFeedError::TooLarge);
    }
    let spans = scan_top_level(bytes)?;
    let authorization = parse_strict_authorization(spans.authorization, &keys.authorization)?;
    Ok(OperatorFeed {
        authorization,
        authorization_envelope: spans.authorization.into(),
    })
}

/// Verify the signed authorization object of a feed and return its operator view.
pub fn verify_authorization_strict(
    bytes: &[u8],
    authorization_key: &VerifyingKey,
) -> Result<OperatorAuthorization, OperatorFeedError> {
    if authorization_key.is_weak() {
        return Err(OperatorFeedError::InvalidKey);
    }
    if bytes.len() > MAX_FEED_BYTES {
        return Err(OperatorFeedError::TooLarge);
    }
    let spans = scan_top_level(bytes)?;
    parse_strict_authorization(spans.authorization, authorization_key)
}

fn parse_strict_authorization(
    raw_envelope: &[u8],
    key: &VerifyingKey,
) -> Result<OperatorAuthorization, OperatorFeedError> {
    let (payload, signature) =
        decode_strict_envelope(raw_envelope).map_err(|error| match error {
            StrictEnvelopeError::Shape => OperatorFeedError::AuthorizationEnvelope,
            StrictEnvelopeError::Encoding => OperatorFeedError::NonCanonicalEncoding,
        })?;
    verify(key, AUTHORIZATION_DOMAIN, &payload, &signature)
        .map_err(|_| OperatorFeedError::AuthorizationSignature)?;
    let parsed = Authorization::parse(&payload).ok_or(OperatorFeedError::AuthorizationPayload)?;
    let digest: Sha256Bytes = Sha256::digest(&payload).into();
    let Authorization {
        revision,
        issued_at,
        status,
        max_version,
    } = parsed;
    let status = match status {
        Status::Disabled => OperatorStatus::Disabled,
        Status::Enabled {
            artifact,
            max_not_after,
        } => OperatorStatus::Enabled {
            artifact: OperatorArtifact {
                version: artifact.version,
                name: artifact.name,
                size: artifact.identity.size,
                sha256: artifact.identity.sha256,
            },
            max_not_after: max_not_after.0,
        },
    };
    Ok(OperatorAuthorization {
        revision: revision.get(),
        issued_at: issued_at.0,
        max_version,
        status,
        digest,
    })
}

fn decode_strict_envelope(raw: &[u8]) -> Result<(Vec<u8>, Signature), StrictEnvelopeError> {
    let Object(wire) = serde_json::from_slice::<Object<StrictWireEnvelope>>(raw)
        .map_err(|_| StrictEnvelopeError::Shape)?;
    let payload = decode_canonical_base64(&wire.payload)?;
    let signature_bytes = decode_canonical_base64(&wire.signature)?;
    let signature =
        Signature::from_slice(&signature_bytes).map_err(|_| StrictEnvelopeError::Shape)?;
    Ok((payload, signature))
}

fn decode_canonical_base64(text: &str) -> Result<Vec<u8>, StrictEnvelopeError> {
    let bytes = STANDARD
        .decode(text)
        .map_err(|_| StrictEnvelopeError::Encoding)?;
    if STANDARD.encode(&bytes) != text {
        return Err(StrictEnvelopeError::Encoding);
    }
    Ok(bytes)
}

fn scan_top_level(bytes: &[u8]) -> Result<TopLevelSpans<'_>, OperatorFeedError> {
    let mut index = skip_json_whitespace(bytes, 0);
    if bytes.get(index) != Some(&b'{') {
        return Err(OperatorFeedError::EnvelopeShape);
    }
    index = skip_json_whitespace(bytes, index + 1);
    if bytes.get(index) == Some(&b'}') {
        return Err(OperatorFeedError::EnvelopeShape);
    }
    let mut authorization = None;
    loop {
        if bytes.get(index) != Some(&b'"') {
            return Err(OperatorFeedError::EnvelopeShape);
        }
        let key_end = scan_json_string(bytes, index)?;
        let key: String =
            serde_json::from_slice(&bytes[index..key_end]).map_err(|_| OperatorFeedError::Json)?;
        index = skip_json_whitespace(bytes, key_end);
        if bytes.get(index) != Some(&b':') {
            return Err(OperatorFeedError::EnvelopeShape);
        }
        index = skip_json_whitespace(bytes, index + 1);
        let value_start = index;
        let value_end = scan_json_value(bytes, value_start)?;
        let value = &bytes[value_start..value_end];
        match key.as_str() {
            "authorization" => {
                if authorization.replace(value).is_some() {
                    return Err(OperatorFeedError::EnvelopeShape);
                }
            }
            _ => return Err(OperatorFeedError::EnvelopeShape),
        }
        index = skip_json_whitespace(bytes, value_end);
        match bytes.get(index) {
            Some(b',') => index = skip_json_whitespace(bytes, index + 1),
            Some(b'}') => {
                index = skip_json_whitespace(bytes, index + 1);
                if index != bytes.len() {
                    return Err(OperatorFeedError::Json);
                }
                break;
            }
            _ => return Err(OperatorFeedError::EnvelopeShape),
        }
    }
    let authorization = authorization.ok_or(OperatorFeedError::EnvelopeShape)?;
    Ok(TopLevelSpans { authorization })
}

fn skip_json_whitespace(bytes: &[u8], mut index: usize) -> usize {
    while matches!(bytes.get(index), Some(b' ' | b'\t' | b'\r' | b'\n')) {
        index += 1;
    }
    index
}

fn scan_json_string(bytes: &[u8], start: usize) -> Result<usize, OperatorFeedError> {
    let mut index = start + 1;
    while let Some(&byte) = bytes.get(index) {
        match byte {
            b'"' => return Ok(index + 1),
            b'\\' => index += 2,
            _ => index += 1,
        }
    }
    Err(OperatorFeedError::Json)
}

fn scan_json_value(bytes: &[u8], start: usize) -> Result<usize, OperatorFeedError> {
    match bytes.get(start) {
        Some(b'{' | b'[') => {
            let mut depth: usize = 0;
            let mut index = start;
            loop {
                match bytes.get(index) {
                    Some(b'"') => index = scan_json_string(bytes, index)?,
                    Some(b'{' | b'[') => {
                        depth += 1;
                        index += 1;
                    }
                    Some(b'}' | b']') => {
                        depth = depth.checked_sub(1).ok_or(OperatorFeedError::Json)?;
                        index += 1;
                        if depth == 0 {
                            return Ok(index);
                        }
                    }
                    Some(_) => index += 1,
                    None => return Err(OperatorFeedError::Json),
                }
            }
        }
        Some(b'"') => scan_json_string(bytes, start),
        Some(_) => {
            let mut index = start;
            while let Some(&byte) = bytes.get(index) {
                if matches!(byte, b',' | b'}' | b']' | b' ' | b'\t' | b'\r' | b'\n') {
                    break;
                }
                index += 1;
            }
            if index == start {
                Err(OperatorFeedError::Json)
            } else {
                Ok(index)
            }
        }
        None => Err(OperatorFeedError::Json),
    }
}

#[cfg(test)]
mod tests;
