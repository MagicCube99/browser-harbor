//! Pure protocol for two-role authorization of stable Windows x64 updates.

use std::{collections::BTreeMap, fmt, num::NonZeroU64, str::FromStr};

use base64::{Engine, engine::general_purpose::STANDARD};
use ed25519_dalek::{Signature, VerifyingKey};
use serde::{Deserialize, Deserializer, Serialize, de};
use sha2::{Digest, Sha256};
use thiserror::Error;

pub const MAX_FEED_BYTES: usize = 32 * 1024;
pub const MAX_ARTIFACT_BYTES: u64 = 10 * 1024 * 1024;

pub const AUTHORIZATION_DOMAIN: &[u8] = b"BrowserHarbor.app-update.authorization.v1\0";
pub const LEASE_DOMAIN: &[u8] = b"BrowserHarbor.app-update.lease.v1\0";
const DAY: u64 = 86_400;
pub const MAX_AUTHORIZATION_LIFETIME: u64 = 365 * DAY;
pub const MAX_LEASE_LIFETIME: u64 = 14 * DAY;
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
    #[error("update keys must be distinct, non-weak Ed25519 keys")]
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

/// Public verification keys provisioned by the integration, not by a feed.
#[derive(Debug)]
pub struct UpdateKeys {
    authorization: VerifyingKey,
    lease: VerifyingKey,
}

impl UpdateKeys {
    pub fn new(authorization: VerifyingKey, lease: VerifyingKey) -> Result<Self, FeedError> {
        if authorization.to_edwards() == lease.to_edwards()
            || authorization.is_weak()
            || lease.is_weak()
        {
            return Err(FeedError::InvalidKeys);
        }
        Ok(Self {
            authorization,
            lease,
        })
    }
}

/// A source with a verified authorization signature, not necessarily installable.
#[derive(Debug)]
pub struct AuthenticatedFeed {
    revision: Option<NonZeroU64>,
    digest: Sha256Bytes,
    signed_authorization: Option<Authorization>,
    supported_envelope: bool,
    lease: LeaseRecord,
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
    lease: Option<CounterMark>,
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
    lease: Option<Object<CounterMark>>,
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
            lease: fields.lease.map(|mark| mark.0),
            approved: fields.approved.map(|mark| mark.0),
            withdrawn_through: fields.withdrawn_through,
            latest_utc: fields.latest_utc,
        };
        let auth = watermark.authorization;
        let approved = watermark.approved;
        if ((approved.is_some() || auth.is_some()) && watermark.latest_utc.is_none())
            || approved
                .is_some_and(|version| auth.is_none_or(|mark| version.revision > mark.counter))
            || (watermark.lease.is_some() && auth.is_none())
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
            && self.lease == other.lease
            && self.approved == other.approved
            && self.withdrawn_through == other.withdrawn_through
    }

    pub fn authorization_revision(&self) -> Option<u64> {
        self.authorization.map(|mark| mark.counter.get())
    }

    pub fn lease_sequence(&self) -> Option<u64> {
        self.lease.map(|mark| mark.counter.get())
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum LeaseIssue {
    Malformed,
    Encoding,
    Signature,
    Binding,
    Policy,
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
    NoLease,
    InvalidLease(LeaseIssue),
    LeaseConflict,
    LeaseReplay,
    LeaseNotYetValid,
    LeaseExpired,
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
    let (payload, signature) = outer
        .authorization
        .0
        .decode()
        .ok_or(FeedError::AuthorizationEncoding)?;
    verify(
        &keys.authorization,
        AUTHORIZATION_DOMAIN,
        &payload,
        &signature,
    )
    .map_err(|_| FeedError::AuthorizationSignature)?;
    // Preserve strict signed payload facts even when the unsigned wire envelope
    // cannot supply an installable authorization.
    let signed_authorization = Authorization::parse(&payload);
    let revision = signed_authorization
        .as_ref()
        .map(|auth| auth.revision)
        .or_else(|| {
            // A unique, positive revision can still protect the watermark even when
            // the rest of this signed control record is unsupported. If no such rank
            // is readable, the record blocks this entire evaluation instead.
            parse_object::<RevisionHint>(&payload).map(|hint| hint.revision)
        });
    let digest = Sha256::digest(&payload).into();
    let lease = if outer.invalid_lease {
        LeaseRecord::Invalid(LeaseIssue::Malformed)
    } else {
        match serde_json::from_slice::<LeaseEnvelope>(bytes) {
            Ok(LeaseEnvelope { lease: None }) => LeaseRecord::Absent,
            Ok(LeaseEnvelope { lease: Some(wire) }) => {
                Lease::authenticate(&wire.0, &keys.lease, revision, &digest)
                    .map_or_else(LeaseRecord::Invalid, LeaseRecord::Signed)
            }
            Err(_) => LeaseRecord::Invalid(LeaseIssue::Malformed),
        }
    };
    Ok(AuthenticatedFeed {
        revision,
        digest,
        signed_authorization,
        supported_envelope: outer.authorization.0.is_supported(),
        lease,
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
    if watermark.authorization_revision() > prior.authorization_revision() {
        watermark.lease = None;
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
    // Lease authentication already checked the binding to its enclosing
    // authorization. Observe counters only once this digest is resolved, but
    // before deciding whether the authorization can grant installation.
    for record in &latest {
        if record.digest == digest
            && let LeaseRecord::Signed(lease) = &record.lease
        {
            CounterMark::observe(&mut watermark.lease, lease.sequence, lease.digest);
        }
    }
    let Some(authorization) = latest
        .iter()
        .filter(|record| record.digest == digest)
        .find_map(|record| record.supported_authorization())
    else {
        return Err(FeedBlock::UnsupportedAuthorization);
    };
    let version_status = observe_version(watermark, authorization, now);
    let selection = match &authorization.status {
        Status::Disabled => {
            version_status?;
            // The envelope is unsigned: a spurious appended lease must not conceal
            // a verified disable. For the same payload a clean copy is preferred.
            if latest.iter().any(|record| {
                record.supported_authorization().is_some()
                    && matches!(record.lease, LeaseRecord::Absent)
            }) {
                Err(FeedBlock::Disabled)
            } else {
                Err(FeedBlock::UnsupportedAuthorization)
            }
        }
        Status::Enabled {
            artifact,
            max_not_after,
        } => {
            let lease = select_lease(
                &latest,
                watermark.lease,
                authorization.issued_at,
                *max_not_after,
                now,
            );
            version_status?;
            if now >= *max_not_after {
                Err(FeedBlock::AuthorizationExpired)
            } else if artifact.version <= installed {
                Err(FeedBlock::NotNewer)
            } else {
                lease.map(|feed| VerifiedCandidate {
                    artifact: artifact.clone(),
                    signed_feed: feed.source.clone(),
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

fn select_lease<'a>(
    feeds: &[&'a AuthenticatedFeed],
    mark: Option<CounterMark>,
    auth_issued: Utc,
    max_not_after: Utc,
    now: Utc,
) -> Result<&'a AuthenticatedFeed, FeedBlock> {
    let mut best: Option<(&Lease, &AuthenticatedFeed)> = None;
    let mut invalid = None;
    for &feed in feeds {
        let issue = match &feed.lease {
            LeaseRecord::Absent => continue,
            LeaseRecord::Invalid(issue) => *issue,
            LeaseRecord::Signed(lease) => {
                if best.is_none_or(|(seen, selected)| {
                    lease.sequence > seen.sequence
                        || (lease.sequence == seen.sequence
                            && lease.window.is_some()
                            && feed.supported_authorization().is_some()
                            && (seen.window.is_none()
                                || selected.supported_authorization().is_none()))
                }) {
                    best = Some((lease, feed));
                }
                continue;
            }
        };
        invalid = invalid.max(Some(issue));
    }
    let Some(mark) = mark else {
        return Err(invalid.map_or(FeedBlock::NoLease, FeedBlock::InvalidLease));
    };
    if mark.digest.is_none() {
        return Err(FeedBlock::LeaseConflict);
    }
    let Some((lease, feed)) = best else {
        return Err(invalid.map_or(FeedBlock::NoLease, FeedBlock::InvalidLease));
    };
    if lease.sequence < mark.counter {
        return Err(FeedBlock::LeaseReplay);
    }
    if feed.supported_authorization().is_none() {
        return Err(FeedBlock::UnsupportedAuthorization);
    }
    let (issued_at, expires_at) = lease
        .window
        .ok_or(FeedBlock::InvalidLease(LeaseIssue::Malformed))?;
    if issued_at < auth_issued
        || expires_at <= issued_at
        || expires_at.0 > issued_at.0 + MAX_LEASE_LIFETIME
        || expires_at > max_not_after
    {
        return Err(FeedBlock::InvalidLease(LeaseIssue::Policy));
    }
    if issued_at.0 > now.0 + ISSUANCE_TOLERANCE {
        return Err(FeedBlock::LeaseNotYetValid);
    }
    if now >= expires_at {
        return Err(FeedBlock::LeaseExpired);
    }
    Ok(feed)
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

struct AuthorizationEnvelope {
    authorization: Object<WireEnvelope>,
    invalid_lease: bool,
}

impl<'de> Deserialize<'de> for AuthorizationEnvelope {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;

        impl<'de> de::Visitor<'de> for Visitor {
            type Value = AuthorizationEnvelope;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("an app-update feed object")
            }

            fn visit_map<A: de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut authorization = None;
                let mut seen_lease = false;
                let mut invalid_lease = false;
                while let Some(field) = map.next_key::<String>()? {
                    match field.as_str() {
                        "authorization" => {
                            if authorization.is_some() {
                                return Err(de::Error::duplicate_field("authorization"));
                            }
                            authorization = Some(map.next_value()?);
                        }
                        "lease" => {
                            // First pass: do not let an unsigned envelope field conceal
                            // a signed control record. Reject the lease independently.
                            map.next_value::<de::IgnoredAny>()?;
                            invalid_lease |= seen_lease;
                            seen_lease = true;
                        }
                        _ => {
                            map.next_value::<de::IgnoredAny>()?;
                            invalid_lease = true;
                        }
                    }
                }
                Ok(AuthorizationEnvelope {
                    authorization: authorization
                        .ok_or_else(|| de::Error::missing_field("authorization"))?,
                    invalid_lease,
                })
            }
        }
        deserializer.deserialize_map(Visitor)
    }
}

#[derive(Deserialize)]
struct LeaseEnvelope {
    lease: Option<Object<WireEnvelope>>,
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

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LeasePayload {
    schema: u64,
    #[serde(rename = "authorizationRevision")]
    _authorization_revision: NonZeroU64,
    #[serde(rename = "authorizationSha256")]
    _authorization_sha256: String,
    #[serde(rename = "sequence")]
    _sequence: NonZeroU64,
    issued_at: Utc,
    expires_at: Utc,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LeaseBinding {
    authorization_revision: NonZeroU64,
    authorization_sha256: String,
    sequence: NonZeroU64,
}

#[derive(Debug)]
enum LeaseRecord {
    Absent,
    Invalid(LeaseIssue),
    Signed(Lease),
}

#[derive(Debug)]
struct Lease {
    sequence: NonZeroU64,
    window: Option<(Utc, Utc)>,
    digest: Sha256Bytes,
}

impl Lease {
    fn authenticate(
        wire: &WireEnvelope,
        key: &VerifyingKey,
        revision: Option<NonZeroU64>,
        digest: &Sha256Bytes,
    ) -> Result<Self, LeaseIssue> {
        let (payload, signature) = wire.decode().ok_or(LeaseIssue::Encoding)?;
        verify(key, LEASE_DOMAIN, &payload, &signature).map_err(|_| LeaseIssue::Signature)?;
        let binding: LeaseBinding = parse_object(&payload).ok_or(LeaseIssue::Malformed)?;
        if Some(binding.authorization_revision) != revision
            || parse_digest(&binding.authorization_sha256).as_ref() != Some(digest)
        {
            return Err(LeaseIssue::Binding);
        }
        // The verified, matching counter still takes precedence when its
        // signed schema/window or unsigned envelope cannot be used to install.
        let window = wire
            .is_supported()
            .then(|| parse_object::<LeasePayload>(&payload))
            .flatten()
            .filter(|lease| lease.schema == 1)
            .map(|lease| (lease.issued_at, lease.expires_at));
        Ok(Self {
            sequence: binding.sequence,
            window,
            digest: Sha256::digest(&payload).into(),
        })
    }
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
    #[error("feed envelope must contain exactly one authorization and one nullable lease")]
    EnvelopeShape,
    #[error("authorization envelope is malformed or has unknown fields")]
    AuthorizationEnvelope,
    #[error("authorization signature failed verification")]
    AuthorizationSignature,
    #[error("authorization payload is unsupported or malformed")]
    AuthorizationPayload,
    #[error("lease envelope is malformed or has unknown fields")]
    LeaseEnvelope,
    #[error("lease signature failed verification")]
    LeaseSignature,
    #[error("lease payload is unsupported or malformed")]
    LeasePayload,
    #[error("lease does not bind to the enclosed authorization")]
    LeaseBinding,
    #[error("lease violates time policy")]
    LeasePolicy,
    #[error("disabled authorization must not contain a lease")]
    DisabledLease,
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperatorLease {
    sequence: u64,
    issued_at: u64,
    expires_at: u64,
    digest: Sha256Bytes,
}

impl OperatorLease {
    pub fn sequence(&self) -> u64 {
        self.sequence
    }

    pub fn issued_at(&self) -> u64 {
        self.issued_at
    }

    pub fn expires_at(&self) -> u64 {
        self.expires_at
    }

    /// SHA-256 of the exact signed lease payload bytes.
    pub fn digest(&self) -> &[u8; 32] {
        &self.digest
    }
}

#[derive(Debug, Clone)]
pub struct OperatorFeed {
    authorization: OperatorAuthorization,
    lease: Option<OperatorLease>,
    authorization_envelope: Box<[u8]>,
}

impl OperatorFeed {
    pub fn authorization(&self) -> &OperatorAuthorization {
        &self.authorization
    }

    pub fn lease(&self) -> Option<&OperatorLease> {
        self.lease.as_ref()
    }

    /// Exact raw JSON object bytes of the `authorization` envelope from the input
    /// feed, preserving its signed payload and signature unchanged.
    pub fn authorization_envelope(&self) -> &[u8] {
        &self.authorization_envelope
    }
}

struct TopLevelSpans<'a> {
    authorization: &'a [u8],
    lease: &'a [u8],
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

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StrictLeasePayload {
    schema: u64,
    authorization_revision: NonZeroU64,
    authorization_sha256: String,
    sequence: NonZeroU64,
    issued_at: Utc,
    expires_at: Utc,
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
    let lease = if spans.lease == b"null" {
        None
    } else {
        Some(parse_strict_lease(
            spans.lease,
            &keys.lease,
            &authorization,
        )?)
    };
    Ok(OperatorFeed {
        authorization,
        lease,
        authorization_envelope: spans.authorization.into(),
    })
}

/// Verify only the signed authorization object of a feed. The top-level envelope
/// must still be a canonical object with `authorization` and `lease` keys, but the
/// lease value is not inspected (used by operator commands that do not hold the
/// lease key).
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

fn parse_strict_lease(
    raw_envelope: &[u8],
    key: &VerifyingKey,
    authorization: &OperatorAuthorization,
) -> Result<OperatorLease, OperatorFeedError> {
    let (payload, signature) =
        decode_strict_envelope(raw_envelope).map_err(|error| match error {
            StrictEnvelopeError::Shape => OperatorFeedError::LeaseEnvelope,
            StrictEnvelopeError::Encoding => OperatorFeedError::NonCanonicalEncoding,
        })?;
    verify(key, LEASE_DOMAIN, &payload, &signature)
        .map_err(|_| OperatorFeedError::LeaseSignature)?;
    let wire: StrictLeasePayload = parse_object(&payload).ok_or(OperatorFeedError::LeasePayload)?;
    if wire.schema != 1 {
        return Err(OperatorFeedError::LeasePayload);
    }
    let max_not_after = match &authorization.status {
        OperatorStatus::Enabled { max_not_after, .. } => *max_not_after,
        OperatorStatus::Disabled => return Err(OperatorFeedError::DisabledLease),
    };
    if wire.authorization_revision.get() != authorization.revision {
        return Err(OperatorFeedError::LeaseBinding);
    }
    let bound_digest =
        parse_digest(&wire.authorization_sha256).ok_or(OperatorFeedError::LeaseBinding)?;
    if bound_digest != authorization.digest {
        return Err(OperatorFeedError::LeaseBinding);
    }
    let issued_at = wire.issued_at.0;
    let expires_at = wire.expires_at.0;
    let lifetime_ok = issued_at
        .checked_add(MAX_LEASE_LIFETIME)
        .is_some_and(|limit| expires_at <= limit);
    if issued_at < authorization.issued_at
        || expires_at <= issued_at
        || !lifetime_ok
        || expires_at > max_not_after
    {
        return Err(OperatorFeedError::LeasePolicy);
    }
    let digest: Sha256Bytes = Sha256::digest(&payload).into();
    Ok(OperatorLease {
        sequence: wire.sequence.get(),
        issued_at,
        expires_at,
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
    let mut lease = None;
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
            "lease" => {
                if lease.replace(value).is_some() {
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
    let lease = lease.ok_or(OperatorFeedError::EnvelopeShape)?;
    Ok(TopLevelSpans {
        authorization,
        lease,
    })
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
