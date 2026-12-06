use std::collections::{BTreeMap, HashSet};

use quick_xml::{Reader, events::Event};

use super::ProviderError;
use crate::{
    domain::{
        release::{
            ArchiveFormat, Artifact, CpuBuild, Integrity, ProviderKind, ReleaseChannel,
            ReleaseDescriptor,
        },
        target::TargetId,
    },
    services::http::HttpClient,
};

pub(super) const UPDATE_URL: &str = "https://updates.bravesoftware.com/service/update2";
const FILE_NAME: &str = "brave_installer-x64.exe";

fn channel_identity(
    channel: ReleaseChannel,
) -> Result<(&'static str, &'static str, &'static str), ProviderError> {
    match channel {
        ReleaseChannel::Stable => Ok((
            "{AFE6A462-C574-4B8A-AF43-4CC60DF4563B}",
            "release",
            "Brave-Release",
        )),
        ReleaseChannel::Beta => Ok((
            "{103BD053-949B-43A8-9120-2E424887DE11}",
            "beta",
            "Brave-Browser-Beta",
        )),
        _ => Err(ProviderError::UnsupportedSelection),
    }
}

pub(super) async fn resolve_at(
    http: &HttpClient,
    channel: ReleaseChannel,
    cpu: CpuBuild,
    url: &str,
) -> Result<ReleaseDescriptor, ProviderError> {
    if cpu != CpuBuild::X64 {
        return Err(ProviderError::UnsupportedSelection);
    }
    let xml = http.post_xml(url, request(channel)?).await?;
    parse(&xml, channel)
}

fn request(channel: ReleaseChannel) -> Result<String, ProviderError> {
    let (app, ap, _) = channel_identity(channel)?;
    // Fixed generic capabilities only; never machine identifiers, ping or event reports.
    // The Omaha endpoint rejects the Windows build number combined with a zero
    // app version (HTTP 400); this is the shape working Omaha clients send.
    Ok(format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><request protocol="3.0" updater="Omaha" updaterversion="1.3.361.151" shell_version="1.3.361.151" ismachine="0" sessionid="{{11111111-1111-1111-1111-111111111111}}" installsource="ondemand" requestid="{{22222222-2222-2222-2222-222222222222}}" dedup="cr" domainjoined="0"><hw physmemory="8" sse="1" sse2="1" sse3="1" ssse3="1" sse41="1" sse42="1" avx="1"/><os platform="win" version="10" sp="" arch="x64"/><app appid="{app}" ap="{ap}" version="" nextversion="" lang="" brand="" client=""><updatecheck/></app></request>"#
    ))
}

fn malformed() -> ProviderError {
    ProviderError::Parse("invalid or ambiguous Brave Omaha response".to_owned())
}

fn parse(xml: &str, channel: ReleaseChannel) -> Result<ReleaseDescriptor, ProviderError> {
    let (app, ap, product) = channel_identity(channel)?;
    let mut reader = Reader::from_str(xml);
    let mut stack = Vec::<String>::new();
    let mut seen = HashSet::new();
    let mut raw_version = None;
    let mut package = None;
    let mut codebases = Vec::new();
    let mut roots = 0;
    let mut nodes = 0;
    loop {
        let event = reader.read_event().map_err(|_| malformed())?;
        match event {
            Event::Start(ref element) | Event::Empty(ref element) => {
                nodes += 1;
                if nodes > 10000 || stack.len() >= 64 {
                    return Err(malformed());
                }
                let name = element.name().as_ref().to_owned();
                let mut attrs = BTreeMap::new();
                for attr in element.attributes() {
                    let attr = attr.map_err(|_| malformed())?;
                    let key = attr.key.as_ref().to_owned();
                    if key == "xmlns" || key.contains(':') {
                        return Err(malformed());
                    }
                    let value = attr
                        .normalized_value(quick_xml::XmlVersion::Implicit1_0)
                        .map_err(|_| malformed())?
                        .into_owned();
                    attrs.insert(key, value);
                }
                if stack.is_empty() {
                    roots += 1;
                    if roots != 1
                        || name != "response"
                        || attrs.get("protocol").map(String::as_str) != Some("3.0")
                    {
                        return Err(malformed());
                    }
                }
                stack.push(name.clone());
                let path = stack.join("/");
                let expected = match name.as_str() {
                    "response" => Some("response"),
                    "app" => Some("response/app"),
                    "updatecheck" => Some("response/app/updatecheck"),
                    "urls" => Some("response/app/updatecheck/urls"),
                    "url" => Some("response/app/updatecheck/urls/url"),
                    "manifest" => Some("response/app/updatecheck/manifest"),
                    "packages" => Some("response/app/updatecheck/manifest/packages"),
                    "package" => Some("response/app/updatecheck/manifest/packages/package"),
                    _ => None,
                };
                if let Some(expected) = expected {
                    if path != expected || (name != "url" && !seen.insert(path)) {
                        return Err(malformed());
                    }
                    match name.as_str() {
                        "app"
                            if attrs.get("appid").map(String::as_str) != Some(app)
                                || attrs.get("status").map(String::as_str) != Some("ok") =>
                        {
                            return Err(malformed());
                        }
                        "updatecheck" if attrs.get("status").map(String::as_str) != Some("ok") => {
                            return Err(malformed());
                        }
                        "url" => {
                            codebases.push(attrs.get("codebase").cloned().ok_or_else(malformed)?)
                        }
                        "manifest" => raw_version = attrs.get("version").cloned(),
                        "package" => package = Some(attrs),
                        _ => {}
                    }
                }
                if matches!(event, Event::Empty(_)) {
                    stack.pop();
                }
            }
            Event::End(_) => {
                stack.pop().ok_or_else(malformed)?;
            }
            Event::Text(text) if !text.as_ref().bytes().all(|byte| byte.is_ascii_whitespace()) => {
                return Err(malformed());
            }
            Event::DocType(_) | Event::GeneralRef(_) | Event::CData(_) => return Err(malformed()),
            Event::Eof => break,
            _ => {}
        }
    }
    if roots != 1 || !stack.is_empty() {
        return Err(malformed());
    }
    let raw = raw_version.ok_or_else(malformed)?;
    let parts = raw.split('.').collect::<Vec<_>>();
    if parts.len() != 4
        || parts[1] != "1"
        || parts.iter().any(|part| {
            part.is_empty()
                || !part.bytes().all(|c| c.is_ascii_digit())
                || (part.len() > 1 && part.starts_with('0'))
                || part.parse::<u32>().is_err()
        })
    {
        return Err(malformed());
    }
    let package = package.ok_or_else(malformed)?;
    if package.get("name").map(String::as_str) != Some(FILE_NAME) {
        return Err(malformed());
    }
    let size = package
        .get("size")
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|size| *size > 0)
        .ok_or_else(malformed)?;
    let sha256 = package
        .get("hash_sha256")
        .filter(|hash| hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .ok_or_else(malformed)?;
    let allowed = ["updates-cdn.bravesoftware.com", "updates-cdn-alt.brave.com"]
        .map(|host| format!("https://{host}/build/{product}/{ap}/win/{raw}/x64/"));
    let mut unique = HashSet::new();
    if codebases.is_empty()
        || codebases.len() > 2
        || codebases
            .iter()
            .any(|base| !allowed.contains(base) || !unique.insert(base.clone()))
    {
        return Err(malformed());
    }
    Ok(ReleaseDescriptor {
        target: TargetId::Brave,
        version: parts[1..].join("."),
        channel,
        cpu_build: CpuBuild::X64,
        provider: ProviderKind::BraveOmaha,
        artifact: Artifact {
            file_name: FILE_NAME.into(),
            format: ArchiveFormat::SevenZip,
            size: Some(size),
            integrity: Some(Integrity::Sha256(sha256.to_ascii_lowercase())),
            urls: codebases
                .into_iter()
                .map(|base| format!("{base}{FILE_NAME}"))
                .collect(),
            signature_url: None,
        },
        placement: TargetId::Brave.spec().placement,
        inner_archive: Some("chrome.7z".into()),
        source: UPDATE_URL.into(),
        published_at: None,
    })
}

#[cfg(test)]
pub(super) mod tests {
    pub(crate) fn fixture(channel: ReleaseChannel) -> String {
        if channel == ReleaseChannel::Beta {
            STABLE
                .replace(
                    "{AFE6A462-C574-4B8A-AF43-4CC60DF4563B}",
                    "{103BD053-949B-43A8-9120-2E424887DE11}",
                )
                .replace("Brave-Release/release", "Brave-Browser-Beta/beta")
                .replace("158.1.100.62", "159.1.102.61")
        } else {
            STABLE.to_owned()
        }
    }
    use super::*;
    use crate::domain::release::{ArchiveFormat, ReleaseChannel};

    const STABLE: &str = r#"<response protocol="3.0"><app appid="{AFE6A462-C574-4B8A-AF43-4CC60DF4563B}" status="ok"><updatecheck status="ok"><urls><url codebase="https://updates-cdn.bravesoftware.com/build/Brave-Release/release/win/158.1.100.62/x64/"/><url codebase="https://updates-cdn-alt.brave.com/build/Brave-Release/release/win/158.1.100.62/x64/"/></urls><manifest version="158.1.100.62"><packages><package name="brave_installer-x64.exe" required="true" size="170040912" hash_sha256="69b8a82578041381cb27826ed52825cd01b61d2fc90817aca65696090c408be0"/></packages><actions><action event="install" arguments="--do-not-launch-chrome"/></actions></manifest></updatecheck></app></response>"#;

    #[test]
    fn requests_select_only_release_or_beta_without_device_identity_or_events() {
        for (channel, app, ap) in [
            (
                ReleaseChannel::Stable,
                "{AFE6A462-C574-4B8A-AF43-4CC60DF4563B}",
                "release",
            ),
            (
                ReleaseChannel::Beta,
                "{103BD053-949B-43A8-9120-2E424887DE11}",
                "beta",
            ),
        ] {
            let xml = request(channel).unwrap();
            assert!(xml.contains(&format!("appid=\"{app}\"")));
            assert!(xml.contains(&format!("ap=\"{ap}\"")));
            assert!(xml.contains(r#"<os platform="win" version="10" sp="" arch="x64"/>"#));
            assert!(xml.contains(r#"version="" nextversion="" lang="" brand="" client=""#,));
            for forbidden in ["<ping", "<event", "userid", "machineid"] {
                assert!(!xml.contains(forbidden));
            }
        }
        assert!(request(ReleaseChannel::Esr).is_err());
    }

    #[test]
    fn full_exe_descriptor_has_normalized_version_and_two_same_artifact_cdns() {
        let release = parse(STABLE, ReleaseChannel::Stable).unwrap();
        assert_eq!(release.version, "1.100.62");
        assert_eq!(release.artifact.size, Some(170040912));
        assert_eq!(release.artifact.format, ArchiveFormat::SevenZip);
        assert_eq!(release.inner_archive.as_deref(), Some("chrome.7z"));
        assert_eq!(release.artifact.urls.len(), 2);
        assert!(
            release
                .artifact
                .urls
                .iter()
                .all(|url| url.ends_with("/158.1.100.62/x64/brave_installer-x64.exe"))
        );
        assert_eq!(
            release.artifact.integrity.unwrap().value(),
            "69b8a82578041381cb27826ed52825cd01b61d2fc90817aca65696090c408be0"
        );
        let beta = STABLE
            .replace(
                "{AFE6A462-C574-4B8A-AF43-4CC60DF4563B}",
                "{103BD053-949B-43A8-9120-2E424887DE11}",
            )
            .replace("Brave-Release/release", "Brave-Browser-Beta/beta")
            .replace("158.1.100.62", "159.1.102.61");
        assert_eq!(
            parse(&beta, ReleaseChannel::Beta).unwrap().version,
            "1.102.61"
        );
        assert!(parse(&beta, ReleaseChannel::Stable).is_err());
    }

    #[test]
    fn rejects_ambiguous_scope_attributes_entities_and_incomplete_documents() {
        let app = STABLE
            .split_once("<app ")
            .unwrap()
            .1
            .split_once("</app>")
            .unwrap()
            .0;
        let duplicate_app = STABLE.replace("</response>", &format!("<app {app}</app></response>"));
        let duplicate_package = STABLE.replace(
            "</packages>",
            "<package name=\"brave_installer-x64.exe\"/></packages>",
        );
        let duplicate_manifest = STABLE.replace(
            "</updatecheck>",
            "<manifest version=\"158.1.100.62\"/></updatecheck>",
        );
        for xml in [
            duplicate_app,
            duplicate_package,
            duplicate_manifest,
            STABLE.replace("status=\"ok\"", "status=\"noupdate\""),
            STABLE.replace("size=\"170040912\"", "size=\"170040912\" size=\"1\""),
            format!("<!DOCTYPE response [<!ENTITY x 'bad'>]>{STABLE}"),
            STABLE.replace("<actions>", "<actions>&unknown;"),
            STABLE.replace("</response>", ""),
            format!("{STABLE}{STABLE}"),
            STABLE
                .replace("<packages>", "<unknown><packages>")
                .replace("</packages>", "</packages></unknown>"),
            STABLE.replace("<app ", "<app xmlns=\"urn:evil\" "),
        ] {
            assert!(
                parse(&xml, ReleaseChannel::Stable).is_err(),
                "accepted {xml}"
            );
        }
        let cross_app = STABLE.replace("<manifest ", "</updatecheck></app><app appid=\"other\" status=\"ok\"><updatecheck status=\"ok\"><manifest ");
        assert!(parse(&cross_app, ReleaseChannel::Stable).is_err());
        assert!(
            parse(
                &STABLE.replace("<actions>", "<unknown foo=\"ok\"/><actions>"),
                ReleaseChannel::Stable
            )
            .is_ok()
        );
    }

    #[test]
    fn rejects_untrusted_urls_versions_hashes_and_non_full_packages() {
        for (from, to) in [
            (
                "https://updates-cdn.bravesoftware.com",
                "http://updates-cdn.bravesoftware.com",
            ),
            (
                "https://updates-cdn.bravesoftware.com",
                "https://user@updates-cdn.bravesoftware.com",
            ),
            (
                "https://updates-cdn.bravesoftware.com",
                "https://updates-cdn.bravesoftware.com:443",
            ),
            (
                "https://updates-cdn.bravesoftware.com",
                "https://evil.example",
            ),
            ("Brave-Release/release", "Brave-Browser-Beta/beta"),
            ("/158.1.100.62/x64/", "/158.1.100.61/x64/"),
            ("brave_installer-x64.exe", "BraveBrowserSetup.exe"),
            ("brave_installer-x64.exe", "delta.7z"),
            ("170040912", "0"),
            ("170040912", "18446744073709551616"),
            ("158.1.100.62", "158.2.100.62"),
            ("158.1.100.62", "158.1.bad.62"),
            ("158.1.100.62", "158.1.100"),
            (
                "69b8a82578041381cb27826ed52825cd01b61d2fc90817aca65696090c408be0",
                "zz",
            ),
            ("hash_sha256=", "hash="),
        ] {
            assert!(
                parse(&STABLE.replace(from, to), ReleaseChannel::Stable).is_err(),
                "accepted {to}"
            );
        }
    }
}
