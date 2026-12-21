use std::{collections::BTreeSet, io::Cursor};

use base64::{Engine, engine::general_purpose::STANDARD};
use pgp::{
    composed::{Deserializable, DetachedSignature, SignedPublicKey},
    types::KeyDetails,
};
use regex_lite::Regex;
use serde::Deserialize;
use url::Url;

use super::ProviderError;
use crate::{
    domain::{
        release::{
            ArchiveFormat, Artifact, CpuBuild, Integrity, ProviderKind, ReleaseChannel,
            ReleaseDescriptor,
        },
        target::TargetId,
        version::{VersionRelation, compare_versions},
    },
    services::http::HttpClient,
};

const CATSXP_HOME: &str = "https://www.catsxp.com/";
const SKYKAKAPO_HOME: &str = "https://tete009.pages.dev/en-US/software";
const TURBO_UPDATE: &str = "https://tbrowser.cn/update/update.js";
const TURBO_CHANGELOG: &str = "https://tbrowser.cn/zh/guide/changelog.html";
const VIVALDI_VERSIONS: &str = "https://vivaldi.com/wp-content/vivaldi-versions.js";
const LIBREWOLF_WINDOWS: &str = "https://librewolf.net/installation/windows/";
const LIBREWOLF_RELEASES: &str =
    "https://librewolf.dev/api/v1/repos/librewolf/bsys6/releases?limit=1";
const LIBREWOLF_KEY: &str = include_str!("keys/librewolf.asc");
const LIBREWOLF_FINGERPRINT: &str = "662E3CDD6FE329002D0CA5BB40339DD82B12EF16";

pub async fn resolve_catsxp(
    http: &HttpClient,
    channel: ReleaseChannel,
    cpu_build: CpuBuild,
) -> Result<ReleaseDescriptor, ProviderError> {
    if !matches!(channel, ReleaseChannel::Stable | ReleaseChannel::Beta)
        || cpu_build != CpuBuild::X64
    {
        return Err(ProviderError::UnsupportedSelection);
    }
    let html = http.get_text(CATSXP_HOME).await?;
    let parsed = parse_catsxp(&html, channel)?;
    Ok(ReleaseDescriptor {
        target: TargetId::Catsxp,
        version: parsed.version,
        channel,
        cpu_build,
        provider: ProviderKind::Catsxp,
        artifact: Artifact {
            file_name: parsed.file_name,
            format: ArchiveFormat::Zip,
            size: None,
            integrity: None,
            urls: parsed.urls,
            signature_url: None,
        },
        placement: TargetId::Catsxp.spec().placement,
        inner_archive: None,
        source: CATSXP_HOME.to_owned(),
        published_at: None,
    })
}

pub async fn resolve_skykakapo(
    http: &HttpClient,
    channel: ReleaseChannel,
    cpu_build: CpuBuild,
) -> Result<ReleaseDescriptor, ProviderError> {
    if channel != ReleaseChannel::Stable || cpu_build != CpuBuild::Sse3 {
        return Err(ProviderError::UnsupportedSelection);
    }
    let html = http.get_text(SKYKAKAPO_HOME).await?;
    let parsed = parse_skykakapo(&html)?;
    let listing_url = format!(
        "https://sourceforge.net/projects/skykakapo/files/{}/",
        parsed.version
    );
    let listing_html = http.get_text(&listing_url).await?;
    let parsed = corroborate_skykakapo_sourceforge(&parsed, &listing_html)?;
    Ok(ReleaseDescriptor {
        target: TargetId::SkyKakapo,
        version: parsed.version,
        channel,
        cpu_build,
        provider: ProviderKind::SkyKakapo,
        artifact: Artifact {
            file_name: parsed.file_name,
            format: ArchiveFormat::SevenZip,
            size: None,
            integrity: Some(Integrity::Sha256(parsed.sha256)),
            urls: vec![parsed.url],
            signature_url: None,
        },
        placement: TargetId::SkyKakapo.spec().placement,
        inner_archive: None,
        source: SKYKAKAPO_HOME.to_owned(),
        published_at: None,
    })
}

pub async fn resolve_turbo(
    http: &HttpClient,
    channel: ReleaseChannel,
    cpu_build: CpuBuild,
) -> Result<ReleaseDescriptor, ProviderError> {
    validate_stable_x64(channel, cpu_build)?;
    let (script, changelog) =
        tokio::join!(http.get_text(TURBO_UPDATE), http.get_text(TURBO_CHANGELOG));
    let changelog = changelog.ok();
    let (parsed, source) = match script {
        Ok(script) => {
            let official = parse_turbo(&script)?;
            let official_url = official.url.clone();
            let selected = prefer_newer_turbo(
                official,
                changelog.as_deref().and_then(parse_turbo_changelog),
            );
            let source = if selected.url == official_url {
                TURBO_UPDATE
            } else {
                TURBO_CHANGELOG
            };
            (selected, source)
        }
        Err(error) => (
            changelog
                .as_deref()
                .and_then(parse_turbo_changelog)
                .ok_or(error)?,
            TURBO_CHANGELOG,
        ),
    };
    Ok(ReleaseDescriptor {
        target: TargetId::Turbo,
        version: parsed.version,
        channel,
        cpu_build,
        provider: ProviderKind::Turbo,
        artifact: Artifact {
            file_name: parsed.file_name,
            format: ArchiveFormat::SevenZip,
            size: None,
            integrity: None,
            urls: vec![parsed.url],
            signature_url: None,
        },
        placement: TargetId::Turbo.spec().placement,
        inner_archive: None,
        source: source.to_owned(),
        published_at: None,
    })
}

pub async fn resolve_vivaldi(
    http: &HttpClient,
    channel: ReleaseChannel,
    cpu_build: CpuBuild,
) -> Result<ReleaseDescriptor, ProviderError> {
    validate_stable_x64(channel, cpu_build)?;
    let script = http.get_text(VIVALDI_VERSIONS).await?;
    let parsed = parse_vivaldi(&script)?;
    Ok(ReleaseDescriptor {
        target: TargetId::Vivaldi,
        version: parsed.version,
        channel,
        cpu_build,
        provider: ProviderKind::Vivaldi,
        artifact: Artifact {
            file_name: parsed.file_name,
            format: ArchiveFormat::SevenZip,
            size: None,
            integrity: None,
            urls: vec![parsed.url],
            signature_url: None,
        },
        placement: TargetId::Vivaldi.spec().placement,
        inner_archive: Some("vivaldi.7z".to_owned()),
        source: VIVALDI_VERSIONS.to_owned(),
        published_at: None,
    })
}

#[derive(Debug, PartialEq, Eq)]
struct VivaldiArtifact {
    version: String,
    file_name: String,
    url: String,
}

fn parse_vivaldi(script: &str) -> Result<VivaldiArtifact, ProviderError> {
    let json_str = script
        .split_once('=')
        .map(|(_, right)| right.trim().trim_end_matches(';'))
        .unwrap_or(script);
    let value: serde_json::Value =
        serde_json::from_str(json_str).map_err(|error| ProviderError::Parse(error.to_string()))?;
    let version = value
        .get("vivaldi_version_number")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| ProviderError::Parse("missing vivaldi_version_number".to_owned()))?
        .to_owned();
    let file_name = value
        .get("vivaldi_version_win64")
        .and_then(serde_json::Value::as_str)
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| format!("Vivaldi.{version}.x64.exe"));
    let url = format!("https://downloads.vivaldi.com/stable/{file_name}");
    Ok(VivaldiArtifact {
        version,
        file_name,
        url,
    })
}

pub async fn resolve_librewolf(
    http: &HttpClient,
    channel: ReleaseChannel,
    cpu_build: CpuBuild,
) -> Result<ReleaseDescriptor, ProviderError> {
    validate_stable_x64(channel, cpu_build)?;
    let forge = match http.get_json::<Vec<ForgeRelease>>(LIBREWOLF_RELEASES).await {
        Ok(releases) => parse_forge_release(&releases),
        Err(error) => Err(ProviderError::Service(error)),
    };
    let parsed = match forge {
        Ok(parsed) => parsed,
        Err(_) => {
            let html = http.get_text(LIBREWOLF_WINDOWS).await?;
            let parsed = parse_librewolf(&html)?;
            ForgeArtifact {
                version: parsed.version,
                file_name: parsed.file_name,
                url: parsed.url.clone(),
                hash_url: format!("{}.sha256sum", parsed.url),
                signature_url: format!("{}.sig", parsed.url),
                published_at: None,
            }
        }
    };
    let hash_text = http.get_text(&parsed.hash_url).await?;
    let sha256 = hash_text
        .split_whitespace()
        .next()
        .filter(|value| value.len() == 64)
        .map(str::to_ascii_lowercase)
        .ok_or(ProviderError::NoCompatibleAsset)?;
    Ok(ReleaseDescriptor {
        target: TargetId::LibreWolf,
        version: parsed.version,
        channel,
        cpu_build,
        provider: ProviderKind::LibreWolf,
        artifact: Artifact {
            file_name: parsed.file_name,
            format: ArchiveFormat::Zip,
            size: None,
            integrity: Some(Integrity::Sha256(sha256)),
            urls: vec![parsed.url.clone()],
            signature_url: Some(parsed.signature_url.clone()),
        },
        placement: TargetId::LibreWolf.spec().placement,
        inner_archive: None,
        source: LIBREWOLF_RELEASES.to_owned(),
        published_at: parsed.published_at,
    })
}

pub fn verify_librewolf_artifact_signature(
    content: &[u8],
    signature: &[u8],
) -> Result<bool, ProviderError> {
    let (key, _) = SignedPublicKey::from_armor_single(Cursor::new(LIBREWOLF_KEY.as_bytes()))
        .map_err(|error| ProviderError::Parse(error.to_string()))?;
    let fingerprint = key
        .fingerprint()
        .to_string()
        .replace(' ', "")
        .to_ascii_uppercase();
    if fingerprint != LIBREWOLF_FINGERPRINT {
        return Err(ProviderError::Parse(
            "LibreWolf signing key fingerprint changed".to_owned(),
        ));
    }
    let signature = DetachedSignature::from_bytes(Cursor::new(signature))
        .map_err(|error| ProviderError::Parse(error.to_string()))?;
    if signature.verify(&key, content).is_ok() {
        return Ok(true);
    }
    Ok(key
        .public_subkeys
        .iter()
        .any(|subkey| signature.verify(subkey, content).is_ok()))
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct WebsiteArtifact {
    version: String,
    file_name: String,
    url: String,
    sha256: String,
    urls: Vec<String>,
}

fn parse_catsxp(html: &str, channel: ReleaseChannel) -> Result<WebsiteArtifact, ProviderError> {
    let prefix = match channel {
        ReleaseChannel::Stable => "portable_x64_release_",
        ReleaseChannel::Beta => "portable_x64_beta_",
        _ => return Err(ProviderError::UnsupportedSelection),
    };
    let encoded = Regex::new(r#"data-url="([A-Za-z0-9+/=]+)""#)
        .map_err(|error| ProviderError::Parse(error.to_string()))?;
    let mut urls = BTreeSet::new();
    for capture in encoded.captures_iter(html) {
        let Some(decoded) = decode_catsxp_url(&capture[1]) else {
            continue;
        };
        let Ok(url) = Url::parse(&decoded) else {
            continue;
        };
        let expected_path = format!("/catsxp_portable/win_x64/{prefix}");
        if url.scheme() == "https"
            && matches!(url.host_str(), Some("b2.catsxp.com" | "r2.catsxp.com"))
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
            && url.path().starts_with(&expected_path)
            && url.path().ends_with(".zip")
        {
            urls.insert(decoded);
        }
    }
    if urls.is_empty() {
        return Err(ProviderError::NoCompatibleAsset);
    }
    let urls = urls.into_iter().collect::<Vec<_>>();
    let primary = urls
        .iter()
        .find(|url| url.starts_with("https://b2.catsxp.com/"))
        .or_else(|| urls.first())
        .ok_or(ProviderError::NoCompatibleAsset)?;
    let file_name = file_name_from_url(primary)?;
    let version = file_name
        .strip_prefix(prefix)
        .and_then(|value| value.strip_suffix(".zip"))
        .map(|value| value.replace('_', "."))
        .ok_or(ProviderError::NoCompatibleAsset)?;
    let parts = version.split('.').collect::<Vec<_>>();
    let expected_parts = if channel == ReleaseChannel::Beta {
        5
    } else {
        4
    };
    if parts.len() != expected_parts
        || parts
            .iter()
            .any(|part| part.is_empty() || part.parse::<u32>().is_err())
    {
        return Err(ProviderError::NoCompatibleAsset);
    }
    Ok(WebsiteArtifact {
        version,
        file_name,
        url: primary.clone(),
        sha256: String::new(),
        urls,
    })
}

#[derive(Debug, Deserialize)]
struct ForgeRelease {
    tag_name: String,
    published_at: Option<String>,
    assets: Vec<ForgeAsset>,
}

#[derive(Debug, Deserialize)]
struct ForgeAsset {
    name: String,
    browser_download_url: String,
}

struct ForgeArtifact {
    version: String,
    file_name: String,
    url: String,
    hash_url: String,
    signature_url: String,
    published_at: Option<String>,
}

fn parse_forge_release(releases: &[ForgeRelease]) -> Result<ForgeArtifact, ProviderError> {
    let release = releases.first().ok_or(ProviderError::NoCompatibleAsset)?;
    let asset = release
        .assets
        .iter()
        .find(|asset| {
            asset.name.contains("-windows-x86_64-portable.zip")
                && !asset.name.ends_with(".sha256sum")
                && !asset.name.ends_with(".sig")
        })
        .ok_or(ProviderError::NoCompatibleAsset)?;
    let version = release
        .tag_name
        .rsplit_once('-')
        .map_or(release.tag_name.as_str(), |(version, _)| version)
        .to_owned();
    Ok(ForgeArtifact {
        version,
        file_name: asset.name.clone(),
        url: asset.browser_download_url.clone(),
        hash_url: format!("{}.sha256sum", asset.browser_download_url),
        signature_url: format!("{}.sig", asset.browser_download_url),
        published_at: release.published_at.clone(),
    })
}

fn parse_skykakapo(html: &str) -> Result<WebsiteArtifact, ProviderError> {
    let heading_pattern =
        Regex::new(r#"(?is)<h4>\s*<a[^>]*>\s*SkyKakapo\s+([0-9.]+)([^<]*)</a>\s*</h4>"#)
            .map_err(|error| ProviderError::Parse(error.to_string()))?;
    let file_pattern =
        Regex::new(r#"skykakapo-([0-9.]+)-[A-Za-z0-9._-]+\.win64-sse3[A-Za-z0-9._-]*\.7z"#)
            .map_err(|error| ProviderError::Parse(error.to_string()))?;
    let hash_pattern = Regex::new(r"(?i)SHA256</abbr>:\s*<a\b[^>]*>([0-9a-f]{64})</a>")
        .map_err(|error| ProviderError::Parse(error.to_string()))?;
    let href_pattern = Regex::new(r#"(?i)\bhref\s*=\s*["']([^"']+)["']"#)
        .map_err(|error| ProviderError::Parse(error.to_string()))?;
    for heading in heading_pattern.captures_iter(html) {
        let Some(heading_match) = heading.get(0) else {
            continue;
        };
        let version = heading[1].to_owned();
        if !heading[2].trim().is_empty() {
            continue;
        }
        let section_end = heading_pattern
            .captures_iter(&html[heading_match.end()..])
            .find_map(|next| {
                next.get(0)
                    .map(|matched| heading_match.end() + matched.start())
            })
            .unwrap_or(html.len());
        let section = &html[heading_match.end()..section_end];
        let Some(file_capture) = file_pattern.captures(section) else {
            continue;
        };
        if file_capture[1] != version {
            continue;
        }
        let Some(href) = href_pattern.captures_iter(section).find_map(|capture| {
            let href = capture.get(1)?.as_str();
            let parsed_href = Url::parse(href).ok()?;
            let is_stable = parsed_href
                .path_segments()
                .is_some_and(|segments| segments.into_iter().any(|segment| segment == version));
            is_stable.then(|| href.to_owned())
        }) else {
            return Err(ProviderError::NoCompatibleAsset);
        };
        let Some(sha256) = hash_pattern
            .captures(section)
            .map(|capture| capture[1].to_ascii_lowercase())
        else {
            return Err(ProviderError::NoCompatibleAsset);
        };
        let file_name = file_capture[0].to_owned();
        let parsed_url = Url::parse(&href).map_err(|_| ProviderError::NoCompatibleAsset)?;
        if parsed_url.scheme() != "https"
            || !matches!(
                parsed_url.host_str(),
                Some("sourceforge.net" | "downloads.sourceforge.net")
            )
        {
            return Err(ProviderError::NoCompatibleAsset);
        }
        return Ok(WebsiteArtifact {
            version,
            file_name,
            url: href.clone(),
            sha256,
            urls: vec![href],
        });
    }
    Err(ProviderError::NoCompatibleAsset)
}

fn corroborate_skykakapo_sourceforge(
    artifact: &WebsiteArtifact,
    html: &str,
) -> Result<WebsiteArtifact, ProviderError> {
    let pattern = Regex::new(
        r#"(?is)net\.sf\.files\s*=\s*\{\s*\"[^\"]+\":\s*\{\s*\"name\":\"([^\"]+)\".*?\"path\":\"/([^\"]+)\".*?\"download_url\":\"([^\"]+)\".*?\"sha256\":\"([0-9a-f]{64})\".*?\}\s*\}"#,
    )
    .map_err(|error| ProviderError::Parse(error.to_string()))?;
    let Some(capture) = pattern.captures(html) else {
        return Err(ProviderError::NoCompatibleAsset);
    };
    let listed_file = &capture[1];
    let listed_path = &capture[2];
    let listed_url = &capture[3];
    let listed_sha256 = &capture[4];
    // The official page links the version folder; the SourceForge listing carries
    // the direct file URL that must be used for the actual artifact download.
    let expected_download_url = if artifact.url.ends_with("/download") {
        artifact.url.clone()
    } else {
        format!(
            "{}/{}/download",
            artifact.url.trim_end_matches('/'),
            artifact.file_name
        )
    };
    if listed_file != artifact.file_name
        || listed_path != artifact.version
        || listed_url != expected_download_url
        || !listed_sha256.eq_ignore_ascii_case(&artifact.sha256)
    {
        return Err(ProviderError::NoCompatibleAsset);
    }
    let mut corroborated = artifact.clone();
    corroborated.url = listed_url.to_owned();
    corroborated.urls = vec![listed_url.to_owned()];
    Ok(corroborated)
}
fn parse_turbo(script: &str) -> Result<WebsiteArtifact, ProviderError> {
    let version_pattern = Regex::new(r#"ver\s*:\s*['"]([^'"]+)['"]"#)
        .map_err(|error| ProviderError::Parse(error.to_string()))?;
    let url_pattern = Regex::new(r#"portable_url\s*:\s*['"]([^'"]+)['"]"#)
        .map_err(|error| ProviderError::Parse(error.to_string()))?;
    let version = version_pattern
        .captures(script)
        .map(|capture| capture[1].to_owned())
        .ok_or(ProviderError::NoCompatibleAsset)?;
    let url = url_pattern
        .captures(script)
        .map(|capture| capture[1].to_owned())
        .ok_or(ProviderError::NoCompatibleAsset)?;
    validate_official_host(&url, "dl.tbrowser.cn")?;
    Ok(WebsiteArtifact {
        version,
        file_name: file_name_from_url(&url)?,
        url: url.clone(),
        sha256: String::new(),
        urls: vec![url],
    })
}

/// Turbo's `update.js` feed can trail the published changelog. Both pages are
/// first-party, so the newer portable package wins when the changelog is ahead.
fn prefer_newer_turbo(
    official: WebsiteArtifact,
    changelog: Option<WebsiteArtifact>,
) -> WebsiteArtifact {
    match changelog {
        Some(candidate)
            if compare_versions(&official.version, &candidate.version)
                == VersionRelation::UpstreamNewer =>
        {
            candidate
        }
        _ => official,
    }
}

fn parse_turbo_changelog(html: &str) -> Option<WebsiteArtifact> {
    let pattern = Regex::new(
        r#"https://dl\.tbrowser\.cn/download/Turbo_([0-9][0-9A-Za-z._-]*)_portable\.7z"#,
    )
    .ok()?;
    let mut latest: Option<WebsiteArtifact> = None;
    for capture in pattern.captures_iter(html) {
        let url = capture.get(0)?.as_str().to_owned();
        let version = capture.get(1)?.as_str().to_owned();
        let is_newer = latest.as_ref().is_none_or(|current| {
            compare_versions(&current.version, &version) == VersionRelation::UpstreamNewer
        });
        if is_newer {
            latest = Some(WebsiteArtifact {
                file_name: file_name_from_url(&url).ok()?,
                url: url.clone(),
                sha256: String::new(),
                urls: vec![url],
                version,
            });
        }
    }
    latest
}

fn parse_librewolf(html: &str) -> Result<WebsiteArtifact, ProviderError> {
    let pattern = Regex::new(
        r#"https://dl\.librewolf\.net/librewolf/([^/"]+)/librewolf-[^"]+-windows-x86_64-portable\.zip"#,
    )
    .map_err(|error| ProviderError::Parse(error.to_string()))?;
    let capture = pattern
        .captures(html)
        .ok_or(ProviderError::NoCompatibleAsset)?;
    let url = capture[0].to_owned();
    let package_version = capture[1].to_owned();
    let version = package_version
        .rsplit_once('-')
        .map_or(package_version.as_str(), |(version, _)| version)
        .to_owned();
    Ok(WebsiteArtifact {
        version,
        file_name: file_name_from_url(&url)?,
        url: url.clone(),
        sha256: String::new(),
        urls: vec![url],
    })
}

fn decode_catsxp_url(encoded: &str) -> Option<String> {
    let decoded = STANDARD.decode(encoded).ok()?;
    let mut transformed = decoded
        .into_iter()
        .map(|byte| byte.wrapping_sub(1))
        .collect::<Vec<_>>();
    transformed.reverse();
    String::from_utf8(transformed).ok()
}

fn file_name_from_url(url: &str) -> Result<String, ProviderError> {
    Url::parse(url)
        .ok()
        .and_then(|url| {
            url.path_segments()
                .and_then(|mut segments| segments.next_back())
                .map(str::to_owned)
        })
        .filter(|name| !name.is_empty())
        .ok_or(ProviderError::NoCompatibleAsset)
}

fn validate_official_host(url: &str, expected: &str) -> Result<(), ProviderError> {
    if Url::parse(url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
        .is_some_and(|host| host == expected)
    {
        Ok(())
    } else {
        Err(ProviderError::NoCompatibleAsset)
    }
}

fn validate_stable_x64(channel: ReleaseChannel, cpu_build: CpuBuild) -> Result<(), ProviderError> {
    if channel == ReleaseChannel::Stable && cpu_build == CpuBuild::X64 {
        Ok(())
    } else {
        Err(ProviderError::UnsupportedSelection)
    }
}

#[cfg(test)]
mod tests {
    use base64::{Engine, engine::general_purpose::STANDARD};

    use super::{
        WebsiteArtifact, corroborate_skykakapo_sourceforge, parse_catsxp, parse_librewolf,
        parse_skykakapo, parse_turbo, parse_turbo_changelog, parse_vivaldi, prefer_newer_turbo,
    };

    fn encode_catsxp(url: &str) -> String {
        let mut bytes = url
            .as_bytes()
            .iter()
            .map(|byte| byte.wrapping_add(1))
            .collect::<Vec<_>>();
        bytes.reverse();
        STANDARD.encode(bytes)
    }

    #[test]
    fn catsxp_decoder_selects_x64_release_portable() {
        let url =
            "https://b2.catsxp.com/catsxp_portable/win_x64/portable_x64_release_156_6_10_4.zip";
        let html = format!(
            r#"<span class="version-value">156.0.8078.50</span><a data-url="{}">download</a>"#,
            encode_catsxp(url)
        );
        let parsed = parse_catsxp(&html, crate::domain::release::ReleaseChannel::Stable).unwrap();
        assert_eq!(parsed.version, "156.6.10.4");
        assert_eq!(parsed.url, url);
    }

    #[test]
    fn catsxp_beta_portable_keeps_the_beta_revision() {
        let url =
            "https://b2.catsxp.com/catsxp_portable/win_x64/portable_x64_beta_156_6_11_1_3.zip";
        let html = format!(r#"<a data-url="{}">Beta</a>"#, encode_catsxp(url));
        let parsed = parse_catsxp(&html, crate::domain::release::ReleaseChannel::Beta).unwrap();
        assert_eq!(parsed.version, "156.6.11.1.3");
        assert_eq!(parsed.url, url);
    }

    #[test]
    fn catsxp_channels_do_not_select_each_others_packages_or_unofficial_hosts() {
        use crate::domain::release::ReleaseChannel::{Beta, Stable};
        let html = [
            "https://b2.catsxp.com/catsxp_portable/win_x64/portable_x64_release_156_6_10_5.zip",
            "https://r2.catsxp.com/catsxp_portable/win_x64/portable_x64_beta_156_6_11_1_3.zip",
            "https://other.invalid/catsxp_portable/win_x64/portable_x64_beta_999_9_9_9_9.zip",
        ]
        .map(|url| format!(r#"<a data-url="{}">download</a>"#, encode_catsxp(url)))
        .join("");
        assert_eq!(parse_catsxp(&html, Stable).unwrap().version, "156.6.10.5");
        assert_eq!(parse_catsxp(&html, Beta).unwrap().version, "156.6.11.1.3");
        assert!(parse_catsxp(&html, crate::domain::release::ReleaseChannel::Esr).is_err());
        let malformed = format!(
            r#"<a data-url="{}">download</a>"#,
            encode_catsxp(
                "https://b2.catsxp.com/catsxp_portable/win_x64/portable_x64_beta_156_6_11_1.zip"
            )
        );
        assert!(parse_catsxp(&malformed, Beta).is_err());
    }

    #[test]
    fn skykakapo_parser_extracts_name_version_and_hash() {
        let url = "https://sourceforge.net/projects/skykakapo/files/158.0.1/skykakapo-158.0.1-2026102011.en-US.win64-sse3-cspgo.7z/download";
        let html = format!(
            r#"<h4><a>SkyKakapo 158.0.1</a></h4><a href="{url}">skykakapo-158.0.1-2026102011.en-US.win64-sse3-cspgo.7z</a>
<li><abbr title="Secure Hash Algorithm 256">SHA256</abbr>: <a href="https://www.virustotal.com/gui/file/2609eea734321e0001fced49895c9d61e366f0410fedc76603a0d74597ae498f">2609eea734321e0001fced49895c9d61e366f0410fedc76603a0d74597ae498f</a></li>
<h4><a>SkyKakapo 159.0.1</a></h4><a href="https://sourceforge.net/projects/skykakapo/files/159.0.1/other.7z/download">skykakapo-159.0.1-2026112011.en-US.win64-sse3-cspgo.7z</a>"#
        );
        let parsed = parse_skykakapo(&html).unwrap();
        assert_eq!(parsed.version, "158.0.1");
        assert_eq!(parsed.url, url);
    }

    #[test]
    fn skykakapo_parser_selects_stable_entry_not_later_test1_hash() {
        let stable_url = "https://sourceforge.net/projects/skykakapo/files/162.0.1/skykakapo-162.0.1-2026121513.en-US.win64-sse3-cspgo.7z/download";
        let stable_hash = "4992686fb92db7d8f38d863c8f0a3e582b82ddbcea1bc13fbeefef1fd50d986e";
        let test1_url = "https://sourceforge.net/projects/skykakapo/files/162.0.1-test1/skykakapo-162.0.1-2026121616.en-US.win64-sse3-cspgo.7z/download";
        let test1_hash = "936757fa4c5e4ed0bbdff6616bdbfb446cfab1b4ad2848eea4f093b5da2ff9cf";
        let html = format!(
            r#"<h4><a>SkyKakapo 162.0.1</a></h4>
<a href="{stable_url}">skykakapo-162.0.1-2026121513.en-US.win64-sse3-cspgo.7z</a>
<li><abbr title="Secure Hash Algorithm 256">SHA256</abbr>: <a href="https://www.virustotal.com/gui/file/{stable_hash}">{stable_hash}</a></li>
<h4><a>SkyKakapo 162.0.1 TEST1</a></h4>
<a href="{test1_url}">skykakapo-162.0.1-2026121616.en-US.win64-sse3-cspgo.7z</a>
<li><abbr title="Secure Hash Algorithm 256">SHA256</abbr>: <a href="https://www.virustotal.com/gui/file/{test1_hash}">{test1_hash}</a></li>"#
        );

        let parsed = parse_skykakapo(&html).unwrap();
        assert_eq!(parsed.url, stable_url);
        assert_eq!(parsed.sha256, stable_hash);
        assert_ne!(parsed.sha256, test1_hash);
    }

    #[test]
    fn skykakapo_parser_rejects_stable_entry_without_hash_instead_of_falling_through() {
        let html = r#"<h4><a>SkyKakapo 162.0.1</a></h4>
<a href="https://sourceforge.net/projects/skykakapo/files/162.0.1/skykakapo-162.0.1-2026121513.en-US.win64-sse3-cspgo.7z/download">skykakapo-162.0.1-2026121513.en-US.win64-sse3-cspgo.7z</a>
<h4><a>SkyKakapo 162.0.1 TEST1</a></h4>
<a href="https://sourceforge.net/projects/skykakapo/files/162.0.1-test1/skykakapo-162.0.1-2026121616.en-US.win64-sse3-cspgo.7z/download">skykakapo-162.0.1-2026121616.en-US.win64-sse3-cspgo.7z</a>
<li><abbr title="Secure Hash Algorithm 256">SHA256</abbr>: <a href="https://www.virustotal.com/gui/file/936757fa4c5e4ed0bbdff6616bdbfb446cfab1b4ad2848eea4f093b5da2ff9cf">936757fa4c5e4ed0bbdff6616bdbfb446cfab1b4ad2848eea4f093b5da2ff9cf</a></li>"#;
        assert!(parse_skykakapo(html).is_err());
    }

    #[test]
    fn skykakapo_parser_rejects_package_without_real_download_link() {
        let html = r#"<h4><a>SkyKakapo 158.0.1</a></h4>
<!-- skykakapo-158.0.1-2026102011.en-US.win64-sse3-cspgo.7z -->
<li><abbr title="Secure Hash Algorithm 256">SHA256</abbr>: <a href="https://www.virustotal.com/gui/file/2609eea734321e0001fced49895c9d61e366f0410fedc76603a0d74597ae498f">2609eea734321e0001fced49895c9d61e366f0410fedc76603a0d74597ae498f</a></li>"#;
        assert!(parse_skykakapo(html).is_err());
    }

    #[test]
    fn skykakapo_parser_pairs_each_filename_with_the_following_hash() {
        let html = r#"<h4><a>SkyKakapo 158.0.1</a></h4>
<a href="https://sourceforge.net/projects/skykakapo/files/158.0.1/stable-custom-path.7z/download">skykakapo-158.0.1-2026102011.en-US.win64-sse3-cspgo.7z</a>
<li><abbr>SHA256</abbr>: <a href="https://virustotal.com/1">1111111111111111111111111111111111111111111111111111111111111111</a></li>
<h4><a>SkyKakapo 159.0.1</a></h4>
<a href="https://sourceforge.net/projects/skykakapo/files/159.0.1/other-custom-path.7z/download">skykakapo-159.0.1-2026112011.en-US.win64-sse3-cspgo.7z</a>
<li><abbr>SHA256</abbr>: <a href="https://virustotal.com/2">2222222222222222222222222222222222222222222222222222222222222222</a></li>"#;
        let parsed = parse_skykakapo(html).unwrap();
        assert_eq!(
            parsed.file_name,
            "skykakapo-158.0.1-2026102011.en-US.win64-sse3-cspgo.7z"
        );
        assert_eq!(parsed.sha256, "1".repeat(64));
    }
    #[test]
    fn skykakapo_parser_pairs_real_page_entries_without_crossing_sections() {
        let html = r#"<h4><a id="SK162">SkyKakapo 162.0.1</a></h4>
<!-- skykakapo-162.0.1-2026121513.en-US.win64-sse3-cspgo.7z -->
<a href="https://sourceforge.net/projects/skykakapo/files/162.0.1/">SkyKakapo 162.0.1</a>
<li><abbr title="Secure Hash Algorithm 256">SHA256</abbr>: <a href="https://www.virustotal.com/gui/file/4992686fb92db7d8f38d863c8f0a3e582b82ddbcea1bc13fbeefef1fd50d986e">4992686fb92db7d8f38d863c8f0a3e582b82ddbcea1bc13fbeefef1fd50d986e</a></li>
<h4><a id="SK162_TEST1">SkyKakapo 162.0.1 TEST1</a></h4>
<!-- skykakapo-162.0.1-2026121616.en-US.win64-sse3-cspgo-test1.7z -->
<a href="https://sourceforge.net/projects/skykakapo/files/162.0.1-test1/">SkyKakapo 162.0.1 TEST1</a>
<li><abbr title="Secure Hash Algorithm 256">SHA256</abbr>: <a href="https://www.virustotal.com/gui/file/936757fa4c5e4ed0bbdff6616bdbfb446cfab1b4ad2848eea4f093b5da2ff9cf">936757fa4c5e4ed0bbdff6616bdbfb446cfab1b4ad2848eea4f093b5da2ff9cf</a></li>
<h4><a id="TMOZDLL_RELEASE_TMEMUTIL">Memory Utility</a></h4>
<a href="../software/mozilla/tmozdll/tmemutil-20231004-x64.7z">tmemutil-20231004-x64.7z</a>
<li><abbr title="Secure Hash Algorithm 256">SHA256</abbr>: 87acdc00f6b22f90efbc9f0f84063187ee8222fcc953d695672874fef745f974</li>"#;
        let parsed = parse_skykakapo(html).unwrap();
        assert_eq!(parsed.version, "162.0.1");
        assert_eq!(
            parsed.file_name,
            "skykakapo-162.0.1-2026121513.en-US.win64-sse3-cspgo.7z"
        );
        assert_eq!(
            parsed.sha256,
            "4992686fb92db7d8f38d863c8f0a3e582b82ddbcea1bc13fbeefef1fd50d986e"
        );
    }

    #[test]
    fn skykakapo_sourceforge_listing_must_match_official_metadata() {
        let artifact = WebsiteArtifact {
            version: "162.0.1".to_owned(),
            file_name: "skykakapo-162.0.1-2026121513.en-US.win64-sse3-cspgo.7z".to_owned(),
            url: "https://sourceforge.net/projects/skykakapo/files/162.0.1/skykakapo-162.0.1-2026121513.en-US.win64-sse3-cspgo.7z/download".to_owned(),
            sha256: "4992686fb92db7d8f38d863c8f0a3e582b82ddbcea1bc13fbeefef1fd50d986e".to_owned(),
            urls: vec![],
        };
        let listing = r#"net.sf.files = {"skykakapo-162.0.1-2026121513.en-US.win64-sse3-cspgo.7z":{"name":"skykakapo-162.0.1-2026121513.en-US.win64-sse3-cspgo.7z","path":"/162.0.1","download_url":"https://sourceforge.net/projects/skykakapo/files/162.0.1/skykakapo-162.0.1-2026121513.en-US.win64-sse3-cspgo.7z/download","url":"/projects/skykakapo/files/162.0.1/skykakapo-162.0.1-2026121513.en-US.win64-sse3-cspgo.7z/","sha1":"cc76ac9dfd85b06938b17ee7c0b92a6c9792fe97","md5":"bc34b44c6bf671dc78d41919cfdd80aa","sha256":"4992686fb92db7d8f38d863c8f0a3e582b82ddbcea1bc13fbeefef1fd50d986e","downloadable":true}};"#;
        assert!(corroborate_skykakapo_sourceforge(&artifact, listing).is_ok());
        assert!(
            corroborate_skykakapo_sourceforge(&artifact, &listing.replace("4992686", "936757f"))
                .is_err()
        );
    }

    #[test]
    fn skykakapo_official_folder_link_is_corroborated_into_direct_download_url() {
        let stable_hash = "4992686fb92db7d8f38d863c8f0a3e582b82ddbcea1bc13fbeefef1fd50d986e";
        let folder_url = "https://sourceforge.net/projects/skykakapo/files/162.0.1/";
        let direct_url = "https://sourceforge.net/projects/skykakapo/files/162.0.1/skykakapo-162.0.1-2026121513.en-US.win64-sse3-cspgo.7z/download";
        let html = format!(
            r#"<h4><a id="SK162">SkyKakapo 162.0.1</a></h4>
<!-- skykakapo-162.0.1-2026121513.en-US.win64-sse3-cspgo.7z -->
<a href="{folder_url}">SkyKakapo 162.0.1</a>
<li><abbr title="Secure Hash Algorithm 256">SHA256</abbr>: <a href="https://www.virustotal.com/gui/file/{stable_hash}">{stable_hash}</a></li>
<h4><a id="SK162_TEST1">SkyKakapo 162.0.1 TEST1</a></h4>"#
        );
        let listing = format!(
            r#"net.sf.files = {{"skykakapo-162.0.1-2026121513.en-US.win64-sse3-cspgo.7z":{{"name":"skykakapo-162.0.1-2026121513.en-US.win64-sse3-cspgo.7z","path":"/162.0.1","download_url":"{direct_url}","url":"/projects/skykakapo/files/162.0.1/skykakapo-162.0.1-2026121513.en-US.win64-sse3-cspgo.7z/","full_path":"162.0.1/skykakapo-162.0.1-2026121513.en-US.win64-sse3-cspgo.7z","sha1":"cc76ac9dfd85b06938b17ee7c0b92a6c9792fe97","md5":"bc34b44c6bf671dc78d41919cfdd80aa","sha256":"{stable_hash}","downloadable":true}}}};"#
        );
        let parsed = parse_skykakapo(&html).unwrap();
        assert_eq!(parsed.url, folder_url);
        let corroborated = corroborate_skykakapo_sourceforge(&parsed, &listing).unwrap();
        assert_eq!(corroborated.url, direct_url);
        assert_eq!(corroborated.urls, vec![direct_url.to_owned()]);
        assert_eq!(corroborated.sha256, stable_hash);
        assert!(
            corroborate_skykakapo_sourceforge(
                &parsed,
                &listing.replace("sha256\":\"4992686", "sha256\":\"4992687")
            )
            .is_err()
        );
        assert!(
            corroborate_skykakapo_sourceforge(
                &parsed,
                &listing.replace("2026121513", "2026121616")
            )
            .is_err()
        );
    }

    #[test]
    fn turbo_parser_uses_script_portable_url() {
        let script = r#"_callback({ ver: '154.0.8037.104', portable_url: 'https://dl.tbrowser.cn/download/Turbo_154.0.8037.104_portable.7z' })"#;
        let parsed = parse_turbo(script).unwrap();
        assert_eq!(parsed.version, "154.0.8037.104");
        assert!(parsed.file_name.ends_with(".7z"));
    }

    #[test]
    fn turbo_changelog_selects_the_newest_portable_package() {
        let html = r#"<h2 id="156.0.8078.86">156.0.8078.86 <a href="https://dl.tbrowser.cn/download/Turbo_156.0.8078.86_portable.7z">绿色版</a></h2>
<h2 id="158.0.8127.89">158.0.8127.89 <a href="https://dl.tbrowser.cn/download/Turbo_158.0.8127.89_portable.7z">绿色版</a></h2>"#;
        let parsed = parse_turbo_changelog(html).unwrap();
        assert_eq!(parsed.version, "158.0.8127.89");
        assert_eq!(
            parsed.url,
            "https://dl.tbrowser.cn/download/Turbo_158.0.8127.89_portable.7z"
        );
    }

    #[test]
    fn turbo_changelog_ignores_unofficial_hosts_and_setup_packages() {
        let html = r#"<a href="https://evil.invalid/download/Turbo_999.0.0.1_portable.7z">x</a>
<a href="https://dl.tbrowser.cn/download/TurboSetup_158.0.8127.89.exe">Windows下载</a>
<a href="https://dl.tbrowser.cn/download/Turbo_156.0.8078.86_portable.7z">绿色版</a>"#;
        let parsed = parse_turbo_changelog(html).unwrap();
        assert_eq!(parsed.version, "156.0.8078.86");
        assert_eq!(
            parsed.url,
            "https://dl.tbrowser.cn/download/Turbo_156.0.8078.86_portable.7z"
        );
        assert!(parse_turbo_changelog("no portable links").is_none());
    }

    #[test]
    fn turbo_prefers_the_changelog_only_when_it_is_newer() {
        let script = r#"_callback({ ver: '156.0.8078.86', portable_url: 'https://dl.tbrowser.cn/download/Turbo_156.0.8078.86_portable.7z' })"#;
        let newer = parse_turbo_changelog(
            r#"<a href="https://dl.tbrowser.cn/download/Turbo_158.0.8127.89_portable.7z">绿色版</a>"#,
        );
        let older = parse_turbo_changelog(
            r#"<a href="https://dl.tbrowser.cn/download/Turbo_154.0.8037.104_portable.7z">绿色版</a>"#,
        );
        assert_eq!(
            prefer_newer_turbo(parse_turbo(script).unwrap(), newer).version,
            "158.0.8127.89"
        );
        assert_eq!(
            prefer_newer_turbo(parse_turbo(script).unwrap(), older).version,
            "156.0.8078.86"
        );
        assert_eq!(
            prefer_newer_turbo(parse_turbo(script).unwrap(), None).version,
            "156.0.8078.86"
        );
    }

    #[test]
    fn librewolf_parser_selects_official_x64_portable() {
        let html = r#"<a href="https://dl.librewolf.net/librewolf/158.0.1-2/librewolf-158.0.1-2-windows-x86_64-portable.zip">Download</a>"#;
        let parsed = parse_librewolf(html).unwrap();
        assert_eq!(parsed.version, "158.0.1");
        assert_eq!(
            parsed.url,
            "https://dl.librewolf.net/librewolf/158.0.1-2/librewolf-158.0.1-2-windows-x86_64-portable.zip"
        );
    }

    #[test]
    fn vivaldi_parser_extracts_version_and_download_url() {
        let script = r#"var vivaldi_versions = {"vivaldi_version_number":"8.2.4133.94","vivaldi_version_win64":"Vivaldi.8.2.4133.94.x64.exe"};"#;
        let parsed = parse_vivaldi(script).unwrap();
        assert_eq!(parsed.version, "8.2.4133.94");
        assert_eq!(parsed.file_name, "Vivaldi.8.2.4133.94.x64.exe");
        assert_eq!(
            parsed.url,
            "https://downloads.vivaldi.com/stable/Vivaldi.8.2.4133.94.x64.exe"
        );
    }
}
