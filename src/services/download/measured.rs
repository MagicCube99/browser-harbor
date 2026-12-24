//! Scoped measured transfers; the coordinator is the only disk writer.
use super::*;

fn take_batch_error(
    results: &mut [Option<Result<segments::Segment, segments::SegmentError>>],
    ledger: &mut policy::CandidateLedger,
    current: usize,
) -> Option<segments::SegmentError> {
    use segments::SegmentError;
    // Cancellation/I/O, protocol retirement, cooldown, recoverable error, then downgrade.
    let priority = |error: &SegmentError| match error {
        SegmentError::Failed(ServiceError::Cancelled) => 6,
        SegmentError::Failed(ServiceError::Io { .. }) => 5,
        SegmentError::Failed(
            ServiceError::Network(_)
            | ServiceError::Transport { .. }
            | ServiceError::Status {
                status: 429 | 500..=599,
                ..
            },
        ) => 2,
        SegmentError::Failed(_) => 4,
        SegmentError::RetryAfter { .. } => 3,
        SegmentError::Unsatisfiable { .. } => 2,
        SegmentError::Cooling => 3,
        SegmentError::RangeIgnored => 1,
    };
    let primary = results
        .iter()
        .enumerate()
        .filter_map(|(index, result)| match result {
            Some(Err(error)) => Some((index, priority(error))),
            _ => None,
        })
        .max_by_key(|&(_, priority)| priority)?
        .0;
    if matches!(
        results[primary],
        Some(Err(SegmentError::Failed(ServiceError::Cancelled)))
    ) {
        return results[primary].take().and_then(Result::err);
    }
    let now = std::time::Instant::now();
    let host = ledger.urls[current]
        .host_str()
        .unwrap_or("unknown")
        .to_owned();
    for (index, result) in results.iter_mut().enumerate() {
        let Some(Err(error)) = result.as_ref() else {
            continue;
        };
        if let SegmentError::RetryAfter {
            delay,
            response_origin,
            ..
        } = error
        {
            ledger.bind_response_origin(current, response_origin.clone());
            ledger.cool_origin(current, now, *delay);
        }
        if priority(error) == 4 {
            ledger.retire(current);
        }
        if index == primary {
            continue;
        }
        if let Some(Err(error)) = result.take() {
            match error {
                SegmentError::Failed(error) => ledger.failed(current, now, &error),
                SegmentError::RetryAfter { status, .. } => ledger.failed(
                    current,
                    now,
                    &ServiceError::Status {
                        status,
                        host: host.clone(),
                    },
                ),
                SegmentError::Unsatisfiable { .. } => ledger.failed(
                    current,
                    now,
                    &ServiceError::Transport {
                        host: host.clone(),
                        reason: "peer range was not satisfiable".into(),
                    },
                ),
                SegmentError::RangeIgnored | SegmentError::Cooling => {}
            }
        }
    }
    results[primary].take().and_then(Result::err)
}

#[derive(Default)]
struct ReprobeEvidence {
    polluted: bool,
    best: Option<routes::Sample>,
}
impl ReprobeEvidence {
    fn record(&mut self, sample: routes::Sample) {
        if !self.polluted
            && self.best.as_ref().is_none_or(|old| {
                sample.bytes as f64 / sample.elapsed.as_secs_f64()
                    > old.bytes as f64 / old.elapsed.as_secs_f64()
            })
        {
            self.best = Some(sample);
        }
    }
    fn disk_overlap(&mut self) {
        self.polluted = true;
        self.best = None;
    }
}

struct ReprobeState<'a> {
    ledger: &'a mut policy::CandidateLedger,
    direct_hosts: &'a HashSet<String>,
    current: usize,
    spent: &'a mut bool,
}
impl ReprobeState<'_> {
    fn consume_sample(
        &mut self,
        outcome: routes::SampleOutcome,
        round: &mut routes::SamplingRound<'_>,
    ) -> Result<Option<routes::Sample>, segments::SegmentError> {
        let sample = match outcome {
            routes::SampleOutcome::Measured(sample) => {
                self.ledger
                    .bind_response_origin(sample.candidate_index, sample.response_origin.clone());
                Some(sample)
            }
            routes::SampleOutcome::Unmeasured {
                candidate_index,
                response_origin,
                retry_after,
            } => {
                if let Some(origin) = response_origin {
                    self.ledger
                        .bind_response_origin(candidate_index, origin.clone());
                    if retry_after.is_some() {
                        round.stop_origin(&origin);
                    }
                }
                if let Some(delay) = retry_after {
                    round.stop_origin(
                        &self.ledger.urls[candidate_index]
                            .origin()
                            .ascii_serialization(),
                    );
                    self.ledger
                        .cool_origin(candidate_index, std::time::Instant::now(), delay);
                }
                None
            }
        };
        if !self
            .ledger
            .can_attempt(self.current, std::time::Instant::now())
        {
            round.stop();
            return Err(segments::SegmentError::Cooling);
        }
        Ok(sample)
    }
}
impl Downloader {
    pub(super) async fn download_measured(
        &self,
        artifact: &Artifact,
        part: &mut PartialDownload,
        candidates: Vec<reqwest::Url>,
        direct_hosts: &HashSet<String>,
        progress: &mut impl FnMut(DownloadProgress),
    ) -> Result<(), ServiceError> {
        use policy::{CandidateLedger, DownloadPolicy};
        use segments::SegmentError;
        use std::time::Instant;
        let total = artifact.size.ok_or(ServiceError::InvalidRange)?;
        let mut ledger = CandidateLedger::new(candidates, direct_hosts);
        let mut hasher = self.hash_prefix(part, artifact)?;
        let no_accelerators = !ledger
            .urls
            .iter()
            .any(|url| url_uses_accelerator(url, direct_hosts));
        let order = if self.policy.legacy_startup()
            || (no_accelerators && self.policy == DownloadPolicy::MeasuredSequentialTightEtaGate)
        {
            let urls = if no_accelerators {
                routes::order_official_candidates(
                    &self.fallback_client,
                    ledger.urls.clone(),
                    artifact.size,
                    &self.cancellation,
                )
                .await?
            } else {
                routes::order_candidates(
                    &self.direct_client,
                    ledger.urls.clone(),
                    direct_hosts,
                    artifact.size,
                    &self.cancellation,
                )
                .await?
            };
            // Preserve duplicate URL entries as distinct ledger slots, just as Legacy does.
            let mut remaining: Vec<_> = (0..ledger.urls.len()).collect();
            let mut order = Vec::with_capacity(urls.len());
            for url in urls {
                let position = remaining
                    .iter()
                    .position(|&index| ledger.urls[index] == url)
                    .ok_or(ServiceError::InvalidRange)?;
                order.push(remaining.remove(position));
            }
            order
        } else {
            self.measured_order(&mut ledger, direct_hosts, total)
                .await?
        };
        let mut order = std::collections::VecDeque::from(order);
        let mut reprobed = false;
        let mut last = ServiceError::AllCandidatesFailed;
        while let Some(index) = order.pop_front() {
            let url = ledger.urls[index].clone();
            let mirror = url_uses_accelerator(&url, direct_hosts);
            let client = if mirror {
                &self.direct_client
            } else {
                &self.fallback_client
            };
            let mut pairs = self.policy == DownloadPolicy::MeasuredPairs
                && total.saturating_sub(part.len()?) >= 32 * 1024 * 1024;
            loop {
                if self.cancellation.load(Ordering::Relaxed) {
                    return Err(ServiceError::Cancelled);
                }
                if let Some(delay) = ledger.retry_wait(index, Instant::now())
                    && delay <= MAX_INLINE_RETRY_DELAY
                {
                    self.wait_before_retry(delay).await?;
                } else {
                    break;
                }
                if !ledger.can_attempt(index, Instant::now()) {
                    break;
                }
                let mut reprobe = ReprobeState {
                    ledger: &mut ledger,
                    direct_hosts,
                    current: index,
                    spent: &mut reprobed,
                };
                let result = if pairs {
                    self.measured_candidate(
                        client,
                        &url,
                        artifact,
                        part,
                        &mut hasher,
                        mirror,
                        &mut reprobe,
                        progress,
                    )
                    .await
                } else {
                    self.measured_sequential(
                        client,
                        &url,
                        artifact,
                        part,
                        &mut hasher,
                        mirror,
                        Some(&mut reprobe),
                        progress,
                    )
                    .await
                };
                if self.cancellation.load(Ordering::Relaxed) {
                    return Err(ServiceError::Cancelled);
                }
                match result {
                    Ok(Some(next)) => {
                        #[cfg(test)]
                        self.observations.switches.fetch_add(1, Ordering::Relaxed);
                        ledger.retire(index);
                        order.retain(|candidate| *candidate != next);
                        order.push_front(next);
                        break;
                    }
                    Ok(None) => {
                        let actual = hasher
                            .take()
                            .map(StreamingHasher::finish_hex)
                            .ok_or(ServiceError::InvalidIntegrity)?;
                        let integrity = artifact
                            .integrity
                            .as_ref()
                            .ok_or(ServiceError::InvalidIntegrity)?;
                        if actual.eq_ignore_ascii_case(integrity.value()) {
                            return Ok(());
                        }
                        last = ServiceError::integrity_mismatch(integrity, actual);
                        ledger.retire(index);
                        part.reset()?;
                        hasher = StreamingHasher::new(artifact.integrity.as_ref());
                        break;
                    }
                    Err(SegmentError::Cooling) => break,
                    Err(SegmentError::RangeIgnored) if pairs && ledger.mark_downgraded(index) => {
                        pairs = false;
                        continue;
                    }
                    Err(SegmentError::Unsatisfiable { total: received }) => {
                        let offset = part.len()?;
                        ledger.failed(
                            index,
                            Instant::now(),
                            &ServiceError::Transport {
                                host: url.host_str().unwrap_or("unknown").into(),
                                reason: "range was not satisfiable".into(),
                            },
                        );
                        if offset > 0 && received == Some(total) && ledger.mark_full_retry(index) {
                            part.reset()?;
                            hasher = StreamingHasher::new(artifact.integrity.as_ref());
                            pairs = false;
                        } else {
                            ledger.retire(index);
                        }
                        last = ServiceError::InvalidRange;
                    }
                    Err(SegmentError::RetryAfter {
                        status,
                        delay,
                        response_origin,
                    }) => {
                        ledger.bind_response_origin(index, response_origin);
                        last = ServiceError::Status {
                            status,
                            host: url.host_str().unwrap_or("unknown").into(),
                        };
                        ledger.failed(index, Instant::now(), &last);
                        ledger.cool_origin(index, Instant::now(), delay);
                        if delay > MAX_INLINE_RETRY_DELAY {
                            break;
                        }
                    }
                    Err(error) => {
                        last = match error {
                            SegmentError::Failed(error) => error,
                            _ => ServiceError::InvalidRange,
                        };
                        if matches!(last, ServiceError::Cancelled | ServiceError::Io { .. }) {
                            return Err(last);
                        }
                        ledger.failed(index, Instant::now(), &last);
                    }
                }
                // Admission above honors the remaining shared cooldown, including when a
                // different URL aliases the failed origin. Success never replenishes failures.
            }
        }
        Err(last)
    }

    async fn measured_order(
        &self,
        ledger: &mut policy::CandidateLedger,
        direct_hosts: &HashSet<String>,
        total: u64,
    ) -> Result<Vec<usize>, ServiceError> {
        use routes::{SampleOutcome, SamplingRound};
        use std::time::Instant;
        let mut accelerated: Vec<_> = (0..ledger.urls.len())
            .filter(|&index| url_uses_accelerator(&ledger.urls[index], direct_hosts))
            .collect();
        let mut queue = accelerated.clone().into_iter();
        let mut round = SamplingRound::new(total, 3, Duration::from_secs(3));
        let mut measured = std::collections::HashMap::new();
        loop {
            if self.cancellation.load(Ordering::Relaxed) {
                return Err(ServiceError::Cancelled);
            }
            while round.available() > 0 {
                let Some(index) = queue.next() else {
                    break;
                };
                if ledger.can_attempt(index, Instant::now()) {
                    round.admit(
                        &self.direct_client,
                        index,
                        ledger.urls[index].clone(),
                        &self.cancellation,
                    );
                }
            }
            let outcome = tokio::select! {
                biased;
                _ = wait_for_cancellation(&self.cancellation) => return Err(ServiceError::Cancelled),
                outcome = round.next() => outcome,
            };
            match outcome {
                Some(SampleOutcome::Measured(sample)) => {
                    ledger.bind_response_origin(sample.candidate_index, sample.response_origin);
                    measured.insert(
                        sample.candidate_index,
                        sample.bytes as f64 / sample.elapsed.as_secs_f64(),
                    );
                }
                Some(SampleOutcome::Unmeasured {
                    candidate_index,
                    response_origin,
                    retry_after,
                }) => {
                    if let Some(origin) = response_origin {
                        ledger.bind_response_origin(candidate_index, origin.clone());
                        if retry_after.is_some() {
                            round.stop_origin(&origin);
                        }
                    }
                    if let Some(delay) = retry_after {
                        ledger.cool_origin(candidate_index, Instant::now(), delay);
                        round.stop_origin(
                            &ledger.urls[candidate_index].origin().ascii_serialization(),
                        );
                    }
                }
                None => break,
            }
        }
        if self.cancellation.load(Ordering::Relaxed) {
            return Err(ServiceError::Cancelled);
        }
        accelerated.sort_by(|a, b| {
            measured
                .get(b)
                .copied()
                .unwrap_or(0.0)
                .total_cmp(&measured.get(a).copied().unwrap_or(0.0))
        });
        accelerated.extend(
            (0..ledger.urls.len())
                .filter(|&index| !url_uses_accelerator(&ledger.urls[index], direct_hosts)),
        );
        Ok(accelerated)
    }

    #[allow(clippy::too_many_arguments)]
    async fn measured_candidate(
        &self,
        client: &reqwest::Client,
        url: &reqwest::Url,
        artifact: &Artifact,
        part: &mut PartialDownload,
        hasher: &mut Option<StreamingHasher>,
        mirror: bool,
        reprobe: &mut ReprobeState<'_>,
        progress: &mut impl FnMut(DownloadProgress),
    ) -> Result<Option<usize>, segments::SegmentError> {
        use segments::{ByteRange, RequestObservation, SegmentError, fetch_segment};
        use std::{future::Future, pin::Pin, task::Poll, time::Instant};
        let failed = SegmentError::Failed;
        let total = artifact
            .size
            .ok_or_else(|| failed(ServiceError::InvalidRange))?;
        let mut offset = part.len().map_err(failed)?;
        let mut capable = false;
        let mut speed = speed::SpeedWindow::new(Instant::now());
        let mut clock = Instant::now();
        while offset < total {
            let first = ByteRange::new(offset, 1024 * 1024, total).map_err(failed)?;
            let mut ranges = vec![first];
            if capable && first.end + 1 < total {
                ranges.push(ByteRange::new(first.end + 1, 1024 * 1024, total).map_err(failed)?);
            }
            let observations: Vec<_> = ranges
                .iter()
                .map(|_| RequestObservation::default())
                .collect();
            type Worker<'a> =
                Pin<Box<dyn Future<Output = Result<segments::Segment, SegmentError>> + Send + 'a>>;
            let mut workers: Vec<Option<Worker<'_>>> = ranges
                .iter()
                .zip(&observations)
                .map(|(&range, observation)| {
                    Some(Box::pin(fetch_segment(
                        client,
                        url,
                        range,
                        &self.cancellation,
                        observation,
                        mirror,
                    )) as Worker<'_>)
                })
                .collect();
            let mut results: Vec<_> = ranges.iter().map(|_| None).collect();
            let mut observed = 0;
            let mut sampling: Option<routes::SamplingRound<'_>> = None;
            let mut alternatives = std::collections::VecDeque::new();
            let mut frozen: Option<speed::SlowEvidence> = None;
            let mut best: Option<routes::Sample> = None;
            let mut boundary_evidence = None;
            let mut probe_started = Instant::now();
            loop {
                enum Event {
                    Workers,
                    Sample(Option<routes::SampleOutcome>),
                    Tick,
                }
                let event = tokio::select! {
                    biased;
                    _ = wait_for_cancellation(&self.cancellation) => return Err(failed(ServiceError::Cancelled)),
                    _ = std::future::poll_fn(|cx| {
                        let mut ready = false;
                        // Poll every occupied slot before handling any result. Ready peer failures
                        // must not disappear merely because the lower offset completed first.
                        for (index, slot) in workers.iter_mut().enumerate() {
                            if let Some(worker) = slot && let Poll::Ready(result) = worker.as_mut().poll(cx) {
                                results[index] = Some(result);
                                *slot = None;
                                ready = true;
                            }
                        }
                        if ready { Poll::Ready(()) } else { Poll::Pending }
                    }) => Event::Workers,
                    sample = async { match sampling.as_mut() {Some(round) => round.next().await, None => std::future::pending().await} } => Event::Sample(sample),
                    _ = tokio::time::sleep(Duration::from_millis(100)) => Event::Tick,
                };
                if self.cancellation.load(Ordering::Relaxed) {
                    return Err(failed(ServiceError::Cancelled));
                }
                for observation in &observations {
                    if let Ok(origin) = observation.response_origin.lock()
                        && let Some(origin) = origin.as_ref()
                    {
                        reprobe
                            .ledger
                            .bind_response_origin(reprobe.current, origin.clone());
                    }
                }
                let latest: u64 = observations
                    .iter()
                    .map(|o| o.body_bytes.load(Ordering::Relaxed))
                    .sum();
                let now = Instant::now();
                if sampling.is_none() {
                    let waiting = segments::body_wait_time(&observations, clock, now);
                    speed.exclude(now.saturating_duration_since(clock).saturating_sub(waiting));
                    speed.observe(latest.saturating_sub(observed), now);
                }
                clock = now;
                observed = latest;
                match event {
                    Event::Workers => {
                        if let Some(error) =
                            take_batch_error(&mut results, reprobe.ledger, reprobe.current)
                        {
                            return Err(error);
                        }
                        if !reprobe.ledger.can_attempt(reprobe.current, Instant::now()) {
                            return Err(SegmentError::Cooling);
                        }
                        if workers.iter().all(Option::is_none) && sampling.is_none() {
                            break;
                        }
                    }
                    Event::Sample(Some(outcome)) => {
                        if let Some(round) = sampling.as_mut()
                            && let Some(sample) = reprobe.consume_sample(outcome, round)?
                            && best.as_ref().is_none_or(|old| {
                                sample.bytes as f64 / sample.elapsed.as_secs_f64()
                                    > old.bytes as f64 / old.elapsed.as_secs_f64()
                            })
                        {
                            best = Some(sample);
                        }
                    }
                    Event::Sample(None) => {
                        if let Some(index) = alternatives.pop_front()
                            && reprobe.ledger.can_attempt(index, Instant::now())
                            && probe_started.elapsed() < Duration::from_secs(3)
                        {
                            let budget = Duration::from_secs(3)
                                .saturating_sub(probe_started.elapsed())
                                .min(Duration::from_millis(1500));
                            let mut round = routes::SamplingRound::new(total, 1, budget);
                            round.admit(
                                &self.direct_client,
                                index,
                                reprobe.ledger.urls[index].clone(),
                                &self.cancellation,
                            );
                            sampling = Some(round);
                            continue;
                        }
                        sampling = None;
                        speed.exclude(probe_started.elapsed());
                        let sample = best.take();
                        if workers.iter().all(Option::is_none) {
                            // Preserve completed evidence over the synchronous ordered commit.
                            // No sample spans disk work; decide with the post-commit remaining bytes.
                            boundary_evidence = frozen.take().zip(sample);
                            break;
                        }
                        if let (Some(mut evidence), Some(sample)) = (frozen.take(), sample) {
                            evidence.remaining = total.saturating_sub(part.len().map_err(failed)?);
                            if reprobe
                                .ledger
                                .can_attempt(sample.candidate_index, Instant::now())
                                && speed::should_switch(
                                    &evidence,
                                    sample.bytes,
                                    sample.elapsed,
                                    probe_started.elapsed(),
                                    None,
                                )
                            {
                                return Ok(Some(sample.candidate_index));
                            }
                        }
                    }
                    Event::Tick => {}
                }
                if !reprobe.ledger.can_attempt(reprobe.current, Instant::now()) {
                    return Err(SegmentError::Cooling);
                }
                if sampling.is_none()
                    && mirror
                    && !*reprobe.spent
                    && total.saturating_sub(offset) >= 32 * 1024 * 1024
                    && let Some(evidence) = speed.slow(Instant::now())
                {
                    alternatives = (0..reprobe.ledger.urls.len())
                        .filter(|&index| {
                            index != reprobe.current
                                && url_uses_accelerator(
                                    &reprobe.ledger.urls[index],
                                    reprobe.direct_hosts,
                                )
                                && reprobe.ledger.can_attempt(index, Instant::now())
                        })
                        .take(2)
                        .collect();
                    if let Some(index) = alternatives.pop_front() {
                        *reprobe.spent = true;
                        #[cfg(test)]
                        self.observations.reprobes.fetch_add(1, Ordering::Relaxed);
                        frozen = Some(evidence);
                        probe_started = Instant::now();
                        let mut round =
                            routes::SamplingRound::new(total, 1, Duration::from_millis(1500));
                        round.admit(
                            &self.direct_client,
                            index,
                            reprobe.ledger.urls[index].clone(),
                            &self.cancellation,
                        );
                        sampling = Some(round);
                    }
                }
            }
            // No live network future or sample spans synchronous disk work. Completed buffers
            // keep their slots until the whole adjacent batch is committed in offset order.
            drop(workers);
            drop(sampling);
            let disk = Instant::now();
            for result in results {
                let segment = result.ok_or_else(|| failed(ServiceError::InvalidRange))??;
                reprobe
                    .ledger
                    .bind_response_origin(reprobe.current, segment.response_origin);
                if segment.range.start != offset {
                    return Err(failed(ServiceError::InvalidRange));
                }
                self.commit_measured(part, hasher, &segment.bytes, total, progress)
                    .map_err(failed)?;
                offset += segment.bytes.len() as u64;
            }
            speed.exclude(disk.elapsed());
            clock = Instant::now();
            if let Some((mut evidence, sample)) = boundary_evidence {
                evidence.remaining = total.saturating_sub(part.len().map_err(failed)?);
                if reprobe
                    .ledger
                    .can_attempt(sample.candidate_index, Instant::now())
                    && speed::should_switch(
                        &evidence,
                        sample.bytes,
                        sample.elapsed,
                        probe_started.elapsed(),
                        None,
                    )
                {
                    return Ok(Some(sample.candidate_index));
                }
            }
            capable = true;
        }
        Ok(None)
    }

    #[allow(clippy::too_many_arguments)]
    async fn measured_sequential(
        &self,
        client: &reqwest::Client,
        url: &reqwest::Url,
        artifact: &Artifact,
        part: &mut PartialDownload,
        hasher: &mut Option<StreamingHasher>,
        mirror: bool,
        mut reprobe: Option<&mut ReprobeState<'_>>,
        progress: &mut impl FnMut(DownloadProgress),
    ) -> Result<Option<usize>, segments::SegmentError> {
        use segments::SegmentError;
        let failed = SegmentError::Failed;
        let total = artifact
            .size
            .ok_or_else(|| failed(ServiceError::InvalidRange))?;
        let offset = part.len().map_err(failed)?;
        let mut request = client.get(url.clone()).header(ACCEPT_ENCODING, "identity");
        if offset > 0 {
            request = request.header(RANGE, format!("bytes={offset}-"));
        }
        let mut response = tokio::select! {
            biased;
            _ = wait_for_cancellation(&self.cancellation) => return Err(failed(ServiceError::Cancelled)),
            _ = tokio::time::sleep(Duration::from_secs(6)), if mirror => return Err(failed(ServiceError::Transport {host:url.host_str().unwrap_or("unknown").into(),reason:"mirror response timed out".into()})),
            result = request.send() => result.map_err(|error|failed(transport_error(url,error)))?,
        };
        if self.cancellation.load(Ordering::Relaxed) {
            return Err(failed(ServiceError::Cancelled));
        }
        if let Some(state) = reprobe.as_deref_mut() {
            state
                .ledger
                .bind_response_origin(state.current, response.url().origin().ascii_serialization());
            if !state
                .ledger
                .can_attempt(state.current, std::time::Instant::now())
            {
                return Err(SegmentError::Cooling);
            }
        }
        let status = response.status().as_u16();
        if status == 416 {
            return Err(SegmentError::Unsatisfiable {
                total: valid_unsatisfied_range(&response, Some(total)).then_some(total),
            });
        }
        if matches!(status, 429 | 503)
            && let Some(delay) = retry_after(&response)
        {
            return Err(SegmentError::RetryAfter {
                status,
                delay,
                response_origin: response.url().origin().ascii_serialization(),
            });
        }
        if !matches!(status, 200 | 206) {
            return Err(failed(ServiceError::Status {
                status,
                host: response.url().host_str().unwrap_or("unknown").into(),
            }));
        }
        if !has_identity_content_encoding(&response)
            || (status == 206
                && (offset == 0 || !valid_content_range(&response, offset, Some(total))))
            || (status == 200 && response.headers().contains_key(CONTENT_RANGE))
        {
            return Err(failed(ServiceError::InvalidRange));
        }
        let write_offset = if status == 200 { 0 } else { offset };
        if response
            .content_length()
            .is_some_and(|length| length != total - write_offset)
        {
            return Err(failed(ServiceError::InvalidRange));
        }
        if status == 200 {
            part.reset().map_err(failed)?;
            *hasher = StreamingHasher::new(artifact.integrity.as_ref());
        }
        let mut speed =
            speed::SpeedWindow::with_warmup(std::time::Instant::now(), self.policy.warmup());
        let eta_gate = self.policy.eta_gate();
        let mut round: Option<routes::SamplingRound<'_>> = None;
        let mut evidence: Option<speed::SlowEvidence> = None;
        let mut probe_started = std::time::Instant::now();
        let mut probe_evidence = ReprobeEvidence::default();
        let mut reprobe_indices: Vec<usize> = Vec::new();
        let mut measured_candidates: Vec<usize> = Vec::new();
        let mut retried = false;
        let mut idle = tokio::time::Instant::now() + Duration::from_secs(8);
        loop {
            enum Event<T> {
                Chunk(T),
                Sample(Option<routes::SampleOutcome>),
                Tick,
            }
            let event = tokio::select! {
                biased;
                _ = wait_for_cancellation(&self.cancellation) => return Err(failed(ServiceError::Cancelled)),
                _ = tokio::time::sleep_until(idle), if mirror => return Err(failed(ServiceError::Transport {host:url.host_str().unwrap_or("unknown").into(),reason:"mirror transfer stalled".into()})),
                chunk = response.chunk() => Event::Chunk(chunk),
                sample = async {match round.as_mut() {Some(round)=>round.next().await,None=>std::future::pending().await}} => Event::Sample(sample),
                _ = tokio::time::sleep(Duration::from_millis(100)) => Event::Tick,
            };
            if self.cancellation.load(Ordering::Relaxed) {
                return Err(failed(ServiceError::Cancelled));
            }
            match event {
                Event::Chunk(chunk) => {
                    let Some(chunk) = chunk.map_err(|error| failed(transport_error(url, error)))?
                    else {
                        break;
                    };
                    if !chunk.is_empty() {
                        idle = tokio::time::Instant::now() + Duration::from_secs(8);
                        if round.is_none() {
                            speed.observe(chunk.len() as u64, std::time::Instant::now());
                        }
                        let disk = std::time::Instant::now();
                        self.commit_measured(part, hasher, &chunk, total, progress)
                            .map_err(failed)?;
                        let elapsed = disk.elapsed();
                        if round.is_none() {
                            speed.exclude(elapsed);
                        }
                        idle += elapsed;
                        if round.is_some() {
                            // A retry sample is kept despite overlap: the main transfer only
                            // makes the backup look slower, so it cannot cause a false switch.
                            if !retried {
                                probe_evidence.disk_overlap();
                            }
                            #[cfg(test)]
                            self.observations
                                .polluted_chunks
                                .fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
                Event::Sample(Some(outcome)) => {
                    if let routes::SampleOutcome::Measured(sample) = &outcome {
                        measured_candidates.push(sample.candidate_index);
                    }
                    if let (Some(state), Some(round)) = (reprobe.as_deref_mut(), round.as_mut())
                        && let Some(sample) = state.consume_sample(outcome, round)?
                    {
                        probe_evidence.record(sample);
                    }
                }
                Event::Sample(None) => {
                    let retry: Vec<(usize, reqwest::Url)> = if !retried
                        && self.policy
                            == super::policy::DownloadPolicy::MeasuredSequentialTightEtaGate
                        && measured_candidates.is_empty()
                    {
                        match reprobe.as_deref() {
                            Some(state) => reprobe_indices
                                .iter()
                                .copied()
                                .filter(|index| {
                                    !measured_candidates.contains(index)
                                        && state
                                            .ledger
                                            .can_attempt(*index, std::time::Instant::now())
                                })
                                .map(|index| (index, state.ledger.urls[index].clone()))
                                .collect(),
                            None => Vec::new(),
                        }
                    } else {
                        Vec::new()
                    };
                    if !retry.is_empty() {
                        retried = true;
                        // Pollution belongs to the round that saw it; the retry is judged
                        // only by chunks that overlap its own window.
                        probe_evidence = ReprobeEvidence::default();
                        let mut sampling =
                            routes::SamplingRound::new(total, 2, Duration::from_secs(3));
                        for (index, url) in retry {
                            let mirror = reprobe.as_deref().is_some_and(|state| {
                                url_uses_accelerator(&url, state.direct_hosts)
                            });
                            let client = if mirror {
                                &self.direct_client
                            } else {
                                &self.fallback_client
                            };
                            sampling.admit(client, index, url, &self.cancellation);
                        }
                        round = Some(sampling);
                        continue;
                    }
                    round = None;
                    speed.exclude(probe_started.elapsed());
                    let frozen = evidence.take();
                    let sample = probe_evidence.best.take();
                    if let (Some(mut frozen), Some(sample), Some(state)) =
                        (frozen, sample, reprobe.as_deref_mut())
                    {
                        frozen.remaining = total.saturating_sub(part.len().map_err(failed)?);
                        if state
                            .ledger
                            .can_attempt(sample.candidate_index, std::time::Instant::now())
                            && speed::should_switch(
                                &frozen,
                                sample.bytes,
                                sample.elapsed,
                                probe_started.elapsed(),
                                eta_gate,
                            )
                        {
                            return Ok(Some(sample.candidate_index));
                        }
                    }
                }
                Event::Tick => {}
            }
            if reprobe.as_deref().is_some_and(|state| {
                !state
                    .ledger
                    .can_attempt(state.current, std::time::Instant::now())
            }) {
                return Err(SegmentError::Cooling);
            }
            // Any slow source may be replaced, official CDN aliases included; the mirror
            // flag only controls accelerator-specific transport deadlines.
            if round.is_none()
                && let Some(state) = reprobe.as_deref_mut()
                && !*state.spent
            {
                let remaining = total.saturating_sub(part.len().map_err(failed)?);
                // The byte gate is unchanged; an active eta gate additionally admits a
                // smaller remainder whose current slow rate still needs at least that long.
                if (remaining >= 32 * 1024 * 1024 || eta_gate.is_some())
                    && let Some(mut slow) = speed.slow(std::time::Instant::now())
                    && (remaining >= 32 * 1024 * 1024
                        || eta_gate.is_some_and(|eta| {
                            slow.current_bps <= 0.0
                                || remaining as f64 / slow.current_bps >= eta.as_secs_f64()
                        }))
                {
                    let alternatives: Vec<_> = (0..state.ledger.urls.len())
                        .filter(|&index| {
                            index != state.current
                                && state.ledger.can_attempt(index, std::time::Instant::now())
                        })
                        .take(2)
                        .collect();
                    if !alternatives.is_empty() {
                        *state.spent = true;
                        #[cfg(test)]
                        self.observations.reprobes.fetch_add(1, Ordering::Relaxed);
                        slow.remaining = remaining;
                        evidence = Some(slow);
                        probe_started = std::time::Instant::now();
                        probe_evidence = ReprobeEvidence::default();
                        let mut sampling =
                            routes::SamplingRound::new(total, 2, Duration::from_millis(1500));
                        reprobe_indices = alternatives.clone();
                        for index in alternatives {
                            let url = state.ledger.urls[index].clone();
                            let mirror = url_uses_accelerator(&url, state.direct_hosts);
                            let client = if mirror {
                                &self.direct_client
                            } else {
                                &self.fallback_client
                            };
                            sampling.admit(client, index, url, &self.cancellation);
                        }
                        round = Some(sampling);
                    }
                }
            }
        }
        if part.len().map_err(failed)? != total {
            return Err(failed(ServiceError::Transport {
                host: url.host_str().unwrap_or("unknown").into(),
                reason: "response ended before trusted length".into(),
            }));
        }
        Ok(None)
    }

    fn commit_measured(
        &self,
        part: &mut PartialDownload,
        hasher: &mut Option<StreamingHasher>,
        bytes: &[u8],
        total: u64,
        progress: &mut impl FnMut(DownloadProgress),
    ) -> Result<(), ServiceError> {
        if self.cancellation.load(Ordering::Relaxed) {
            return Err(ServiceError::Cancelled);
        }
        let downloaded = part
            .len()?
            .checked_add(bytes.len() as u64)
            .ok_or(ServiceError::ResponseTooLarge)?;
        if downloaded > total {
            return Err(ServiceError::SizeMismatch {
                expected: total,
                actual: downloaded,
            });
        }
        part.file
            .write_all(bytes)
            .map_err(|error| ServiceError::io(&part.path, error))?;
        if let Some(hasher) = hasher {
            hasher.update(bytes);
        }
        progress(DownloadProgress {
            downloaded,
            total: Some(total),
        });
        if self.cancellation.load(Ordering::Relaxed) {
            return Err(ServiceError::Cancelled);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        policy::DownloadPolicy,
        test_server::{TestServer, read_request, read_request_within, write_all},
    };
    use super::*;
    use std::sync::Mutex;

    fn artifact(body: &[u8], urls: Vec<String>) -> Artifact {
        Artifact {
            file_name: "matrix.zip".into(),
            format: crate::domain::release::ArchiveFormat::Zip,
            size: Some(body.len() as u64),
            integrity: Some(Integrity::Sha256(hex::encode(Sha256::digest(body)))),
            urls,
            signature_url: None,
        }
    }
    fn respond(socket: &mut std::net::TcpStream, request: &str, body: &[u8]) {
        let range = request
            .lines()
            .find_map(|line| line.strip_prefix("range: bytes="));
        let (status, headers, start, end) = if let Some(range) = range {
            let (start, end) = range.split_once('-').unwrap();
            let start: usize = start.parse().unwrap();
            let end = if end.is_empty() {
                body.len() - 1
            } else {
                end.parse().unwrap()
            };
            (
                "206 Partial Content",
                format!("Content-Range: bytes {start}-{end}/{}\r\n", body.len()),
                start,
                end,
            )
        } else {
            ("200 OK", String::new(), 0, body.len() - 1)
        };
        let header = format!(
            "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
            end - start + 1
        );
        let _ = write_all(socket, header.as_bytes());
        let _ = write_all(socket, &body[start..=end]);
    }
    async fn measured(
        body: &[u8],
        urls: Vec<String>,
        policy: DownloadPolicy,
    ) -> Result<Vec<u8>, ServiceError> {
        let directory = tempfile::tempdir().unwrap();
        let artifact = artifact(body, urls);
        let downloader = Downloader {
            policy,
            ..Downloader::new(
                reqwest::Client::builder().no_proxy().build().unwrap(),
                directory.path().into(),
                Arc::new(AtomicBool::new(false)),
            )
        };
        let mut part = PartialDownload::open(directory.path(), &artifact).unwrap();
        downloader
            .download_measured(
                &artifact,
                &mut part,
                artifact
                    .urls
                    .iter()
                    .map(|url| reqwest::Url::parse(url).unwrap())
                    .collect(),
                &HashSet::new(),
                &mut |_| {},
            )
            .await?;
        part.file.seek(SeekFrom::Start(0)).unwrap();
        let mut payload = Vec::new();
        part.file.read_to_end(&mut payload).unwrap();
        Ok(payload)
    }
    #[test]
    fn disk_overlap_discards_already_completed_probe_evidence() {
        let mut evidence = ReprobeEvidence::default();
        evidence.record(routes::Sample {
            candidate_index: 1,
            bytes: 65536,
            elapsed: Duration::from_millis(10),
            response_origin: "https://mirror.example".into(),
        });
        evidence.disk_overlap();
        assert!(evidence.best.is_none());
        evidence.record(routes::Sample {
            candidate_index: 2,
            bytes: 65536,
            elapsed: Duration::from_millis(1),
            response_origin: "https://other.example".into(),
        });
        assert!(
            evidence.best.is_none(),
            "a conservatively polluted round never regains evidence"
        );
    }

    #[tokio::test]
    async fn sequential_redirect_into_cooling_origin_stops_without_writing() {
        let final_server = TestServer::start(|mut socket| {
            read_request(&mut socket).unwrap();
            write_all(
                &mut socket,
                b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\nConnection: close\r\n\r\n123456789",
            )
            .unwrap();
        })
        .unwrap();
        let location = format!("http://{}/final", final_server.address());
        let redirect = TestServer::start(move |mut socket| {
            read_request(&mut socket).unwrap();
            write_all(&mut socket, format!("HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes()).unwrap();
        }).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let artifact = artifact(
            b"123456789",
            vec![
                format!("http://{}/a", redirect.address()),
                format!("http://{}/b", final_server.address()),
            ],
        );
        let downloader = Downloader::new(
            reqwest::Client::builder().no_proxy().build().unwrap(),
            directory.path().into(),
            Arc::new(AtomicBool::new(false)),
        );
        let hosts = HashSet::new();
        let mut ledger = policy::CandidateLedger::new(
            artifact
                .urls
                .iter()
                .map(|url| reqwest::Url::parse(url).unwrap())
                .collect(),
            &hosts,
        );
        ledger.cool_origin(1, std::time::Instant::now(), Duration::from_secs(60));
        let url = ledger.urls[0].clone();
        let mut part = PartialDownload::open(directory.path(), &artifact).unwrap();
        let mut hasher = downloader.hash_prefix(&mut part, &artifact).unwrap();
        let mut spent = false;
        let mut state = ReprobeState {
            ledger: &mut ledger,
            direct_hosts: &hosts,
            current: 0,
            spent: &mut spent,
        };
        let result = downloader
            .measured_sequential(
                &downloader.direct_client,
                &url,
                &artifact,
                &mut part,
                &mut hasher,
                false,
                Some(&mut state),
                &mut |_| {},
            )
            .await;
        assert!(
            result.is_err(),
            "redirect into an already cooling origin must not consume the body"
        );
        assert_eq!(part.len().unwrap(), 0);
        assert!(!ledger.can_attempt(0, std::time::Instant::now()));
    }

    #[tokio::test]
    async fn pair_200_downgrades_once_after_workers_stop() {
        let body = Arc::new(vec![17; 33 * 1024 * 1024 + 9]);
        let bytes = body.clone();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let log = requests.clone();
        let server = TestServer::start(move |mut socket| {
            let request = String::from_utf8(read_request(&mut socket).unwrap())
                .unwrap()
                .to_ascii_lowercase();
            log.lock().unwrap().push(request.clone());
            if request.contains("range: bytes=0-1048575") {
                respond(&mut socket, &request, &bytes)
            } else {
                respond(&mut socket, "", &bytes)
            }
        })
        .unwrap();
        assert_eq!(
            measured(
                &body,
                vec![format!("http://{}/a", server.address())],
                DownloadPolicy::MeasuredPairs
            )
            .await
            .unwrap(),
            *body
        );
        let log = requests.lock().unwrap();
        assert_eq!(
            log.iter()
                .filter(|request| request.contains("range: bytes=0-1048575"))
                .count(),
            1
        );
        assert!(
            log.iter()
                .any(|request| request.contains("range: bytes=1048576-\r\n"))
        );
    }
    #[tokio::test]
    async fn formal_failures_share_budget_then_fall_back() {
        let body = Arc::new(vec![11; 33 * 1024 * 1024 + 9]);
        let bytes = body.clone();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let log = requests.clone();
        let server = TestServer::start(move |mut socket| {
            let request = String::from_utf8(read_request(&mut socket).unwrap())
                .unwrap()
                .to_ascii_lowercase();
            log.lock().unwrap().push(request.clone());
            if request.starts_with("get /bad ") {
                let _ = write_all(
                    &mut socket,
                    b"HTTP/1.1 503 Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            } else {
                respond(&mut socket, &request, &bytes)
            }
        })
        .unwrap();
        let base = format!("http://{}", server.address());
        assert_eq!(
            measured(
                &body,
                vec![format!("{base}/bad"), format!("{base}/good")],
                DownloadPolicy::MeasuredPairs
            )
            .await
            .unwrap(),
            *body
        );
        assert_eq!(
            requests
                .lock()
                .unwrap()
                .iter()
                .filter(|request| request.starts_with("get /bad "))
                .count(),
            3
        );
    }

    #[tokio::test]
    async fn sequential_startup_uses_one_byte_and_does_not_wait_for_dead_peer() {
        let body = Arc::new(vec![29; 33 * 1024 * 1024 + 3]);
        let bytes = body.clone();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let log = requests.clone();
        let dead_started = Arc::new(AtomicBool::new(false));
        let started = dead_started.clone();
        let dead_finished = Arc::new(AtomicBool::new(false));
        let finished = dead_finished.clone();
        let formal_before_dead = Arc::new(AtomicBool::new(false));
        let formal = formal_before_dead.clone();
        let server = TestServer::start(move |mut socket| {
            let request = String::from_utf8(read_request(&mut socket).unwrap())
                .unwrap()
                .to_ascii_lowercase();
            log.lock().unwrap().push(request.clone());
            if request.starts_with("get /dead ") {
                started.store(true, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(500));
                finished.store(true, Ordering::SeqCst);
                return;
            }
            if request.contains("range: bytes=0-0\r\n")
                || request.contains("range: bytes=0-65535\r\n")
            {
                let deadline = std::time::Instant::now() + Duration::from_secs(2);
                while !started.load(Ordering::SeqCst) {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "peer probe must start concurrently"
                    );
                    std::thread::yield_now();
                }
            } else {
                formal.store(!finished.load(Ordering::SeqCst), Ordering::SeqCst);
            }
            respond(&mut socket, &request, &bytes);
        })
        .unwrap();
        let base = format!("http://{}", server.address());
        let directory = tempfile::tempdir().unwrap();
        let artifact = artifact(&body, vec![format!("{base}/good"), format!("{base}/dead")]);
        let downloader = Downloader {
            policy: DownloadPolicy::MeasuredSequential,
            ..Downloader::new(
                reqwest::Client::builder().no_proxy().build().unwrap(),
                directory.path().into(),
                Arc::new(AtomicBool::new(false)),
            )
        };
        let mut part = PartialDownload::open(directory.path(), &artifact).unwrap();
        downloader
            .download_measured(
                &artifact,
                &mut part,
                artifact
                    .urls
                    .iter()
                    .map(|url| reqwest::Url::parse(url).unwrap())
                    .collect(),
                &HashSet::from(["127.0.0.1".into()]),
                &mut |_| {},
            )
            .await
            .unwrap();
        let log = requests.lock().unwrap();
        assert!(
            log.iter()
                .any(|request| request.contains("range: bytes=0-0\r\n")),
            "cold startup must issue Legacy one-byte probes"
        );
        assert!(
            !log.iter()
                .any(|request| request.contains("range: bytes=0-65535\r\n")),
            "healthy download must not pay for throughput samples"
        );
        assert!(
            formal_before_dead.load(Ordering::SeqCst),
            "formal transfer must begin without waiting for the losing peer"
        );
        assert_eq!(downloader.observations.reprobes.load(Ordering::Relaxed), 0);
        assert_eq!(downloader.observations.switches.load(Ordering::Relaxed), 0);
        part.file.seek(SeekFrom::Start(0)).unwrap();
        let mut result = Vec::new();
        part.file.read_to_end(&mut result).unwrap();
        assert_eq!(result, *body);
    }

    #[tokio::test]
    async fn old_startup_complete_samples_rank_body_rate_before_formal_transfer() {
        let body = Arc::new(vec![29; 33 * 1024 * 1024 + 3]);
        let bytes = body.clone();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let log = requests.clone();
        let server = TestServer::start(move |mut socket| {
            let request = String::from_utf8(read_request(&mut socket).unwrap())
                .unwrap()
                .to_ascii_lowercase();
            log.lock().unwrap().push(request.clone());
            if request.starts_with("get /slow ") && request.contains("range: bytes=0-65535") {
                std::thread::sleep(Duration::from_millis(200));
            }
            respond(&mut socket, &request, &bytes);
        })
        .unwrap();
        let directory = tempfile::tempdir().unwrap();
        let base = format!("http://{}", server.address());
        let artifact = artifact(&body, vec![format!("{base}/slow"), format!("{base}/fast")]);
        let downloader = Downloader {
            policy: DownloadPolicy::MeasuredSequentialOldStartup,
            ..Downloader::new(
                reqwest::Client::builder().no_proxy().build().unwrap(),
                directory.path().into(),
                Arc::new(AtomicBool::new(false)),
            )
        };
        let mut part = PartialDownload::open(directory.path(), &artifact).unwrap();
        downloader
            .download_measured(
                &artifact,
                &mut part,
                artifact
                    .urls
                    .iter()
                    .map(|url| reqwest::Url::parse(url).unwrap())
                    .collect(),
                &HashSet::from(["127.0.0.1".into()]),
                &mut |_| {},
            )
            .await
            .unwrap();
        let log = requests.lock().unwrap();
        assert_eq!(
            log.iter()
                .filter(|request| request.contains("range: bytes=0-65535"))
                .count(),
            2
        );
        let formal = log
            .iter()
            .find(|request| !request.contains("range: bytes=0-65535"))
            .unwrap();
        assert!(
            formal.starts_with("get /fast "),
            "complete body rate must select fast source"
        );
        part.file.seek(SeekFrom::Start(0)).unwrap();
        let mut payload = Vec::new();
        part.file.read_to_end(&mut payload).unwrap();
        assert_eq!(payload, *body);
    }

    #[tokio::test]
    async fn trickle_reprobes_once_without_idle_timeout() {
        use std::sync::atomic::AtomicUsize;
        let body = Arc::new(vec![41; 34 * 1024 * 1024 + 7]);
        let bytes = body.clone();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let log = requests.clone();
        let samples = Arc::new(AtomicUsize::new(0));
        let count = samples.clone();
        let server = TestServer::start(move |mut socket| {
            let request = String::from_utf8(read_request(&mut socket).unwrap())
                .unwrap()
                .to_ascii_lowercase();
            log.lock().unwrap().push(request.clone());
            let sample = request.contains("range: bytes=0-65535");
            if request.starts_with("get /fast ") {
                if request.contains("range: bytes=0-0\r\n") {
                    std::thread::sleep(Duration::from_millis(150));
                }
                if sample && count.fetch_add(1, Ordering::SeqCst) == 0 {
                    std::thread::sleep(Duration::from_millis(150));
                }
                respond(&mut socket, &request, &bytes);
            } else if sample {
                respond(&mut socket, &request, &bytes);
            } else {
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    bytes.len()
                );
                let _ = write_all(&mut socket, header.as_bytes());
                let started = std::time::Instant::now();
                let deadline = started + Duration::from_secs(26);
                while std::time::Instant::now() < deadline {
                    // The accepted switch case deliberately leaves a network-only sampling
                    // interval. A chunk/disk write overlapping a probe invalidates that sample.
                    if (Duration::from_secs(19)..Duration::from_secs(23))
                        .contains(&started.elapsed())
                    {
                        std::thread::sleep(Duration::from_millis(20));
                        continue;
                    }
                    if write_all(&mut socket, &vec![41; 1024]).is_err() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        })
        .unwrap();
        let directory = tempfile::tempdir().unwrap();
        let base = format!("http://{}", server.address());
        let artifact = artifact(&body, vec![format!("{base}/slow"), format!("{base}/fast")]);
        let downloader = Downloader {
            policy: DownloadPolicy::MeasuredSequential,
            ..Downloader::new(
                reqwest::Client::builder().no_proxy().build().unwrap(),
                directory.path().into(),
                Arc::new(AtomicBool::new(false)),
            )
        };
        let mut part = PartialDownload::open(directory.path(), &artifact).unwrap();
        downloader
            .download_measured(
                &artifact,
                &mut part,
                artifact
                    .urls
                    .iter()
                    .map(|url| reqwest::Url::parse(url).unwrap())
                    .collect(),
                &HashSet::from(["127.0.0.1".into()]),
                &mut |_| {},
            )
            .await
            .unwrap();
        let log = requests.lock().unwrap();
        assert_eq!(
            samples.load(Ordering::SeqCst),
            1,
            "one throughput reprobe; startup only probes one byte"
        );
        assert_eq!(downloader.observations.reprobes.load(Ordering::Relaxed), 1);
        assert_eq!(downloader.observations.switches.load(Ordering::Relaxed), 1);
        let resumed = log
            .iter()
            .find(|request| {
                request.starts_with("get /fast ")
                    && !request.contains("range: bytes=0-65535")
                    && !request.contains("range: bytes=0-0\r\n")
            })
            .unwrap();
        assert!(
            resumed.contains("range: bytes="),
            "switch must retain committed prefix"
        );
        assert_eq!(
            log.iter()
                .filter(|request| request.starts_with("get /slow ")
                    && !request.contains("range: bytes=0-65535")
                    && !request.contains("range: bytes=0-0\r\n"))
                .count(),
            1
        );
        assert!(server.maximum() <= 3);
    }

    #[tokio::test]
    async fn tight_window_reprobes_before_slow_start_finishes() {
        use std::time::Instant;
        let body = Arc::new(vec![31u8; 36 * 1024 * 1024 + 17]);
        let bytes = body.clone();
        let server = TestServer::start(move |mut socket| {
            let request = String::from_utf8(read_request(&mut socket).unwrap())
                .unwrap()
                .to_ascii_lowercase();
            let range = request
                .lines()
                .find_map(|line| line.strip_prefix("range: bytes="))
                .map(str::to_owned);
            let sample = matches!(range.as_deref(), Some("0-0" | "0-65535"));
            if request.starts_with("get /slow ") {
                if sample {
                    respond(&mut socket, &request, &bytes);
                    return;
                }
                // Slow start: one 64KiB chunk per second until 18s, then send the rest fast.
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    bytes.len()
                );
                if write_all(&mut socket, header.as_bytes()).is_err() {
                    return;
                }
                let began = Instant::now();
                for (index, chunk) in bytes.chunks(65536).enumerate() {
                    if index > 0 && began.elapsed() < Duration::from_secs(18) {
                        std::thread::sleep(Duration::from_secs(1));
                    }
                    if write_all(&mut socket, chunk).is_err() {
                        return;
                    }
                }
                return;
            }
            // Keep the ordering probe deterministic: /slow must be the started route.
            if range.as_deref() == Some("0-0") {
                std::thread::sleep(Duration::from_millis(150));
            }
            respond(&mut socket, &request, &bytes);
        })
        .unwrap();
        let directory = tempfile::tempdir().unwrap();
        let base = format!("http://{}", server.address());
        let artifact = artifact(&body, vec![format!("{base}/slow"), format!("{base}/fast")]);
        let downloader = Downloader {
            policy: DownloadPolicy::MeasuredSequentialTightWindow,
            ..Downloader::new(
                reqwest::Client::builder().no_proxy().build().unwrap(),
                directory.path().into(),
                Arc::new(AtomicBool::new(false)),
            )
        };
        let mut part = PartialDownload::open(directory.path(), &artifact).unwrap();
        let started = Instant::now();
        downloader
            .download_measured(
                &artifact,
                &mut part,
                artifact
                    .urls
                    .iter()
                    .map(|url| reqwest::Url::parse(url).unwrap())
                    .collect(),
                &HashSet::from(["127.0.0.1".into()]),
                &mut |_| {},
            )
            .await
            .unwrap();
        let elapsed = started.elapsed();
        let reprobes = downloader.observations.reprobes.load(Ordering::Relaxed);
        let switches = downloader.observations.switches.load(Ordering::Relaxed);
        assert_eq!(
            reprobes, 1,
            "tight window must reprobe before the 18s slow start finishes (elapsed {elapsed:?})"
        );
        assert!(
            switches <= reprobes,
            "switches {switches} exceed reprobes {reprobes}"
        );
        assert!(elapsed < Duration::from_secs(20), "elapsed {elapsed:?}");
        part.file.seek(SeekFrom::Start(0)).unwrap();
        let mut payload = Vec::new();
        part.file.read_to_end(&mut payload).unwrap();
        assert_eq!(payload, *body);
    }

    #[tokio::test]
    async fn eta_gate_reprobes_below_byte_threshold_with_long_eta() {
        use std::time::Instant;
        let body = Arc::new(vec![31u8; 20 * 1024 * 1024 + 17]);
        let bytes = body.clone();
        let slow_started = std::sync::Mutex::new(None::<Instant>);
        let server = TestServer::start(move |mut socket| {
            let request = String::from_utf8(read_request(&mut socket).unwrap())
                .unwrap()
                .to_ascii_lowercase();
            let range = request
                .lines()
                .find_map(|line| line.strip_prefix("range: bytes="));
            let sample = matches!(range, Some("0-0" | "0-65535"));
            if request.starts_with("get /fast ") {
                // Delay only the one-byte ordering probe so /slow wins startup.
                if range == Some("0-0") {
                    std::thread::sleep(Duration::from_millis(150));
                }
                respond(&mut socket, &request, &bytes);
                return;
            }
            // /slow: samples stay fast; the formal transfer trickles like RecoverableSlow.
            if sample {
                respond(&mut socket, &request, &bytes);
                return;
            }
            // A shared start keeps retries aligned to one absolute schedule: a fallback
            // after the 21s mirror idle deadline still finishes the body at ~27s.
            let began = *slow_started.lock().unwrap().get_or_insert_with(Instant::now);
            let (start, end) = match range {
                Some(range) => {
                    let (start, end) = range.split_once('-').unwrap();
                    let start: usize = start.parse().unwrap();
                    let end = if end.is_empty() {
                        bytes.len() - 1
                    } else {
                        end.parse::<usize>().unwrap().min(bytes.len() - 1)
                    };
                    (start, end)
                }
                None => (0, bytes.len() - 1),
            };
            let length = end - start + 1;
            let header = if range.is_some() {
                format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n",
                    bytes.len()
                )
            } else {
                format!("HTTP/1.1 200 OK\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n")
            };
            if write_all(&mut socket, header.as_bytes()).is_err() {
                return;
            }
            for (index, chunk) in bytes[start..=end].chunks(65536).enumerate() {
                // Write-free network-only window covers the two-window (20s) reevaluation.
                while (Duration::from_secs(14)..Duration::from_secs(23)).contains(&began.elapsed()) {
                    std::thread::sleep(Duration::from_millis(10));
                }
                if began.elapsed() < Duration::from_secs(27) && index > 0 {
                    std::thread::sleep(Duration::from_secs(1));
                }
                if write_all(&mut socket, chunk).is_err() {
                    break;
                }
            }
        })
        .unwrap();
        let directory = tempfile::tempdir().unwrap();
        let base = format!("http://{}", server.address());
        let artifact = artifact(&body, vec![format!("{base}/slow"), format!("{base}/fast")]);
        let downloader = Downloader {
            policy: DownloadPolicy::MeasuredSequentialEtaGate,
            ..Downloader::new(
                reqwest::Client::builder().no_proxy().build().unwrap(),
                directory.path().into(),
                Arc::new(AtomicBool::new(false)),
            )
        };
        let mut part = PartialDownload::open(directory.path(), &artifact).unwrap();
        let started = Instant::now();
        downloader
            .download_measured(
                &artifact,
                &mut part,
                artifact
                    .urls
                    .iter()
                    .map(|url| reqwest::Url::parse(url).unwrap())
                    .collect(),
                &HashSet::from(["127.0.0.1".into()]),
                &mut |_| {},
            )
            .await
            .unwrap();
        let elapsed = started.elapsed();
        let reprobes = downloader.observations.reprobes.load(Ordering::Relaxed);
        let switches = downloader.observations.switches.load(Ordering::Relaxed);
        assert_eq!(
            reprobes, 1,
            "eta gate must reprobe below 32MiB when ETA >= 60s (elapsed {elapsed:?})"
        );
        assert!(
            switches <= 1,
            "switches {switches} exceed reprobes {reprobes}"
        );
        assert!(elapsed < Duration::from_secs(23), "elapsed {elapsed:?}");
        part.file.seek(SeekFrom::Start(0)).unwrap();
        let mut payload = Vec::new();
        part.file.read_to_end(&mut payload).unwrap();
        assert_eq!(payload, *body);
    }

    #[tokio::test]
    async fn tight_eta_gate_reprobes_at_tight_window_below_byte_threshold() {
        use std::time::Instant;
        let body = Arc::new(vec![31u8; 20 * 1024 * 1024 + 17]);
        let bytes = body.clone();
        let slow_started = std::sync::Mutex::new(None::<Instant>);
        let server = TestServer::start(move |mut socket| {
            let request = String::from_utf8(read_request(&mut socket).unwrap())
                .unwrap()
                .to_ascii_lowercase();
            let range = request
                .lines()
                .find_map(|line| line.strip_prefix("range: bytes="));
            let sample = matches!(range, Some("0-0" | "0-65535"));
            if request.starts_with("get /fast ") {
                // Delay the samples so /slow wins the initial throughput ranking.
                if matches!(range, Some("0-0" | "0-65535")) {
                    std::thread::sleep(Duration::from_millis(150));
                }
                respond(&mut socket, &request, &bytes);
                return;
            }
            // /slow: samples stay fast; the formal transfer trickles like RecoverableSlow.
            if sample {
                respond(&mut socket, &request, &bytes);
                return;
            }
            // A shared start keeps retries aligned to one absolute schedule: a fallback
            // after the 21s mirror idle deadline still finishes the body at ~27s.
            let began = *slow_started.lock().unwrap().get_or_insert_with(Instant::now);
            let (start, end) = match range {
                Some(range) => {
                    let (start, end) = range.split_once('-').unwrap();
                    let start: usize = start.parse().unwrap();
                    let end = if end.is_empty() {
                        bytes.len() - 1
                    } else {
                        end.parse::<usize>().unwrap().min(bytes.len() - 1)
                    };
                    (start, end)
                }
                None => (0, bytes.len() - 1),
            };
            let length = end - start + 1;
            let header = if range.is_some() {
                format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n",
                    bytes.len()
                )
            } else {
                format!("HTTP/1.1 200 OK\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n")
            };
            if write_all(&mut socket, header.as_bytes()).is_err() {
                return;
            }
            for (index, chunk) in bytes[start..=end].chunks(65536).enumerate() {
                // Write-free network-only window covers both the 15s tight reevaluation and
                // the 20s two-window baseline so this fixture can serve either policy.
                while (Duration::from_secs(14)..Duration::from_secs(23)).contains(&began.elapsed()) {
                    std::thread::sleep(Duration::from_millis(10));
                }
                if began.elapsed() < Duration::from_secs(27) && index > 0 {
                    std::thread::sleep(Duration::from_secs(1));
                }
                if write_all(&mut socket, chunk).is_err() {
                    break;
                }
            }
        })
        .unwrap();
        let directory = tempfile::tempdir().unwrap();
        let base = format!("http://{}", server.address());
        let artifact = artifact(&body, vec![format!("{base}/slow"), format!("{base}/fast")]);
        let downloader = Downloader {
            policy: DownloadPolicy::MeasuredSequentialTightEtaGate,
            ..Downloader::new(
                reqwest::Client::builder().no_proxy().build().unwrap(),
                directory.path().into(),
                Arc::new(AtomicBool::new(false)),
            )
        };
        let mut part = PartialDownload::open(directory.path(), &artifact).unwrap();
        let started = Instant::now();
        downloader
            .download_measured(
                &artifact,
                &mut part,
                artifact
                    .urls
                    .iter()
                    .map(|url| reqwest::Url::parse(url).unwrap())
                    .collect(),
                &HashSet::from(["127.0.0.1".into()]),
                &mut |_| {},
            )
            .await
            .unwrap();
        let elapsed = started.elapsed();
        let reprobes = downloader.observations.reprobes.load(Ordering::Relaxed);
        let switches = downloader.observations.switches.load(Ordering::Relaxed);
        assert_eq!(
            reprobes, 1,
            "tight+eta gate must reprobe below 32MiB when ETA >= 60s (elapsed {elapsed:?})"
        );
        assert!(
            switches <= 1,
            "switches {switches} exceed reprobes {reprobes}"
        );
        assert!(
            elapsed < Duration::from_secs(17),
            "tight+eta gate must reevaluate at the 15s window, not the 20s baseline (elapsed {elapsed:?})"
        );
        part.file.seek(SeekFrom::Start(0)).unwrap();
        let mut payload = Vec::new();
        part.file.read_to_end(&mut payload).unwrap();
        assert_eq!(payload, *body);
    }

    #[tokio::test]
    async fn combo_switches_between_official_cdns_when_no_accelerator_is_present() {
        use std::time::Instant;
        let body = Arc::new(vec![93u8; 20 * 1024 * 1024 + 17]);
        let bytes = body.clone();
        let slow_started = std::sync::Mutex::new(None::<Instant>);
        let server = TestServer::start(move |mut socket| {
            let request = String::from_utf8(read_request(&mut socket).unwrap())
                .unwrap()
                .to_ascii_lowercase();
            let range = request
                .lines()
                .find_map(|line| line.strip_prefix("range: bytes="));
            if request.starts_with("get /official-alt ") {
                // Delay only the one-byte ordering probe so the primary CDN wins startup.
                if range == Some("0-0") {
                    std::thread::sleep(Duration::from_millis(150));
                }
                respond(&mut socket, &request, &bytes);
                return;
            }
            // The primary CDN: samples stay fast; the formal transfer trickles below the
            // slow threshold until the 15s reevaluation, then finishes fast if no switch.
            if matches!(range, Some("0-0" | "0-65535")) {
                respond(&mut socket, &request, &bytes);
                return;
            }
            let began = *slow_started.lock().unwrap().get_or_insert_with(Instant::now);
            let (start, end) = match range {
                Some(range) => {
                    let (start, end) = range.split_once('-').unwrap();
                    let start: usize = start.parse().unwrap();
                    let end = if end.is_empty() {
                        bytes.len() - 1
                    } else {
                        end.parse::<usize>().unwrap().min(bytes.len() - 1)
                    };
                    (start, end)
                }
                None => (0, bytes.len() - 1),
            };
            let length = end - start + 1;
            let header = if range.is_some() {
                format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n",
                    bytes.len()
                )
            } else {
                format!("HTTP/1.1 200 OK\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n")
            };
            if write_all(&mut socket, header.as_bytes()).is_err() {
                return;
            }
            for (index, chunk) in bytes[start..=end].chunks(65536).enumerate() {
                // Write-free window spans the 15s reevaluation so only a switch can make
                // the download finish before the fallback completion at ~20s.
                while (Duration::from_secs(14)..Duration::from_secs(17)).contains(&began.elapsed()) {
                    std::thread::sleep(Duration::from_millis(10));
                }
                if began.elapsed() < Duration::from_secs(20) && index > 0 {
                    std::thread::sleep(Duration::from_secs(1));
                }
                if write_all(&mut socket, chunk).is_err() {
                    break;
                }
            }
        })
        .unwrap();
        let directory = tempfile::tempdir().unwrap();
        let base = format!("http://{}", server.address());
        let artifact = artifact(
            &body,
            vec![format!("{base}/official"), format!("{base}/official-alt")],
        );
        let downloader = Downloader {
            policy: DownloadPolicy::MeasuredSequentialTightEtaGate,
            ..Downloader::new(
                reqwest::Client::builder().no_proxy().build().unwrap(),
                directory.path().into(),
                Arc::new(AtomicBool::new(false)),
            )
        };
        let mut part = PartialDownload::open(directory.path(), &artifact).unwrap();
        let started = Instant::now();
        downloader
            .download_measured(
                &artifact,
                &mut part,
                artifact
                    .urls
                    .iter()
                    .map(|url| reqwest::Url::parse(url).unwrap())
                    .collect(),
                &HashSet::new(),
                &mut |_| {},
            )
            .await
            .unwrap();
        let elapsed = started.elapsed();
        let reprobes = downloader.observations.reprobes.load(Ordering::Relaxed);
        let switches = downloader.observations.switches.load(Ordering::Relaxed);
        assert_eq!(
            reprobes, 1,
            "a slow official CDN must trigger the reevaluation (elapsed {elapsed:?})"
        );
        assert_eq!(
            switches, 1,
            "the faster official CDN must replace the slow one (elapsed {elapsed:?})"
        );
        assert!(
            elapsed < Duration::from_secs(24),
            "a successful switch must beat the slow source's completion (elapsed {elapsed:?})"
        );
        part.file.seek(SeekFrom::Start(0)).unwrap();
        let mut payload = Vec::new();
        part.file.read_to_end(&mut payload).unwrap();
        assert_eq!(payload, *body);
    }

    #[tokio::test]
    async fn cancel_during_reprobe_never_falls_back() {
        async fn exercise(policy: DownloadPolicy) {
            let cancellation = Arc::new(AtomicBool::new(false));
            let signal = cancellation.clone();
            let seen = Arc::new(Mutex::new(Vec::new()));
            let log = seen.clone();
            let connections = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let accepted = connections.clone();
            let body = vec![47; 34 * 1024 * 1024];
            let total = body.len();
            let server = TestServer::start(move |mut socket| {
                // The main transfer owns the first connection; any later one is the
                // reprobe sample. Signal cancellation on accept because a loaded runner
                // can delay the sample's header write past any fixture read deadline.
                let ordinal = accepted.fetch_add(1, Ordering::SeqCst);
                if ordinal > 0 {
                    signal.store(true, Ordering::SeqCst);
                    return;
                }
                let request = String::from_utf8(
                    read_request_within(&mut socket, Duration::from_secs(10))
                        .expect("the main transfer must send its request"),
                )
                .unwrap()
                .to_ascii_lowercase();
                log.lock().unwrap().push(request.clone());
                assert!(request.starts_with("get /original "));
                let header = if request.contains("range: bytes=0-1048575") {
                    format!("HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-1048575/{total}\r\nContent-Length: 1048576\r\nConnection: close\r\n\r\n")
                } else {
                    format!("HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nConnection: close\r\n\r\n")
                };
                let _ = write_all(&mut socket, header.as_bytes());
                let deadline = std::time::Instant::now() + Duration::from_secs(25);
                while std::time::Instant::now() < deadline && !signal.load(Ordering::SeqCst) {
                    if write_all(&mut socket, &[47; 1024]).is_err() { break; }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }).unwrap();
            let directory = tempfile::tempdir().unwrap();
            let base = format!("http://{}", server.address());
            let artifact = artifact(
                &body,
                vec![
                    format!("{base}/original"),
                    format!("{base}/alternative"),
                    format!("{base}/forbidden"),
                ],
            );
            let downloader = Downloader {
                policy,
                ..Downloader::new(
                    reqwest::Client::builder().no_proxy().build().unwrap(),
                    directory.path().into(),
                    cancellation,
                )
            };
            let mut part = PartialDownload::open(directory.path(), &artifact).unwrap();
            let mut hasher = downloader.hash_prefix(&mut part, &artifact).unwrap();
            let hosts = HashSet::from(["127.0.0.1".into()]);
            let mut ledger = policy::CandidateLedger::new(
                artifact
                    .urls
                    .iter()
                    .map(|url| reqwest::Url::parse(url).unwrap())
                    .collect(),
                &hosts,
            );
            // A retired candidate must not be revived by the single reevaluation.
            ledger.retire(2);
            let url = ledger.urls[0].clone();
            let mut spent = false;
            let mut state = ReprobeState {
                ledger: &mut ledger,
                direct_hosts: &hosts,
                current: 0,
                spent: &mut spent,
            };
            let result = if policy == DownloadPolicy::MeasuredPairs {
                downloader
                    .measured_candidate(
                        &downloader.direct_client,
                        &url,
                        &artifact,
                        &mut part,
                        &mut hasher,
                        true,
                        &mut state,
                        &mut |_| {},
                    )
                    .await
            } else {
                downloader
                    .measured_sequential(
                        &downloader.direct_client,
                        &url,
                        &artifact,
                        &mut part,
                        &mut hasher,
                        true,
                        Some(&mut state),
                        &mut |_| {},
                    )
                    .await
            };
            assert!(matches!(
                result,
                Err(segments::SegmentError::Failed(ServiceError::Cancelled))
            ));
            assert!(spent);
            assert_eq!(
                connections.load(Ordering::SeqCst),
                2,
                "the main transfer plus exactly one reprobe connection, no fallback"
            );
            let requests = seen.lock().unwrap();
            assert_eq!(
                requests.len(),
                1,
                "cancellation on connect lets only the main transfer send a request: {requests:?}"
            );
            assert!(requests[0].starts_with("get /original "));
            assert!(part.len().unwrap() < 1024 * 1024);
            assert!(server.maximum() <= 3);
        }
        tokio::join!(
            exercise(DownloadPolicy::MeasuredSequential),
            exercise(DownloadPolicy::MeasuredPairs)
        );
    }

    #[tokio::test]
    async fn completed_reprobe_cooling_precedes_next_admission() {
        use routes::{SampleOutcome, SamplingRound};
        let server = TestServer::start(|mut socket| {
            let request = String::from_utf8(read_request(&mut socket).unwrap()).unwrap();
            assert!(request.starts_with("GET /limited "));
            write_all(&mut socket,b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 60\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
        }).unwrap();
        let urls = vec![
            reqwest::Url::parse(&format!("http://{}/current", server.address())).unwrap(),
            reqwest::Url::parse(&format!("http://{}/limited", server.address())).unwrap(),
        ];
        let mut ledger = policy::CandidateLedger::new(urls, &HashSet::new());
        let downloader = Downloader::new(
            reqwest::Client::builder().no_proxy().build().unwrap(),
            PathBuf::new(),
            Arc::new(AtomicBool::new(false)),
        );
        let mut round = SamplingRound::new(33554432, 2, Duration::from_secs(1));
        round.admit(
            &downloader.direct_client,
            1,
            ledger.urls[1].clone(),
            &downloader.cancellation,
        );
        let outcome = round.next().await.unwrap();
        assert!(matches!(
            outcome,
            SampleOutcome::Unmeasured {
                retry_after: Some(_),
                ..
            }
        ));
        let hosts = HashSet::new();
        let mut spent = true;
        let mut state = ReprobeState {
            ledger: &mut ledger,
            direct_hosts: &hosts,
            current: 0,
            spent: &mut spent,
        };
        let result = state.consume_sample(outcome, &mut round);
        assert!(
            matches!(result, Err(segments::SegmentError::Cooling)),
            "current-origin cooldown must stop transfer before admission or switch"
        );
        assert!(!state.ledger.can_attempt(0, std::time::Instant::now()));
    }

    #[tokio::test]
    async fn reprobe_retry_after_stops_requested_alias_peer() {
        let total = 36 * 1024 * 1024;
        let rejected = Arc::new(AtomicBool::new(false));
        let signal = rejected.clone();
        let disconnected = Arc::new(AtomicBool::new(false));
        let closed = disconnected.clone();
        let final_server = TestServer::start(move |mut socket| {
            let request = String::from_utf8(read_request(&mut socket).unwrap()).unwrap();
            if request.starts_with("GET /reject ") {
                std::thread::sleep(Duration::from_millis(100));
                write_all(&mut socket, b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 60\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
                signal.store(true, Ordering::SeqCst);
            } else {
                // No response headers yet: only its requested origin is known to the sampler.
                socket.set_read_timeout(Some(Duration::from_millis(100))).unwrap();
                let deadline = std::time::Instant::now() + Duration::from_secs(3);
                while std::time::Instant::now() < deadline {
                    if socket.peek(&mut [0]).is_ok_and(|read| read == 0) {
                        closed.store(true, Ordering::SeqCst);
                        break;
                    }
                }
            }
        }).unwrap();
        let final_address = final_server.address();
        let redirects = TestServer::start(move |mut socket| {
            let request = String::from_utf8(read_request(&mut socket).unwrap()).unwrap();
            let path = if request.starts_with("GET /reject ") { "reject" } else { "peer" };
            write_all(&mut socket, format!("HTTP/1.1 302 Found\r\nLocation: http://{final_address}/{path}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes()).unwrap();
        }).unwrap();
        let slow = TestServer::start(move |mut socket| {
            read_request(&mut socket).unwrap();
            let _ = write_all(
                &mut socket,
                format!("HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nConnection: close\r\n\r\n")
                    .as_bytes(),
            );
            let deadline = std::time::Instant::now() + Duration::from_secs(25);
            while std::time::Instant::now() < deadline {
                if write_all(&mut socket, &[17; 65536]).is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_secs(1));
            }
        })
        .unwrap();
        let directory = tempfile::tempdir().unwrap();
        let artifact = artifact(
            &vec![17; total],
            vec![
                format!("http://{}/a", slow.address()),
                format!("http://{}/reject", redirects.address()),
                format!("http://{}/peer", redirects.address()),
            ],
        );
        let downloader = Downloader::new(
            reqwest::Client::builder().no_proxy().build().unwrap(),
            directory.path().into(),
            Arc::new(AtomicBool::new(false)),
        );
        let mut part = PartialDownload::open(directory.path(), &artifact).unwrap();
        let mut hasher = downloader.hash_prefix(&mut part, &artifact).unwrap();
        let hosts = HashSet::from(["127.0.0.1".into()]);
        let mut ledger = policy::CandidateLedger::new(
            artifact
                .urls
                .iter()
                .map(|url| reqwest::Url::parse(url).unwrap())
                .collect(),
            &hosts,
        );
        let url = ledger.urls[0].clone();
        let mut spent = false;
        let mut state = ReprobeState {
            ledger: &mut ledger,
            direct_hosts: &hosts,
            current: 0,
            spent: &mut spent,
        };
        let cancellation = downloader.cancellation_token();
        let observer = async {
            let rejected_in_time = tokio::time::timeout(Duration::from_secs(23), async {
                while !rejected.load(Ordering::SeqCst) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .is_ok();
            tokio::time::sleep(Duration::from_millis(400)).await;
            let stopped = disconnected.load(Ordering::SeqCst);
            cancellation.store(true, Ordering::SeqCst);
            (rejected_in_time, stopped)
        };
        let mut progress = |_| {};
        let (result, (rejected_in_time, stopped)) = tokio::join!(
            downloader.measured_sequential(
                &downloader.direct_client,
                &url,
                &artifact,
                &mut part,
                &mut hasher,
                true,
                Some(&mut state),
                &mut progress,
            ),
            observer
        );
        assert!(matches!(
            result,
            Err(segments::SegmentError::Failed(ServiceError::Cancelled))
        ));
        assert!(spent && rejected_in_time);
        assert!(
            stopped,
            "Retry-After must drop the known requested-origin peer before its 1.5s deadline"
        );
    }

    #[tokio::test]
    async fn no_better_sample_keeps_original_response_and_spends_reprobe() {
        use std::sync::atomic::AtomicUsize;
        let body = Arc::new(vec![89; 34 * 1024 * 1024 + 7]);
        let bytes = body.clone();
        let samples = Arc::new(AtomicUsize::new(0));
        let count = samples.clone();
        let formal = Arc::new(AtomicUsize::new(0));
        let requests = formal.clone();
        let server = TestServer::start(move |mut socket| {
            let request = String::from_utf8(read_request(&mut socket).unwrap())
                .unwrap()
                .to_ascii_lowercase();
            if request.contains("range: bytes=0-0\r\n") {
                if request.starts_with("get /alternative ") {
                    std::thread::sleep(Duration::from_millis(150));
                }
                respond(&mut socket, &request, &bytes);
                return;
            }
            if request.starts_with("get /alternative ") {
                assert!(
                    request.contains("range: bytes=0-65535"),
                    "unmeasured alternative must not replace the original response"
                );
                count.fetch_add(1, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(1700));
                return;
            }
            if request.contains("range: bytes=0-65535") {
                respond(&mut socket, &request, &bytes);
                return;
            }
            requests.fetch_add(1, Ordering::SeqCst);
            write_all(
                &mut socket,
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    bytes.len()
                )
                .as_bytes(),
            )
            .unwrap();
            let started = std::time::Instant::now();
            let mut sent = 0;
            while started.elapsed() < Duration::from_secs(23) {
                if write_all(&mut socket, &bytes[sent..sent + 1024]).is_err() {
                    return;
                }
                sent += 1024;
                std::thread::sleep(Duration::from_millis(100));
            }
            let _ = write_all(&mut socket, &bytes[sent..]);
        })
        .unwrap();
        let directory = tempfile::tempdir().unwrap();
        let base = format!("http://{}", server.address());
        let artifact = artifact(
            &body,
            vec![format!("{base}/original"), format!("{base}/alternative")],
        );
        let downloader = Downloader {
            policy: DownloadPolicy::MeasuredSequential,
            ..Downloader::new(
                reqwest::Client::builder().no_proxy().build().unwrap(),
                directory.path().into(),
                Arc::new(AtomicBool::new(false)),
            )
        };
        let mut part = PartialDownload::open(directory.path(), &artifact).unwrap();
        downloader
            .download_measured(
                &artifact,
                &mut part,
                artifact
                    .urls
                    .iter()
                    .map(|url| reqwest::Url::parse(url).unwrap())
                    .collect(),
                &HashSet::from(["127.0.0.1".into()]),
                &mut |_| {},
            )
            .await
            .unwrap();
        assert_eq!(formal.load(Ordering::SeqCst), 1);
        assert_eq!(
            samples.load(Ordering::SeqCst),
            1,
            "only the sole unmeasured throughput reprobe"
        );
        assert_eq!(downloader.observations.reprobes.load(Ordering::Relaxed), 1);
        assert_eq!(downloader.observations.switches.load(Ordering::Relaxed), 0);
        part.file.seek(SeekFrom::Start(0)).unwrap();
        let mut result = Vec::new();
        part.file.read_to_end(&mut result).unwrap();
        assert_eq!(result, *body);
    }

    #[tokio::test]
    async fn combo_retries_an_unmeasured_candidate_with_a_longer_budget() {
        use std::sync::atomic::AtomicUsize;
        let body = Arc::new(vec![91; 20 * 1024 * 1024 + 7]);
        let bytes = body.clone();
        let samples = Arc::new(AtomicUsize::new(0));
        let count = samples.clone();
        let server = TestServer::start(move |mut socket| {
            let request = String::from_utf8(read_request(&mut socket).unwrap())
                .unwrap()
                .to_ascii_lowercase();
            let range = request
                .lines()
                .find_map(|line| line.strip_prefix("range: bytes="));
            if request.starts_with("get /alternative ") {
                if range == Some("0-65535") {
                    match count.fetch_add(1, Ordering::SeqCst) {
                        0 => {
                            // Startup: leave this candidate unmeasured so /original starts.
                            write_all(&mut socket, b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
                            return;
                        }
                        1 => {
                            // The first reevaluation must end without a complete sample.
                            std::thread::sleep(Duration::from_millis(1800));
                            return;
                        }
                        _ => {
                            // The retry succeeds only with the longer sampling window.
                            std::thread::sleep(Duration::from_millis(1800));
                        }
                    }
                }
                respond(&mut socket, &request, &bytes);
                return;
            }
            if range == Some("0-65535") {
                respond(&mut socket, &request, &bytes);
                return;
            }
            write_all(
                &mut socket,
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    bytes.len()
                )
                .as_bytes(),
            )
            .unwrap();
            let started = std::time::Instant::now();
            let mut sent = 0;
            while started.elapsed() < Duration::from_secs(23) && sent < bytes.len() {
                if write_all(&mut socket, &bytes[sent..sent + 1024]).is_err() {
                    return;
                }
                sent += 1024;
                std::thread::sleep(Duration::from_millis(100));
            }
            let _ = write_all(&mut socket, &bytes[sent..]);
        })
        .unwrap();
        let directory = tempfile::tempdir().unwrap();
        let base = format!("http://{}", server.address());
        let artifact = artifact(
            &body,
            vec![format!("{base}/original"), format!("{base}/alternative")],
        );
        let downloader = Downloader {
            policy: DownloadPolicy::MeasuredSequentialTightEtaGate,
            ..Downloader::new(
                reqwest::Client::builder().no_proxy().build().unwrap(),
                directory.path().into(),
                Arc::new(AtomicBool::new(false)),
            )
        };
        let mut part = PartialDownload::open(directory.path(), &artifact).unwrap();
        let started = std::time::Instant::now();
        downloader
            .download_measured(
                &artifact,
                &mut part,
                artifact
                    .urls
                    .iter()
                    .map(|url| reqwest::Url::parse(url).unwrap())
                    .collect(),
                &HashSet::from(["127.0.0.1".into()]),
                &mut |_| {},
            )
            .await
            .unwrap();
        let elapsed = started.elapsed();
        assert_eq!(
            samples.load(Ordering::SeqCst),
            3,
            "expected one startup sample, one unmeasured reevaluation, and one longer retry (elapsed {elapsed:?})"
        );
        assert_eq!(downloader.observations.reprobes.load(Ordering::Relaxed), 1);
        assert_eq!(
            downloader.observations.switches.load(Ordering::Relaxed),
            1,
            "the retried sample must be eligible to switch"
        );
        assert!(
            elapsed < Duration::from_secs(30),
            "the single retry must stay bounded (elapsed {elapsed:?})"
        );
        part.file.seek(SeekFrom::Start(0)).unwrap();
        let mut payload = Vec::new();
        part.file.read_to_end(&mut payload).unwrap();
        assert_eq!(payload, *body);
    }

    #[tokio::test]
    async fn pair_boundary_finishes_pending_round_and_preserves_best_sample() {
        for already_measured in [false, true] {
            let body = Arc::new(vec![71; 40 * 1024 * 1024 + 7]);
            let bytes = body.clone();
            let last_sample_started = Arc::new(AtomicBool::new(false));
            let started = last_sample_started.clone();
            let server = TestServer::start(move |mut socket| {
                let request = String::from_utf8(read_request(&mut socket).unwrap())
                    .unwrap().to_ascii_lowercase();
                if request.starts_with("get /slow ") && request.contains("range: bytes=0-1048575") {
                    let header = format!("HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-1048575/{}\r\nContent-Length: 1048576\r\nConnection: close\r\n\r\n", bytes.len());
                    write_all(&mut socket, header.as_bytes()).unwrap();
                    let deadline = std::time::Instant::now() + Duration::from_secs(26);
                    let mut next_chunk = std::time::Instant::now();
                    let mut sent = 0;
                    while !started.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
                        if std::time::Instant::now() >= next_chunk && sent < 15 * 65536 {
                            if write_all(&mut socket, &bytes[sent..sent + 65536]).is_err() { return; }
                            sent += 65536;
                            next_chunk += Duration::from_secs(2);
                        }
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    // Complete the finite batch while the last bounded sample is outstanding.
                    std::thread::sleep(Duration::from_millis(100));
                    let _ = write_all(&mut socket, &bytes[sent..1048576]);
                } else {
                    if request.contains("range: bytes=0-65535")
                        && (!already_measured || request.starts_with("get /second "))
                    {
                        started.store(true, Ordering::SeqCst);
                        std::thread::sleep(Duration::from_millis(400));
                    }
                    respond(&mut socket, &request, &bytes);
                }
            }).unwrap();
            let directory = tempfile::tempdir().unwrap();
            let base = format!("http://{}", server.address());
            let mut urls = vec![format!("{base}/slow"), format!("{base}/fast")];
            if already_measured {
                urls.push(format!("{base}/second"));
            }
            let artifact = artifact(&body, urls.clone());
            let downloader = Downloader::new(
                reqwest::Client::builder().no_proxy().build().unwrap(),
                directory.path().into(),
                Arc::new(AtomicBool::new(false)),
            );
            let hosts = HashSet::from(["127.0.0.1".into()]);
            let mut ledger = policy::CandidateLedger::new(
                urls.iter()
                    .map(|url| reqwest::Url::parse(url).unwrap())
                    .collect(),
                &hosts,
            );
            let mut spent = false;
            let mut state = ReprobeState {
                ledger: &mut ledger,
                direct_hosts: &hosts,
                current: 0,
                spent: &mut spent,
            };
            let mut part = PartialDownload::open(directory.path(), &artifact).unwrap();
            let mut hasher = downloader.hash_prefix(&mut part, &artifact).unwrap();
            let result = downloader
                .measured_candidate(
                    &downloader.direct_client,
                    &reqwest::Url::parse(&urls[0]).unwrap(),
                    &artifact,
                    &mut part,
                    &mut hasher,
                    true,
                    &mut state,
                    &mut |_| {},
                )
                .await
                .unwrap();
            assert_eq!(
                result,
                Some(1),
                "batch boundary lost reprobe; recorded={already_measured}"
            );
            assert_eq!(
                part.len().unwrap(),
                1048576,
                "commit before rechecking remaining"
            );
            assert!(spent);
        }
    }

    #[tokio::test]
    async fn pair_trickle_reprobes_before_segment_eof() {
        use std::sync::atomic::AtomicUsize;
        let body = Arc::new(vec![71; 34 * 1024 * 1024 + 7]);
        let bytes = body.clone();
        let samples = Arc::new(AtomicUsize::new(0));
        let count = samples.clone();
        let server = TestServer::start(move |mut socket| {
            let request = String::from_utf8(read_request(&mut socket).unwrap()).unwrap().to_ascii_lowercase();
            let sample = request.contains("range: bytes=0-65535");
            if request.starts_with("get /fast ") {
                if sample && count.fetch_add(1,Ordering::SeqCst)==0 {std::thread::sleep(Duration::from_millis(150));}
                respond(&mut socket,&request,&bytes);
            } else if sample {respond(&mut socket,&request,&bytes);}
            else {
                let header = format!("HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-1048575/{}\r\nContent-Length: 1048576\r\nConnection: close\r\n\r\n",bytes.len());
                let _ = write_all(&mut socket,header.as_bytes());
                let deadline = std::time::Instant::now()+Duration::from_secs(26);
                while std::time::Instant::now()<deadline {
                    if write_all(&mut socket,&[71;1024]).is_err() {break;}
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let base = format!("http://{}", server.address());
        let artifact = artifact(&body, vec![format!("{base}/slow"), format!("{base}/fast")]);
        let downloader = Downloader {
            policy: DownloadPolicy::MeasuredPairs,
            ..Downloader::new(
                reqwest::Client::builder().no_proxy().build().unwrap(),
                directory.path().into(),
                Arc::new(AtomicBool::new(false)),
            )
        };
        let mut part = PartialDownload::open(directory.path(), &artifact).unwrap();
        downloader
            .download_measured(
                &artifact,
                &mut part,
                artifact
                    .urls
                    .iter()
                    .map(|url| reqwest::Url::parse(url).unwrap())
                    .collect(),
                &HashSet::from(["127.0.0.1".into()]),
                &mut |_| {},
            )
            .await
            .unwrap();
        assert_eq!(samples.load(Ordering::SeqCst), 2);
        assert_eq!(part.len().unwrap(), body.len() as u64);
    }

    #[tokio::test]
    async fn pair_hash_mismatch_resets_entire_result() {
        let body = Arc::new(vec![53; 33 * 1024 * 1024 + 7]);
        let bytes = body.clone();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        let server = TestServer::start(move |mut socket| {
            let request = String::from_utf8(read_request(&mut socket).unwrap())
                .unwrap()
                .to_ascii_lowercase();
            log.lock().unwrap().push(request.clone());
            if request.starts_with("get /bad ") {
                respond(&mut socket, &request, &vec![54; bytes.len()]);
            } else {
                respond(&mut socket, &request, &bytes);
            }
        })
        .unwrap();
        let base = format!("http://{}", server.address());
        assert_eq!(
            measured(
                &body,
                vec![format!("{base}/bad"), format!("{base}/good")],
                DownloadPolicy::MeasuredPairs
            )
            .await
            .unwrap(),
            *body
        );
        let log = seen.lock().unwrap();
        assert!(
            log.iter()
                .find(|request| request.starts_with("get /good "))
                .unwrap()
                .contains("range: bytes=0-1048575")
        );
    }

    #[tokio::test]
    async fn pair_mode_does_not_restart_below_entry_threshold() {
        let body = Arc::new(vec![83; 34 * 1024 * 1024 + 7]);
        let bytes = body.clone();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        let server = TestServer::start(move |mut socket| {
            let request = String::from_utf8(read_request(&mut socket).unwrap()).unwrap().to_ascii_lowercase();
            log.lock().unwrap().push(request.clone());
            if request.starts_with("get /bad ") && request.contains("range: bytes=3145728-4194303") {
                let _ = write_all(&mut socket,b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-0/1\r\nContent-Length: 1\r\nConnection: close\r\n\r\nx");
            } else { respond(&mut socket, &request, &bytes); }
        }).unwrap();
        let base = format!("http://{}", server.address());
        assert_eq!(
            measured(
                &body,
                vec![format!("{base}/bad"), format!("{base}/good")],
                DownloadPolicy::MeasuredPairs
            )
            .await
            .unwrap(),
            *body
        );
        let log = seen.lock().unwrap();
        let next = log
            .iter()
            .find(|request| request.starts_with("get /good "))
            .unwrap();
        assert!(
            next.contains("range: bytes=3145728-\r\n"),
            "a new candidate below 32MiB must resume sequentially: {next}"
        );
    }

    #[tokio::test]
    async fn pair_protocol_error_retires_candidate_preserving_prefix() {
        let body = Arc::new(vec![61; 34 * 1024 * 1024 + 7]);
        let bytes = body.clone();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        let server = TestServer::start(move |mut socket| {
            let request = String::from_utf8(read_request(&mut socket).unwrap()).unwrap().to_ascii_lowercase();
            log.lock().unwrap().push(request.clone());
            if request.starts_with("get /bad ") && !request.contains("range: bytes=0-1048575") {
                let _ = write_all(&mut socket,b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-0/1\r\nContent-Length: 1\r\nConnection: close\r\n\r\nx");
            } else {respond(&mut socket,&request,&bytes);}
        }).unwrap();
        let base = format!("http://{}", server.address());
        assert_eq!(
            measured(
                &body,
                vec![format!("{base}/bad"), format!("{base}/good")],
                DownloadPolicy::MeasuredPairs
            )
            .await
            .unwrap(),
            *body
        );
        let log = seen.lock().unwrap();
        assert!(
            log.iter()
                .find(|request| request.starts_with("get /good "))
                .unwrap()
                .contains("range: bytes=1048576-2097151")
        );
        assert!(
            log.iter()
                .filter(|request| request.starts_with("get /bad "))
                .count()
                <= 3
        );
    }

    #[tokio::test]
    async fn pair_holds_completed_slot_until_ordered_commit() {
        use std::sync::atomic::AtomicUsize;
        let body = Arc::new(vec![59; 34 * 1024 * 1024 + 19]);
        let bytes = body.clone();
        let released = Arc::new(AtomicBool::new(false));
        let release = released.clone();
        let second_sent = Arc::new(AtomicBool::new(false));
        let sent = second_sent.clone();
        let requests = Arc::new(AtomicUsize::new(0));
        let count = requests.clone();
        let server = TestServer::start(move |mut socket| {
            let request = String::from_utf8(read_request(&mut socket).unwrap())
                .unwrap()
                .to_ascii_lowercase();
            count.fetch_add(1, Ordering::SeqCst);
            if request.contains("range: bytes=1048576-2097151") {
                let deadline = std::time::Instant::now() + Duration::from_secs(3);
                while !release.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(10));
                }
                assert!(
                    release.load(Ordering::SeqCst),
                    "ordered slot never released"
                );
            }
            respond(&mut socket, &request, &bytes);
            if request.contains("range: bytes=2097152-3145727") {
                sent.store(true, Ordering::SeqCst);
            }
        })
        .unwrap();
        let directory = tempfile::tempdir().unwrap();
        let artifact = artifact(&body, vec![format!("http://{}/a", server.address())]);
        let downloader = Downloader {
            policy: DownloadPolicy::MeasuredPairs,
            ..Downloader::new(
                reqwest::Client::builder().no_proxy().build().unwrap(),
                directory.path().into(),
                Arc::new(AtomicBool::new(false)),
            )
        };
        let mut part = PartialDownload::open(directory.path(), &artifact).unwrap();
        let observer = async {
            tokio::time::timeout(Duration::from_secs(2), async {
                while !second_sent.load(Ordering::SeqCst) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            tokio::time::sleep(Duration::from_millis(200)).await;
            assert_eq!(
                requests.load(Ordering::SeqCst),
                3,
                "completed payload must retain its request slot"
            );
            released.store(true, Ordering::SeqCst);
        };
        let mut commits = 0;
        let direct_hosts = HashSet::new();
        let mut progress = |progress: DownloadProgress| {
            commits += 1;
            assert!(progress.downloaded <= body.len() as u64);
        };
        let (result, ()) = tokio::join!(
            downloader.download_measured(
                &artifact,
                &mut part,
                artifact
                    .urls
                    .iter()
                    .map(|url| reqwest::Url::parse(url).unwrap())
                    .collect(),
                &direct_hosts,
                &mut progress,
            ),
            observer
        );
        result.unwrap();
        assert_eq!(part.len().unwrap(), body.len() as u64);
        part.file.rewind().unwrap();
        let mut actual = Vec::new();
        part.file.read_to_end(&mut actual).unwrap();
        assert_eq!(actual, *body);
        assert!(commits >= 35);
        assert!(server.maximum() <= 2);
    }

    #[tokio::test]
    async fn cancel_out_of_order_pair_preserves_only_committed_prefix() {
        let body = Arc::new(vec![67; 33 * 1024 * 1024 + 7]);
        let bytes = body.clone();
        let cancelled = Arc::new(AtomicBool::new(false));
        let signal = cancelled.clone();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        let server = TestServer::start(move |mut socket| {
            let request = String::from_utf8(read_request(&mut socket).unwrap())
                .unwrap()
                .to_ascii_lowercase();
            log.lock().unwrap().push(request.clone());
            if request.contains("range: bytes=1048576-2097151") {
                let deadline = std::time::Instant::now() + Duration::from_secs(2);
                while !signal.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(10));
                }
            } else {
                respond(&mut socket, &request, &bytes);
                if request.contains("range: bytes=2097152-3145727") {
                    signal.store(true, Ordering::SeqCst);
                }
            }
        })
        .unwrap();
        let directory = tempfile::tempdir().unwrap();
        let artifact = artifact(&body, vec![format!("http://{}/a", server.address())]);
        let downloader = Downloader {
            policy: DownloadPolicy::MeasuredPairs,
            ..Downloader::new(
                reqwest::Client::builder().no_proxy().build().unwrap(),
                directory.path().into(),
                cancelled,
            )
        };
        let mut part = PartialDownload::open(directory.path(), &artifact).unwrap();
        let error = downloader
            .download_measured(
                &artifact,
                &mut part,
                artifact
                    .urls
                    .iter()
                    .map(|url| reqwest::Url::parse(url).unwrap())
                    .collect(),
                &HashSet::new(),
                &mut |_| {},
            )
            .await
            .unwrap_err();
        assert!(matches!(error, ServiceError::Cancelled));
        assert_eq!(part.len().unwrap(), 1048576);
        assert_eq!(
            seen.lock().unwrap().len(),
            3,
            "completed second slot must not dispatch a third segment"
        );
    }

    #[tokio::test]
    async fn startup_rate_limit_does_not_block_official_fallback_to_same_origin() {
        let body = Arc::new(vec![73; 16 * 1024 * 1024]);
        let bytes = body.clone();
        let server = TestServer::start(move |mut socket| {
            let request = String::from_utf8(read_request(&mut socket).unwrap())
                .unwrap()
                .to_ascii_lowercase();
            if request.starts_with("get /official ") {
                let address = socket.local_addr().unwrap();
                let header = format!("HTTP/1.1 302 Found\r\nLocation: http://{address}/asset\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                let _ = write_all(&mut socket, header.as_bytes());
            } else if request.lines().any(|line| line == "x-test-route: official") {
                respond(&mut socket, &request, &bytes);
            } else {
                let _ = write_all(&mut socket, b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 60\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            }
        }).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let direct = reqwest::Client::builder().no_proxy().build().unwrap();
        let fallback = reqwest::Client::builder()
            .no_proxy()
            .default_headers(reqwest::header::HeaderMap::from_iter([(
                reqwest::header::HeaderName::from_static("x-test-route"),
                reqwest::header::HeaderValue::from_static("official"),
            )]))
            .build()
            .unwrap();
        let downloader = Downloader::with_fallback_clients(
            direct,
            fallback,
            directory.path().into(),
            Arc::new(AtomicBool::new(false)),
        );
        let artifact = artifact(
            &body,
            vec![
                format!("http://{}/asset", server.address()),
                format!("http://localhost:{}/official", server.address().port()),
            ],
        );
        let mut part = PartialDownload::open(directory.path(), &artifact).unwrap();
        let prefix = 37;
        part.file.write_all(&body[..prefix]).unwrap();
        downloader
            .download_measured(
                &artifact,
                &mut part,
                artifact
                    .urls
                    .iter()
                    .map(|url| reqwest::Url::parse(url).unwrap())
                    .collect(),
                &HashSet::from(["127.0.0.1".into()]),
                &mut |_| {},
            )
            .await
            .expect("official route must resume despite the direct path's Retry-After");
        assert_eq!(part.len().unwrap(), body.len() as u64);
    }

    #[tokio::test]
    async fn startup_prefers_responsive_official_cdn_when_there_are_no_accelerators() {
        let body = Arc::new(vec![51; 16 * 1024 * 1024]);
        let bytes = body.clone();
        let primary_requested = Arc::new(AtomicBool::new(false));
        let primary = primary_requested.clone();
        let server = TestServer::start(move |mut socket| {
            let request = String::from_utf8(read_request(&mut socket).unwrap())
                .unwrap()
                .to_ascii_lowercase();
            if request.starts_with("get /first ") {
                if request.lines().any(|line| line == "range: bytes=0-0") {
                    let _ = write_all(&mut socket, b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                    return;
                }
                primary.store(true, Ordering::Relaxed);
            }
            respond(&mut socket, &request, &bytes);
        }).unwrap();
        let base = format!("http://{}", server.address());
        let payload = measured(
            &body,
            vec![format!("{base}/first"), format!("{base}/second")],
            DownloadPolicy::MeasuredSequentialTightEtaGate,
        )
        .await
        .unwrap();
        assert_eq!(payload, *body);
        assert!(
            !primary_requested.load(Ordering::Relaxed),
            "the failed startup probe must not receive the formal download"
        );
    }

    #[tokio::test]
    async fn probe_retry_after_blocks_queued_same_origin_and_skips_official() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        let server = TestServer::start(move |mut socket| {
            let request = String::from_utf8(read_request(&mut socket).unwrap()).unwrap().to_ascii_lowercase();
            log.lock().unwrap().push(request.clone());
            if request.starts_with("get /limited ") { let _ = write_all(&mut socket,b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 60\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"); }
            else {std::thread::sleep(Duration::from_millis(200));}
        }).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let downloader = Downloader::new(
            reqwest::Client::builder().no_proxy().build().unwrap(),
            directory.path().into(),
            Arc::new(AtomicBool::new(false)),
        );
        let base = format!("http://{}", server.address());
        let hosts = HashSet::from(["127.0.0.1".into()]);
        let urls = [
            format!("{base}/limited"),
            format!("{base}/peer1"),
            format!("{base}/peer2"),
            format!("{base}/queued"),
            format!("http://localhost:{}/official", server.address().port()),
        ]
        .into_iter()
        .map(|url| reqwest::Url::parse(&url).unwrap())
        .collect();
        let mut ledger = policy::CandidateLedger::new(urls, &hosts);
        let order = downloader
            .measured_order(&mut ledger, &hosts, 33554432)
            .await
            .unwrap();
        assert_eq!(order.last(), Some(&4));
        assert!(!ledger.can_attempt(3, std::time::Instant::now()));
        let log = seen.lock().unwrap();
        assert!(
            !log.iter()
                .any(|r| r.starts_with("get /queued ") || r.starts_with("get /official "))
        );
    }

    #[tokio::test]
    async fn successful_sample_binds_redirect_origin_for_later_cooldown() {
        let body = Arc::new(vec![83; 65536]);
        let bytes = body.clone();
        let destination = TestServer::start(move |mut socket| {
            let _ = read_request(&mut socket);
            let _ = write_all(&mut socket,b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-65535/33554432\r\nContent-Length: 65536\r\nConnection: close\r\n\r\n");
            let _ = write_all(&mut socket,&bytes);
        }).unwrap();
        let final_url = format!("http://{}/final", destination.address());
        let redirect = final_url.clone();
        let server = TestServer::start(move |mut socket| {
            let _ = read_request(&mut socket);
            let header = format!("HTTP/1.1 302 Found\r\nLocation: {redirect}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            let _ = write_all(&mut socket,header.as_bytes());
        }).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let downloader = Downloader::new(
            reqwest::Client::builder().no_proxy().build().unwrap(),
            directory.path().into(),
            Arc::new(AtomicBool::new(false)),
        );
        let hosts = HashSet::from(["127.0.0.1".into()]);
        let mut ledger = policy::CandidateLedger::new(
            vec![
                reqwest::Url::parse(&format!("http://{}/a", server.address())).unwrap(),
                reqwest::Url::parse(&final_url).unwrap(),
            ],
            &hosts,
        );
        downloader
            .measured_order(&mut ledger, &hosts, 33554432)
            .await
            .unwrap();
        ledger.cool_origin(0, std::time::Instant::now(), Duration::from_secs(60));
        assert!(
            !ledger.can_attempt(1, std::time::Instant::now()),
            "successful redirect must bind its observed final origin"
        );
    }

    #[tokio::test]
    async fn retained_prefix_survives_pair_reset_and_416_cannot_repeat() {
        for (matching, sha512) in [(true, false), (true, true), (false, false)] {
            let body = Arc::new(vec![97; 33 * 1024 * 1024 + 19]);
            let bytes = body.clone();
            let requests = Arc::new(Mutex::new(Vec::new()));
            let log = requests.clone();
            let server = TestServer::start(move |mut socket| {
                let request = String::from_utf8(read_request(&mut socket).unwrap()).unwrap().to_ascii_lowercase();
                log.lock().unwrap().push(request.clone());
                if request.starts_with("get /bad ") {
                    let total = if matching {bytes.len()} else {bytes.len()+1};
                    let _ = write_all(&mut socket,format!("HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{total}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes());
                } else {respond(&mut socket,&request,&bytes);}
            }).unwrap();
            let directory = tempfile::tempdir().unwrap();
            let base = format!("http://{}", server.address());
            let mut artifact = artifact(&body, vec![format!("{base}/bad"), format!("{base}/good")]);
            if sha512 {
                artifact.integrity = Some(Integrity::Sha512(hex::encode(Sha512::digest(
                    body.as_slice(),
                ))));
            }
            let downloader = Downloader {
                policy: DownloadPolicy::MeasuredPairs,
                ..Downloader::new(
                    reqwest::Client::builder().no_proxy().build().unwrap(),
                    directory.path().into(),
                    Arc::new(AtomicBool::new(false)),
                )
            };
            let mut part = PartialDownload::open(directory.path(), &artifact).unwrap();
            part.file.write_all(&body[..37]).unwrap();
            downloader
                .download_measured(
                    &artifact,
                    &mut part,
                    artifact
                        .urls
                        .iter()
                        .map(|url| reqwest::Url::parse(url).unwrap())
                        .collect(),
                    &HashSet::new(),
                    &mut |_| {},
                )
                .await
                .unwrap();
            part.file.seek(SeekFrom::Start(0)).unwrap();
            let mut actual = Vec::new();
            part.file.read_to_end(&mut actual).unwrap();
            assert_eq!(actual, *body);
            let requests = requests.lock().unwrap();
            assert_eq!(
                requests
                    .iter()
                    .filter(|r| r.starts_with("get /bad "))
                    .count(),
                if matching { 2 } else { 1 }
            );
            let good = requests
                .iter()
                .find(|r| r.starts_with("get /good "))
                .unwrap();
            assert!(
                good.contains(if matching {
                    "range: bytes=0-1048575"
                } else {
                    "range: bytes=37-1048612"
                }),
                "{good}"
            );
        }
    }

    #[tokio::test]
    async fn fast_near_completion_and_fast_official_transfers_never_reprobe() {
        for (length, hosts) in [
            (1024 * 1024, HashSet::from(["127.0.0.1".into()])),
            (33 * 1024 * 1024, HashSet::new()),
        ] {
            let body = Arc::new(vec![101; length]);
            let bytes = body.clone();
            let seen = Arc::new(Mutex::new(Vec::new()));
            let log = seen.clone();
            let server = TestServer::start(move |mut socket| {
                let request = String::from_utf8(read_request(&mut socket).unwrap())
                    .unwrap()
                    .to_ascii_lowercase();
                log.lock().unwrap().push(request.clone());
                respond(&mut socket, &request, &bytes);
            })
            .unwrap();
            let directory = tempfile::tempdir().unwrap();
            let base = format!("http://{}", server.address());
            let artifact = artifact(
                &body,
                vec![format!("{base}/original"), format!("{base}/unused")],
            );
            let downloader = Downloader::new(
                reqwest::Client::builder().no_proxy().build().unwrap(),
                directory.path().into(),
                Arc::new(AtomicBool::new(false)),
            );
            let mut part = PartialDownload::open(directory.path(), &artifact).unwrap();
            let mut hasher = downloader.hash_prefix(&mut part, &artifact).unwrap();
            let mut ledger = policy::CandidateLedger::new(
                artifact
                    .urls
                    .iter()
                    .map(|url| reqwest::Url::parse(url).unwrap())
                    .collect(),
                &hosts,
            );
            let url = ledger.urls[0].clone();
            let mut spent = false;
            let mut state = ReprobeState {
                ledger: &mut ledger,
                direct_hosts: &hosts,
                current: 0,
                spent: &mut spent,
            };
            let result = downloader
                .measured_sequential(
                    &downloader.direct_client,
                    &url,
                    &artifact,
                    &mut part,
                    &mut hasher,
                    !hosts.is_empty(),
                    Some(&mut state),
                    &mut |_| {},
                )
                .await
                .unwrap();
            assert_eq!(result, None);
            assert!(!spent);
            assert_eq!(part.len().unwrap(), body.len() as u64);
            assert_eq!(seen.lock().unwrap().len(), 1);
        }
    }

    // The redirect hook sets cancellation while the selected send future is being polled.
    // A cancellation check only before select would incorrectly report HTTP 302 instead.
    #[tokio::test]
    async fn cancellation_during_ready_headers_precedes_status() {
        for pair in [false, true] {
            let server = TestServer::start(|mut socket| {
                read_request(&mut socket).unwrap();
                write_all(&mut socket, b"HTTP/1.1 302 Found\r\nLocation: /unused\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
            }).unwrap();
            let cancellation = Arc::new(AtomicBool::new(false));
            let signal = cancellation.clone();
            let client = reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::custom(move |attempt| {
                    signal.store(true, Ordering::SeqCst);
                    attempt.stop()
                }))
                .build()
                .unwrap();
            let directory = tempfile::tempdir().unwrap();
            let artifact = artifact(b"abc", vec![format!("http://{}/a", server.address())]);
            let downloader = Downloader::new(
                client.clone(),
                directory.path().into(),
                cancellation.clone(),
            );
            let url = reqwest::Url::parse(&artifact.urls[0]).unwrap();
            let mut part = PartialDownload::open(directory.path(), &artifact).unwrap();
            let mut hasher = downloader.hash_prefix(&mut part, &artifact).unwrap();
            let observation = segments::RequestObservation::default();
            let result = if pair {
                segments::fetch_segment(
                    &client,
                    &url,
                    segments::ByteRange::new(0, 3, 3).unwrap(),
                    &cancellation,
                    &observation,
                    false,
                )
                .await
                .map(|_| None)
            } else {
                downloader
                    .measured_sequential(
                        &client,
                        &url,
                        &artifact,
                        &mut part,
                        &mut hasher,
                        false,
                        None,
                        &mut |_| {},
                    )
                    .await
            };
            assert!(
                matches!(
                    result,
                    Err(segments::SegmentError::Failed(ServiceError::Cancelled))
                ),
                "pair={pair}: {result:?}"
            );
            assert_eq!(part.len().unwrap(), 0);
        }
    }

    #[test]
    fn synchronous_commit_returns_cancellation_before_success() {
        let directory = tempfile::tempdir().unwrap();
        let artifact = artifact(b"abc", vec![]);
        let signal = Arc::new(AtomicBool::new(false));
        let downloader = Downloader::new(
            reqwest::Client::new(),
            directory.path().into(),
            signal.clone(),
        );
        let mut part = PartialDownload::open(directory.path(), &artifact).unwrap();
        let mut hasher = downloader.hash_prefix(&mut part, &artifact).unwrap();
        let result = downloader.commit_measured(&mut part, &mut hasher, b"abc", 3, &mut |_| {
            signal.store(true, Ordering::SeqCst);
        });
        assert!(matches!(result, Err(ServiceError::Cancelled)));
        assert_eq!(
            part.len().unwrap(),
            3,
            "cancellation retains the committed prefix"
        );
    }

    #[tokio::test]
    async fn partial_write_failure_stops_all_network_without_fallback() {
        let body = Arc::new(vec![103; 33 * 1024 * 1024]);
        let bytes = body.clone();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        let server = TestServer::start(move |mut socket| {
            let request = String::from_utf8(read_request(&mut socket).unwrap())
                .unwrap()
                .to_ascii_lowercase();
            log.lock().unwrap().push(request.clone());
            // Make the official-alias startup ordering deterministic: /first must win the
            // probe so the disk failure happens on the source the test names.
            if request.starts_with("get /forbidden ") && request.contains("range: bytes=0-0") {
                std::thread::sleep(Duration::from_millis(150));
            }
            respond(&mut socket, &request, &bytes);
        })
        .unwrap();
        for policy in [
            DownloadPolicy::MeasuredSequential,
            DownloadPolicy::MeasuredPairs,
        ] {
            seen.lock().unwrap().clear();
            let directory = tempfile::tempdir().unwrap();
            let base = format!("http://{}", server.address());
            let artifact = artifact(
                &body,
                vec![format!("{base}/first"), format!("{base}/forbidden")],
            );
            let downloader = Downloader {
                policy,
                ..Downloader::new(
                    reqwest::Client::builder().no_proxy().build().unwrap(),
                    directory.path().into(),
                    Arc::new(AtomicBool::new(false)),
                )
            };
            let mut part = PartialDownload::open(directory.path(), &artifact).unwrap();
            let readonly = directory.path().join("readonly-fixture");
            std::fs::write(&readonly, []).unwrap();
            // Swap only the test's owned handle, without production I/O hooks or unsafe handles.
            part.file = File::open(&readonly).unwrap();
            let result = downloader
                .download_measured(
                    &artifact,
                    &mut part,
                    artifact
                        .urls
                        .iter()
                        .map(|url| reqwest::Url::parse(url).unwrap())
                        .collect(),
                    &HashSet::new(),
                    &mut |_| {},
                )
                .await;
            assert!(matches!(result, Err(ServiceError::Io { .. })), "{result:?}");
            let seen = seen.lock().unwrap();
            // Official aliases may be probed for ordering; a disk failure must still stop
            // every body transfer, leaving exactly one formal request and no fallback.
            let formal: Vec<_> = seen
                .iter()
                .filter(|request| !request.contains("range: bytes=0-0"))
                .collect();
            assert_eq!(
                formal.len(),
                1,
                "disk I/O failure must stop body transfers: {seen:?}"
            );
            assert!(formal[0].starts_with("get /first "), "{seen:?}");
            assert_eq!(part.len().unwrap(), 0);
        }
    }

    #[test]
    fn cancelled_batch_precedes_io_and_never_charges_peers() {
        use segments::SegmentError;
        let mut ledger = policy::CandidateLedger::new(
            vec![reqwest::Url::parse("https://mirror.example/a").unwrap()],
            &HashSet::new(),
        );
        let mut results = vec![
            Some(Err(SegmentError::Failed(ServiceError::Cancelled))),
            Some(Err(SegmentError::Failed(ServiceError::io(
                std::path::Path::new("owned.part"),
                std::io::Error::other("disk full"),
            )))),
        ];
        assert!(matches!(
            take_batch_error(&mut results, &mut ledger, 0),
            Some(SegmentError::Failed(ServiceError::Cancelled))
        ));
        assert!(ledger.can_attempt(0, std::time::Instant::now()));
    }

    #[test]
    fn pair_ready_failures_share_one_budget() {
        let urls = vec![reqwest::Url::parse("https://mirror.example/a").unwrap()];
        let mut ledger = policy::CandidateLedger::new(urls, &HashSet::new());
        let error = || {
            segments::SegmentError::Failed(ServiceError::Status {
                status: 503,
                host: "mirror.example".into(),
            })
        };
        ledger.failed(
            0,
            std::time::Instant::now() - Duration::from_secs(10),
            &ServiceError::Status {
                status: 503,
                host: "mirror.example".into(),
            },
        );
        let mut results = vec![Some(Err(error())), Some(Err(error()))];
        let primary = take_batch_error(&mut results, &mut ledger, 0).unwrap();
        let segments::SegmentError::Failed(primary) = primary else {
            panic!("expected status")
        };
        ledger.failed(0, std::time::Instant::now(), &primary);
        assert!(
            !ledger.can_attempt(0, std::time::Instant::now() + Duration::from_secs(10)),
            "both visible failures must exhaust the remaining two attempts"
        );
    }

    #[test]
    fn pair_protocol_failure_precedes_200_and_retry_after_still_cools_origin() {
        use segments::SegmentError;
        let urls = vec![
            reqwest::Url::parse("https://mirror.example/a").unwrap(),
            reqwest::Url::parse("https://cdn.example/b").unwrap(),
        ];
        let mut ledger = policy::CandidateLedger::new(urls, &HashSet::new());
        let mut results = vec![
            Some(Err(SegmentError::RangeIgnored)),
            Some(Err(SegmentError::Failed(ServiceError::InvalidRange))),
        ];
        assert!(matches!(
            take_batch_error(&mut results, &mut ledger, 0),
            Some(SegmentError::Failed(ServiceError::InvalidRange))
        ));
        assert!(!ledger.can_attempt(0, std::time::Instant::now() + Duration::from_secs(100)));
        let mut ledger = policy::CandidateLedger::new(
            vec![
                reqwest::Url::parse("https://mirror.example/a").unwrap(),
                reqwest::Url::parse("https://cdn.example/b").unwrap(),
            ],
            &HashSet::new(),
        );
        let mut results = vec![
            Some(Err(SegmentError::Failed(ServiceError::InvalidRange))),
            Some(Err(SegmentError::RetryAfter {
                status: 429,
                delay: Duration::from_secs(60),
                response_origin: "https://cdn.example".into(),
            })),
        ];
        assert!(matches!(
            take_batch_error(&mut results, &mut ledger, 0),
            Some(SegmentError::Failed(ServiceError::InvalidRange))
        ));
        assert!(!ledger.can_attempt(1, std::time::Instant::now() + Duration::from_secs(30)));
    }

    #[tokio::test]
    async fn pairs_hash_and_append_in_order_sha256_sha512() {
        for sha512 in [false, true] {
            let body = Arc::new(vec![73u8; 33 * 1024 * 1024 + 17]);
            let bytes = body.clone();
            let requests = Arc::new(Mutex::new(Vec::new()));
            let log = requests.clone();
            let server = TestServer::start(move |mut socket| {
                let request = String::from_utf8(read_request(&mut socket).unwrap()).unwrap().to_ascii_lowercase();
                log.lock().unwrap().push(request.clone());
                if let Some(range) = request.lines().find_map(|line| line.strip_prefix("range: bytes=")) {
                    let (start,end) = range.split_once('-').unwrap();
                    let start:usize = start.parse().unwrap();
                    let end = if end.is_empty() { bytes.len()-1 } else { end.parse().unwrap() };
                    let header = format!("HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",bytes.len(),end-start+1);
                    let _ = write_all(&mut socket,header.as_bytes());
                    let _ = write_all(&mut socket,&bytes[start..=end]);
                } else {
                    let header = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",bytes.len());
                    let _ = write_all(&mut socket,header.as_bytes());
                    let _ = write_all(&mut socket,&bytes);
                }
            }).unwrap();
            let directory = tempfile::tempdir().unwrap();
            let artifact = Artifact {
                file_name: "measured.zip".into(),
                format: crate::domain::release::ArchiveFormat::Zip,
                size: Some(body.len() as u64),
                integrity: Some(if sha512 {
                    Integrity::Sha512(hex::encode(Sha512::digest(&*body)))
                } else {
                    Integrity::Sha256(hex::encode(Sha256::digest(&*body)))
                }),
                urls: vec![format!("http://{}/artifact", server.address())],
                signature_url: None,
            };
            let mut downloader = Downloader::new(
                reqwest::Client::builder().no_proxy().build().unwrap(),
                directory.path().into(),
                Arc::new(AtomicBool::new(false)),
            );
            downloader.policy = DownloadPolicy::MeasuredPairs;
            let path = downloader
                .download(&artifact, &NetworkSettings::default(), |_| {})
                .await
                .unwrap();
            assert_eq!(fs::read(path).unwrap(), *body);
            let log = requests.lock().unwrap();
            assert!(
                log.iter()
                    .any(|request| request.contains("range: bytes=0-1048575")),
                "must exercise bounded ranges, not legacy full response"
            );
            assert!(log.len() >= 34);
            assert!(server.maximum() <= 3);
        }
    }
}
