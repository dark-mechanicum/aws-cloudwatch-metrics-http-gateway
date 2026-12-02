//! Unit tests for the HTTP API. Every test talks to `serve` over a local socket, so requests
//! take the same path as in production: connection, routing, handler, response.

use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::os::fd::OwnedFd;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::timeout;

use super::{Api, serve};
use crate::test_support::{FakeCloudWatch, Logs, Upload};

const CORS_HEADERS: [(&str, &str); 3] = [
    ("access-control-allow-origin", "*"),
    ("access-control-allow-methods", "GET, POST, OPTIONS"),
    (
        "access-control-allow-headers",
        "Content-Type, X-Custom-User-Agent",
    ),
];

/// How long a test waits for the server before it gives up.
const PATIENCE: Duration = Duration::from_secs(10);

/// How long a stopping server is given to wrongly stop early.
const GRACE_CHECK_DELAY: Duration = Duration::from_millis(50);

const HEALTHCHECK: &str = "GET /healthcheck HTTP/1.1\r\nHost: gateway\r\nConnection: close\r\n\r\n";

/// The gateway serving on a local socket, in front of a fake CloudWatch API.
struct Server {
    cloudwatch: FakeCloudWatch,
    api: Arc<Api>,
    address: SocketAddr,
    stop: oneshot::Sender<()>,
    serving: JoinHandle<()>,
}

impl Server {
    async fn start() -> Self {
        Self::start_with(|api| api).await
    }

    /// Starts a server whose limits are the ones `limit` puts on an API without any.
    async fn start_with(limit: impl FnOnce(Api) -> Api) -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await;
        let cloudwatch = FakeCloudWatch::accepting();
        let api = limit(cloudwatch.api());
        Self::start_on(listener.expect("a local port is free"), cloudwatch, api)
    }

    fn start_on(listener: TcpListener, cloudwatch: FakeCloudWatch, api: Api) -> Self {
        let api = Arc::new(api);
        let address = listener.local_addr().expect("listener has an address");
        let (stop, stopped) = oneshot::channel::<()>();
        let serving = tokio::spawn(serve(listener, Arc::clone(&api), async {
            let _ = stopped.await;
        }));
        Self {
            cloudwatch,
            api,
            address,
            stop,
            serving,
        }
    }

    async fn connect(&self) -> TcpStream {
        let stream = TcpStream::connect(self.address).await;
        stream.expect("server accepts connections")
    }

    /// Sends one request on a connection of its own and reads the response.
    async fn send(&self, method: &str, target: &str, body: impl AsRef<[u8]>) -> Reply {
        let body = body.as_ref();
        let head = format!(
            "{method} {target} HTTP/1.1\r\nHost: gateway\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        // One write, so that the body has arrived by the time the response is sent: a server
        // that closes a connection with unread data resets it.
        let request = [head.as_bytes(), body].concat();
        let mut stream = self.connect().await;
        stream.write_all(&request).await.expect("request is sent");
        Reply::parse(&read_to_end(&mut stream).await)
    }

    async fn post(&self, target: &str, body: impl AsRef<[u8]>) -> Reply {
        self.send("POST", target, body).await
    }

    /// Flushes the buffer and returns everything uploaded so far.
    async fn uploads(&self) -> Vec<Upload> {
        // A stop signal that has already fired makes this a single, final flush.
        self.api.buffer.flush_periodically(async {}).await;
        self.cloudwatch.uploads()
    }

    /// Asks the server to stop and waits until it has.
    async fn stop(self) {
        drop(self.stop);
        self.serving.await.expect("server stops cleanly");
    }
}

/// A parsed HTTP response.
struct Reply {
    status: u16,
    headers: HashMap<String, String>,
    body: String,
}

impl Reply {
    fn parse(response: &str) -> Self {
        let (head, body) = response
            .split_once("\r\n\r\n")
            .expect("response has a head");
        let mut lines = head.lines();
        let status_line = lines.next().expect("response has a status line");
        let status = status_line
            .split(' ')
            .nth(1)
            .expect("status line has a code");
        let headers = lines
            .map(|line| line.split_once(": ").expect("header has a value"))
            .map(|(name, value)| (name.to_ascii_lowercase(), value.to_owned()))
            .collect();
        Self {
            status: status.parse().expect("status code is a number"),
            headers,
            body: body.to_owned(),
        }
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(String::as_str)
    }

    fn has_cors_headers(&self) -> bool {
        CORS_HEADERS
            .iter()
            .all(|(name, value)| self.header(name) == Some(value))
    }

    /// Whether this is a response with `status` and no content.
    fn is_empty_with_status(&self, status: u16) -> bool {
        self.status == status && self.body.is_empty() && self.header("content-type").is_none()
    }

    /// The text of the `{"error": "..."}` body.
    fn error(&self) -> String {
        assert_eq!(self.header("content-type"), Some("application/json"));
        let body: Value = serde_json::from_str(&self.body).expect("error body is JSON");
        let fields = body.as_object().expect("error body is an object");
        assert_eq!(fields.len(), 1, "error body has only the error field");
        let message = fields["error"].as_str().expect("error is text");
        message.to_owned()
    }
}

/// Sends `request` and returns everything the server answers until it closes the connection.
async fn exchange(stream: &mut TcpStream, request: &str) -> String {
    let sent = stream.write_all(request.as_bytes()).await;
    sent.expect("request is sent");
    read_to_end(stream).await
}

async fn read_to_end(stream: &mut TcpStream) -> String {
    let mut response = String::new();
    let read = timeout(PATIENCE, stream.read_to_string(&mut response)).await;
    let read = read.expect("server answers and closes the connection in time");
    read.expect("response is read");
    response
}

fn valid_payload(metric_name: &str) -> Value {
    json!({
        "Namespace": "MyApp",
        "MetricData": [{ "MetricName": metric_name, "Unit": "Count", "Value": 1 }],
    })
}

#[tokio::test]
async fn answers_the_healthcheck() {
    let server = Server::start().await;

    let reply = server.send("GET", "/healthcheck", "").await;

    assert!(reply.is_empty_with_status(200));
    assert_eq!(reply.header("content-length"), Some("0"));
}

#[tokio::test]
async fn answers_preflight_requests_on_every_route() {
    let server = Server::start().await;
    for target in ["/healthcheck", "/metrics", "/batch"] {
        let reply = server.send("OPTIONS", target, "").await;
        assert!(reply.is_empty_with_status(204), "target: {target}");
    }
}

#[tokio::test]
async fn answers_not_found_for_any_other_method_or_target() {
    let server = Server::start().await;
    let cases = [
        ("GET", "/"),
        ("GET", "/metrics"),
        ("GET", "/batch"),
        ("POST", "/healthcheck"),
        ("PUT", "/batch"),
        ("DELETE", "/unknown"),
        ("OPTIONS", "/unknown"),
        ("GET", "/HealthCheck"),
        ("POST", "/metrics/"),
        // A query string makes a route unknown, even an empty one.
        ("POST", "/metrics?x=1"),
        ("GET", "/healthcheck?"),
        ("OPTIONS", "/batch?x"),
        ("OPTIONS", "*"),
    ];
    for (method, target) in cases {
        let reply = server.send(method, target, "").await;
        assert_eq!(reply.status, 404, "{method} {target}");
        assert_eq!(reply.body, r#"{"error":"Not Found"}"#, "{method} {target}");
        assert_eq!(reply.error(), "Not Found");
    }
    assert!(server.uploads().await.is_empty());
}

#[tokio::test]
async fn answers_not_found_without_a_body_to_head_requests() {
    let server = Server::start().await;

    let reply = server.send("HEAD", "/healthcheck", "").await;

    assert_eq!(reply.status, 404);
    assert_eq!(reply.header("content-type"), Some("application/json"));
    assert_eq!(reply.body, "");
}

#[tokio::test]
async fn logs_requests_it_cannot_route() {
    let logs = Logs::capture();
    let server = Server::start().await;

    server.send("PUT", "/batch?x=1", "").await;

    let warnings = logs.lines_with("Invalid request URL or method");
    assert_eq!(warnings.len(), 1);
    assert_eq!(warnings[0]["level"], "WARN");
    assert_eq!(warnings[0]["url"], "/batch?x=1");
    assert_eq!(warnings[0]["method"], "PUT");
}

#[tokio::test]
async fn puts_cors_headers_on_every_response() {
    let server = Server::start().await;
    let valid = valid_payload("Requests").to_string();
    let replies = [
        server.send("GET", "/healthcheck", "").await,
        server.send("OPTIONS", "/metrics", "").await,
        server.post("/metrics", valid).await,
        server.post("/metrics", "{}").await,
        server.post("/batch", "{}").await,
        server.send("GET", "/unknown", "").await,
    ];

    let statuses: Vec<u16> = replies.iter().map(|reply| reply.status).collect();
    assert_eq!(statuses, [200, 204, 202, 400, 400, 404]);
    for reply in replies {
        assert!(reply.has_cors_headers(), "status: {}", reply.status);
    }
}

#[tokio::test]
async fn accepts_a_valid_payload_and_buffers_its_metrics() {
    let server = Server::start().await;

    let reply = server
        .post("/metrics", valid_payload("Requests").to_string())
        .await;

    assert!(reply.is_empty_with_status(202));
    let uploads = server.uploads().await;
    assert_eq!(uploads.len(), 1);
    assert_eq!(uploads[0].metric_count(), 1);
    assert!(uploads[0].contains("MyApp") && uploads[0].contains("Requests"));
}

#[tokio::test]
async fn rejects_an_invalid_payload_with_every_validation_error() {
    let server = Server::start().await;

    let reply = server.post("/metrics", "{}").await;

    assert_eq!(reply.status, 400);
    assert_eq!(
        reply.error(),
        "Validation Errors: Metric at index 0: The 'MetricData' field is required., \
         The 'Namespace' field is required."
    );
    assert!(server.uploads().await.is_empty());
}

#[tokio::test]
async fn rejects_a_body_that_is_not_json() {
    let server = Server::start().await;
    for target in ["/metrics", "/batch"] {
        for body in ["", "{abc", r#"{"Namespace":"MyApp""#, "{} x"] {
            let reply = server.post(target, body).await;
            assert_eq!(reply.status, 400, "{target} {body:?}");
            assert!(!reply.error().is_empty(), "{target} {body:?}");
        }
    }
    assert!(server.uploads().await.is_empty());
}

#[tokio::test]
async fn replaces_bytes_that_are_not_utf8_instead_of_rejecting_the_body() {
    let server = Server::start().await;
    let mut body = br#"{"Namespace":"a"#.to_vec();
    body.extend_from_slice(&[0xff, 0xfe]);
    body.extend_from_slice(br#"b","MetricData":[{"MetricName":"Requests","Unit":"Count"}]}"#);

    let reply = server.post("/metrics", body).await;

    assert!(reply.is_empty_with_status(202));
    let uploads = server.uploads().await;
    assert!(
        uploads[0].contains("a\u{fffd}\u{fffd}b"),
        "the namespace keeps its other characters"
    );
}

#[tokio::test]
async fn accepts_a_batch_of_valid_payloads() {
    let server = Server::start().await;
    let batch = json!([valid_payload("First"), valid_payload("Second")]);

    let reply = server.post("/batch", batch.to_string()).await;

    assert!(reply.is_empty_with_status(202));
    let uploads = server.uploads().await;
    assert_eq!(uploads.len(), 1);
    assert_eq!(uploads[0].metric_count(), 2);
    assert!(uploads[0].contains("First") && uploads[0].contains("Second"));
}

#[tokio::test]
async fn accepts_an_empty_batch() {
    let server = Server::start().await;

    let reply = server.post("/batch", "[]").await;

    assert!(reply.is_empty_with_status(202));
    assert!(server.uploads().await.is_empty());
}

#[tokio::test]
async fn rejects_a_batch_that_is_not_an_array() {
    let server = Server::start().await;
    let payload = valid_payload("Requests").to_string();
    for body in [payload.as_str(), "null", "5", r#""text""#] {
        let reply = server.post("/batch", body).await;
        assert_eq!(reply.status, 400, "body: {body}");
        assert_eq!(
            reply.error(),
            "Expected an array of metrics",
            "body: {body}"
        );
    }
    assert!(server.uploads().await.is_empty());
}

#[tokio::test]
async fn rejects_a_batch_with_invalid_payloads_but_buffers_the_valid_ones() {
    let server = Server::start().await;
    let batch = json!([
        valid_payload("kept-1"),
        { "Namespace": "MyApp" },
        valid_payload("kept-2"),
        5,
    ]);

    let reply = server.post("/batch", batch.to_string()).await;

    assert_eq!(reply.status, 400);
    assert_eq!(
        reply.error(),
        "Validation Errors: Metric at index 1: The 'MetricData' field is required.; \
         Metric at index 3: The '' must be an Object."
    );
    let uploads = server.uploads().await;
    assert_eq!(uploads.len(), 1);
    assert_eq!(uploads[0].metric_count(), 2);
    assert!(uploads[0].contains("kept-1") && uploads[0].contains("kept-2"));
}

#[tokio::test]
async fn refuses_a_body_that_is_larger_than_the_limit() {
    let payload = valid_payload("Requests").to_string();
    let batch = format!("[{payload}]");
    let server = Server::start_with(|api| Api {
        max_body_size: batch.len(),
        ..api
    })
    .await;

    let accepted = [
        server.post("/metrics", &payload).await,
        server.post("/batch", &batch).await,
    ];
    let refused = [
        server.post("/metrics", format!("{payload}   ")).await,
        server.post("/batch", format!("{batch} ")).await,
    ];

    for reply in accepted {
        assert!(reply.is_empty_with_status(202));
    }
    for reply in refused {
        assert_eq!(reply.status, 413);
        assert_eq!(
            reply.error(),
            format!(
                "The request body must be at most {} bytes long",
                batch.len()
            )
        );
        assert!(reply.has_cors_headers());
    }
    let uploads = server.uploads().await;
    assert_eq!(uploads.len(), 1);
    assert_eq!(uploads[0].metric_count(), 2, "only the accepted requests");
}

#[tokio::test]
async fn refuses_metrics_that_do_not_fit_into_the_memory_limit() {
    let payload = valid_payload("Requests").to_string();
    let batch = format!("[{payload}]");
    // While a request is parsed it takes 32 times its size. The limit has room for that, and
    // for the metric an earlier request has left in the buffer, which takes some 300 bytes,
    // but not for the metrics of two earlier requests.
    let memory_limit = 32 * batch.len() + 300;
    let cloudwatch = FakeCloudWatch::accepting();
    let api = Api {
        buffer: cloudwatch.buffer_limited_to(memory_limit),
        ..cloudwatch.api()
    };
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await;
    let server = Server::start_on(listener.expect("a local port is free"), cloudwatch, api);

    // One byte more than the largest body the limit has room for.
    let padding = memory_limit / 32 + 1 - payload.len();
    let never_fitting = server
        .post("/metrics", format!("{payload}{}", " ".repeat(padding)))
        .await;
    let accepted = [
        server.post("/metrics", &payload).await,
        server.post("/batch", &batch).await,
    ];
    let refused = [
        server.post("/metrics", &payload).await,
        server.post("/batch", &batch).await,
    ];
    let healthcheck = server.send("GET", "/healthcheck", "").await;
    let uploads = server.uploads().await;
    let accepted_again = server.post("/metrics", &payload).await;

    for reply in accepted {
        assert!(reply.is_empty_with_status(202));
    }
    for reply in [never_fitting].into_iter().chain(refused) {
        assert_eq!(reply.status, 507);
        assert_eq!(reply.error(), "Not enough memory to buffer more metrics");
        assert!(reply.has_cors_headers());
    }
    assert_eq!(
        healthcheck.status, 200,
        "the gateway still counts as healthy"
    );
    assert_eq!(uploads.len(), 1);
    assert_eq!(uploads[0].metric_count(), 2, "only the accepted requests");
    assert!(
        accepted_again.is_empty_with_status(202),
        "the upload made room"
    );
}

#[tokio::test]
async fn drops_a_request_whose_body_is_cut_short_and_keeps_serving() {
    let logs = Logs::capture();
    let server = Server::start().await;
    for target in ["/metrics", "/batch"] {
        let head =
            format!("POST {target} HTTP/1.1\r\nHost: gateway\r\nContent-Length: 500\r\n\r\n[{{");
        let mut stream = server.connect().await;
        stream
            .write_all(head.as_bytes())
            .await
            .expect("request is sent");
        stream.shutdown().await.expect("client stops sending");

        let response = read_to_end(&mut stream).await;

        assert_eq!(response, "", "target: {target}");
    }

    let reply = server.send("GET", "/healthcheck", "").await;
    assert_eq!(reply.status, 200);
    assert!(server.uploads().await.is_empty());
    assert_eq!(logs.lines_with("Connection closed with an error").len(), 2);
}

#[tokio::test]
async fn serves_several_requests_on_one_connection() {
    let server = Server::start().await;
    let first = "GET /healthcheck HTTP/1.1\r\nHost: gateway\r\n\r\n";

    let responses = exchange(
        &mut server.connect().await,
        &format!("{first}{HEALTHCHECK}"),
    )
    .await;

    assert_eq!(
        responses.matches("HTTP/1.1 200 OK\r\n").count(),
        2,
        "responses: {responses}"
    );
}

#[tokio::test]
async fn finishes_a_request_in_flight_before_it_stops() {
    let server = Server::start().await;
    let payload = valid_payload("InFlight").to_string();
    let head = format!(
        "POST /metrics HTTP/1.1\r\nHost: gateway\r\nContent-Length: {}\r\n\r\n",
        payload.len()
    );
    let mut stream = server.connect().await;
    stream
        .write_all(head.as_bytes())
        .await
        .expect("head is sent");
    // By the time a second request is answered, the first one is waiting for its body.
    exchange(&mut server.connect().await, HEALTHCHECK).await;

    let Server {
        cloudwatch,
        api,
        stop,
        serving,
        ..
    } = server;
    drop(stop);
    tokio::time::sleep(GRACE_CHECK_DELAY).await;
    assert!(
        !serving.is_finished(),
        "the server waits for the request in flight"
    );
    let response = exchange(&mut stream, &payload).await;
    serving.await.expect("server stops cleanly");

    assert!(
        response.starts_with("HTTP/1.1 202 Accepted\r\n"),
        "response: {response}"
    );
    api.buffer.flush_periodically(async {}).await;
    assert!(cloudwatch.uploads()[0].contains("InFlight"));
}

#[tokio::test]
async fn stops_accepting_connections_once_stopped() {
    let server = Server::start().await;
    let address = server.address;

    server.stop().await;

    assert!(TcpStream::connect(address).await.is_err());
}

#[tokio::test]
async fn logs_a_connection_that_does_not_speak_http() {
    let logs = Logs::capture();
    let server = Server::start().await;

    let response = exchange(&mut server.connect().await, "this is not HTTP\r\n\r\n").await;
    server.stop().await;

    assert!(
        response.starts_with("HTTP/1.1 400 Bad Request\r\n"),
        "response: {response}"
    );
    let failures = logs.lines_with("Connection closed with an error");
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0]["level"], "DEBUG");
}

#[tokio::test]
async fn keeps_running_when_accepting_a_connection_fails() {
    let logs = Logs::capture();
    // A UDP socket dressed up as a TCP listener: every attempt to accept on it fails. The
    // datagram makes the socket readable, which is when the server tries to accept.
    let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("a local port is free");
    socket
        .set_nonblocking(true)
        .expect("socket becomes non-blocking");
    let address = socket.local_addr().expect("socket has an address");
    let sent = socket.send_to(b"wake up", address);
    sent.expect("datagram is sent");
    let listener = std::net::TcpListener::from(OwnedFd::from(socket));
    let listener = TcpListener::from_std(listener).expect("listener is registered");
    let cloudwatch = FakeCloudWatch::accepting();
    let api = cloudwatch.api();
    let server = Server::start_on(listener, cloudwatch, api);

    let retried = timeout(PATIENCE, async {
        while logs.lines_with("Failed to accept a connection").len() < 2 {
            tokio::task::yield_now().await;
        }
    });
    retried.await.expect("the server tries to accept again");
    assert!(!server.serving.is_finished(), "the server is still running");
    server.stop().await;

    let failures = logs.lines_with("Failed to accept a connection");
    assert_eq!(failures[0]["level"], "ERROR");
    assert!(failures[0]["error"].is_string());
}
