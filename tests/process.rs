//! Tests of the gateway as a process: start-up, the environment variables it reads, shutdown,
//! and an upload over real HTTP to a local stand-in for CloudWatch.

mod support;

use std::io::{BufReader, Write};
use std::net::{Ipv4Addr, Ipv6Addr, TcpListener};
use std::process::Output;
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::Duration;

use support::{Gateway, UPLOAD_ACCEPTED, free_port, gateway_command, read_request};

const PAYLOAD: &str =
    r#"{"Namespace":"MyApp","MetricData":[{"MetricName":"ViaRealHttp","Unit":"Count","Value":1}]}"#;
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(20);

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
    cloudwatch_endpoint_ignoring(0)
}

/// A local endpoint that stands in for CloudWatch: it leaves the first `ignored` uploads
/// without an answer, then accepts one upload and hands over its head and body.
fn cloudwatch_endpoint_ignoring(ignored: usize) -> (String, Receiver<(String, Vec<u8>)>) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("a local port is free");
    let address = listener.local_addr().expect("listener has an address");
    let (uploads, received) = mpsc::channel();
    thread::spawn(move || {
        let mut unanswered = Vec::new();
        for _ in 0..ignored {
            let (stream, _) = listener.accept().expect("gateway connects");
            read_request(&mut BufReader::new(&stream)).expect("upload is complete");
            // Kept open: the gateway is left waiting for an answer that never comes.
            unanswered.push(stream);
        }
        let (mut stream, _) = listener.accept().expect("gateway connects");
        let upload = read_request(&mut BufReader::new(&stream)).expect("upload is complete");
        stream.write_all(UPLOAD_ACCEPTED).expect("answer is sent");
        uploads
            .send(upload)
            .expect("test is waiting for the upload");
    });
    (format!("http://{address}"), received)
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
fn sends_an_upload_again_when_cloudwatch_does_not_answer_in_time() {
    // More attempts than the three the AWS SDK makes when it is left at its default.
    let (endpoint, uploads) = cloudwatch_endpoint_ignoring(4);
    let gateway = Gateway::start_with(&[
        ("AWS_ENDPOINT_URL", &endpoint),
        ("METRICS_FLUSH_INTERVAL", "100"),
        ("CLOUDWATCH_REQUEST_TIMEOUT", "200"),
    ]);

    post_metric(&gateway);
    let upload = uploads.recv_timeout(UPLOAD_TIMEOUT);

    let (_, body) = upload.expect("the metric is uploaded a fifth time");
    assert!(contains(&body, "ViaRealHttp"));
    let logs = stdout(&gateway.stop());
    assert!(logs.contains(r#""metrics":1,"requests":1"#), "logs: {logs}");
    assert!(!logs.contains("Rejected request"), "logs: {logs}");
}

#[test]
fn refuses_a_body_larger_than_the_configured_size() {
    let gateway = Gateway::start_with(&[("MAX_BODY_SIZE", "100")]);

    let fitting = gateway.send("POST", "/metrics", PAYLOAD);
    let too_large = gateway.send("POST", "/metrics", &format!("{PAYLOAD}{}", " ".repeat(100)));

    assert_eq!(fitting.expect("gateway answers").status().as_u16(), 202);
    assert_eq!(too_large.expect("gateway answers").status().as_u16(), 413);
    assert!(gateway.stop().status.success());
}

#[test]
fn refuses_metrics_once_the_buffered_ones_reach_the_memory_limit() {
    // Every request has a namespace of its own, so no batch fills up and nothing is uploaded
    // before the flush interval. A request takes almost a megabyte while it is parsed, and
    // its 900 metrics take a quarter of one afterwards, so the sixth request does not fit.
    let gateway = Gateway::start_with(&[("MEMORY_LIMIT", "2")]);
    let metric = r#"{"MetricName":"M","Unit":"None"}"#;
    let metrics = vec![metric; 900].join(",");
    let payload =
        |request: usize| format!(r#"{{"Namespace":"App{request}","MetricData":[{metrics}]}}"#);

    let statuses: Vec<u16> = (0..7)
        .map(|request| gateway.send("POST", "/metrics", &payload(request)))
        .map(|response| response.expect("gateway answers").status().as_u16())
        .collect();
    let healthcheck = gateway.send("GET", "/healthcheck", "");

    assert_eq!(statuses, [202, 202, 202, 202, 202, 507, 507]);
    assert_eq!(healthcheck.expect("gateway answers").status().as_u16(), 200);
    let logs = stdout(&gateway.stop());
    assert!(
        logs.contains(r#""memory_limit_megabytes":2,"#),
        "logs: {logs}"
    );
    assert!(
        logs.contains(r#""message":"Memory limit reached, refused requests","requests":2,"#),
        "logs: {logs}"
    );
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
