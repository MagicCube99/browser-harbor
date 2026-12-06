//! Bounded network-only range workers. No worker owns a file or publishes progress.
use crate::services::ServiceError;
use reqwest::{Client, Response, Url};
use std::{
    sync::atomic::{AtomicBool, AtomicU64},
    time::Duration,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ByteRange {
    pub start: u64,
    pub end: u64,
    pub total: u64,
}
impl ByteRange {
    pub fn new(start: u64, len: u64, total: u64) -> Result<Self, ServiceError> {
        let end = start
            .checked_add(len)
            .and_then(|end| end.checked_sub(1))
            .ok_or(ServiceError::InvalidRange)?;
        if len == 0 || start >= total {
            return Err(ServiceError::InvalidRange);
        }
        Ok(Self {
            start,
            end: end.min(total - 1),
            total,
        })
    }
    pub fn len(self) -> u64 {
        self.end - self.start + 1
    }
}
#[derive(Default)]
pub(super) struct RequestObservation {
    pub body_bytes: AtomicU64,
    pub excluded_nanos: AtomicU64,
    pub response_origin: std::sync::Mutex<Option<String>>,
    body: std::sync::Mutex<Option<(std::time::Instant, Option<std::time::Instant>)>>,
}
impl RequestObservation {
    pub fn body_interval(
        &self,
        now: std::time::Instant,
    ) -> Option<(std::time::Instant, std::time::Instant)> {
        self.body
            .lock()
            .ok()
            .and_then(|body| body.map(|(start, end)| (start, end.unwrap_or(now))))
    }
}
struct BodyWait<'a>(&'a RequestObservation);
impl Drop for BodyWait<'_> {
    fn drop(&mut self) {
        if let Ok(mut body) = self.0.body.lock()
            && let Some((_, end)) = body.as_mut()
        {
            *end = Some(std::time::Instant::now());
        }
    }
}
pub(super) fn body_wait_time(
    observations: &[RequestObservation],
    from: std::time::Instant,
    to: std::time::Instant,
) -> Duration {
    let mut intervals: Vec<_> = observations
        .iter()
        .filter_map(|observation| observation.body_interval(to))
        .map(|(start, end)| (start.max(from), end.min(to)))
        .filter(|(start, end)| start < end)
        .collect();
    intervals.sort_unstable();
    let mut total = Duration::ZERO;
    let mut boundary = from;
    for (start, end) in intervals {
        total += end.saturating_duration_since(start.max(boundary));
        boundary = boundary.max(end);
    }
    total
}

pub(super) struct Segment {
    pub range: ByteRange,
    pub bytes: Vec<u8>,
    pub response_origin: String,
}

#[derive(Debug)]
pub(super) enum SegmentError {
    /// An already known origin cooled while this request was in flight; not a failure.
    Cooling,
    RangeIgnored,
    Unsatisfiable {
        total: Option<u64>,
    },
    RetryAfter {
        status: u16,
        delay: Duration,
        response_origin: String,
    },
    Failed(ServiceError),
}
pub(super) fn validate_response(response: &Response, range: ByteRange) -> Result<(), ServiceError> {
    use reqwest::header::{CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE};
    let headers = response.headers();
    let mut ranges = headers.get_all(CONTENT_RANGE).iter();
    let parsed = ranges
        .next()
        .and_then(|value| value.to_str().ok())
        .and_then(super::parse_content_range);
    if response.status().as_u16() != 206
        || parsed != Some((range.start, range.end, range.total))
        || ranges.next().is_some()
        || !super::has_identity_content_encoding(response)
    {
        return Err(ServiceError::InvalidRange);
    }
    let mut lengths = headers.get_all(CONTENT_LENGTH).iter();
    if let Some(length) = lengths.next()
        && (length
            .to_str()
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            != Some(range.len())
            || lengths.next().is_some())
    {
        return Err(ServiceError::InvalidRange);
    }
    if headers.get_all(CONTENT_TYPE).iter().any(|value| {
        value.to_str().map_or(true, |value| {
            value.to_ascii_lowercase().starts_with("multipart/")
        })
    }) {
        return Err(ServiceError::InvalidRange);
    }
    Ok(())
}
pub(super) async fn fetch_segment(
    client: &Client,
    url: &Url,
    range: ByteRange,
    cancellation: &AtomicBool,
    observation: &RequestObservation,
    mirror: bool,
) -> Result<Segment, SegmentError> {
    use crate::services::http::{transport_error, wait_for_cancellation};
    use reqwest::header::{ACCEPT_ENCODING, CONTENT_RANGE, RANGE};
    use std::sync::atomic::Ordering;
    let failed = SegmentError::Failed;
    // Each response owns its deadlines; polling peers never reconstructs these timers.
    let header_deadline = tokio::time::sleep(Duration::from_secs(6));
    tokio::pin!(header_deadline);
    let request = client
        .get(url.clone())
        .header(ACCEPT_ENCODING, "identity")
        .header(RANGE, format!("bytes={}-{}", range.start, range.end));
    let mut response = tokio::select! {
        biased;
        _ = wait_for_cancellation(cancellation) => return Err(failed(ServiceError::Cancelled)),
        _ = &mut header_deadline, if mirror => return Err(failed(ServiceError::Transport { host: url.host_str().unwrap_or("unknown").into(), reason: "mirror response timed out".into() })),
        response = request.send() => response.map_err(|error| failed(transport_error(url,error)))?,
    };
    if cancellation.load(Ordering::Relaxed) {
        return Err(failed(ServiceError::Cancelled));
    }
    let origin = response.url().origin().ascii_serialization();
    if let Ok(mut observed) = observation.response_origin.lock() {
        *observed = Some(origin.clone());
    }
    match response.status().as_u16() {
        200 => return Err(SegmentError::RangeIgnored),
        416 => {
            let mut values = response.headers().get_all(CONTENT_RANGE).iter();
            let total = values
                .next()
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.strip_prefix("bytes */"))
                .and_then(|value| value.parse().ok());
            return Err(SegmentError::Unsatisfiable {
                total: if values.next().is_none() { total } else { None },
            });
        }
        429 | 503 if super::retry_after(&response).is_some() => {
            return Err(SegmentError::RetryAfter {
                status: response.status().as_u16(),
                delay: super::retry_after(&response).unwrap_or_default(),
                response_origin: origin,
            });
        }
        206 => {}
        status => {
            return Err(failed(ServiceError::Status {
                status,
                host: response.url().host_str().unwrap_or("unknown").into(),
            }));
        }
    }
    validate_response(&response, range).map_err(failed)?;
    let capacity =
        usize::try_from(range.len()).map_err(|_| failed(ServiceError::ResponseTooLarge))?;
    if capacity > 1024 * 1024 {
        return Err(failed(ServiceError::ResponseTooLarge));
    }
    let mut bytes = Vec::with_capacity(capacity);
    if let Ok(mut body) = observation.body.lock() {
        *body = Some((std::time::Instant::now(), None));
    }
    let _body_wait = BodyWait(observation);
    let mut idle = tokio::time::Instant::now() + Duration::from_secs(8);
    let mut excluded = observation.excluded_nanos.load(Ordering::Relaxed);
    loop {
        let latest = observation.excluded_nanos.load(Ordering::Relaxed);
        idle += Duration::from_nanos(latest.saturating_sub(excluded));
        excluded = latest;
        let chunk = tokio::select! {
            biased;
            _ = wait_for_cancellation(cancellation) => return Err(failed(ServiceError::Cancelled)),
            _ = tokio::time::sleep_until(idle), if mirror => return Err(failed(ServiceError::Transport { host: url.host_str().unwrap_or("unknown").into(), reason: "mirror transfer stalled".into() })),
            chunk = response.chunk() => chunk.map_err(|error| failed(transport_error(url,error)))?,
        };
        let Some(chunk) = chunk else {
            break;
        };
        if chunk.len() > capacity - bytes.len() {
            return Err(failed(ServiceError::InvalidRange));
        }
        if !chunk.is_empty() {
            bytes.extend_from_slice(&chunk);
            observation
                .body_bytes
                .fetch_add(chunk.len() as u64, Ordering::Relaxed);
            idle = tokio::time::Instant::now() + Duration::from_secs(8);
        }
    }
    if bytes.len() != capacity {
        return Err(failed(ServiceError::InvalidRange));
    }
    Ok(Segment {
        range,
        bytes,
        response_origin: origin,
    })
}

#[cfg(test)]
mod tests {
    use super::super::test_server::{TestListener, read_request, write_all};
    use super::*;
    use std::thread;

    #[test]
    fn overlapping_body_waits_count_once_and_completed_idle_counts_zero() {
        let start = std::time::Instant::now();
        let observations = [RequestObservation::default(), RequestObservation::default()];
        *observations[0].body.lock().unwrap() = Some((
            start + Duration::from_secs(2),
            Some(start + Duration::from_secs(6)),
        ));
        *observations[1].body.lock().unwrap() = Some((
            start + Duration::from_secs(4),
            Some(start + Duration::from_secs(8)),
        ));
        assert_eq!(
            body_wait_time(&observations, start, start + Duration::from_secs(10)),
            Duration::from_secs(6)
        );
        assert_eq!(
            body_wait_time(
                &observations,
                start + Duration::from_secs(8),
                start + Duration::from_secs(12)
            ),
            Duration::ZERO
        );
    }

    #[tokio::test]
    async fn body_clock_excludes_header_wait_and_completed_slot_idle() {
        use super::super::test_server::TestServer;
        let server = TestServer::start(|mut socket| {
            read_request(&mut socket).unwrap();
            thread::sleep(Duration::from_millis(200));
            write_all(&mut socket,b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-2/3\r\nContent-Length: 3\r\nConnection: close\r\n\r\nabc").unwrap();
        }).unwrap();
        let client = Client::builder().no_proxy().build().unwrap();
        let observation = RequestObservation::default();
        let cancellation = AtomicBool::new(false);
        let start = std::time::Instant::now();
        let url = Url::parse(&format!("http://{}/range", server.address())).unwrap();
        fetch_segment(
            &client,
            &url,
            ByteRange::new(0, 3, 3).unwrap(),
            &cancellation,
            &observation,
            true,
        )
        .await
        .unwrap();
        let completed = std::time::Instant::now();
        tokio::time::sleep(Duration::from_millis(100)).await;
        let now = std::time::Instant::now();
        let waiting = observation.body_interval(now);
        assert!(
            waiting.is_some(),
            "valid body must have an observed interval"
        );
        let (body_start, body_end) = waiting.unwrap();
        assert!(body_start.duration_since(start) >= Duration::from_millis(180));
        assert!(body_end <= completed);
        assert!(now.duration_since(body_end) >= Duration::from_millis(90));
    }

    #[tokio::test]
    async fn retry_after_preserves_original_http_status() {
        use super::super::test_server::TestServer;
        let server = TestServer::start(|mut socket| {
            read_request(&mut socket).unwrap();
            write_all(&mut socket,b"HTTP/1.1 503 Unavailable\r\nRetry-After: 60\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
        }).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let body = b"abc";
        let artifact = crate::domain::release::Artifact {
            file_name: "status.zip".into(),
            format: crate::domain::release::ArchiveFormat::Zip,
            size: Some(3),
            integrity: Some(crate::domain::release::Integrity::Sha256({
                use sha2::Digest;
                hex::encode(sha2::Sha256::digest(body))
            })),
            urls: vec![format!("http://{}/a", server.address())],
            signature_url: None,
        };
        let downloader = super::super::Downloader::new(
            Client::builder().no_proxy().build().unwrap(),
            directory.path().into(),
            std::sync::Arc::new(AtomicBool::new(false)),
        );
        let mut part = super::super::PartialDownload::open(directory.path(), &artifact).unwrap();
        let result = downloader
            .download_measured(
                &artifact,
                &mut part,
                artifact
                    .urls
                    .iter()
                    .map(|url| Url::parse(url).unwrap())
                    .collect(),
                &std::collections::HashSet::new(),
                &mut |_| {},
                None,
            )
            .await;
        assert!(
            matches!(result, Err(ServiceError::Status { status: 503, .. })),
            "{result:?}"
        );
    }

    // Local transport may buffer small HTTP bodies; a partial 1 MiB range with a
    // 64 KiB first block must still deliver before EOF. No downloader worker is involved.
    #[tokio::test]
    async fn identity_body_is_delivered_before_server_eof() {
        use super::super::test_server::TestServer;
        let server = TestServer::start(|mut socket| {
            let request = String::from_utf8(read_request(&mut socket).unwrap()).unwrap();
            assert!(request.contains("bytes=0-1048575"));
            write_all(&mut socket, b"HTTP/1.1 206 Partial Content\r\nContent-Type: application/octet-stream\r\nContent-Range: bytes 0-1048575/33554432\r\nContent-Length: 1048576\r\nConnection: close\r\n\r\n").unwrap();
            write_all(&mut socket, &[b'x'; 65536]).unwrap();
            use std::io::Read;
            socket.set_read_timeout(Some(Duration::from_secs(4))).unwrap();
            let _ = socket.read(&mut [0]);
        }).unwrap();
        let client = Client::builder().no_proxy().no_gzip().build().unwrap();
        let mut response = client
            .get(format!("http://{}/peer", server.address()))
            .header(reqwest::header::ACCEPT_ENCODING, "identity")
            .header(reqwest::header::RANGE, "bytes=0-1048575")
            .send()
            .await
            .unwrap();
        let chunk = tokio::time::timeout(Duration::from_secs(2), response.chunk()).await;
        assert!(
            matches!(chunk, Ok(Ok(Some(ref bytes))) if !bytes.is_empty()),
            "{chunk:?}"
        );
    }

    #[tokio::test]
    async fn peer_bytes_and_ticks_do_not_extend_response_deadlines() {
        use super::super::test_server::TestServer;
        use std::io::Read;
        use std::sync::atomic::Ordering;
        // One response never sends headers, another sends headers but no body;
        // a third keeps delivering bytes. All are real independently polled workers.
        let sent = std::sync::Arc::new(AtomicU64::new(0));
        let sent_peer = sent.clone();
        let server = TestServer::start(move |mut socket| {
            let request = String::from_utf8(read_request(&mut socket).unwrap()).unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(11)))
                .unwrap();
            if !request.starts_with("GET /headers ") {
                let range = if request.starts_with("GET /peer ") {
                    "Content-Range: bytes 0-1048575/33554432\r\nContent-Length: 1048576"
                } else {
                    "Content-Range: bytes 0-65535/33554432\r\nContent-Length: 65536"
                };
                let _ = write_all(
                    &mut socket,
                    format!("HTTP/1.1 206 Partial Content\r\n{range}\r\nConnection: close\r\n\r\n")
                        .as_bytes(),
                );
            }
            if request.starts_with("GET /peer ") {
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while std::time::Instant::now() < deadline {
                    if write_all(&mut socket, &[b'x'; 65536]).is_err() {
                        break;
                    }
                    sent_peer.fetch_add(65536, Ordering::SeqCst);
                    thread::sleep(Duration::from_secs(1));
                }
            } else {
                let _ = socket.read(&mut [0]);
            }
        })
        .unwrap();
        let client = Client::builder().no_proxy().build().unwrap();
        let cancellation = AtomicBool::new(false);
        let observations = [
            RequestObservation::default(),
            RequestObservation::default(),
            RequestObservation::default(),
        ];
        let urls = ["headers", "idle", "peer"]
            .map(|path| Url::parse(&format!("http://{}/{path}", server.address())).unwrap());
        let started = std::time::Instant::now();
        let header = async {
            let result = fetch_segment(
                &client,
                &urls[0],
                ByteRange::new(0, 65536, 33554432).unwrap(),
                &cancellation,
                &observations[0],
                true,
            )
            .await;
            (result, started.elapsed())
        };
        let idle = async {
            let result = fetch_segment(
                &client,
                &urls[1],
                ByteRange::new(0, 65536, 33554432).unwrap(),
                &cancellation,
                &observations[1],
                true,
            )
            .await;
            (result, started.elapsed())
        };
        let peer = async {
            fetch_segment(
                &client,
                &urls[2],
                ByteRange::new(0, 1048576, 33554432).unwrap(),
                &cancellation,
                &observations[2],
                true,
            )
            .await
        };
        tokio::pin!(header, idle, peer);
        let mut header_result = None;
        let mut idle_result = None;
        while header_result.is_none() || idle_result.is_none() {
            tokio::select! {
                result=&mut header, if header_result.is_none()=>header_result=Some(result),
                result=&mut idle, if idle_result.is_none()=>idle_result=Some(result),
                result=&mut peer=>panic!("peer ended: {:?}, sent: {}, observed: {}, origin: {:?}",result.err(),sent.load(Ordering::SeqCst),observations[2].body_bytes.load(Ordering::SeqCst),observations[2].response_origin.lock().unwrap()),
                _=tokio::time::sleep(Duration::from_millis(50))=>{},
            }
        }
        cancellation.store(true, Ordering::SeqCst);
        let (header, header_time) = header_result.unwrap();
        let (idle, idle_time) = idle_result.unwrap();
        assert!(matches!(
            header,
            Err(SegmentError::Failed(ServiceError::Transport { .. }))
        ));
        assert!(matches!(
            idle,
            Err(SegmentError::Failed(ServiceError::Transport { .. }))
        ));
        assert!(
            (Duration::from_secs(6)..Duration::from_secs(8)).contains(&header_time),
            "{header_time:?}"
        );
        assert!(
            (Duration::from_secs(8)..Duration::from_secs(10)).contains(&idle_time),
            "{idle_time:?}"
        );
        assert!(
            observations[2].body_bytes.load(Ordering::SeqCst) > 20,
            "peer bytes: {}, sent: {}, origin: {:?}, header: {header_time:?}, idle: {idle_time:?}",
            observations[2].body_bytes.load(Ordering::SeqCst),
            sent.load(Ordering::SeqCst),
            observations[2].response_origin.lock().unwrap()
        );
    }

    #[tokio::test]
    async fn response_origin_is_observed_even_when_protocol_is_rejected() {
        use super::super::test_server::TestServer;
        let final_server = TestServer::start(|mut socket| {
            read_request(&mut socket).unwrap();
            write_all(
                &mut socket,
                b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .unwrap();
        })
        .unwrap();
        let location = format!("http://{}/final", final_server.address());
        let redirect = TestServer::start(move |mut socket| {
            read_request(&mut socket).unwrap();
            write_all(&mut socket, format!("HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes()).unwrap();
        }).unwrap();
        let observation = RequestObservation::default();
        let result = fetch_segment(
            &Client::builder().no_proxy().build().unwrap(),
            &Url::parse(&format!("http://{}/redirect", redirect.address())).unwrap(),
            ByteRange::new(0, 3, 9).unwrap(),
            &AtomicBool::new(false),
            &observation,
            true,
        )
        .await;
        assert!(matches!(result, Err(SegmentError::RangeIgnored)));
        assert_eq!(
            observation.response_origin.lock().unwrap().as_deref(),
            Some(format!("http://{}", final_server.address()).as_str())
        );
    }

    #[test]
    fn bounded_range_checks_arithmetic_and_short_tail() {
        assert_eq!(
            ByteRange::new(3, 100, 9).unwrap(),
            ByteRange {
                start: 3,
                end: 8,
                total: 9
            }
        );
        for (start, len, total) in [(0, 0, 9), (9, 1, 9), (0, 1, 0), (u64::MAX - 1, 8, u64::MAX)] {
            assert!(ByteRange::new(start, len, total).is_err());
        }
    }
    #[tokio::test]
    async fn bounded_range_checks_every_header_and_exact_eof() {
        let cases = [
            (
                "206 Partial Content",
                "Content-Range: bytes 3-5/9\r\nContent-Length: 3\r\n",
                b"def".as_slice(),
                true,
            ),
            (
                "206 Partial Content",
                "Content-Range: bytes 3-5/9\r\n",
                b"def",
                true,
            ),
            (
                "206 Partial Content",
                "Content-Range: bytes 2-5/9\r\n",
                b"cdef",
                false,
            ),
            (
                "206 Partial Content",
                "Content-Range: bytes 3-6/9\r\n",
                b"defg",
                false,
            ),
            (
                "206 Partial Content",
                "Content-Range: bytes 3-5/10\r\n",
                b"def",
                false,
            ),
            ("206 Partial Content", "", b"def", false),
            (
                "206 Partial Content",
                "Content-Range: bytes 3-5/9\r\nContent-Range: bytes 3-5/9\r\n",
                b"def",
                false,
            ),
            (
                "206 Partial Content",
                "Content-Range: bytes 3-5/9\r\nContent-Length: 2\r\n",
                b"de",
                false,
            ),
            (
                "206 Partial Content",
                "Content-Range: bytes 3-5/9\r\nContent-Encoding: gzip\r\n",
                b"def",
                false,
            ),
            (
                "206 Partial Content",
                "Content-Range: bytes 3-5/9\r\nContent-Type: multipart/byteranges; boundary=x\r\n",
                b"def",
                false,
            ),
            (
                "206 Partial Content",
                "Content-Range: bytes 3-5/9\r\n",
                b"de",
                false,
            ),
            (
                "206 Partial Content",
                "Content-Range: bytes 3-5/9\r\n",
                b"defg",
                false,
            ),
            ("200 OK", "Content-Length: 9\r\n", b"abcdefghi", false),
            (
                "416 Range Not Satisfiable",
                "Content-Range: bytes */9\r\n",
                b"",
                false,
            ),
        ];
        for (status, headers, bytes, valid) in cases {
            let (listener, address) = TestListener::bind().unwrap();
            let response = [
                format!("HTTP/1.1 {status}\r\n{headers}Connection: close\r\n\r\n").as_bytes(),
                bytes,
            ]
            .concat();
            let server = thread::spawn(move || {
                let mut socket = listener.accept().unwrap();
                let request = read_request(&mut socket).unwrap();
                assert!(
                    String::from_utf8_lossy(&request)
                        .to_ascii_lowercase()
                        .contains("range: bytes=3-5")
                );
                let _ = write_all(&mut socket, &response);
            });
            let url = Url::parse(&format!("http://{address}/range")).unwrap();
            let client = Client::builder().no_proxy().build().unwrap();
            let result = fetch_segment(
                &client,
                &url,
                ByteRange {
                    start: 3,
                    end: 5,
                    total: 9,
                },
                &AtomicBool::new(false),
                &RequestObservation::default(),
                true,
            )
            .await;
            assert_eq!(
                result.is_ok(),
                valid,
                "{status} {headers}: {:?}",
                result.as_ref().err()
            );
            if let Ok(segment) = result {
                assert_eq!(segment.bytes, b"def");
            }
            server.join().unwrap();
        }
    }
}
