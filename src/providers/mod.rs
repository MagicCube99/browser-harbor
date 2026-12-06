//! Official release metadata adapters.

mod brave;
mod github;
mod official;
#[cfg(test)]
mod tests;
mod website;

async fn resolve_brave(
    http: &HttpClient,
    channel: ReleaseChannel,
    cpu: CpuBuild,
    omaha_url: &str,
    github_url: &str,
) -> Result<ReleaseDescriptor, ProviderError> {
    if !matches!(channel, ReleaseChannel::Stable | ReleaseChannel::Beta) || cpu != CpuBuild::X64 {
        return Err(ProviderError::UnsupportedSelection);
    }
    match brave::resolve_at(http, channel, cpu, omaha_url)
        .await
        .and_then(verified_brave)
    {
        Ok(descriptor) => Ok(descriptor),
        Err(error) if error.stops_resolution() => Err(error),
        Err(_) => verified_brave(
            github::resolve_at(http, TargetId::Brave, channel, cpu, github_url).await?,
        ),
    }
}

fn verified_brave(descriptor: ReleaseDescriptor) -> Result<ReleaseDescriptor, ProviderError> {
    descriptor
        .validate()
        .map_err(ProviderError::InvalidDescriptor)?;
    if descriptor
        .artifact
        .integrity
        .as_ref()
        .is_none_or(|integrity| {
            !integrity
                .value()
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit())
        })
    {
        return Err(ProviderError::InvalidDescriptor(
            "Brave artifact has no trusted digest".into(),
        ));
    }
    Ok(descriptor)
}

use thiserror::Error;

use crate::{
    domain::{
        release::{CpuBuild, ProviderKind, ReleaseChannel, ReleaseDescriptor},
        target::TargetId,
    },
    services::{ServiceError, http::HttpClient},
};

#[derive(Debug, Error)]
pub enum ProviderError {
    #[error(transparent)]
    Service(#[from] ServiceError),
    #[error("release selection is not supported for the target")]
    UnsupportedSelection,
    #[error("provider response could not be parsed: {0}")]
    Parse(String),
    #[error("provider did not publish a compatible x64 artifact")]
    NoCompatibleAsset,
    #[error("release descriptor is invalid: {0}")]
    InvalidDescriptor(String),
}

impl ProviderError {
    pub(crate) fn stops_resolution(&self) -> bool {
        matches!(
            self,
            Self::Service(ServiceError::Cancelled | ServiceError::ResolutionTimedOut)
                | Self::UnsupportedSelection
        )
    }
}

pub struct ProviderResolver {
    http: HttpClient,
}

impl ProviderResolver {
    pub fn new(http: HttpClient) -> Self {
        Self { http }
    }

    pub async fn resolve_legacy_metadata(
        &self,
        target: TargetId,
        channel: ReleaseChannel,
        cpu_build: CpuBuild,
    ) -> Result<ReleaseDescriptor, ProviderError> {
        if target != TargetId::Brave {
            return self.resolve(target, channel, cpu_build).await;
        }
        if !target.spec().channels.contains(&channel)
            || !target.spec().cpu_builds.contains(&cpu_build)
        {
            return Err(ProviderError::UnsupportedSelection);
        }
        let descriptor = github::resolve(&self.http, target, channel, cpu_build).await?;
        descriptor
            .validate()
            .map_err(ProviderError::InvalidDescriptor)?;
        Ok(descriptor)
    }

    pub async fn resolve(
        &self,
        target: TargetId,
        channel: ReleaseChannel,
        cpu_build: CpuBuild,
    ) -> Result<ReleaseDescriptor, ProviderError> {
        let spec = target.spec();
        if !spec.channels.contains(&channel) || !spec.cpu_builds.contains(&cpu_build) {
            return Err(ProviderError::UnsupportedSelection);
        }
        let descriptor = match spec.provider {
            ProviderKind::ChromeOmaha => {
                official::resolve_chrome(&self.http, channel, cpu_build).await?
            }
            ProviderKind::BraveOmaha => {
                resolve_brave(
                    &self.http,
                    channel,
                    cpu_build,
                    brave::UPDATE_URL,
                    "https://api.github.com/repos/brave/brave-browser/releases?per_page=50",
                )
                .await?
            }
            ProviderKind::Mozilla => {
                official::resolve_firefox(&self.http, channel, cpu_build).await?
            }
            ProviderKind::GitHubRelease => {
                github::resolve(&self.http, target, channel, cpu_build).await?
            }
            ProviderKind::LibreWolf => {
                website::resolve_librewolf(&self.http, channel, cpu_build).await?
            }
            ProviderKind::Catsxp => website::resolve_catsxp(&self.http, channel, cpu_build).await?,
            ProviderKind::SkyKakapo => {
                website::resolve_skykakapo(&self.http, channel, cpu_build).await?
            }
            ProviderKind::Turbo => website::resolve_turbo(&self.http, channel, cpu_build).await?,
            ProviderKind::Vivaldi => {
                website::resolve_vivaldi(&self.http, channel, cpu_build).await?
            }
        };
        descriptor
            .validate()
            .map_err(ProviderError::InvalidDescriptor)?;
        Ok(descriptor)
    }
}

pub fn verify_artifact_signature(
    target: TargetId,
    content: &[u8],
    signature: &[u8],
) -> Result<bool, ProviderError> {
    match target {
        TargetId::LibreWolf => website::verify_librewolf_artifact_signature(content, signature),
        _ => Ok(true),
    }
}
