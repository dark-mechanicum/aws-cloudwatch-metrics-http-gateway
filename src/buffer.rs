//! In-memory buffer of accepted metrics and their periodic upload to CloudWatch.

use std::collections::HashMap;
use std::future::Future;
use std::mem;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use aws_sdk_cloudwatch::Client;
use aws_sdk_cloudwatch::error::DisplayErrorContext;
use aws_sdk_cloudwatch::operation::put_metric_data::builders::PutMetricDataFluentBuilder;
use aws_sdk_cloudwatch::types::MetricDatum;
use futures_util::stream::{self, StreamExt};
use tracing::{debug, error, info};

use crate::payload::MetricsPayload;

/// The most metrics CloudWatch accepts in a single `PutMetricData` request.
const MAX_METRICS_PER_REQUEST: usize = 1000;

/// How many requests to CloudWatch may be in flight at once. A request is only serialized when
/// it is sent, so this also bounds the memory a large flush needs.
const MAX_CONCURRENT_UPLOADS: usize = 50;

/// The metrics of one `PutMetricData` request.
type Batch = Vec<MetricDatum>;

/// Buffered metrics by namespace, already split into the requests that will carry them, so
/// that a flush hands them over without copying anything.
type Pending = HashMap<String, Vec<Batch>>;

/// Collects metrics from HTTP requests and uploads them to CloudWatch in batches.
pub struct MetricsBuffer {
    client: Client,
    flush_interval: Duration,
    /// Metrics waiting for the next flush. The lock is only held to append metrics or to swap
    /// the map out, never while talking to CloudWatch, so request handlers are not kept waiting.
    pending: Mutex<Pending>,
}

impl MetricsBuffer {
    pub fn new(client: Client, flush_interval: Duration) -> Self {
        Self {
            client,
            flush_interval,
            pending: Mutex::default(),
        }
    }

    /// Queues the metrics of every payload for the next flush, taking the lock only once.
    pub fn add(&self, payloads: Vec<MetricsPayload>) {
        for metric in payloads.iter().flat_map(|payload| &payload.metric_data) {
            debug!(?metric, "Added metric to buffer");
        }
        let mut pending = self.pending();
        for payload in payloads {
            let batches = pending.entry(payload.namespace).or_default();
            for metric in payload.metric_data {
                match batches.last_mut() {
                    Some(batch) if batch.len() < MAX_METRICS_PER_REQUEST => batch.push(metric),
                    _ => batches.push(vec![metric]),
                }
            }
        }
    }

    /// Flushes once per flush interval until `stop` completes, then one last time so that
    /// nothing buffered is lost on shutdown.
    pub async fn flush_periodically(&self, stop: impl Future) {
        tokio::pin!(stop);
        loop {
            tokio::select! {
                // A flush runs inside this branch, so `stop` can never interrupt an upload.
                () = tokio::time::sleep(self.flush_interval) => self.flush().await,
                _ = &mut stop => break,
            }
        }
        self.flush().await;
    }

    /// Uploads everything buffered so far. Metrics of a rejected request are not retried.
    async fn flush(&self) {
        let pending = mem::take(&mut *self.pending());
        let metrics: usize = pending.values().flatten().map(Vec::len).sum();
        let mut requests = Vec::new();
        for (namespace, batches) in pending {
            for batch in batches {
                requests.push(self.request(&namespace, batch));
            }
        }
        if requests.is_empty() {
            return;
        }

        let request_count = requests.len();
        let results: Vec<_> = stream::iter(requests)
            .map(|request| request.send())
            .buffer_unordered(MAX_CONCURRENT_UPLOADS)
            .collect()
            .await;
        info!(
            metrics,
            requests = request_count,
            "Uploaded metrics to AWS CloudWatch API"
        );
        for error in results.into_iter().filter_map(Result::err) {
            let reason = DisplayErrorContext(&error);
            error!(%reason, "Rejected request to the AWS CloudWatch API");
        }
    }

    /// Prepares the `PutMetricData` request that uploads one batch.
    fn request(&self, namespace: &str, batch: Batch) -> PutMetricDataFluentBuilder {
        debug!(
            count = batch.len(),
            namespace, "Sending metrics to CloudWatch under namespace"
        );
        debug!(chunk = ?batch, namespace, "Sending metrics to CloudWatch content");
        self.client
            .put_metric_data()
            .namespace(namespace)
            .set_metric_data(Some(batch))
    }

    fn pending(&self) -> MutexGuard<'_, Pending> {
        // A poisoned lock still guards a usable map: an interrupted update only loses the
        // metrics that had not been appended yet.
        self.pending.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests;
