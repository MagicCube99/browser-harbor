use super::*;
use crate::domain::release::{ArchiveFormat, Integrity};
use crate::domain::settings::NetworkSettings;
use std::net::TcpListener;
use std::{
    io::{Read, Write},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

fn serve(body: String) -> (String, thread::JoinHandle<usize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap();
    let task = thread::spawn(move || {
        let deadline = std::time::Instant::now() + Duration::from_millis(400);
        let mut count = 0;
        loop {
            let mut socket = loop {
                match listener.accept() {
                    Ok((socket, _)) => break socket,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        if std::time::Instant::now() >= deadline {
                            return count;
                        }
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("fixture accept: {error}"),
                }
            };
            socket.set_nonblocking(false).unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(1)))
                .unwrap();
            socket
                .set_write_timeout(Some(Duration::from_secs(1)))
                .unwrap();
            let mut request = [0; 8192];
            assert!(socket.read(&mut request).unwrap() > 0);
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            count += 1;
        }
    });
    (format!("http://{address}/metadata"), task)
}

fn github(channel: ReleaseChannel, digest: bool) -> String {
    let name = if channel == ReleaseChannel::Stable {
        "Release"
    } else {
        "Beta"
    };
    serde_json::json!([{
        "tag_name":"v1.100.62", "name":format!("{name} v1.100.62"), "draft":false,
        "prerelease":channel == ReleaseChannel::Beta, "published_at":null,
        "html_url":"https://github.com/brave/brave-browser/releases/tag/v1.100.62",
        "assets":[{"name":"brave-v1.100.62-win32-x64.zip", "size":260491273,
        "digest": if digest { Some(format!("sha256:{}", "a".repeat(64))) } else { None },
        "browser_download_url":"https://github.com/brave/brave-browser/releases/download/v1.100.62/brave-v1.100.62-win32-x64.zip"}]
    }]).to_string()
}

#[tokio::test]
async fn brave_official_success_never_queries_github_and_legacy_remains_zip() {
    for channel in [ReleaseChannel::Stable, ReleaseChannel::Beta] {
        let fixture = brave::tests::fixture(channel);
        let (omaha, primary) = serve(fixture);
        let (github_url, fallback) = serve(github(channel, true));
        let http = HttpClient::new(&NetworkSettings::default()).unwrap();
        let release = resolve_brave(&http, channel, CpuBuild::X64, &omaha, &github_url)
            .await
            .unwrap();
        assert_eq!(release.provider, ProviderKind::BraveOmaha);
        assert_eq!(release.artifact.format, ArchiveFormat::SevenZip);
        assert!(matches!(
            release.artifact.integrity,
            Some(Integrity::Sha256(_))
        ));
        assert_eq!(primary.join().unwrap(), 1);
        assert_eq!(fallback.join().unwrap(), 0);
        let (github_url, legacy) = serve(github(channel, true));
        let release =
            github::resolve_at(&http, TargetId::Brave, channel, CpuBuild::X64, &github_url)
                .await
                .unwrap();
        assert_eq!(release.provider, ProviderKind::GitHubRelease);
        assert_eq!(release.artifact.format, ArchiveFormat::Zip);
        assert_eq!(release.channel, channel);
        assert_eq!(legacy.join().unwrap(), 1);
    }
}

#[tokio::test]
async fn brave_bad_primary_falls_back_once_but_missing_digest_is_not_success() {
    for digest in [true, false] {
        let (omaha, primary) = serve("<response/>".into());
        let (github_url, fallback) = serve(github(ReleaseChannel::Beta, digest));
        let http = HttpClient::new(&NetworkSettings::default()).unwrap();
        let result = resolve_brave(
            &http,
            ReleaseChannel::Beta,
            CpuBuild::X64,
            &omaha,
            &github_url,
        )
        .await;
        if digest {
            let release = result.unwrap();
            assert_eq!(release.provider, ProviderKind::GitHubRelease);
            assert_eq!(release.channel, ReleaseChannel::Beta);
            assert_eq!(release.version, "1.100.62");
        } else {
            assert!(result.is_err());
        }
        assert_eq!(primary.join().unwrap(), 1);
        assert_eq!(fallback.join().unwrap(), 1);
    }
}

#[tokio::test]
async fn brave_cancellation_and_unsupported_selection_never_query_fallback() {
    for cancelled in [true, false] {
        let (omaha, primary) = serve("<response/>".into());
        let (github_url, fallback) = serve(github(ReleaseChannel::Stable, true));
        let cancellation = Arc::new(AtomicBool::new(cancelled));
        let http = HttpClient::new(&NetworkSettings::default())
            .unwrap()
            .with_operation(cancellation.clone());
        let channel = if cancelled {
            ReleaseChannel::Stable
        } else {
            ReleaseChannel::Esr
        };
        let error = resolve_brave(&http, channel, CpuBuild::X64, &omaha, &github_url)
            .await
            .unwrap_err();
        if cancelled {
            assert!(matches!(
                error,
                ProviderError::Service(ServiceError::Cancelled)
            ));
        } else {
            assert!(matches!(error, ProviderError::UnsupportedSelection));
        }
        cancellation.store(true, Ordering::Relaxed);
        assert_eq!(primary.join().unwrap(), 0);
        assert_eq!(fallback.join().unwrap(), 0);
    }
}
