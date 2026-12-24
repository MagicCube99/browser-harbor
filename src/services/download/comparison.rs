//! Opt-in comparisons. Never compiled into the shipped application.
use super::*;
use crate::infra::windows::test_resources;
use serde::Serialize;
use std::{sync::atomic::AtomicU64, time::Instant};

// Invocation observations only; no production API, clocks, or scheduling changes.
#[derive(Default)]
pub(super) struct Observations {
    pub(super) reprobes: AtomicU64,
    pub(super) switches: AtomicU64,
    // Chunks committed while a throughput probe was outstanding; each one discards
    // the probe evidence. Recorded only to attribute ablation outcomes to fixture
    // pollution rather than to policy behaviour.
    pub(super) polluted_chunks: AtomicU64,
}

#[derive(Clone, Copy, Debug)]
enum Scenario {
    Fast,
    HighRtt,
    PerRequestCap,
    SharedCap,
    NoRange,
    SlowDisk,
    GoodAndDead,
    RecoverableSlow,
    SlowStart,
    SmallSlow,
    ColdStartupMismatch,
}
impl Scenario {
    fn name(self) -> &'static str {
        match self {
            Self::Fast => "fast",
            Self::HighRtt => "high_rtt",
            Self::PerRequestCap => "per_request_cap",
            Self::SharedCap => "shared_cap",
            Self::NoRange => "no_range",
            Self::SlowDisk => "slow_disk",
            Self::GoodAndDead => "good_and_dead",
            Self::RecoverableSlow => "recoverable_slow",
            Self::SlowStart => "slow_start",
            Self::SmallSlow => "small_slow",
            Self::ColdStartupMismatch => "cold_startup_mismatch",
        }
    }
}
#[derive(Serialize)]
struct Trial {
    scenario: String,
    policy: String,
    repetition: usize,
    elapsed_ms: f64,
    requests: u64,
    formal_slow_requests: u64,
    sent_body_bytes: u64,
    excess_sent_bytes: u64,
    max_remote_handlers: usize,
    peak_process_rss_bytes: u64,
    process_cpu_ms: f64,
    process_read_bytes: u64,
    process_written_bytes: u64,
    injected_disk_pause_ms: f64,
    reprobes: u64,
    switches: u64,
    polluted_chunks: u64,
}
fn policy_name(policy: policy::DownloadPolicy) -> &'static str {
    match policy {
        policy::DownloadPolicy::Legacy => "legacy",
        policy::DownloadPolicy::MeasuredSequential => "measured_sequential",
        policy::DownloadPolicy::MeasuredSequentialOldStartup => "measured_sequential_old_startup",
        policy::DownloadPolicy::MeasuredSequentialTightWindow => "measured_sequential_tight_window",
        policy::DownloadPolicy::MeasuredSequentialEtaGate => "measured_sequential_eta_gate",
        policy::DownloadPolicy::MeasuredSequentialTightEtaGate => {
            "measured_sequential_tight_eta_gate"
        }
        policy::DownloadPolicy::MeasuredPairs => "measured_pairs",
    }
}

struct Fixture {
    server: test_server::TestServer,
    requests: Arc<AtomicU64>,
    sent: Arc<AtomicU64>,
    formal_slow_requests: Arc<AtomicU64>,
}
impl Fixture {
    fn new(body: Arc<Vec<u8>>, scenario: Scenario) -> Self {
        use test_server::{read_request, write_all};
        let requests = Arc::new(AtomicU64::new(0));
        let sent = Arc::new(AtomicU64::new(0));
        let count = requests.clone();
        let transferred = sent.clone();
        let formal_slow_requests = Arc::new(AtomicU64::new(0));
        let slow_requests = formal_slow_requests.clone();
        let bandwidth = Arc::new(std::sync::Mutex::new(Instant::now()));
        let slow_started = std::sync::Mutex::new(None::<Instant>);
        let server = test_server::TestServer::start(move |mut socket| {
            let Ok(request) = read_request(&mut socket) else { return };
            let request = String::from_utf8(request).unwrap().to_ascii_lowercase();
            count.fetch_add(1, Ordering::Relaxed);
            let range = request.lines().find_map(|line| line.strip_prefix("range: bytes="));
            let sample = matches!(range, Some("0-0" | "0-65535"));
            if matches!(scenario, Scenario::ColdStartupMismatch)
                && !sample
                && request.starts_with("get /slow ")
            {
                slow_requests.fetch_add(1, Ordering::Relaxed);
            }
            if request.starts_with("get /dead ") {
                // Bounded unresponsive peer; the good route must not await it.
                std::thread::sleep(Duration::from_millis(500));
                return;
            }
            if matches!(scenario, Scenario::HighRtt) {
                std::thread::sleep(Duration::from_millis(100));
            }
            if matches!(scenario, Scenario::RecoverableSlow | Scenario::SmallSlow)
                && sample
                && request.starts_with("get /fast ")
            {
                std::thread::sleep(Duration::from_millis(150));
            }
            if matches!(scenario, Scenario::ColdStartupMismatch) {
                if range == Some("0-0") && request.starts_with("get /fast ") {
                    std::thread::sleep(Duration::from_millis(100));
                }
                if range == Some("0-65535") && request.starts_with("get /slow ") {
                    std::thread::sleep(Duration::from_millis(500));
                }
            }
            if matches!(scenario, Scenario::SlowStart)
                && matches!(range, Some("0-0"))
                && request.starts_with("get /fast ")
            {
                // Deterministic startup ordering: /slow must win the one-byte probe so the
                // slow path is always the started route. Only the 0-0 probe is delayed;
                // 64KiB throughput samples and the formal transfer stay undelayed.
                std::thread::sleep(Duration::from_millis(1000));
            }
            let (start, end, partial) = if let Some(range) = range.filter(|_| !matches!(scenario, Scenario::NoRange)) {
                let (start, end) = range.split_once('-').unwrap();
                (start.parse::<usize>().unwrap(), if end.is_empty() { body.len()-1 } else { end.parse::<usize>().unwrap().min(body.len()-1) }, true)
            } else { (0,body.len()-1,false) };
            let length = end-start+1;
            let header = if partial {
                format!("HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n",body.len())
            } else {
                format!("HTTP/1.1 200 OK\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n")
            };
            if write_all(&mut socket,header.as_bytes()).is_err() { return; }
            let began = if !sample && request.starts_with("get /slow ") {
                *slow_started.lock().unwrap().get_or_insert_with(Instant::now)
            } else {
                Instant::now()
            };
            for (index, chunk) in body[start..=end].chunks(65536).enumerate() {
                if !sample {
                    match scenario {
                        Scenario::ColdStartupMismatch if request.starts_with("get /slow ") => {
                            std::thread::sleep(Duration::from_millis(25));
                        }
                        Scenario::PerRequestCap => std::thread::sleep(Duration::from_millis(4)),
                        Scenario::SharedCap => {
                            let wait = {
                                let mut next = bandwidth.lock().unwrap();
                                let now = Instant::now();
                                let slot = (*next).max(now);
                                *next = slot + Duration::from_millis(4);
                                slot.saturating_duration_since(now)
                            };
                            std::thread::sleep(wait);
                        }
                        Scenario::RecoverableSlow | Scenario::SmallSlow if request.starts_with("get /slow ") && began.elapsed() < Duration::from_secs(27) => {
                            // Real low-speed windows; a bounded network-only reprobe interval.
                            // The write-free span covers both reevaluation points: 15s for the
                            // Tight policy and 20s for the two-window baseline.
                            while (Duration::from_secs(14)..Duration::from_secs(23)).contains(&began.elapsed()) {
                                std::thread::sleep(Duration::from_millis(10));
                            }
                            if began.elapsed() < Duration::from_secs(27) && index > 0 {
                                std::thread::sleep(Duration::from_secs(1));
                            }
                        }
                        Scenario::SlowStart if request.starts_with("get /slow ")
                            && index > 0
                            && began.elapsed() < Duration::from_secs(14) =>
                        {
                            // Slow start: one chunk per second, never crossing into the
                            // write-free window reserved for the 15s reevaluation.
                            let remaining = Duration::from_secs(14).saturating_sub(began.elapsed());
                            std::thread::sleep(remaining.min(Duration::from_secs(1)));
                        }
                        Scenario::SlowStart if request.starts_with("get /slow ")
                            && index > 0
                            && began.elapsed() < Duration::from_millis(15_500) =>
                        {
                            // Hold 14s-15.5s write-free so the 15s Tight reevaluation samples
                            // a clean network-only interval, then resume fast as if the slow
                            // start recovered 0.5s after the trigger.
                            while began.elapsed() < Duration::from_millis(15_500) {
                                std::thread::sleep(Duration::from_millis(10));
                            }
                        }
                        _ => {}
                    }
                }
                if write_all(&mut socket,chunk).is_err() { break; }
                transferred.fetch_add(chunk.len() as u64,Ordering::Relaxed);
            }
        }).unwrap();
        Self {
            server,
            requests,
            sent,
            formal_slow_requests,
        }
    }
    fn urls(&self, scenario: Scenario) -> Vec<reqwest::Url> {
        let paths: &[&str] = match scenario {
            Scenario::GoodAndDead => &["good", "dead"],
            Scenario::RecoverableSlow | Scenario::SlowStart | Scenario::SmallSlow => {
                &["slow", "fast"]
            }
            Scenario::ColdStartupMismatch => &["fast", "slow"],
            _ => &["good"],
        };
        paths
            .iter()
            .map(|path| {
                reqwest::Url::parse(&format!("http://{}/{path}", self.server.address())).unwrap()
            })
            .collect()
    }
}

// One sampler per trial. The metrics include the fixture and hashing in this process;
// they are NOT isolated downloader CPU, disk latency, or a per-trial OS peak counter.
struct Resources {
    stop: Arc<AtomicBool>,
    peak: Arc<AtomicU64>,
    worker: Option<std::thread::JoinHandle<()>>,
}
impl Resources {
    fn start() -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let peak = Arc::new(AtomicU64::new(0));
        let signal = stop.clone();
        let observed = peak.clone();
        let worker = std::thread::spawn(move || {
            while !signal.load(Ordering::Relaxed) {
                observed.fetch_max(
                    test_resources::snapshot().unwrap().rss_bytes,
                    Ordering::Relaxed,
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        Self {
            stop,
            peak,
            worker: Some(worker),
        }
    }
}
impl Drop for Resources {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            worker.join().unwrap();
        }
    }
}

async fn transfer(
    downloader: &Downloader,
    artifact: &Artifact,
    urls: Vec<reqwest::Url>,
    hosts: &HashSet<String>,
    progress: &mut impl FnMut(DownloadProgress),
) -> Result<(), ServiceError> {
    let mut part = PartialDownload::open(&downloader.cache_dir, artifact)?;
    if downloader.policy == policy::DownloadPolicy::Legacy {
        let order = routes::order_candidates(
            &downloader.direct_client,
            urls,
            hosts,
            artifact.size,
            &downloader.cancellation,
        )
        .await?;
        let mut last = ServiceError::AllCandidatesFailed;
        let mut complete = false;
        for url in order {
            match downloader
                .try_download(url, artifact, &mut part, hosts, progress)
                .await
            {
                Ok(()) => {
                    complete = true;
                    break;
                }
                Err(error @ (ServiceError::Cancelled | ServiceError::Io { .. })) => {
                    return Err(error);
                }
                Err(error) => last = error,
            }
        }
        if !complete {
            return Err(last);
        }
    } else {
        downloader
            .download_measured(artifact, &mut part, urls, hosts, progress)
            .await?;
    }
    // Include the unchanged publication and final full-file verification in all policies.
    part.publish(
        &downloader.cached_path(artifact),
        artifact,
        Some(&downloader.cancellation),
    )?;
    Ok(())
}

async fn local_trial(
    body: Arc<Vec<u8>>,
    scenario: Scenario,
    policy: policy::DownloadPolicy,
    repetition: usize,
) -> Trial {
    let fixture = Fixture::new(body.clone(), scenario);
    let urls = fixture.urls(scenario);
    let artifact = Artifact {
        file_name: "controlled.bin".into(),
        format: crate::domain::release::ArchiveFormat::Zip,
        size: Some(body.len() as u64),
        integrity: Some(Integrity::Sha256(hex::encode(Sha256::digest(&*body)))),
        urls: urls.iter().map(ToString::to_string).collect(),
        signature_url: None,
    };
    let directory = tempfile::tempdir().unwrap();
    let client = reqwest::Client::builder()
        .no_proxy()
        .no_gzip()
        .timeout(Duration::from_secs(60))
        .build()
        .unwrap();
    let downloader = Downloader {
        policy,
        ..Downloader::new(
            client,
            directory.path().into(),
            Arc::new(AtomicBool::new(false)),
        )
    };
    let resources = Resources::start();
    let before = test_resources::snapshot().unwrap();
    let started = Instant::now();
    let mut previous = 0;
    let mut disk_pause = Duration::ZERO;
    transfer(
        &downloader,
        &artifact,
        urls,
        &HashSet::from(["127.0.0.1".into()]),
        &mut |progress| {
            if matches!(scenario, Scenario::SlowDisk) {
                let pause = Instant::now();
                std::thread::sleep(Duration::from_secs_f64(
                    progress.downloaded.saturating_sub(previous) as f64 / (16.0 * 1024.0 * 1024.0),
                ));
                disk_pause += pause.elapsed();
            }
            previous = progress.downloaded;
        },
    )
    .await
    .unwrap();
    let elapsed = started.elapsed();
    let after = test_resources::snapshot().unwrap();
    assert_eq!(
        std::fs::read(downloader.cached_path(&artifact)).unwrap(),
        *body
    );
    let sent = fixture.sent.load(Ordering::Relaxed);
    let trial = Trial {
        scenario: scenario.name().into(),
        policy: policy_name(policy).into(),
        repetition,
        elapsed_ms: elapsed.as_secs_f64() * 1000.0,
        requests: fixture.requests.load(Ordering::Relaxed),
        formal_slow_requests: fixture.formal_slow_requests.load(Ordering::Relaxed),
        sent_body_bytes: sent,
        excess_sent_bytes: sent.saturating_sub(body.len() as u64),
        max_remote_handlers: fixture.server.maximum(),
        peak_process_rss_bytes: resources.peak.load(Ordering::Relaxed),
        process_cpu_ms: after.cpu_100ns.saturating_sub(before.cpu_100ns) as f64 / 10000.0,
        process_read_bytes: after.read_bytes.saturating_sub(before.read_bytes),
        process_written_bytes: after.written_bytes.saturating_sub(before.written_bytes),
        injected_disk_pause_ms: disk_pause.as_secs_f64() * 1000.0,
        reprobes: downloader.observations.reprobes.load(Ordering::Relaxed),
        switches: downloader.observations.switches.load(Ordering::Relaxed),
        polluted_chunks: downloader
            .observations
            .polluted_chunks
            .load(Ordering::Relaxed),
    };
    println!("{}", serde_json::to_string(&trial).unwrap());
    trial
}

#[tokio::test]
async fn production_combination_orders_cold_sources_by_throughput_not_probe_headers() {
    use policy::DownloadPolicy;
    let body = Arc::new(vec![37; 33 * 1024 * 1024 + 19]);
    let trial = local_trial(
        body,
        Scenario::ColdStartupMismatch,
        DownloadPolicy::MeasuredSequentialTightEtaGate,
        0,
    )
    .await;

    assert_eq!(
        trial.reprobes, 0,
        "initial ordering should choose fast source"
    );
    assert_eq!(
        trial.switches, 0,
        "no slow-source recovery should be needed"
    );
    assert_eq!(
        trial.formal_slow_requests, 0,
        "formal transfer must avoid slow source"
    );
    assert!(
        trial.excess_sent_bytes >= 65_536,
        "measured startup should read 64KiB throughput samples, got {} excess bytes",
        trial.excess_sent_bytes
    );
}

#[tokio::test]
async fn comparison_exercises_real_publish_and_no_range_downgrade() {
    let body = Arc::new(vec![61; 33 * 1024 * 1024 + 13]);
    for policy in [
        policy::DownloadPolicy::Legacy,
        policy::DownloadPolicy::MeasuredSequential,
        policy::DownloadPolicy::MeasuredPairs,
    ] {
        let result = local_trial(body.clone(), Scenario::NoRange, policy, 0).await;
        assert!(result.sent_body_bytes >= body.len() as u64);
        assert!(result.requests >= 1);
        assert!(result.max_remote_handlers <= 3);
        assert!(result.peak_process_rss_bytes > 0);
    }
}

#[tokio::test]
#[ignore = "explicit local performance matrix; 72 cold-cache trials, real 20s low-speed windows"]
async fn compare_three_policies_local() {
    let policies = [
        policy::DownloadPolicy::Legacy,
        policy::DownloadPolicy::MeasuredSequential,
        policy::DownloadPolicy::MeasuredPairs,
    ];
    let scenarios = [
        Scenario::Fast,
        Scenario::HighRtt,
        Scenario::PerRequestCap,
        Scenario::SharedCap,
        Scenario::NoRange,
        Scenario::SlowDisk,
        Scenario::GoodAndDead,
        Scenario::RecoverableSlow,
    ];
    let body = Arc::new(
        (0..36 * 1024 * 1024 + 17)
            .map(|index| (index % 251) as u8)
            .collect::<Vec<_>>(),
    );
    let mut trials = Vec::new();
    for scenario in scenarios {
        for repetition in 0..3 {
            for position in 0..3 {
                trials.push(
                    local_trial(
                        body.clone(),
                        scenario,
                        policies[(position + repetition) % 3],
                        repetition,
                    )
                    .await,
                );
            }
        }
    }
    let report = Path::new(".internal/download-optimization/comparison.json");
    std::fs::create_dir_all(report.parent().unwrap()).unwrap();
    std::fs::write(report, serde_json::to_vec_pretty(&trials).unwrap()).unwrap();
}

#[tokio::test]
#[ignore = "explicit startup-only ablation; 72 interleaved trials with real low-speed windows"]
async fn compare_sequential_startup_ablation() {
    let policies = [
        policy::DownloadPolicy::Legacy,
        policy::DownloadPolicy::MeasuredSequentialOldStartup,
        policy::DownloadPolicy::MeasuredSequential,
    ];
    let scenarios = [
        Scenario::Fast,
        Scenario::HighRtt,
        Scenario::PerRequestCap,
        Scenario::SharedCap,
        Scenario::NoRange,
        Scenario::SlowDisk,
        Scenario::GoodAndDead,
        Scenario::RecoverableSlow,
    ];
    let body = Arc::new(
        (0..36 * 1024 * 1024 + 17)
            .map(|index| (index % 251) as u8)
            .collect::<Vec<_>>(),
    );
    let mut trials = Vec::new();
    for scenario in scenarios {
        for repetition in 0..3 {
            for position in 0..3 {
                let trial = local_trial(
                    body.clone(),
                    scenario,
                    policies[(position + repetition) % 3],
                    repetition,
                )
                .await;
                assert!(trial.reprobes <= 1 && trial.switches <= trial.reprobes);
                if !matches!(scenario, Scenario::RecoverableSlow) {
                    assert_eq!((trial.reprobes, trial.switches), (0, 0));
                }
                trials.push(trial);
            }
        }
    }
    let report = Path::new(".internal/download-optimization/startup-ablation-20261205/trials.json");
    std::fs::create_dir_all(report.parent().unwrap()).unwrap();
    std::fs::write(report, serde_json::to_vec_pretty(&trials).unwrap()).unwrap();
}

#[tokio::test]
#[ignore = "explicit single-variable tight-window ablation; real low-speed windows"]
async fn compare_tight_window_ablation() {
    use policy::DownloadPolicy;
    let policies = [
        DownloadPolicy::Legacy,
        DownloadPolicy::MeasuredSequential,
        DownloadPolicy::MeasuredSequentialTightWindow,
    ];
    let scenarios = [
        Scenario::Fast,
        Scenario::HighRtt,
        Scenario::SlowStart,
        Scenario::NoRange,
        Scenario::RecoverableSlow,
    ];
    let body = Arc::new(
        (0..36 * 1024 * 1024 + 17)
            .map(|index| (index % 251) as u8)
            .collect::<Vec<_>>(),
    );
    let mut trials = Vec::new();
    for scenario in scenarios {
        for repetition in 0..3 {
            for position in 0..3 {
                let selected = policies[(position + repetition) % 3];
                let trial = local_trial(body.clone(), scenario, selected, repetition).await;
                assert!(trial.reprobes <= 1 && trial.switches <= trial.reprobes);
                match scenario {
                    Scenario::SlowStart if selected == DownloadPolicy::MeasuredSequential => {
                        assert_eq!(
                            (trial.reprobes, trial.switches),
                            (0, 0),
                            "slow_start measured_sequential"
                        );
                    }
                    Scenario::Fast | Scenario::HighRtt | Scenario::NoRange
                        if matches!(
                            selected,
                            DownloadPolicy::MeasuredSequential
                                | DownloadPolicy::MeasuredSequentialTightWindow
                        ) =>
                    {
                        assert_eq!(
                            (trial.reprobes, trial.switches),
                            (0, 0),
                            "{} {}",
                            scenario.name(),
                            policy_name(selected)
                        );
                    }
                    Scenario::RecoverableSlow
                        if selected == DownloadPolicy::MeasuredSequentialTightWindow =>
                    {
                        // Tight may use its one allowed reprobe/switch on the real slow route.
                        assert!(trial.reprobes <= 1 && trial.switches <= trial.reprobes);
                    }
                    _ => {}
                }
                trials.push(trial);
            }
        }
    }
    let report = Path::new(".internal/download-optimization/tight-window-20261205/trials.json");
    std::fs::create_dir_all(report.parent().unwrap()).unwrap();
    std::fs::write(report, serde_json::to_vec_pretty(&trials).unwrap()).unwrap();
}

#[tokio::test]
#[ignore = "explicit single-variable eta-gate ablation; real low-speed windows"]
async fn compare_eta_gate_ablation() {
    use policy::DownloadPolicy;
    let policies = [
        DownloadPolicy::Legacy,
        DownloadPolicy::MeasuredSequential,
        DownloadPolicy::MeasuredSequentialEtaGate,
    ];
    let scenarios = [
        Scenario::Fast,
        Scenario::HighRtt,
        Scenario::SmallSlow,
        Scenario::NoRange,
    ];
    let body = Arc::new(vec![43u8; 20 * 1024 * 1024 + 17]);
    let mut trials = Vec::new();
    for scenario in scenarios {
        for repetition in 0..3 {
            for position in 0..3 {
                let selected = policies[(position + repetition) % 3];
                let trial = local_trial(body.clone(), scenario, selected, repetition).await;
                assert!(trial.reprobes <= 1 && trial.switches <= trial.reprobes);
                match scenario {
                    Scenario::SmallSlow if selected == DownloadPolicy::MeasuredSequential => {
                        // The 32MiB byte gate still governs the current policy on a small body.
                        assert_eq!(
                            (trial.reprobes, trial.switches),
                            (0, 0),
                            "small_slow measured_sequential"
                        );
                    }
                    Scenario::SmallSlow
                        if selected == DownloadPolicy::MeasuredSequentialEtaGate =>
                    {
                        // The eta gate admits exactly one reprobe and at most one switch.
                        assert_eq!(trial.reprobes, 1, "small_slow eta_gate reprobe");
                        assert!(
                            trial.switches <= 1,
                            "small_slow eta_gate switch {}",
                            trial.switches
                        );
                    }
                    Scenario::Fast | Scenario::HighRtt | Scenario::NoRange
                        if matches!(
                            selected,
                            DownloadPolicy::MeasuredSequential
                                | DownloadPolicy::MeasuredSequentialEtaGate
                        ) =>
                    {
                        assert_eq!(
                            (trial.reprobes, trial.switches),
                            (0, 0),
                            "{} {}",
                            scenario.name(),
                            policy_name(selected)
                        );
                    }
                    _ => {}
                }
                trials.push(trial);
            }
        }
    }
    let report = Path::new(".internal/download-optimization/eta-gate-20261205/trials.json");
    std::fs::create_dir_all(report.parent().unwrap()).unwrap();
    std::fs::write(report, serde_json::to_vec_pretty(&trials).unwrap()).unwrap();
}

#[tokio::test]
#[ignore = "explicit combined tight-window+eta-gate ablation; 45 interleaved trials with real low-speed windows"]
async fn compare_combined_ablation() {
    use policy::DownloadPolicy;
    let policies = [
        DownloadPolicy::MeasuredSequentialTightWindow,
        DownloadPolicy::MeasuredSequentialEtaGate,
        DownloadPolicy::MeasuredSequentialTightEtaGate,
    ];
    let scenarios = [
        Scenario::Fast,
        Scenario::HighRtt,
        Scenario::SmallSlow,
        Scenario::RecoverableSlow,
        Scenario::NoRange,
    ];
    // SmallSlow keeps the 20MiB body where the 32MiB byte gate still governs the current
    // policy; the remaining scenarios use the shared 36MiB body.
    let small_body = Arc::new(vec![43u8; 20 * 1024 * 1024 + 17]);
    let large_body = Arc::new(
        (0..36 * 1024 * 1024 + 17)
            .map(|index| (index % 251) as u8)
            .collect::<Vec<_>>(),
    );
    let mut trials = Vec::new();
    for scenario in scenarios {
        for repetition in 0..3 {
            for position in 0..3 {
                let selected = policies[(position + repetition) % 3];
                let body = if matches!(scenario, Scenario::SmallSlow) {
                    small_body.clone()
                } else {
                    large_body.clone()
                };
                let trial = local_trial(body, scenario, selected, repetition).await;
                assert!(trial.reprobes <= 1 && trial.switches <= trial.reprobes);
                match scenario {
                    Scenario::SmallSlow => match selected {
                        DownloadPolicy::MeasuredSequentialTightWindow => {
                            // Below 32MiB the tight window alone must not reprobe.
                            assert_eq!(
                                (trial.reprobes, trial.switches),
                                (0, 0),
                                "small_slow tight_window"
                            );
                        }
                        DownloadPolicy::MeasuredSequentialEtaGate => {
                            // The eta gate admits exactly one reprobe on the small body.
                            assert_eq!(trial.reprobes, 1, "small_slow eta_gate reprobe");
                        }
                        DownloadPolicy::MeasuredSequentialTightEtaGate => {
                            // Tight+eta must reprobe below 32MiB and switch at most once.
                            assert_eq!(trial.reprobes, 1, "small_slow tight_eta_gate reprobe");
                            assert!(
                                trial.switches <= 1,
                                "small_slow tight_eta_gate switch {}",
                                trial.switches
                            );
                        }
                        _ => {}
                    },
                    Scenario::RecoverableSlow => {
                        // All three policies see the slow route and reprobe exactly once.
                        assert_eq!(
                            trial.reprobes,
                            1,
                            "recoverable_slow {} reprobe",
                            policy_name(selected)
                        );
                    }
                    Scenario::Fast | Scenario::HighRtt | Scenario::NoRange => {
                        assert_eq!(
                            (trial.reprobes, trial.switches),
                            (0, 0),
                            "{} {}",
                            scenario.name(),
                            policy_name(selected)
                        );
                    }
                    _ => {}
                }
                trials.push(trial);
            }
        }
    }
    let report = Path::new(".internal/download-optimization/combined-20261205/trials.json");
    std::fs::create_dir_all(report.parent().unwrap()).unwrap();
    std::fs::write(report, serde_json::to_vec_pretty(&trials).unwrap()).unwrap();
}
