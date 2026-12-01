//! Tests of the gateway as a process: start-up, the environment variables it reads, shutdown,
//! and an upload over real HTTP to a local stand-in for CloudWatch.

mod support;

use std::io::{BufRead, BufReader, Write};
use std::net::{Ipv4Addr, Ipv6Addr, TcpListener};
use std::process::Output;
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::Duration;

use support::{Gateway, free_port, gateway_command};

const PAYLOAD: &str =
    r#"{"Namespace":"MyApp","MetricData":[{"MetricName":"ViaRealHttp","Unit":"Count","Value":1}]}"#;
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(20);

/// What CloudWatch answers to a successful `PutMetricData`: an empty CBOR map.
const UPLOAD_ACCEPTED: &[u8] = b"HTTP/1.1 200 OK\r\nsmithy-protocol: rpc-v2-cbor\r\n\
    content-type: application/cbor\r\ncontent-length: 1\r\n\r\n\xa0";

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn post_metric(gateway: &Gateway) {
    let response = gateway.send("POST", "/metrics", PAYLOAD);
    let status = response.expect("gateway answers").status();
    assert_eq!(status.as_u16(), 202);
}

/// A local endpoint that stands in for CloudWatch: it accepts the first upload and hands over
/// its head and body.
fn cloudwatch_endpoint() -> (String, Receiver<(String, Vec<u8>)>) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("a local port is free");
    let address = listener.local_addr().expect("listener has an address");
    let (uploads, received) = mpsc::channel();
    thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("gateway connects");
        let upload = read_request(&mut BufReader::new(&stream));
        stream.write_all(UPLOAD_ACCEPTED).expect("answer is sent");
        uploads
            .send(upload)
            .expect("test is waiting for the upload");
    });
    (format!("http://{address}"), received)
}

/// Reads one HTTP request with a `Content-Length` body.
fn read_request(stream: &mut impl BufRead) -> (String, Vec<u8>) {
    let mut head = String::new();
    while !head.ends_with("\r\n\r\n") {
        let read = stream.read_line(&mut head).expect("request head is read");
        assert_ne!(read, 0, "request head is complete");
    }
    let content_length = head
        .lines()
        .filter_map(|line| line.split_once(": "))
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .map(|(_, value)| value.parse::<usize>().expect("content length is a number"))
        .expect("request has a content length");
    let mut body = vec![0; content_length];
    stream.read_exact(&mut body).expect("request body is read");
    (head, body)
}

fn contains(haystack: &[u8], needle: &str) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle.as_bytes())
}

#[test]
fn stops_cleanly_on_sigterm() {
    let gateway = Gateway::start();

    let stopped = gateway.stop();

    assert!(stopped.status.success(), "status: {}", stopped.status);
    let logs = stdout(&stopped);
    let messages: Vec<&str> = logs
        .lines()
        .filter_map(|line| line.split(r#""message":""#).nth(1))
        .filter_map(|rest| rest.split('"').next())
        .collect();
    assert_eq!(
        messages,
        [
            "Server listening",
            "Shutting down gracefully",
            "HTTP server closed"
        ]
    );
    assert!(logs.contains(r#""signal":"SIGTERM""#), "logs: {logs}");
    assert_eq!(stderr(&stopped), "");
}

#[test]
fn logs_debug_lines_only_when_debug_is_set() {
    let quiet = Gateway::start();
    let verbose = Gateway::start_with(&[("DEBUG", "1")]);
    post_metric(&quiet);
    post_metric(&verbose);

    let quiet_logs = stdout(&quiet.stop());
    let verbose_logs = stdout(&verbose.stop());

    assert!(
        !quiet_logs.contains(r#""level":"DEBUG""#),
        "logs: {quiet_logs}"
    );
    assert!(
        verbose_logs.contains("Added metric to buffer"),
        "logs: {verbose_logs}"
    );
    assert!(verbose_logs.contains("ViaRealHttp"), "logs: {verbose_logs}");
}

#[test]
fn uploads_buffered_metrics_to_cloudwatch_once_per_flush_interval() {
    let (endpoint, uploads) = cloudwatch_endpoint();
    let gateway = Gateway::start_with(&[
        ("AWS_ENDPOINT_URL", &endpoint),
        ("METRICS_FLUSH_INTERVAL", "100"),
    ]);

    post_metric(&gateway);
    let upload = uploads.recv_timeout(UPLOAD_TIMEOUT);

    let (head, body) = upload.expect("the metric is uploaded without stopping the gateway");
    assert!(
        head.starts_with("POST /service/GraniteServiceVersion20100801/operation/PutMetricData "),
        "head: {head}"
    );
    assert!(contains(&body, "MyApp") && contains(&body, "ViaRealHttp"));
    let logs = stdout(&gateway.stop());
    assert!(logs.contains(r#""metrics":1,"requests":1"#), "logs: {logs}");
    assert!(!logs.contains("Rejected request"), "logs: {logs}");
}

#[test]
fn uploads_buffered_metrics_before_it_exits() {
    let (endpoint, uploads) = cloudwatch_endpoint();
    let gateway = Gateway::start_with(&[("AWS_ENDPOINT_URL", &endpoint)]);
    post_metric(&gateway);
    assert!(
        uploads.try_recv().is_err(),
        "nothing is uploaded before the flush interval"
    );

    let stopped = gateway.stop();

    assert!(stopped.status.success(), "status: {}", stopped.status);
    let (_, body) = uploads
        .try_recv()
        .expect("the metric was uploaded before the exit");
    assert!(contains(&body, "ViaRealHttp"));
}

#[test]
fn refuses_to_start_with_an_invalid_port() {
    let output = gateway_command().env("PORT", "abc").output();

    let output = output.expect("gateway binary runs");
    assert!(!output.status.success(), "status: {}", output.status);
    let error = stderr(&output);
    assert!(error.contains(r#"invalid PORT \"abc\""#), "stderr: {error}");
}

#[test]
fn refuses_to_start_on_a_port_that_is_taken() {
    let port = free_port();
    // Both address families: which of them one socket occupies differs between systems.
    let _ipv6 = TcpListener::bind((Ipv6Addr::UNSPECIFIED, port));
    let _ipv4 = TcpListener::bind((Ipv4Addr::UNSPECIFIED, port));

    let output = gateway_command().env("PORT", port.to_string()).output();

    let output = output.expect("gateway binary runs");
    assert!(!output.status.success(), "status: {}", output.status);
    let error = stderr(&output);
    assert!(error.contains("AddrInUse"), "stderr: {error}");
}
