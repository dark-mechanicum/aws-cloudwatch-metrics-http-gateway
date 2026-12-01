//! Unit tests for buffering metrics and uploading them to CloudWatch.

use std::sync::Arc;
use std::thread;
use std::time::Duration;

use tokio::sync::oneshot;

use crate::test_support::{FakeCloudWatch, Logs, payload};

const FLUSH_INTERVAL: Duration = Duration::from_secs(30);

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

    buffer.flush().await;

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

    buffer.flush().await;

    assert_eq!(metric_counts(&cloudwatch), [1000, 1000, 400]);
}

#[tokio::test]
async fn uploads_a_full_batch_on_its_own() {
    let cloudwatch = FakeCloudWatch::accepting();
    let buffer = cloudwatch.buffer();
    buffer.add(vec![payload("MyApp", "requests", 1000)]);
    buffer.add(vec![payload("MyApp", "requests", 1)]);

    buffer.flush().await;

    assert_eq!(metric_counts(&cloudwatch), [1000, 1]);
}

#[tokio::test]
async fn uploads_nothing_when_no_metric_is_buffered() {
    let cloudwatch = FakeCloudWatch::accepting();
    let buffer = cloudwatch.buffer();
    let logs = Logs::capture();

    buffer.flush().await;
    buffer.add(Vec::new());
    buffer.add(vec![payload("MyApp", "requests", 0)]);
    buffer.flush().await;

    assert!(cloudwatch.uploads().is_empty());
    assert_eq!(logs.text(), "");
}

#[tokio::test]
async fn uploads_every_metric_only_once() {
    let cloudwatch = FakeCloudWatch::accepting();
    let buffer = cloudwatch.buffer();
    buffer.add(vec![payload("MyApp", "requests", 3)]);

    buffer.flush().await;
    buffer.flush().await;

    assert_eq!(metric_counts(&cloudwatch), [3]);
}

#[tokio::test]
async fn logs_how_much_a_flush_uploaded() {
    let cloudwatch = FakeCloudWatch::accepting();
    let buffer = cloudwatch.buffer();
    let logs = Logs::capture();
    buffer.add(vec![
        payload("Orders", "created", 1000),
        payload("Orders", "created", 1),
        payload("Billing", "charged", 2),
    ]);

    buffer.flush().await;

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
    buffer.flush().await;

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

    buffer.flush().await;
    buffer.flush().await;

    assert_eq!(
        cloudwatch.uploads().len(),
        1,
        "the request is not sent again"
    );
    let rejections = logs.lines_with("Rejected request to the AWS CloudWatch API");
    assert_eq!(rejections.len(), 1);
    assert_eq!(rejections[0]["level"], "ERROR");
    let reason = rejections[0]["reason"].as_str().expect("reason is logged");
    assert!(!reason.is_empty());
}

#[tokio::test(start_paused = true)]
async fn flushes_once_per_interval_and_once_more_when_stopped() {
    let cloudwatch = FakeCloudWatch::accepting();
    let buffer = cloudwatch.buffer_flushing_every(FLUSH_INTERVAL);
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
    buffer.flush().await;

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
                    buffer.flush().await;
                }
            })
        })
        .collect();
    for writer in writers {
        writer.await.expect("writer finishes");
    }
    buffer.flush().await;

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
            buffer.flush().await;
        });
    });
    other.join().expect("other thread finishes");

    let buffer = FakeCloudWatch::accepting().buffer();
    buffer.add(vec![payload("MyApp", "requests", 2)]);
    buffer.flush().await;

    let sending = logs.lines_with("Sending metrics to CloudWatch under namespace");
    assert_eq!(
        sending.len(),
        1,
        "only the lines of this thread are captured"
    );
    assert_eq!(sending[0]["namespace"], "MyApp");
}
