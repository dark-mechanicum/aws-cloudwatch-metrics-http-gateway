//! Helpers shared by the unit tests: a CloudWatch API that records uploads instead of
//! receiving them over the network, and a way to read what a test logged.

use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;
use std::{env, fs, io, process};

use aws_sdk_cloudwatch::Client;
use aws_sdk_cloudwatch::config::{BehaviorVersion, Credentials, Region};
use aws_sdk_cloudwatch::primitives::DateTime;
use aws_smithy_http_client::test_util::infallible_client_fn;
use hyper::StatusCode;
use serde_json::Value;
use tokio::time::Instant;
use tracing_subscriber::layer::SubscriberExt;

use crate::buffer::{MetricsBuffer, with_upload_retries};
use crate::log_levels;
use crate::memory::MemoryFiles;
use crate::payload::MetricsPayload;
use crate::server::Api;

/// A flush interval that never elapses during a test, so that a test decides when to flush.
pub const NEVER_FLUSH: Duration = Duration::from_secs(3600);

/// A request body limit that no test request reaches.
const ROOMY_BODY_SIZE: usize = 16 * 1024 * 1024;

/// The body of a successful `PutMetricData` response: an empty CBOR map.
const EMPTY_CBOR_MAP: [u8; 1] = [0xa0];

/// Stands in for the CloudWatch API. It records every `PutMetricData` request it is sent,
/// answers the first `failures` of them with `failure` and accepts the ones after that.
#[derive(Clone)]
pub struct FakeCloudWatch {
    uploads: Arc<Mutex<Vec<Upload>>>,
    failure: StatusCode,
    failures: usize,
}

impl FakeCloudWatch {
    /// A CloudWatch API that accepts every upload.
    pub fn accepting() -> Self {
        Self::failing_first(0, StatusCode::OK)
    }

    /// A CloudWatch API that rejects every upload as invalid.
    pub fn rejecting() -> Self {
        Self::failing(StatusCode::BAD_REQUEST)
    }

    /// A CloudWatch API that answers every upload with `failure`.
    pub fn failing(failure: StatusCode) -> Self {
        Self::failing_first(usize::MAX, failure)
    }

    /// A CloudWatch API that answers the first `failures` uploads with `failure`.
    pub fn failing_first(failures: usize, failure: StatusCode) -> Self {
        Self {
            uploads: Arc::default(),
            failure,
            failures,
        }
    }

    /// The HTTP API in front of this CloudWatch API, with no limit a test request reaches.
    pub fn api(&self) -> Api {
        Api {
            buffer: self.buffer(),
            max_body_size: ROOMY_BODY_SIZE,
        }
    }

    /// A metrics buffer that uploads to this API and only flushes when a test asks it to.
    pub fn buffer(&self) -> MetricsBuffer {
        self.buffer_flushing_every(NEVER_FLUSH)
    }

    pub fn buffer_flushing_every(&self, flush_interval: Duration) -> MetricsBuffer {
        MetricsBuffer::new(self.client(), flush_interval, None)
    }

    /// A metrics buffer whose metrics may take `memory_limit` bytes.
    pub fn buffer_limited_to(&self, memory_limit: usize) -> MetricsBuffer {
        MetricsBuffer::new(self.client(), NEVER_FLUSH, Some(memory_limit))
    }

    /// The requests received so far.
    pub fn uploads(&self) -> Vec<Upload> {
        self.uploads.lock().expect("uploads lock").clone()
    }

    fn client(&self) -> Client {
        let fake = self.clone();
        let http_client = infallible_client_fn(move |request| {
            let body = request.body().bytes().expect("request body is in memory");
            let upload = Upload {
                body: body.to_vec(),
                received_at: Instant::now(),
            };
            let mut uploads = fake.uploads.lock().expect("uploads lock");
            let fails = uploads.len() < fake.failures;
            uploads.push(upload);
            hyper::Response::builder()
                .status(if fails { fake.failure } else { StatusCode::OK })
                .header("smithy-protocol", "rpc-v2-cbor")
                .body(EMPTY_CBOR_MAP.to_vec())
                .expect("response is valid")
        });
        let config = aws_sdk_cloudwatch::Config::builder()
            .behavior_version(BehaviorVersion::latest())
            .region(Region::new("us-east-1"))
            .credentials_provider(Credentials::new("test", "test", None, None, "test"))
            // Bodies stay readable: large requests would be gzipped otherwise.
            .disable_request_compression(true)
            .http_client(http_client);
        // Failed uploads are retried the way the gateway retries them.
        Client::from_conf(with_upload_retries(config).build())
    }
}

/// One `PutMetricData` request: its CBOR body, and when it arrived.
#[derive(Clone)]
pub struct Upload {
    body: Vec<u8>,
    pub received_at: Instant,
}

impl Upload {
    /// How many metrics the request carries.
    pub fn metric_count(&self) -> usize {
        self.occurrences("MetricName")
    }

    /// The size of the request body in bytes.
    pub fn size(&self) -> usize {
        self.body.len()
    }

    /// Whether `text` appears in the request, as a namespace, a metric name or a dimension.
    pub fn contains(&self, text: &str) -> bool {
        self.occurrences(text) > 0
    }

    fn occurrences(&self, text: &str) -> usize {
        self.body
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

/// Memory files as Linux would write them: the limits of the container and the memory of
/// the host. A file that is given no content does not exist.
pub fn memory_files(container_limits: [&str; 2], meminfo: &str) -> MemoryFiles {
    MemoryFiles {
        container_limits: container_limits.map(temp_file),
        host_memory: temp_file(meminfo),
    }
}

/// A path that no other test uses, holding `content` unless that is empty.
fn temp_file(content: &str) -> PathBuf {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let name = format!(
        "gateway-test-{}-{}",
        process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    );
    let path = env::temp_dir().join(name);
    if !content.is_empty() {
        fs::write(&path, content).expect("temporary file is written");
    }
    path
}
