//! Unit tests for buffering metrics and uploading them to CloudWatch.

use std::sync::Arc;
use std::thread;
use std::time::Duration;

use aws_sdk_cloudwatch::types::{Dimension, MetricDatum};
use hyper::StatusCode;
use tokio::sync::oneshot;

use super::{MAX_REQUEST_BYTES, MetricsBuffer, estimated_size};
use crate::payload::MetricsPayload;
use crate::test_support::{FakeCloudWatch, Logs, NEVER_FLUSH, payload};

const FLUSH_INTERVAL: Duration = Duration::from_secs(30);

/// How long a test waits for an upload before it gives up.
const PATIENCE: Duration = Duration::from_secs(10);

/// The longest the SDK waits before a retry.
const LONGEST_RETRY_DELAY: Duration = Duration::from_secs(20);

/// Uploads what is buffered and waits until CloudWatch has answered every upload.
async fn flush(buffer: &MetricsBuffer) {
    // A stop signal that has already fired makes this a single, final flush.
    buffer.flush_periodically(async {}).await;
}

/// Waits until CloudWatch has received `count` uploads, without flushing anything.
async fn received(cloudwatch: &FakeCloudWatch, count: usize) {
    let arrived = tokio::time::timeout(PATIENCE, async {
        while cloudwatch.uploads().len() < count {
            tokio::task::yield_now().await;
        }
    });
    arrived.await.expect("the uploads arrive in time");
}

/// A metric with as many dimensions as CloudWatch allows, all of the greatest length.
fn heavy_metric() -> MetricDatum {
    let text = "x".repeat(255);
    let dimension = Dimension::builder().name(&text).value(&text).build();
    MetricDatum::builder()
        .metric_name("heavy")
        .set_dimensions(Some(vec![dimension; 30]))
        .build()
}

/// A metric that is larger than a whole CloudWatch request.
fn oversized_metric() -> MetricDatum {
    MetricDatum::builder()
        .metric_name("oversized")
        .set_values(Some(vec![1.0; MAX_REQUEST_BYTES / 8]))
        .build()
}

fn payload_of(metric_data: Vec<MetricDatum>) -> MetricsPayload {
    MetricsPayload {
        namespace: "MyApp".to_owned(),
        metric_data,
    }
}

/// How many metrics each upload carried, largest first.
fn metric_counts(cloudwatch: &FakeCloudWatch) -> Vec<usize> {
    let mut counts: Vec<usize> = cloudwatch
        .uploads()
        .iter()
        .map(|upload| upload.metric_count())
        .collect();
    counts.sort_unstable_by(|a, b| b.cmp(a));
    counts
}

#[tokio::test]
async fn uploads_the_metrics_of_each_namespace_in_one_request() {
    let cloudwatch = FakeCloudWatch::accepting();
    let buffer = cloudwatch.buffer();
    buffer.add(vec![
        payload("Orders", "created", 2),
        payload("Billing", "charged", 1),
        payload("Orders", "shipped", 3),
    ]);

    flush(&buffer).await;

    let uploads = cloudwatch.uploads();
    assert_eq!(uploads.len(), 2);
    let orders = uploads.iter().find(|upload| upload.contains("Orders"));
    let orders = orders.expect("the Orders namespace is uploaded");
    assert_eq!(orders.metric_count(), 5);
    assert!(orders.contains("created") && orders.contains("shipped"));
    assert!(!orders.contains("charged"));
    let billing = uploads.iter().find(|upload| upload.contains("Billing"));
    let billing = billing.expect("the Billing namespace is uploaded");
    assert_eq!(billing.metric_count(), 1);
    assert!(billing.contains("charged"));
}

#[tokio::test]
async fn splits_a_namespace_into_requests_of_at_most_1000_metrics() {
    let cloudwatch = FakeCloudWatch::accepting();
    let buffer = cloudwatch.buffer();
    // Three payloads of 800 metrics: batches fill up across payloads, 1000 + 1000 + 400.
    buffer.add(vec![
        payload("MyApp", "requests", 800),
        payload("MyApp", "requests", 800),
    ]);
    buffer.add(vec![payload("MyApp", "requests", 800)]);

    flush(&buffer).await;

    assert_eq!(metric_counts(&cloudwatch), [1000, 1000, 400]);
}

#[tokio::test]
async fn uploads_a_full_batch_on_its_own() {
    let cloudwatch = FakeCloudWatch::accepting();
    let buffer = cloudwatch.buffer();
    buffer.add(vec![payload("MyApp", "requests", 1000)]);
    buffer.add(vec![payload("MyApp", "requests", 1)]);

    flush(&buffer).await;

    assert_eq!(metric_counts(&cloudwatch), [1000, 1]);
}

#[tokio::test]
async fn uploads_a_batch_as_soon_as_it_is_full_without_waiting_for_a_flush() {
    let cloudwatch = FakeCloudWatch::accepting();
    let buffer = cloudwatch.buffer();

    buffer.add(vec![payload("MyApp", "requests", 999)]);
    tokio::task::yield_now().await;
    assert!(
        cloudwatch.uploads().is_empty(),
        "a batch that can take more metrics waits for the flush"
    );
    buffer.add(vec![payload("MyApp", "requests", 1)]);
    received(&cloudwatch, 1).await;
    buffer.add(vec![payload("MyApp", "requests", 2500)]);
    received(&cloudwatch, 3).await;

    assert_eq!(metric_counts(&cloudwatch), [1000, 1000, 1000]);
    flush(&buffer).await;
    assert_eq!(metric_counts(&cloudwatch), [1000, 1000, 1000, 500]);
}

#[tokio::test]
async fn uploads_a_batch_before_it_outgrows_a_cloudwatch_request() {
    let metrics_per_request = MAX_REQUEST_BYTES / estimated_size(&heavy_metric());
    assert!(
        (2..500).contains(&metrics_per_request),
        "the size limit is reached before the limit of 1000 metrics"
    );
    let cloudwatch = FakeCloudWatch::accepting();
    let buffer = cloudwatch.buffer();

    buffer.add(vec![payload_of(vec![
        heavy_metric();
        metrics_per_request + 1
    ])]);
    received(&cloudwatch, 1).await;

    assert_eq!(metric_counts(&cloudwatch), [metrics_per_request]);
    flush(&buffer).await;
    assert_eq!(metric_counts(&cloudwatch), [metrics_per_request, 1]);
}

#[tokio::test]
async fn estimates_a_metric_larger_than_cloudwatch_encodes_it() {
    let cloudwatch = FakeCloudWatch::accepting();
    let buffer = cloudwatch.buffer();
    let metrics = [
        heavy_metric(),
        payload("MyApp", "light", 1).metric_data.remove(0),
    ];

    for metric in metrics {
        let estimate = estimated_size(&metric);
        buffer.add(vec![payload_of(vec![metric])]);
        flush(&buffer).await;
        let uploads = cloudwatch.uploads();
        let encoded = uploads.last().expect("the metric is uploaded").size();
        assert!(estimate > encoded, "estimate {estimate}, encoded {encoded}");
    }
}

#[tokio::test]
async fn uploads_a_metric_that_is_larger_than_a_request_on_its_own() {
    let cloudwatch = FakeCloudWatch::accepting();
    let buffer = cloudwatch.buffer();
    let light = payload("MyApp", "light", 1).metric_data.remove(0);

    buffer.add(vec![payload_of(vec![
        oversized_metric(),
        light,
        oversized_metric(),
    ])]);
    flush(&buffer).await;

    assert_eq!(
        metric_counts(&cloudwatch),
        [1, 1, 1],
        "no request is empty and none holds two metrics"
    );
    let uploads = cloudwatch.uploads();
    let oversized = uploads.iter().filter(|upload| upload.contains("oversized"));
    assert_eq!(oversized.count(), 2);
}

#[tokio::test]
async fn uploads_nothing_when_no_metric_is_buffered() {
    let cloudwatch = FakeCloudWatch::accepting();
    let buffer = cloudwatch.buffer();
    let logs = Logs::capture();

    flush(&buffer).await;
    buffer.add(Vec::new());
    buffer.add(vec![payload("MyApp", "requests", 0)]);
    flush(&buffer).await;

    assert!(cloudwatch.uploads().is_empty());
    assert_eq!(logs.text(), "");
}

#[tokio::test]
async fn uploads_every_metric_only_once() {
    let cloudwatch = FakeCloudWatch::accepting();
    let buffer = cloudwatch.buffer();
    buffer.add(vec![payload("MyApp", "requests", 3)]);

    flush(&buffer).await;
    flush(&buffer).await;

    assert_eq!(metric_counts(&cloudwatch), [3]);
}

#[tokio::test(start_paused = true)]
async fn counts_the_metrics_it_holds_until_they_are_uploaded_or_dropped() {
    let metric_size = estimated_size(&payload("MyApp", "requests", 1).metric_data[0]);
    let failing = FakeCloudWatch::failing(StatusCode::INTERNAL_SERVER_ERROR);
    for cloudwatch in [FakeCloudWatch::accepting(), failing] {
        let buffer = cloudwatch.buffer_limited_to(100 * metric_size);
        let has_room = || buffer.memory().reserve(0).is_ok();

        buffer.add(vec![payload("MyApp", "requests", 94)]);
        assert!(has_room(), "94 metrics are held");
        buffer.add(vec![payload("Other", "requests", 1)]);
        assert!(!has_room(), "95 metrics are held");
        flush(&buffer).await;

        assert!(
            buffer.memory().reserve(100 * metric_size).is_ok(),
            "none is held"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn logs_how_many_requests_the_memory_limit_refused_once_per_interval() {
    let cloudwatch = FakeCloudWatch::accepting();
    let buffer = cloudwatch.buffer_limited_to(100);
    let logs = Logs::capture();
    let refusals = || logs.lines_with("Memory limit reached, refused requests");
    let (stop, stopped) = oneshot::channel::<()>();

    let scenario = async {
        for _ in 0..3 {
            assert!(buffer.memory().reserve(101).is_err());
        }
        assert!(refusals().is_empty(), "not a line per refusal");
        tokio::time::sleep(NEVER_FLUSH + FLUSH_INTERVAL).await;
        assert_eq!(refusals().len(), 1);

        assert!(buffer.memory().reserve(101).is_err());
        drop(stop);
    };
    tokio::join!(buffer.flush_periodically(stopped), scenario);

    let refusals = refusals();
    assert_eq!(refusals.len(), 2, "stopping logs the rest");
    assert_eq!(refusals[0]["level"], "WARN");
    assert_eq!(refusals[0]["requests"], 3);
    assert_eq!(refusals[1]["requests"], 1);
}

#[tokio::test]
async fn logs_how_much_was_uploaded() {
    let cloudwatch = FakeCloudWatch::accepting();
    let buffer = cloudwatch.buffer();
    let logs = Logs::capture();
    buffer.add(vec![
        payload("Orders", "created", 1000),
        payload("Orders", "created", 1),
        payload("Billing", "charged", 2),
    ]);

    flush(&buffer).await;

    let summaries = logs.lines_with("Uploaded metrics to AWS CloudWatch API");
    assert_eq!(summaries.len(), 1);
    assert_eq!(summaries[0]["level"], "INFO");
    assert_eq!(summaries[0]["metrics"], 1003);
    assert_eq!(summaries[0]["requests"], 3);
    assert!(
        logs.lines_with("Rejected request to the AWS CloudWatch API")
            .is_empty()
    );
}

#[tokio::test]
async fn logs_buffered_and_uploaded_metrics_at_debug_level() {
    let cloudwatch = FakeCloudWatch::accepting();
    let buffer = cloudwatch.buffer();
    let logs = Logs::capture();

    buffer.add(vec![payload("MyApp", "requests", 2)]);
    flush(&buffer).await;

    let added = logs.lines_with("Added metric to buffer");
    assert_eq!(added.len(), 2);
    assert_eq!(added[0]["level"], "DEBUG");
    let sending = logs.lines_with("Sending metrics to CloudWatch under namespace");
    assert_eq!(sending.len(), 1);
    assert_eq!(sending[0]["count"], 2);
    assert_eq!(sending[0]["namespace"], "MyApp");
    let content = logs.lines_with("Sending metrics to CloudWatch content");
    assert_eq!(content.len(), 1);
    let chunk = content[0]["chunk"]
        .as_str()
        .expect("chunk is logged as text");
    assert!(chunk.contains("requests"), "chunk: {chunk}");
}

#[tokio::test]
async fn drops_the_metrics_of_a_rejected_request() {
    let cloudwatch = FakeCloudWatch::rejecting();
    let buffer = cloudwatch.buffer();
    let logs = Logs::capture();
    buffer.add(vec![payload("MyApp", "requests", 2)]);

    flush(&buffer).await;
    flush(&buffer).await;

    assert_eq!(
        cloudwatch.uploads().len(),
        1,
        "a request CloudWatch refuses as invalid is not sent again"
    );
    let rejections = logs.lines_with("Rejected request to the AWS CloudWatch API");
    assert_eq!(rejections.len(), 1);
    assert_eq!(rejections[0]["level"], "ERROR");
    assert_eq!(rejections[0]["metrics"], 2);
    let reason = rejections[0]["reason"].as_str().expect("reason is logged");
    assert!(!reason.is_empty());
    assert!(
        logs.lines_with("Uploaded metrics to AWS CloudWatch API")
            .is_empty(),
        "dropped metrics are not counted as uploaded"
    );
}

#[tokio::test(start_paused = true)]
async fn sends_a_failed_upload_again_10_times_before_it_drops_the_metrics() {
    let failures = [
        StatusCode::INTERNAL_SERVER_ERROR,
        StatusCode::SERVICE_UNAVAILABLE,
        StatusCode::TOO_MANY_REQUESTS,
    ];
    for failure in failures {
        let cloudwatch = FakeCloudWatch::failing(failure);
        let buffer = cloudwatch.buffer();
        let logs = Logs::capture();
        buffer.add(vec![payload("MyApp", "requests", 2)]);

        flush(&buffer).await;

        assert_eq!(cloudwatch.uploads().len(), 11, "failure: {failure}");
        let rejections = logs.lines_with("Rejected request to the AWS CloudWatch API");
        assert_eq!(rejections.len(), 1, "failure: {failure}");
        assert_eq!(rejections[0]["metrics"], 2);
    }
}

#[tokio::test(start_paused = true)]
async fn uploads_the_metrics_when_a_retry_succeeds() {
    let cloudwatch = FakeCloudWatch::failing_first(10, StatusCode::SERVICE_UNAVAILABLE);
    let buffer = cloudwatch.buffer();
    let logs = Logs::capture();
    buffer.add(vec![payload("MyApp", "requests", 2)]);

    flush(&buffer).await;

    assert_eq!(cloudwatch.uploads().len(), 11);
    let summaries = logs.lines_with("Uploaded metrics to AWS CloudWatch API");
    assert_eq!(summaries.len(), 1);
    assert_eq!(summaries[0]["metrics"], 2);
    assert_eq!(summaries[0]["requests"], 1);
    assert!(
        logs.lines_with("Rejected request to the AWS CloudWatch API")
            .is_empty()
    );
}

#[tokio::test(start_paused = true)]
async fn waits_longer_before_each_retry_while_cloudwatch_throttles() {
    let cloudwatch = FakeCloudWatch::failing(StatusCode::TOO_MANY_REQUESTS);
    let buffer = cloudwatch.buffer();
    buffer.add(vec![payload("MyApp", "requests", 1)]);

    flush(&buffer).await;

    let arrivals: Vec<_> = cloudwatch
        .uploads()
        .iter()
        .map(|upload| upload.received_at)
        .collect();
    let delays: Vec<Duration> = arrivals.windows(2).map(|pair| pair[1] - pair[0]).collect();
    assert_eq!(delays.len(), 10);
    // The SDK picks every delay at random below a ceiling that doubles: 1, 2, 4... seconds.
    for (retry, delay) in delays.iter().enumerate() {
        let ceiling = Duration::from_secs(1 << retry).min(LONGEST_RETRY_DELAY);
        assert!(*delay <= ceiling, "retry {retry} waited {delay:?}");
    }
    // Ten delays that all stay below the first ceiling would be a one in a billion draw.
    let longest = delays.iter().max().expect("there are delays");
    assert!(*longest > Duration::from_secs(1), "delays: {delays:?}");
}

#[tokio::test(start_paused = true)]
async fn retries_every_failed_upload_however_many_fail_at_once() {
    // More failures than the SDK retries by default before it gives up on retrying at all.
    const NAMESPACES: usize = 60;
    let cloudwatch = FakeCloudWatch::failing(StatusCode::INTERNAL_SERVER_ERROR);
    let buffer = cloudwatch.buffer();
    let payloads = (0..NAMESPACES).map(|index| payload(&format!("App{index}"), "requests", 1));
    buffer.add(payloads.collect());

    flush(&buffer).await;

    assert_eq!(cloudwatch.uploads().len(), NAMESPACES * 11);
}

#[tokio::test(start_paused = true)]
async fn flushes_once_per_interval_and_once_more_when_stopped() {
    let cloudwatch = FakeCloudWatch::accepting();
    let buffer = cloudwatch.buffer_flushing_every(FLUSH_INTERVAL);
    let logs = Logs::capture();
    let (stop, stopped) = oneshot::channel::<()>();

    let scenario = async {
        buffer.add(vec![payload("MyApp", "first", 1)]);
        tokio::time::sleep(FLUSH_INTERVAL / 2).await;
        assert!(
            cloudwatch.uploads().is_empty(),
            "nothing is uploaded before the interval"
        );

        tokio::time::sleep(FLUSH_INTERVAL).await;
        assert_eq!(
            metric_counts(&cloudwatch),
            [1],
            "the interval flushes the buffer"
        );

        tokio::time::sleep(FLUSH_INTERVAL).await;
        let summaries = logs.lines_with("Uploaded metrics to AWS CloudWatch API");
        assert_eq!(summaries.len(), 1, "the next interval logs the upload");
        assert_eq!(summaries[0]["metrics"], 1);

        buffer.add(vec![payload("MyApp", "last", 2)]);
        drop(stop);
    };
    tokio::join!(buffer.flush_periodically(stopped), scenario);

    assert_eq!(
        metric_counts(&cloudwatch),
        [2, 1],
        "stopping flushes what is left"
    );
    assert!(cloudwatch.uploads()[1].contains("last"));
    let summaries = logs.lines_with("Uploaded metrics to AWS CloudWatch API");
    assert_eq!(summaries.len(), 2, "stopping logs what it uploaded");
    assert_eq!(summaries[1]["metrics"], 2);
}

#[tokio::test]
async fn keeps_working_after_a_thread_panicked_while_holding_the_lock() {
    let cloudwatch = FakeCloudWatch::accepting();
    let buffer = Arc::new(cloudwatch.buffer());
    buffer.add(vec![payload("MyApp", "before", 1)]);
    let poisoner = thread::spawn({
        let buffer = Arc::clone(&buffer);
        move || {
            let _pending = buffer.pending();
            panic!("poison the lock on purpose");
        }
    });
    assert!(poisoner.join().is_err());

    buffer.add(vec![payload("MyApp", "after", 1)]);
    flush(&buffer).await;

    assert_eq!(metric_counts(&cloudwatch), [2]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn loses_no_metric_when_requests_and_flushes_run_concurrently() {
    const TASKS: usize = 8;
    const PAYLOADS_PER_TASK: usize = 50;
    const METRICS_PER_PAYLOAD: usize = 7;
    let cloudwatch = FakeCloudWatch::accepting();
    let buffer = Arc::new(cloudwatch.buffer());

    let writers: Vec<_> = (0..TASKS)
        .map(|_| {
            let buffer = Arc::clone(&buffer);
            tokio::spawn(async move {
                for _ in 0..PAYLOADS_PER_TASK {
                    buffer.add(vec![payload("MyApp", "requests", METRICS_PER_PAYLOAD)]);
                    flush(&buffer).await;
                }
            })
        })
        .collect();
    for writer in writers {
        writer.await.expect("writer finishes");
    }
    flush(&buffer).await;

    let uploaded: usize = metric_counts(&cloudwatch).iter().sum();
    assert_eq!(uploaded, TASKS * PAYLOADS_PER_TASK * METRICS_PER_PAYLOAD);
}

/// Guards the log capture of the tests themselves. This order of events used to switch the
/// events off for the capturing test and made the test suite fail at random.
#[tokio::test]
async fn captures_events_that_a_thread_without_capture_logged_first() {
    let logs = Logs::capture();
    let other = thread::spawn(|| {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build();
        runtime.expect("runtime starts").block_on(async {
            let buffer = FakeCloudWatch::accepting().buffer();
            buffer.add(vec![payload("Other", "requests", 1)]);
            flush(&buffer).await;
        });
    });
    other.join().expect("other thread finishes");

    let buffer = FakeCloudWatch::accepting().buffer();
    buffer.add(vec![payload("MyApp", "requests", 2)]);
    flush(&buffer).await;

    let sending = logs.lines_with("Sending metrics to CloudWatch under namespace");
    assert_eq!(
        sending.len(),
        1,
        "only the lines of this thread are captured"
    );
    assert_eq!(sending[0]["namespace"], "MyApp");
}
