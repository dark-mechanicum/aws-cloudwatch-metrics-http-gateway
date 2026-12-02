//! In-memory buffer of accepted metrics and their periodic upload to CloudWatch.

use std::collections::HashMap;
use std::future::Future;
use std::mem;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use aws_sdk_cloudwatch::Client;
use aws_sdk_cloudwatch::config::Builder as ClientConfig;
use aws_sdk_cloudwatch::config::retry::{RetryConfig, RetryPartition, TokenBucket};
use aws_sdk_cloudwatch::error::DisplayErrorContext;
use aws_sdk_cloudwatch::types::MetricDatum;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio::time::{Instant, Interval, MissedTickBehavior};
use tracing::{debug, error, info, warn};

use crate::memory::{MemoryBudget, release_free_memory};
use crate::payload::MetricsPayload;

/// The most metrics CloudWatch accepts in a single `PutMetricData` request.
const MAX_METRICS_PER_REQUEST: usize = 1000;

/// The largest `PutMetricData` request CloudWatch accepts is 1 MB. Batches are measured before
/// compression and with an estimate that errs on the large side, so they stay below it.
const MAX_REQUEST_BYTES: usize = 1_000_000;

/// How many requests to CloudWatch may be in flight at once. A request is only serialized when
/// it is sent, so this also bounds the memory a large flush needs.
const MAX_CONCURRENT_UPLOADS: usize = 50;

/// How many times a failed request to CloudWatch is sent again before its metrics are dropped.
const MAX_UPLOAD_RETRIES: u32 = 10;

/// How often the memory that uploaded metrics have left behind goes back to the system.
const MEMORY_RELEASE_INTERVAL: Duration = Duration::from_secs(10);

// The sizes below are what a metric takes in memory or in a request, whichever is more, so
// that one estimate serves the memory limit and the request size limit alike.

/// What a metric takes besides its texts and its lists of numbers. In memory that is the
/// metric itself and two allocations. In a request it is the field names, the timestamp, the
/// value, the unit, the resolution and a complete statistic set.
const METRIC_OVERHEAD_BYTES: usize = 280;

/// What a dimension takes besides its name and its value: in memory, the dimension itself
/// and two allocations.
const DIMENSION_OVERHEAD_BYTES: usize = 80;

/// What a number takes in a request, one byte more than in memory.
const NUMBER_BYTES: usize = 9;

/// The metrics of one `PutMetricData` request.
#[derive(Default)]
struct Batch {
    metrics: Vec<MetricDatum>,
    /// The estimated size of the metrics.
    bytes: usize,
}

impl Batch {
    /// Whether a metric of `size` bytes still fits. An empty batch takes a metric of any size,
    /// because a metric cannot be split.
    fn has_room_for(&self, size: usize) -> bool {
        self.metrics.is_empty() || self.bytes + size <= MAX_REQUEST_BYTES
    }

    fn push(&mut self, metric: MetricDatum, size: usize) {
        self.metrics.push(metric);
        self.bytes += size;
    }

    fn is_full(&self) -> bool {
        self.metrics.len() == MAX_METRICS_PER_REQUEST
    }
}

/// The batch that is still filling up for each namespace. A batch that cannot take more
/// metrics is uploaded at once, so this never holds more than one request per namespace.
type Pending = HashMap<String, Batch>;

/// Collects metrics from HTTP requests and uploads them to CloudWatch in batches.
pub struct MetricsBuffer {
    uploader: Arc<Uploader>,
    flush_interval: Duration,
    memory: Arc<MemoryBudget>,
    /// Metrics waiting for the next flush. The lock is only held to append metrics or to swap
    /// the map out, never while talking to CloudWatch, so request handlers are not kept waiting.
    pending: Mutex<Pending>,
    /// The uploads that have been started and may still be running.
    uploads: Mutex<JoinSet<()>>,
}

impl MetricsBuffer {
    /// A buffer whose metrics may take `memory_limit` bytes, or any amount without a limit.
    /// Their size is an estimate, see `estimated_size`.
    pub fn new(client: Client, flush_interval: Duration, memory_limit: Option<usize>) -> Self {
        let memory = Arc::new(MemoryBudget::new(memory_limit));
        Self {
            uploader: Arc::new(Uploader::new(client, Arc::clone(&memory))),
            flush_interval,
            memory,
            pending: Mutex::default(),
            uploads: Mutex::default(),
        }
    }

    /// The memory the metrics take, from the moment they are buffered until CloudWatch has
    /// them or they are dropped.
    pub fn memory(&self) -> &MemoryBudget {
        &self.memory
    }

    /// Queues the metrics of every payload for the next flush, and uploads the batches they
    /// fill up straight away: waiting could not make those requests any larger.
    pub fn add(&self, payloads: Vec<MetricsPayload>) {
        for metric in payloads.iter().flat_map(|payload| &payload.metric_data) {
            debug!(?metric, "Added metric to buffer");
        }
        for (namespace, batch) in self.fill_batches(payloads) {
            self.upload(namespace, batch);
        }
    }

    /// Appends the metrics to the batches of their namespaces, taking the lock only once, and
    /// returns the batches that cannot take more metrics.
    fn fill_batches(&self, payloads: Vec<MetricsPayload>) -> Vec<(String, Batch)> {
        let mut complete = Vec::new();
        let mut added_bytes = 0;
        let mut pending = self.pending();
        for payload in payloads {
            let batch = pending.entry(payload.namespace.clone()).or_default();
            for metric in payload.metric_data {
                let size = estimated_size(&metric);
                added_bytes += size;
                if !batch.has_room_for(size) {
                    complete.push((payload.namespace.clone(), mem::take(batch)));
                }
                batch.push(metric, size);
                if batch.is_full() {
                    complete.push((payload.namespace.clone(), mem::take(batch)));
                }
            }
        }
        self.memory.hold(added_bytes);
        complete
    }

    /// Flushes once per flush interval until `stop` completes, then one last time so that
    /// nothing buffered is lost on shutdown, and waits for every upload to finish.
    pub async fn flush_periodically(&self, stop: impl Future) {
        tokio::pin!(stop);
        let mut flushes = ticks(self.flush_interval);
        let mut memory_releases = ticks(MEMORY_RELEASE_INTERVAL);
        loop {
            tokio::select! {
                // Uploads run as tasks of their own, so `stop` can never interrupt one.
                _ = flushes.tick() => {
                    self.flush();
                    self.uploader.log_progress();
                }
                _ = memory_releases.tick() => release_free_memory(),
                _ = &mut stop => break,
            }
        }
        self.flush();
        self.finish_uploads().await;
        self.uploader.log_progress();
    }

    /// Starts the upload of every batch that is still filling up.
    fn flush(&self) {
        let pending = mem::take(&mut *self.pending());
        for (namespace, batch) in pending {
            if !batch.metrics.is_empty() {
                self.upload(namespace, batch);
            }
        }
    }

    /// Starts the upload of one batch in a task of its own.
    fn upload(&self, namespace: String, batch: Batch) {
        let uploader = Arc::clone(&self.uploader);
        let mut uploads = lock(&self.uploads);
        // Forgets the uploads that have finished, so that the set only holds the running ones.
        while uploads.try_join_next().is_some() {}
        uploads.spawn(async move { uploader.upload(namespace, batch).await });
    }

    async fn finish_uploads(&self) {
        let mut uploads = mem::take(&mut *lock(&self.uploads));
        while uploads.join_next().await.is_some() {}
    }

    fn pending(&self) -> MutexGuard<'_, Pending> {
        lock(&self.pending)
    }
}

/// Sends batches to CloudWatch and keeps count of what arrived.
struct Uploader {
    client: Client,
    /// One permit per request that may be in flight.
    slots: Semaphore,
    memory: Arc<MemoryBudget>,
    /// The metrics and the requests CloudWatch has accepted since they were last logged.
    uploaded_metrics: AtomicUsize,
    uploaded_requests: AtomicUsize,
}

impl Uploader {
    fn new(client: Client, memory: Arc<MemoryBudget>) -> Self {
        Self {
            client,
            slots: Semaphore::new(MAX_CONCURRENT_UPLOADS),
            memory,
            uploaded_metrics: AtomicUsize::new(0),
            uploaded_requests: AtomicUsize::new(0),
        }
    }

    /// Uploads one batch as soon as a request slot is free. The SDK sends a request that
    /// failed again, see `with_upload_retries`; the metrics of a request that still fails
    /// after that, or that CloudWatch refuses for good, are dropped.
    async fn upload(&self, namespace: String, batch: Batch) {
        // The semaphore is never closed, so this always yields a permit.
        let _slot = self.slots.acquire().await;
        let metrics = batch.metrics.len();
        debug!(
            count = metrics,
            namespace, "Sending metrics to CloudWatch under namespace"
        );
        debug!(chunk = ?batch.metrics, namespace, "Sending metrics to CloudWatch content");
        let request = self
            .client
            .put_metric_data()
            .namespace(namespace)
            .set_metric_data(Some(batch.metrics));
        match request.send().await {
            Ok(_) => {
                self.uploaded_metrics.fetch_add(metrics, Ordering::Relaxed);
                self.uploaded_requests.fetch_add(1, Ordering::Relaxed);
            }
            Err(error) => {
                let reason = DisplayErrorContext(&error);
                error!(%reason, metrics, "Rejected request to the AWS CloudWatch API");
            }
        }
        self.memory.release(batch.bytes);
    }

    /// Logs how much has been uploaded and how many requests have been refused since the
    /// last time this was logged, if anything.
    fn log_progress(&self) {
        let metrics = self.uploaded_metrics.swap(0, Ordering::Relaxed);
        let requests = self.uploaded_requests.swap(0, Ordering::Relaxed);
        if requests > 0 {
            info!(metrics, requests, "Uploaded metrics to AWS CloudWatch API");
        }
        let requests = self.memory.take_refused_requests();
        if requests > 0 {
            warn!(requests, "Memory limit reached, refused requests");
        }
    }
}

/// Makes a CloudWatch client send a failed upload again up to `MAX_UPLOAD_RETRIES` times.
///
/// The SDK waits between the attempts, twice as long each time up to 20 seconds, starting at
/// one second when CloudWatch throttles and at a fraction of that for other failures. It only
/// retries what can succeed later: throttling, server errors, timeouts and broken
/// connections. A request CloudWatch refuses as invalid or unauthorized fails at once.
pub fn with_upload_retries(config: ClientConfig) -> ClientConfig {
    // By default the SDK stops retrying once too many requests have failed, which during an
    // outage would drop most batches after their first attempt.
    let every_request_is_retried = RetryPartition::custom("uploads")
        .token_bucket(TokenBucket::unlimited())
        .build();
    config
        .retry_config(RetryConfig::standard().with_max_attempts(1 + MAX_UPLOAD_RETRIES))
        .retry_partition(every_request_is_retried)
}

/// An estimate, on the large side, of the bytes a metric takes in memory and in a
/// `PutMetricData` request.
fn estimated_size(metric: &MetricDatum) -> usize {
    let length = |text: Option<&str>| text.map_or(0, str::len);
    let dimensions: usize = metric
        .dimensions()
        .iter()
        .map(|dimension| {
            DIMENSION_OVERHEAD_BYTES + length(dimension.name()) + length(dimension.value())
        })
        .sum();
    let numbers = metric.values().len() + metric.counts().len();
    METRIC_OVERHEAD_BYTES + length(metric.metric_name()) + dimensions + NUMBER_BYTES * numbers
}

/// A timer that fires once per `period`, for the first time one period from now.
fn ticks(period: Duration) -> Interval {
    let mut ticks = tokio::time::interval_at(Instant::now() + period, period);
    // A tick that comes late does not make the next one come early.
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    ticks
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // A poisoned lock still guards a usable value: an interrupted update only loses the
    // metrics that had not been appended yet.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests;
