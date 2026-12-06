//! Transport observations affect mirror scheduling, never release identity or trust.

use super::diagnostics::DownloadDiagnostics;
use crate::services::{
    ServiceError,
    http::{url_uses_accelerator, wait_for_cancellation},
};
use futures_util::{StreamExt, stream};
use reqwest::{
    Client, Url,
    header::{ACCEPT_ENCODING, CONTENT_LENGTH, CONTENT_RANGE, RANGE},
};
use std::{
    collections::{HashMap, HashSet},
    sync::{Mutex, OnceLock, atomic::AtomicBool},
    time::{Duration, Instant},
};

const PROBE_BUDGET: Duration = Duration::from_secs(3);
const HISTORY_TTL: Duration = Duration::from_secs(10 * 60);
type History = HashMap<String, (Instant, bool)>;
static HISTORY: OnceLock<Mutex<History>> = OnceLock::new();

pub(super) fn record(url: &Url, success: bool) {
    if let Ok(mut history) = HISTORY.get_or_init(Mutex::default).lock() {
        history.retain(|_, (at, _)| at.elapsed() < HISTORY_TTL);
        if history.len() >= 64 {
            history.clear();
        }
        history.insert(
            url.origin().ascii_serialization(),
            (Instant::now(), success),
        );
    }
}

pub(super) async fn order_candidates(
    client: &Client,
    candidates: Vec<Url>,
    direct_hosts: &HashSet<String>,
    expected_size: Option<u64>,
    cancellation: &AtomicBool,
    diagnostics: Option<&DownloadDiagnostics>,
) -> Result<Vec<Url>, ServiceError> {
    let mut accelerated: Vec<_> = candidates
        .iter()
        .enumerate()
        .filter(|(_, url)| url_uses_accelerator(url, direct_hosts))
        .map(|(index, url)| (index, url.clone()))
        .collect();
    if accelerated.is_empty() {
        return Ok(candidates);
    }
    if let Ok(history) = HISTORY.get_or_init(Mutex::default).lock() {
        accelerated.sort_by_key(|(_, url)| {
            match history.get(&url.origin().ascii_serialization()) {
                Some((at, true)) if at.elapsed() < HISTORY_TTL => 0,
                Some((at, false)) if at.elapsed() < HISTORY_TTL => 2,
                _ => 1,
            }
        });
    }
    rank_by_probe(
        client,
        &mut accelerated,
        expected_size,
        cancellation,
        diagnostics,
    )
    .await?;
    let mut ordered: Vec<_> = accelerated.into_iter().map(|(_, url)| url).collect();
    ordered.extend(
        candidates
            .into_iter()
            .filter(|url| !url_uses_accelerator(url, direct_hosts)),
    );
    Ok(ordered)
}

/// Orders official aliases of the same artifact by first verified probe. Unlike mirror
/// ordering there is no acceleration history and no unprobed tail: every candidate is
/// probed, so a provider that lists two official CDNs still starts from the responsive one.
pub(super) async fn order_official_candidates(
    client: &Client,
    candidates: Vec<Url>,
    expected_size: Option<u64>,
    cancellation: &AtomicBool,
    diagnostics: Option<&DownloadDiagnostics>,
) -> Result<Vec<Url>, ServiceError> {
    if candidates.len() < 2 {
        return Ok(candidates);
    }
    let mut ranked: Vec<_> = candidates.into_iter().enumerate().collect();
    rank_by_probe(
        client,
        &mut ranked,
        expected_size,
        cancellation,
        diagnostics,
    )
    .await?;
    Ok(ranked.into_iter().map(|(_, url)| url).collect())
}

async fn rank_by_probe(
    client: &Client,
    candidates: &mut [(usize, Url)],
    expected_size: Option<u64>,
    cancellation: &AtomicBool,
    diagnostics: Option<&DownloadDiagnostics>,
) -> Result<(), ServiceError> {
    let mut failed = HashSet::new();
    let mut winner = None;
    {
        let mut probes = stream::iter(candidates.iter().map(|(index, url)| async move {
            let result = probe(client, url, expected_size, diagnostics).await;
            (*index, result)
        }))
        .buffer_unordered(3);
        let deadline = tokio::time::sleep(PROBE_BUDGET);
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                biased;
                _ = wait_for_cancellation(cancellation) => return Err(ServiceError::Cancelled),
                _ = &mut deadline => break,
                next = probes.next() => match next {
                    Some((index, Ok(true))) => {winner = Some(index); break;}
                    Some((index, Ok(false) | Err(_))) => {failed.insert(index);}
                    None => break,
                }
            }
        }
    }
    // Cancel losing probes immediately: one dead mirror must not delay an already usable mirror.
    candidates.sort_by_key(|(index, _)| (Some(*index) != winner, failed.contains(index)));
    Ok(())
}

async fn probe(
    client: &Client,
    url: &Url,
    expected_size: Option<u64>,
    diagnostics: Option<&DownloadDiagnostics>,
) -> Result<bool, reqwest::Error> {
    if let Some(diagnostics) = diagnostics {
        diagnostics.request();
    }
    let mut response = client
        .get(url.clone())
        .header(RANGE, "bytes=0-0")
        .header(ACCEPT_ENCODING, "identity")
        .send()
        .await?;
    if !super::has_identity_content_encoding(&response) {
        return Ok(false);
    }
    let partial = match response.status().as_u16() {
        206 => {
            if !valid_probe_range(&response, expected_size) {
                return Ok(false);
            }
            true
        }
        200 => {
            if response.headers().contains_key(CONTENT_RANGE)
                || expected_size.is_some_and(|expected| {
                    response
                        .headers()
                        .get(CONTENT_LENGTH)
                        .and_then(|value| value.to_str().ok())
                        .and_then(|value| value.parse::<u64>().ok())
                        .is_some_and(|length| length != expected)
                })
            {
                return Ok(false);
            }
            false
        }
        _ => return Ok(false),
    };
    Ok(response.chunk().await?.is_some_and(|bytes| {
        if partial {
            bytes.len() == 1
        } else {
            !bytes.is_empty()
        }
    }))
}

fn valid_probe_range(response: &reqwest::Response, expected_size: Option<u64>) -> bool {
    let mut values = response.headers().get_all(CONTENT_RANGE).iter();
    let Some(value) = values.next() else {
        return false;
    };
    if values.next().is_some() {
        return false;
    }
    let Some((start, end, total)) = value.to_str().ok().and_then(super::parse_content_range) else {
        return false;
    };
    start == 0
        && end == 0
        && expected_size.is_none_or(|expected| expected == total)
        && response.content_length().is_none_or(|length| length == 1)
}

#[derive(Debug)]
pub(super) struct Sample {
    pub candidate_index: usize,
    pub bytes: u64,
    pub elapsed: Duration,
    pub response_origin: String,
}
#[derive(Debug)]
pub(super) enum SampleOutcome {
    Measured(Sample),
    Unmeasured {
        candidate_index: usize,
        response_origin: Option<String>,
        retry_after: Option<Duration>,
    },
}
type SampleFuture<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = SampleOutcome> + Send + 'a>>;
pub(super) struct SamplingRound<'a> {
    total: u64,
    maximum: usize,
    deadline: tokio::time::Instant,
    diagnostics: Option<&'a DownloadDiagnostics>,
    pending: Vec<(
        String,
        std::sync::Arc<super::segments::RequestObservation>,
        SampleFuture<'a>,
    )>,
}
impl<'a> SamplingRound<'a> {
    pub fn new(
        total: u64,
        max_parallel: usize,
        budget: Duration,
        diagnostics: Option<&'a DownloadDiagnostics>,
    ) -> Self {
        let deadline = tokio::time::Instant::now() + budget;
        Self {
            total,
            maximum: max_parallel.min(3),
            deadline,
            diagnostics,
            pending: Vec::new(),
        }
    }
    pub fn admit(
        &mut self,
        client: &'a Client,
        index: usize,
        url: Url,
        cancellation: &'a AtomicBool,
    ) {
        if self.pending.len() >= self.maximum || tokio::time::Instant::now() >= self.deadline {
            return;
        }
        if let Some(diagnostics) = self.diagnostics {
            diagnostics.request();
        }
        let total = self.total;
        let origin = url.origin().ascii_serialization();
        let observation = std::sync::Arc::new(super::segments::RequestObservation::default());
        self.pending.push((
            origin,
            observation.clone(),
            Box::pin(async move {
                use super::segments::{ByteRange, SegmentError, fetch_segment};
                let started = Instant::now();
                let result = match ByteRange::new(0, 65536, total) {
                    Ok(range) if range.len() == 65536 => {
                        fetch_segment(client, &url, range, cancellation, &observation, true)
                            .await
                            .map(|segment| Sample {
                                candidate_index: index,
                                bytes: segment.bytes.len() as u64,
                                elapsed: started.elapsed(),
                                response_origin: segment.response_origin,
                            })
                    }
                    _ => Err(SegmentError::Failed(ServiceError::InvalidRange)),
                };
                match result {
                    Ok(sample) => SampleOutcome::Measured(sample),
                    Err(SegmentError::RetryAfter {
                        delay,
                        response_origin,
                        ..
                    }) => SampleOutcome::Unmeasured {
                        candidate_index: index,
                        response_origin: Some(response_origin),
                        retry_after: Some(delay),
                    },
                    Err(_) => SampleOutcome::Unmeasured {
                        candidate_index: index,
                        response_origin: observation
                            .response_origin
                            .lock()
                            .ok()
                            .and_then(|origin| origin.clone()),
                        retry_after: None,
                    },
                }
            }),
        ));
    }
    pub async fn next(&mut self) -> Option<SampleOutcome> {
        if self.pending.is_empty() {
            return None;
        }
        let deadline = self.deadline;
        let result = tokio::select! {
            biased;
            _ = tokio::time::sleep_until(deadline) => None,
            next = std::future::poll_fn(|cx| {
                for (index, (_, _, future)) in self.pending.iter_mut().enumerate() {
                    if let std::task::Poll::Ready(outcome) = future.as_mut().poll(cx) {
                        return std::task::Poll::Ready((index,outcome));
                    }
                }
                std::task::Poll::Pending
            }) => Some(next),
        };
        match result {
            Some((index, outcome)) => {
                drop(self.pending.swap_remove(index));
                Some(outcome)
            }
            None => {
                self.stop();
                None
            }
        }
    }
    pub fn available(&self) -> usize {
        self.maximum.saturating_sub(self.pending.len())
    }
    pub fn stop_origin(&mut self, origin: &str) {
        self.pending.retain(|(requested, observation, _)| {
            requested != origin
                && observation
                    .response_origin
                    .lock()
                    .is_ok_and(|observed| observed.as_deref() != Some(origin))
        });
    }
    pub fn stop(&mut self) {
        self.pending.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::settings::NetworkSettings;
    use std::{io::Write, sync::Arc, thread};

    #[tokio::test]
    async fn stopping_origin_drops_pending_redirect_aliases() {
        use super::super::test_server::{TestServer, read_request, write_all};
        let final_server = TestServer::start(|mut socket| {
            let request = String::from_utf8(read_request(&mut socket).unwrap()).unwrap();
            write_all(&mut socket,b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-65535/33554432\r\nContent-Length: 65536\r\nConnection: close\r\n\r\n").unwrap();
            if request.starts_with("GET /slow ") {
                let _ = write_all(&mut socket,b"x");
                thread::sleep(Duration::from_millis(500));
            } else {
                thread::sleep(Duration::from_millis(100));
                let _ = write_all(&mut socket,&vec![7;65536]);
            }
        }).unwrap();
        let address = final_server.address();
        let redirect = TestServer::start(move |mut socket| {
            let request = String::from_utf8(read_request(&mut socket).unwrap()).unwrap();
            let path = if request.starts_with("GET /slow ") {"slow"} else {"fast"};
            write_all(&mut socket,format!("HTTP/1.1 302 Found\r\nLocation: http://{address}/{path}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes()).unwrap();
        }).unwrap();
        let client = Client::builder().no_proxy().build().unwrap();
        let cancel = AtomicBool::new(false);
        let mut round = SamplingRound::new(33554432, 2, Duration::from_secs(3), None);
        for (index, path) in ["slow", "fast"].into_iter().enumerate() {
            round.admit(
                &client,
                index,
                Url::parse(&format!("http://{}/{path}", redirect.address())).unwrap(),
                &cancel,
            );
        }
        let Some(SampleOutcome::Measured(sample)) = round.next().await else {
            panic!("complete fast sample required");
        };
        round.stop_origin(&sample.response_origin);
        assert!(
            tokio::time::timeout(Duration::from_millis(100), round.next())
                .await
                .expect("known redirected peer must be dropped, not left running")
                .is_none()
        );
    }

    #[tokio::test]
    async fn sampling_cancel_leaves_no_requests_or_partial_changes() {
        use super::super::test_server::{TestServer, read_request, write_all};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let active = Arc::new(AtomicUsize::new(0));
        let observed = active.clone();
        let cancellation = Arc::new(AtomicBool::new(false));
        let signal = cancellation.clone();
        let server = TestServer::start(move |mut socket| {
            read_request(&mut socket).unwrap();
            observed.fetch_add(1,Ordering::SeqCst);
            let _ = write_all(&mut socket,b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-65535/33554432\r\nContent-Length: 65536\r\nConnection: close\r\n\r\nx");
            if observed.load(Ordering::SeqCst)==3 {signal.store(true,Ordering::SeqCst);}
            let deadline = Instant::now()+Duration::from_secs(2);
            while Instant::now()<deadline {
                if write_all(&mut socket,b"x").is_err() {break;}
                thread::sleep(Duration::from_millis(10));
            }
            observed.fetch_sub(1,Ordering::SeqCst);
        }).unwrap();
        let client = Client::builder().no_proxy().build().unwrap();
        let directory = tempfile::tempdir().unwrap();
        let downloader =
            super::super::Downloader::new(client, directory.path().into(), cancellation);
        let hosts = std::collections::HashSet::from(["127.0.0.1".into()]);
        let urls = (0..4)
            .map(|index| Url::parse(&format!("http://{}/{index}", server.address())).unwrap())
            .collect();
        let artifact = crate::domain::release::Artifact {
            file_name: "cancel.zip".into(),
            format: crate::domain::release::ArchiveFormat::Zip,
            size: Some(33554432),
            integrity: Some(crate::domain::release::Integrity::Sha256("00".repeat(32))),
            urls: vec![],
            signature_url: None,
        };
        let mut part = super::super::PartialDownload::open(directory.path(), &artifact).unwrap();
        part.file.write_all(b"retained").unwrap();
        assert!(matches!(
            downloader
                .download_measured(&artifact, &mut part, urls, &hosts, &mut |_| {}, None)
                .await,
            Err(crate::services::ServiceError::Cancelled)
        ));
        assert_eq!(part.len().unwrap(), 8);
        let deadline = Instant::now() + Duration::from_secs(3);
        while active.load(Ordering::SeqCst) > 0 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(active.load(Ordering::SeqCst), 0);
        assert_eq!(server.maximum(), 3);
    }

    #[tokio::test]
    async fn samples_complete_body_not_just_headers() {
        let server = super::super::test_server::TestServer::start(|mut socket| {
            let request = super::super::test_server::read_request(&mut socket).unwrap();
            assert!(String::from_utf8_lossy(&request).to_ascii_lowercase().contains("range: bytes=0-65535"));
            super::super::test_server::write_all(&mut socket, b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-65535/33554432\r\nContent-Length: 65536\r\nConnection: close\r\n\r\n").unwrap();
            super::super::test_server::write_all(&mut socket, &vec![7;65536]).unwrap();
        }).unwrap();
        let client = Client::builder().no_proxy().build().unwrap();
        let cancel = AtomicBool::new(false);
        let mut round = SamplingRound::new(33554432, 3, Duration::from_secs(3), None);
        round.admit(
            &client,
            4,
            Url::parse(&format!("http://{}/sample", server.address())).unwrap(),
            &cancel,
        );
        let Some(SampleOutcome::Measured(sample)) = round.next().await else {
            panic!("complete legal sample must be measured")
        };
        assert_eq!(sample.bytes, 65536);
        assert_eq!(sample.candidate_index, 4);
        assert!(sample.elapsed > Duration::ZERO);
    }

    #[tokio::test]
    async fn samples_reject_wrong_ranges_lengths_encoding_and_200() {
        for (headers, length, measured) in [
            ("Content-Range: bytes 1-65536/33554432\r\n", 65536, false),
            ("Content-Range: bytes 0-65534/33554432\r\n", 65536, false),
            ("Content-Range: bytes 0-65535/33554433\r\n", 65536, false),
            (
                "Content-Range: bytes 0-65535/33554432\r\nContent-Range: bytes 0-65535/33554432\r\n",
                65536,
                false,
            ),
            ("", 65536, false),
            (
                "Content-Range: bytes 0-65535/33554432\r\nContent-Encoding: gzip\r\n",
                65536,
                false,
            ),
            (
                "Content-Range: bytes 0-65535/33554432\r\nContent-Length: 1\r\n",
                1,
                false,
            ),
            ("Content-Range: bytes 0-65535/33554432\r\n", 65535, false),
            ("Content-Range: bytes 0-65535/33554432\r\n", 65537, false),
            ("Content-Range: bytes 0-65535/33554432\r\n", 65536, true),
            ("200", 65536, false),
        ] {
            let server = super::super::test_server::TestServer::start(move |mut socket| {
                let _ = super::super::test_server::read_request(&mut socket);
                let header = if headers == "200" {
                    "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n".into()
                } else {
                    format!("HTTP/1.1 206 Partial Content\r\n{headers}Connection: close\r\n\r\n")
                };
                let _ = super::super::test_server::write_all(&mut socket, header.as_bytes());
                let _ = super::super::test_server::write_all(&mut socket, &vec![7; length]);
            })
            .unwrap();
            let client = Client::builder().no_proxy().build().unwrap();
            let cancel = AtomicBool::new(false);
            let mut round = SamplingRound::new(33554432, 1, Duration::from_secs(3), None);
            round.admit(
                &client,
                0,
                Url::parse(&format!("http://{}/a", server.address())).unwrap(),
                &cancel,
            );
            assert_eq!(
                matches!(round.next().await, Some(SampleOutcome::Measured(_))),
                measured,
                "{headers}, length {length}"
            );
        }
    }

    #[tokio::test]
    async fn sampling_budget_and_concurrency_are_global() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let requests = Arc::new(AtomicUsize::new(0));
        let seen = requests.clone();
        let server = super::super::test_server::TestServer::start(move |mut socket| {
            if super::super::test_server::read_request(&mut socket).is_ok() {
                seen.fetch_add(1, Ordering::SeqCst);
                thread::sleep(Duration::from_millis(200));
            }
        })
        .unwrap();
        let client = Client::builder().no_proxy().build().unwrap();
        let cancel = AtomicBool::new(false);
        let started = Instant::now();
        let mut round = SamplingRound::new(33554432, 3, Duration::from_millis(80), None);
        for index in 0..4 {
            round.admit(
                &client,
                index,
                Url::parse(&format!("http://{}/{index}", server.address())).unwrap(),
                &cancel,
            );
        }
        assert!(round.next().await.is_none());
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(requests.load(Ordering::SeqCst), 3);
        assert!(server.maximum() <= 3);
    }

    #[tokio::test]
    async fn usable_mirror_does_not_wait_for_a_stalled_probe_and_keeps_official_last() {
        let (slow, slow_address) = super::super::test_server::TestListener::bind().unwrap();
        let (fast, fast_address) = super::super::test_server::TestListener::bind().unwrap();
        let slow_url = Url::parse(&format!("http://{slow_address}/slow")).unwrap();
        let fast_url = Url::parse(&format!("http://{fast_address}/fast")).unwrap();
        let (release, released) = std::sync::mpsc::channel();
        let server = thread::spawn(move || {
            let mut socket = fast.accept().unwrap();
            let _ = super::super::test_server::read_request(&mut socket);
            super::super::test_server::write_all(&mut socket, b"HTTP/1.1 206 Partial Content\r\nContent-Length: 1\r\nContent-Range: bytes 0-0/9\r\nConnection: close\r\n\r\nx").unwrap();
            let _ = released.recv_timeout(Duration::from_secs(3));
            drop(slow);
        });
        let official = Url::parse("https://github.com/owner/repo/releases/file").unwrap();
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            order_candidates(
                &Client::new(),
                vec![slow_url.clone(), fast_url.clone(), official.clone()],
                &HashSet::from(["127.0.0.1".into()]),
                Some(9),
                &AtomicBool::new(false),
                None,
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(result, vec![fast_url, slow_url, official]);
        release.send(()).unwrap();
        server.join().unwrap();
    }

    #[tokio::test]
    async fn probe_cancellation_interrupts_stalled_body() {
        let (listener, address) = super::super::test_server::TestListener::bind().unwrap();
        let url = Url::parse(&format!("http://{address}/slow")).unwrap();
        let cancellation = Arc::new(AtomicBool::new(false));
        let signal = cancellation.clone();
        let (release, released) = std::sync::mpsc::channel();
        let server = thread::spawn(move || {
            let mut socket = listener.accept().unwrap();
            let _ = super::super::test_server::read_request(&mut socket);
            super::super::test_server::write_all(
                &mut socket,
                b"HTTP/1.1 200 OK\r\nContent-Length: 20\r\n\r\n",
            )
            .unwrap();
            signal.store(true, std::sync::atomic::Ordering::Relaxed);
            let _ = released.recv_timeout(Duration::from_secs(3));
        });
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            order_candidates(
                &Client::new(),
                vec![url],
                &HashSet::from(["127.0.0.1".into()]),
                None,
                &cancellation,
                None,
            ),
        )
        .await
        .unwrap();
        assert!(matches!(result, Err(ServiceError::Cancelled)));
        release.send(()).unwrap();
        server.join().unwrap();
    }

    #[tokio::test]
    async fn invalid_probe_responses_never_become_the_winner() {
        fn serve(response: &'static [u8]) -> (Url, thread::JoinHandle<()>) {
            let (listener, address) = super::super::test_server::TestListener::bind().unwrap();
            let url = Url::parse(&format!("http://{address}/probe")).unwrap();
            let server = thread::spawn(move || {
                let mut socket = listener.accept().unwrap();
                let _ = super::super::test_server::read_request(&mut socket).unwrap();
                super::super::test_server::write_all(&mut socket, response).unwrap();
            });
            (url, server)
        }

        let (wrong_range, wrong_range_server) = serve(
            b"HTTP/1.1 206 Partial Content\r\nContent-Length: 1\r\nContent-Range: bytes 1-1/3\r\nConnection: close\r\n\r\nx",
        );
        let (encoded, encoded_server) = serve(
            b"HTTP/1.1 206 Partial Content\r\nContent-Length: 1\r\nContent-Range: bytes 0-0/3\r\nContent-Encoding: gzip\r\nConnection: close\r\n\r\nx",
        );
        let (wrong_length, wrong_length_server) = serve(
            b"HTTP/1.1 200 OK\r\nContent-Length: 17\r\nConnection: close\r\n\r\n<html></html>",
        );
        let (overlong_range, overlong_range_server) = serve(
            b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-0/3\r\nConnection: close\r\n\r\nxx",
        );
        let (valid_listener, valid_address) =
            super::super::test_server::TestListener::bind().unwrap();
        let valid = Url::parse(&format!("http://{valid_address}/valid")).unwrap();
        let valid_server = thread::spawn(move || {
            let mut socket = valid_listener.accept().unwrap();
            let _ = super::super::test_server::read_request(&mut socket).unwrap();
            thread::sleep(Duration::from_millis(100));
            super::super::test_server::write_all(
                &mut socket,
                b"HTTP/1.1 206 Partial Content\r\nContent-Length: 1\r\nContent-Range: bytes 0-0/3\r\nConnection: close\r\n\r\nx",
            )
            .unwrap();
        });
        let closed = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            drop(listener);
            Url::parse(&format!("http://{address}/closed")).unwrap()
        };
        let official = Url::parse("https://github.com/owner/repo/releases/file").unwrap();
        let client =
            crate::services::http::HttpClient::download_client(&NetworkSettings::default())
                .unwrap();
        let result = order_candidates(
            &client,
            vec![
                wrong_range.clone(),
                encoded.clone(),
                wrong_length.clone(),
                overlong_range.clone(),
                valid.clone(),
                closed.clone(),
                official.clone(),
            ],
            &HashSet::from(["127.0.0.1".into()]),
            Some(3),
            &AtomicBool::new(false),
            None,
        )
        .await
        .unwrap();
        assert_eq!(result.first(), Some(&valid));
        assert_eq!(result.last(), Some(&official));
        assert!(result.contains(&closed));
        wrong_range_server.join().unwrap();
        encoded_server.join().unwrap();
        wrong_length_server.join().unwrap();
        overlong_range_server.join().unwrap();
        valid_server.join().unwrap();
    }

    #[tokio::test]
    async fn probes_three_mirrors_at_a_time() {
        let active = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let maximum = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut urls = Vec::new();
        let mut servers = Vec::new();
        for _ in 0..5 {
            let (listener, address) = super::super::test_server::TestListener::bind().unwrap();
            urls.push(Url::parse(&format!("http://{address}/probe")).unwrap());
            let active = Arc::clone(&active);
            let maximum = Arc::clone(&maximum);
            servers.push(thread::spawn(move || {
                let Ok(mut socket) = listener.accept_for(Duration::from_secs(2)) else {
                    return;
                };
                let _ = super::super::test_server::read_request(&mut socket).unwrap();
                let now = active.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                maximum.fetch_max(now, std::sync::atomic::Ordering::SeqCst);
                let deadline = Instant::now() + Duration::from_secs(1);
                while active.load(std::sync::atomic::Ordering::SeqCst) < 3
                    && Instant::now() < deadline
                {
                    thread::sleep(Duration::from_millis(5));
                }
                let _ = super::super::test_server::write_all(
                    &mut socket,
                    b"HTTP/1.1 206 Partial Content\r\nContent-Length: 1\r\nContent-Range: bytes 0-0/1\r\nConnection: close\r\n\r\nx",
                );
                active.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            }));
        }
        let official = Url::parse("https://github.com/owner/repo/releases/file").unwrap();
        let client =
            crate::services::http::HttpClient::download_client(&NetworkSettings::default())
                .unwrap();
        order_candidates(
            &client,
            urls.into_iter().chain([official]).collect(),
            &HashSet::from(["127.0.0.1".into()]),
            Some(1),
            &AtomicBool::new(false),
            None,
        )
        .await
        .unwrap();
        assert_eq!(maximum.load(std::sync::atomic::Ordering::SeqCst), 3);
        for server in servers {
            server.join().unwrap();
        }
    }

    #[tokio::test]
    async fn official_aliases_are_ranked_by_probe_without_accelerator_hosts() {
        let (fast_listener, fast_address) =
            super::super::test_server::TestListener::bind().unwrap();
        let (slow_listener, slow_address) =
            super::super::test_server::TestListener::bind().unwrap();
        let fast = Url::parse(&format!("http://{fast_address}/fast")).unwrap();
        let slow = Url::parse(&format!("http://{slow_address}/slow")).unwrap();
        let fast_server = thread::spawn(move || {
            let mut socket = fast_listener.accept().unwrap();
            let _ = super::super::test_server::read_request(&mut socket);
            super::super::test_server::write_all(&mut socket, b"HTTP/1.1 206 Partial Content\r\nContent-Length: 1\r\nContent-Range: bytes 0-0/9\r\nConnection: close\r\n\r\nx").unwrap();
        });
        let slow_server = thread::spawn(move || {
            let mut socket = slow_listener.accept().unwrap();
            let _ = super::super::test_server::read_request(&mut socket);
            thread::sleep(Duration::from_millis(150));
            super::super::test_server::write_all(&mut socket, b"HTTP/1.1 206 Partial Content\r\nContent-Length: 1\r\nContent-Range: bytes 0-0/9\r\nConnection: close\r\n\r\nx").unwrap();
        });
        let client = Client::new();
        let order = tokio::time::timeout(
            Duration::from_secs(1),
            order_official_candidates(
                &client,
                vec![slow.clone(), fast.clone()],
                Some(9),
                &AtomicBool::new(false),
                None,
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(order, vec![fast, slow]);
        slow_server.join().unwrap();
        fast_server.join().unwrap();
    }

    #[tokio::test]
    async fn probe_has_one_three_second_total_budget() {
        let (listener, address) = super::super::test_server::TestListener::bind().unwrap();
        let url = Url::parse(&format!("http://{address}/probe")).unwrap();
        let (release, released) = std::sync::mpsc::channel();
        let server = thread::spawn(move || {
            let mut socket = listener.accept().unwrap();
            let _ = super::super::test_server::read_request(&mut socket).unwrap();
            super::super::test_server::write_all(
                &mut socket,
                b"HTTP/1.1 206 Partial Content\r\nContent-Length: 1\r\nContent-Range: bytes 0-0/1\r\n\r\n",
            )
            .unwrap();
            let _ = released.recv_timeout(Duration::from_secs(5));
            drop(socket);
        });
        let client =
            crate::services::http::HttpClient::download_client(&NetworkSettings::default())
                .unwrap();
        let started = Instant::now();
        let result = tokio::time::timeout(
            Duration::from_secs(4),
            order_candidates(
                &client,
                vec![url],
                &HashSet::from(["127.0.0.1".into()]),
                Some(1),
                &AtomicBool::new(false),
                None,
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(started.elapsed() >= Duration::from_millis(2_900));
        assert_eq!(result.len(), 1);
        release.send(()).unwrap();
        server.join().unwrap();
    }
}
