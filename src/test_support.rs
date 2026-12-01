//! Helpers shared by the unit tests: a CloudWatch API that records uploads instead of
//! receiving them over the network, and a way to read what a test logged.

use std::cell::RefCell;
use std::io;
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;

use aws_sdk_cloudwatch::Client;
use aws_sdk_cloudwatch::config::retry::RetryConfig;
use aws_sdk_cloudwatch::config::{BehaviorVersion, Credentials, Region};
use aws_sdk_cloudwatch::primitives::DateTime;
use aws_smithy_http_client::test_util::infallible_client_fn;
use hyper::StatusCode;
use serde_json::Value;
use tracing_subscriber::layer::SubscriberExt;

use crate::buffer::MetricsBuffer;
use crate::log_levels;
use crate::payload::MetricsPayload;

/// A flush interval that never elapses during a test, so that a test decides when to flush.
pub const NEVER_FLUSH: Duration = Duration::from_secs(3600);

/// The body of a successful `PutMetricData` response: an empty CBOR map.
const EMPTY_CBOR_MAP: [u8; 1] = [0xa0];

/// Stands in for the CloudWatch API. It records every `PutMetricData` request it is sent and
/// answers all of them with the same status.
#[derive(Clone)]
pub struct FakeCloudWatch {
    uploads: Arc<Mutex<Vec<Upload>>>,
    status: StatusCode,
}

impl FakeCloudWatch {
    /// A CloudWatch API that accepts every upload.
    pub fn accepting() -> Self {
        Self::answering(StatusCode::OK)
    }

    /// A CloudWatch API that rejects every upload.
    pub fn rejecting() -> Self {
        Self::answering(StatusCode::BAD_REQUEST)
    }

    fn answering(status: StatusCode) -> Self {
        Self {
            uploads: Arc::default(),
            status,
        }
    }

    /// A metrics buffer that uploads to this API and only flushes when a test asks it to.
    pub fn buffer(&self) -> MetricsBuffer {
        self.buffer_flushing_every(NEVER_FLUSH)
    }

    pub fn buffer_flushing_every(&self, flush_interval: Duration) -> MetricsBuffer {
        MetricsBuffer::new(self.client(), flush_interval)
    }

    /// The requests received so far.
    pub fn uploads(&self) -> Vec<Upload> {
        self.uploads.lock().expect("uploads lock").clone()
    }

    fn client(&self) -> Client {
        let fake = self.clone();
        let http_client = infallible_client_fn(move |request| {
            let body = request.body().bytes().expect("request body is in memory");
            let upload = Upload(body.to_vec());
            fake.uploads.lock().expect("uploads lock").push(upload);
            hyper::Response::builder()
                .status(fake.status)
                .header("smithy-protocol", "rpc-v2-cbor")
                .body(EMPTY_CBOR_MAP.to_vec())
                .expect("response is valid")
        });
        let config = aws_sdk_cloudwatch::Config::builder()
            .behavior_version(BehaviorVersion::latest())
            .region(Region::new("us-east-1"))
            .credentials_provider(Credentials::new("test", "test", None, None, "test"))
            .retry_config(RetryConfig::disabled())
            // Bodies stay readable: large requests would be gzipped otherwise.
            .disable_request_compression(true)
            .http_client(http_client)
            .build();
        Client::from_conf(config)
    }
}

/// The CBOR body of one `PutMetricData` request.
#[derive(Clone)]
pub struct Upload(Vec<u8>);

impl Upload {
    /// How many metrics the request carries.
    pub fn metric_count(&self) -> usize {
        self.occurrences("MetricName")
    }

    /// Whether `text` appears in the request, as a namespace, a metric name or a dimension.
    pub fn contains(&self, text: &str) -> bool {
        self.occurrences(text) > 0
    }

    fn occurrences(&self, text: &str) -> usize {
        self.0
            .windows(text.len())
            .filter(|window| *window == text.as_bytes())
            .count()
    }
}

thread_local! {
    /// The log lines written by the current thread. Every test runs on a thread of its own.
    static CAPTURED: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// The log lines written by the current test.
///
/// One subscriber serves the whole test process and keeps the lines of each thread apart. A
/// subscriber per test looks simpler but loses events at random: while only one of them is
/// alive, tracing asks the first thread that reaches an event whether anyone wants it, and
/// that thread may belong to a test that captures nothing.
pub struct Logs;

impl Logs {
    /// Starts capturing the lines of the current thread, at the levels of `DEBUG=1`.
    pub fn capture() -> Self {
        static INSTALL: Once = Once::new();
        INSTALL.call_once(|| {
            let json_lines = tracing_subscriber::fmt::layer()
                .json()
                .flatten_event(true)
                .without_time()
                .with_writer(|| ThreadWriter);
            let subscriber = tracing_subscriber::registry()
                .with(json_lines)
                .with(log_levels(Some("1".into())));
            tracing::subscriber::set_global_default(subscriber)
                .expect("no other subscriber is installed");
        });
        // Events another thread reached while the subscriber was being installed are switched
        // on here at the latest.
        tracing::callsite::rebuild_interest_cache();
        CAPTURED.with_borrow_mut(Vec::clear);
        Self
    }

    pub fn text(&self) -> String {
        let bytes = CAPTURED.with_borrow(Vec::clone);
        String::from_utf8(bytes).expect("logs are UTF-8")
    }

    /// The captured lines that carry `message`.
    pub fn lines_with(&self, message: &str) -> Vec<Value> {
        self.text()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).expect("log line is JSON"))
            .filter(|line| line["message"] == message)
            .collect()
    }
}

/// Appends what is logged to the lines of the thread that logs it.
struct ThreadWriter;

impl io::Write for ThreadWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        CAPTURED.with_borrow_mut(|captured| captured.extend_from_slice(bytes));
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The time requests are considered to be received at in tests.
pub fn received_at() -> DateTime {
    DateTime::from_secs(1_700_000_000)
}

/// A valid payload with `count` metrics that are all called `metric_name`.
pub fn payload(namespace: &str, metric_name: &str, count: usize) -> MetricsPayload {
    let datum = serde_json::json!({ "MetricName": metric_name, "Unit": "Count", "Value": 1 });
    let json = serde_json::json!({ "Namespace": namespace, "MetricData": vec![datum; count] });
    MetricsPayload::parse(json, received_at()).expect("payload is valid")
}
