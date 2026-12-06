//! Real-network experiments for the production combination policy. Every test is
//! `#[ignore]`; nothing here runs in the normal suite.
use browser_harbor::{
    domain::{
        release::Artifact,
        settings::{Accelerator, NetworkSettings},
    },
    services::{
        ServiceError,
        download::{Downloader, verify_artifact},
        http::HttpClient,
        trusted_metadata::TrustedMetadata,
    },
};
use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const COMBINATION_POLICY: &str = "measured_sequential_tight_eta";
const SLOW_RATE_BYTES_PER_SECOND: u64 = 4 * 1024;
/// The no-TUN fixture uses a faster loopback throttle so a full download stays bounded.
const NO_TUN_RATE_BYTES_PER_SECOND: u64 = 16 * 1024;
/// Closed ranges up to this size are synthetic samples, not real body bytes.
const SAMPLE_RANGE_LIMIT: u64 = 64 * 1024;
/// Leaves at least 16 MiB (about 18 MiB) for the measured attempt even when one stream
/// chunk lands just past the threshold.
const RETAINED_MARGIN: u64 = 18 * 1024 * 1024;

fn smallest_embedded_artifact_at_least_16_mib() -> Artifact {
    let metadata = TrustedMetadata::load_embedded().expect("embedded metadata must verify");
    let artifact = metadata
        .releases
        .into_iter()
        .filter(|release| {
            release
                .artifact
                .size
                .is_some_and(|size| size >= 16 * 1024 * 1024)
        })
        .min_by_key(|release| release.artifact.size)
        .expect("an embedded artifact of at least 16 MiB is required")
        .artifact;
    assert!(artifact.size.is_some_and(|size| size >= 16 * 1024 * 1024));
    assert!(!artifact.urls.is_empty());
    artifact
}

fn read_single_diagnostics_line(directory: &std::path::Path) -> (String, serde_json::Value) {
    let content = std::fs::read_to_string(directory.join("download-policy.jsonl"))
        .expect("the experimental attempt must append one diagnostics line");
    assert_eq!(content.lines().count(), 1, "one attempt, one line");
    let value = serde_json::from_str(content.trim_end()).expect("diagnostics must be valid JSON");
    (content, value)
}

fn assert_redacted(content: &str, forbidden: &[&str]) {
    for value in forbidden {
        assert!(
            !content.contains(value),
            "diagnostics leaked {value}: {content}"
        );
    }
}

/// Local HTTP/1.1 forwarder. One-byte and closed ranges up to 64 KiB are synthetic so the
/// loopback mirror wins startup sampling; larger or open ranges are forwarded to the
/// upstream mirror with the caller's Range preserved (redirects followed inside reqwest)
/// and throttled.
struct Forwarder {
    address: SocketAddr,
    stop: Arc<AtomicBool>,
    accept: Option<JoinHandle<()>>,
}

impl Drop for Forwarder {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(accept) = self.accept.take() {
            let _ = accept.join();
        }
    }
}

fn start_forwarder(upstream: String, size: u64, rate: u64) -> Forwarder {
    let listener = TcpListener::bind("127.0.0.1:0").expect("forwarder must bind loopback");
    listener
        .set_nonblocking(true)
        .expect("nonblocking accept required");
    let address = listener.local_addr().expect("forwarder address");
    let stop = Arc::new(AtomicBool::new(false));
    let signal = stop.clone();
    let accept = thread::spawn(move || {
        while !signal.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((stream, _)) => {
                    let upstream = upstream.clone();
                    thread::spawn(move || {
                        let _ = forward_connection(stream, &upstream, size, rate);
                    });
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });
    Forwarder {
        address,
        stop,
        accept: Some(accept),
    }
}

/// Parses `bytes=start-end` and `bytes=start-`; suffix ranges are forwarded untouched.
fn parse_byte_range(value: &str) -> Option<(u64, Option<u64>)> {
    let value = value.trim().strip_prefix("bytes=")?;
    let (start, end) = value.split_once('-')?;
    let start = start.trim().parse::<u64>().ok()?;
    let end = if end.trim().is_empty() {
        None
    } else {
        Some(end.trim().parse::<u64>().ok()?)
    };
    Some((start, end))
}

fn forward_connection(
    mut stream: TcpStream,
    upstream_url: &str,
    size: u64,
    rate: u64,
) -> std::io::Result<()> {
    use reqwest::header::{ACCEPT_ENCODING, ACCEPT_RANGES, CONTENT_LENGTH, CONTENT_RANGE, RANGE};

    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.set_write_timeout(Some(Duration::from_secs(30)))?;
    let mut request = Vec::new();
    let mut buffer = [0u8; 2048];
    loop {
        let read = stream.read(&mut buffer)?;
        if read == 0 {
            return Ok(());
        }
        request.extend_from_slice(&buffer[..read]);
        if request.windows(4).any(|window| window == b"\r\n\r\n") {
            break;
        }
        if request.len() > 64 * 1024 {
            return Ok(());
        }
    }
    let request = String::from_utf8_lossy(&request);
    let range = request.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.trim()
            .eq_ignore_ascii_case("range")
            .then(|| value.trim().to_owned())
    });
    if range.as_deref() == Some("bytes=0-0") {
        let header = format!(
            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-0/{size}\r\nContent-Length: 1\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(header.as_bytes())?;
        stream.write_all(b"\0")?;
        return Ok(());
    }
    // Closed ranges up to 64 KiB are synthetic samples. This forces the "fast sample,
    // slow body" slow-start fixture: startup throughput sampling must rank the loopback
    // source first even though its real body below is throttled by `rate`.
    if let Some((start, Some(end))) = range.as_deref().and_then(parse_byte_range)
        && end >= start
        && end < size
        && end - start < SAMPLE_RANGE_LIMIT
    {
        let length = end - start + 1;
        let header = format!(
            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{size}\r\nContent-Length: {length}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(header.as_bytes())?;
        stream.write_all(&vec![0u8; usize::try_from(length).unwrap_or(0)])?;
        return Ok(());
    }

    // Per-connection client and runtime avoid sharing hyper connections across runtimes.
    let Ok(client) = reqwest::Client::builder().no_proxy().build() else {
        return Ok(());
    };
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return Ok(());
    };
    runtime.block_on(async move {
        let mut upstream = client.get(upstream_url).header(ACCEPT_ENCODING, "identity");
        if let Some(range) = range.as_deref() {
            upstream = upstream.header(RANGE, range);
        }
        let Ok(mut response) = upstream.send().await else {
            return;
        };
        let status = response.status();
        let mut header = format!(
            "HTTP/1.1 {} {}\r\nConnection: close\r\n",
            status.as_u16(),
            status.canonical_reason().unwrap_or("")
        );
        for name in [CONTENT_RANGE, CONTENT_LENGTH, ACCEPT_RANGES] {
            if let Some(value) = response.headers().get(&name).and_then(|v| v.to_str().ok()) {
                header.push_str(&format!("{}: {value}\r\n", name.as_str()));
            }
        }
        header.push_str("\r\n");
        if stream.write_all(header.as_bytes()).is_err() {
            return;
        }
        let started = Instant::now();
        let mut sent = 0u64;
        loop {
            let chunk = match response.chunk().await {
                Ok(Some(chunk)) => chunk,
                Ok(None) | Err(_) => break,
            };
            if stream.write_all(&chunk).is_err() {
                return;
            }
            sent = sent.saturating_add(chunk.len() as u64);
            let target = sent as f64 / rate as f64;
            let elapsed = started.elapsed().as_secs_f64();
            if target > elapsed {
                tokio::time::sleep(Duration::from_secs_f64(target - elapsed)).await;
            }
        }
    });
    Ok(())
}

#[tokio::test]
#[ignore = "real network: downloads a signed artifact of at least 16 MiB over real TLS"]
async fn healthy_real_download_completes_without_reprobe_or_switch() {
    let artifact = smallest_embedded_artifact_at_least_16_mib();
    let network = NetworkSettings {
        proxy: None,
        accelerators_enabled: false,
        ..NetworkSettings::default()
    };
    let cache = tempfile::tempdir().expect("cache dir");
    let diagnostics = tempfile::tempdir().expect("diagnostics dir");
    let (direct, fallback) = HttpClient::download_clients(&network).expect("download clients");
    let downloader = Downloader::with_fallback_clients(
        direct,
        fallback,
        cache.path().to_path_buf(),
        Arc::new(AtomicBool::new(false)),
    )
    .with_diagnostics(Some(diagnostics.path().to_path_buf()));

    let path = downloader
        .download(&artifact, &network, |_| {})
        .await
        .expect("real healthy download must succeed");
    verify_artifact(&path, &artifact).expect("trusted digest must verify");
    assert_eq!(
        std::fs::metadata(&path).expect("downloaded file").len(),
        artifact.size.expect("trusted size")
    );

    let (content, value) = read_single_diagnostics_line(diagnostics.path());
    assert_eq!(value["policy"], COMBINATION_POLICY);
    assert_eq!(value["status"], "completed");
    assert_eq!(value["reprobes"], 0);
    assert_eq!(value["switches"], 0);
    assert_eq!(value["reason"], "none");
    assert!(
        value["http_requests"]
            .as_u64()
            .is_some_and(|count| count >= 1)
    );
    assert_redacted(
        &content,
        &[
            artifact.urls.first().expect("official url").as_str(),
            cache.path().to_string_lossy().as_ref(),
            diagnostics.path().to_string_lossy().as_ref(),
            "://",
        ],
    );
}

#[tokio::test]
#[ignore = "real network: ~57 MiB via a built-in mirror plus a 4 KiB/s loopback first source"]
async fn slow_local_first_source_switches_to_the_real_cdn() {
    let test_started = Instant::now();
    let artifact = smallest_embedded_artifact_at_least_16_mib();
    let size = artifact.size.expect("trusted size");
    let official = artifact.urls.first().expect("official url").clone();
    // Built-in ghfast.top accelerator; the project classifies this host as a mirror.
    // Current measurements: ghfast.top is the only built-in mirror near the shared 1.5s
    // reevaluation budget (gh-proxy ~10.2s, ghproxy ~5.2s, github.akams returns 404).
    let mirror = format!("https://ghfast.top/{official}");
    // The loopback first source forwards through a different built-in host, so the slow
    // connection and the reevaluation candidate never share or compete on one host during
    // the shared 1.5s sample window.
    let slow_upstream = format!("https://gh-proxy.com/{official}");
    let cache = tempfile::tempdir().expect("cache dir");
    let diagnostics = tempfile::tempdir().expect("diagnostics dir");

    // Legacy warm-up over the real mirror; cancel once enough remains for the measured floor.
    let warm_network = NetworkSettings {
        proxy: None,
        timeout_seconds: 300,
        accelerators_enabled: false,
        ..NetworkSettings::default()
    };
    let (direct, fallback) = HttpClient::download_clients(&warm_network).expect("download clients");
    let cancellation = Arc::new(AtomicBool::new(false));
    let warm = Downloader::with_fallback_clients(
        direct,
        fallback,
        cache.path().to_path_buf(),
        cancellation.clone(),
    );
    let mut warm_artifact = artifact.clone();
    warm_artifact.urls = vec![mirror.clone(), official.clone()];
    let signal = cancellation.clone();
    let last = Arc::new(AtomicU64::new(0));
    let observed = last.clone();
    let stop_after = size.saturating_sub(RETAINED_MARGIN);
    let result = warm
        .download(&warm_artifact, &warm_network, move |progress| {
            observed.store(progress.downloaded, Ordering::Relaxed);
            if progress.downloaded >= stop_after {
                signal.store(true, Ordering::Relaxed);
            }
        })
        .await;
    assert!(
        matches!(&result, Err(ServiceError::Cancelled)),
        "warm-up must be cancelled: {result:?}"
    );
    let retained = last.load(Ordering::Relaxed);
    assert!(
        retained > 0 && retained < size,
        "retained {retained} of {size}"
    );
    assert!(
        size - retained >= 16 * 1024 * 1024,
        "combination floor requires at least 16 MiB remaining"
    );
    assert!(
        std::fs::read_dir(cache.path())
            .expect("cache dir readable")
            .flatten()
            .any(|entry| {
                let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
                name.ends_with(".part")
                    && !name.ends_with(".resume.part")
                    && !name.ends_with(".owner.part")
                    && entry.metadata().is_ok_and(|metadata| metadata.len() > 0)
            }),
        "a non-empty .part payload must survive cancellation"
    );
    drop(warm);

    let forwarder = start_forwarder(slow_upstream.clone(), size, SLOW_RATE_BYTES_PER_SECOND);
    let local = format!(
        "http://127.0.0.1:{}/slow-artifact",
        forwarder.address.port()
    );
    // accelerators_enabled=false keeps prefix candidates out. The loopback entry only
    // populates direct_hosts so the local first source is classified as a mirror; the
    // built-in ghfast.top host is already in direct_hosts and is the real alternative.
    let combo_network = NetworkSettings {
        proxy: None,
        timeout_seconds: 300,
        accelerators_enabled: false,
        accelerators: vec![Accelerator {
            prefix: format!("https://127.0.0.1:{}/", forwarder.address.port()),
            enabled: true,
        }],
    };
    let mut artifact = artifact;
    artifact.urls = vec![local.clone(), mirror.clone(), official.clone()];
    let (direct, fallback) =
        HttpClient::download_clients(&combo_network).expect("download clients");
    let downloader = Downloader::with_fallback_clients(
        direct,
        fallback,
        cache.path().to_path_buf(),
        Arc::new(AtomicBool::new(false)),
    )
    .with_diagnostics(Some(diagnostics.path().to_path_buf()));

    let path = downloader
        .download(&artifact, &combo_network, |_| {})
        .await
        .expect("combination download must complete");
    verify_artifact(&path, &artifact).expect("final artifact must verify from real bytes");
    assert_eq!(
        std::fs::metadata(&path).expect("downloaded file").len(),
        size
    );

    let (content, value) = read_single_diagnostics_line(diagnostics.path());
    eprintln!(
        "live policy experiment elapsed={:?} diagnostics={content}",
        test_started.elapsed()
    );
    assert_eq!(value["policy"], COMBINATION_POLICY);
    assert_eq!(value["status"], "switched");
    assert!(value["reprobes"].as_u64().is_some_and(|count| count >= 1));
    assert!(value["switches"].as_u64().is_some_and(|count| count >= 1));
    assert_eq!(value["reason"], "switch");
    assert!(
        value["elapsed_ms"]
            .as_u64()
            .is_some_and(|elapsed| elapsed >= 15_000)
    );
    assert!(
        value["http_requests"]
            .as_u64()
            .is_some_and(|count| count >= 1)
    );
    assert_redacted(
        &content,
        &[
            official.as_str(),
            mirror.as_str(),
            slow_upstream.as_str(),
            local.as_str(),
            cache.path().to_string_lossy().as_ref(),
            diagnostics.path().to_string_lossy().as_ref(),
            "://",
        ],
    );
}

/// No-TUN experiment: same artifact, same loopback slow source, same retained prefix.
/// The production combination must complete and verify; a switch is recorded rather
/// than required.
#[tokio::test]
#[ignore = "real network: no-TUN combination run, ~57 MiB via a built-in mirror"]
async fn no_tun_combination_completes() {
    let started = Instant::now();
    let artifact = smallest_embedded_artifact_at_least_16_mib();
    let size = artifact.size.expect("trusted size");
    let official = artifact.urls.first().expect("official url").clone();
    // ghfast.top is the only built-in mirror used by the no-TUN runs; direct GitHub is
    // intentionally absent so an unreachable official URL cannot stall the A/B.
    let mirror = format!("https://ghfast.top/{official}");
    let cache = tempfile::tempdir().expect("cache dir");
    let diagnostics = tempfile::tempdir().expect("diagnostics dir");

    let warm_network = NetworkSettings {
        proxy: None,
        timeout_seconds: 300,
        accelerators_enabled: false,
        ..NetworkSettings::default()
    };
    let (direct, fallback) = HttpClient::download_clients(&warm_network).expect("download clients");
    let cancellation = Arc::new(AtomicBool::new(false));
    let warm = Downloader::with_fallback_clients(
        direct,
        fallback,
        cache.path().to_path_buf(),
        cancellation.clone(),
    );
    let mut warm_artifact = artifact.clone();
    warm_artifact.urls = vec![mirror.clone()];
    let signal = cancellation.clone();
    let last = Arc::new(AtomicU64::new(0));
    let observed = last.clone();
    let stop_after = size.saturating_sub(RETAINED_MARGIN);
    let result = warm
        .download(&warm_artifact, &warm_network, move |progress| {
            observed.store(progress.downloaded, Ordering::Relaxed);
            if progress.downloaded >= stop_after {
                signal.store(true, Ordering::Relaxed);
            }
        })
        .await;
    assert!(
        matches!(&result, Err(ServiceError::Cancelled)),
        "warm-up must be cancelled: {result:?}"
    );
    let retained = last.load(Ordering::Relaxed);
    assert!(
        retained > 0 && retained < size,
        "retained {retained} of {size}"
    );
    assert!(
        size - retained >= 16 * 1024 * 1024,
        "combination floor requires at least 16 MiB remaining"
    );
    drop(warm);

    let forwarder = start_forwarder(mirror.clone(), size, NO_TUN_RATE_BYTES_PER_SECOND);
    let local = format!(
        "http://127.0.0.1:{}/slow-artifact",
        forwarder.address.port()
    );
    let network = NetworkSettings {
        proxy: None,
        timeout_seconds: 300,
        accelerators_enabled: false,
        accelerators: vec![Accelerator {
            prefix: format!("https://127.0.0.1:{}/", forwarder.address.port()),
            enabled: true,
        }],
    };
    let mut artifact = artifact;
    artifact.urls = vec![local.clone(), mirror.clone()];
    let (direct, fallback) = HttpClient::download_clients(&network).expect("download clients");
    let downloader = Downloader::with_fallback_clients(
        direct,
        fallback,
        cache.path().to_path_buf(),
        Arc::new(AtomicBool::new(false)),
    )
    .with_diagnostics(Some(diagnostics.path().to_path_buf()));

    let path = downloader
        .download(&artifact, &network, |_| {})
        .await
        .expect("no-TUN comparison download must complete");
    verify_artifact(&path, &artifact).expect("final artifact must verify");
    assert_eq!(
        std::fs::metadata(&path).expect("downloaded file").len(),
        size
    );

    let (content, value) = read_single_diagnostics_line(diagnostics.path());
    eprintln!(
        "no-tun combination elapsed={:?} diagnostics={content}",
        started.elapsed()
    );
    assert_eq!(value["policy"], COMBINATION_POLICY);
    assert!(
        matches!(value["status"].as_str(), Some("completed" | "switched")),
        "unexpected status: {content}"
    );
    assert!(
        value["elapsed_ms"]
            .as_u64()
            .is_some_and(|elapsed| elapsed >= 15_000),
        "the combination attempt must reach the first judgement window: {content}"
    );
    assert_redacted(
        &content,
        &[
            official.as_str(),
            mirror.as_str(),
            local.as_str(),
            cache.path().to_string_lossy().as_ref(),
            diagnostics.path().to_string_lossy().as_ref(),
            "://",
        ],
    );
}
