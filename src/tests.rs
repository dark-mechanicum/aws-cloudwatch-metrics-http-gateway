//! Unit tests for start-up, configuration and shutdown. `main` itself is covered by the
//! process-level tests in `tests/`, which run the real binary.

use std::ffi::OsString;
use std::io::ErrorKind;
use std::net::Ipv4Addr;
use std::time::Duration;

use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::signal::unix::SignalKind;
use tokio::sync::oneshot;
use tracing::Level;

use super::{
    flush_interval, listen, log_levels, max_body_size, port, positive_number, request_timeout, run,
    shutdown_signal, signal_handler,
};
use crate::test_support::{FakeCloudWatch, Logs};

const GATEWAY: &str = env!("CARGO_CRATE_NAME");
const SIGNAL_TIMEOUT: Duration = Duration::from_secs(10);
const QUIET_PERIOD: Duration = Duration::from_millis(50);

fn variable(value: &str) -> Option<String> {
    Some(value.to_owned())
}

/// Sends `signal` to this test process, the way an operator or an orchestrator would.
fn send_to_this_process(signal: Signal) {
    kill(Pid::this(), signal).expect("signal is sent");
}

#[test]
fn uses_port_3000_unless_the_variable_names_one() {
    let cases = [
        (None, 3000),
        (variable(""), 3000),
        (variable("8080"), 8080),
        (variable("0"), 0),
    ];
    for (value, expected) in cases {
        let port = port(value.clone()).expect("port is valid");
        assert_eq!(port, expected, "PORT: {value:?}");
    }
}

#[test]
fn refuses_a_port_that_is_not_a_port_number() {
    for value in ["abc", "70000", "-1", "80 ", "3000.5"] {
        let error = port(variable(value)).expect_err("port is invalid");
        assert_eq!(error.kind(), ErrorKind::InvalidInput, "PORT: {value:?}");
        let message = error.to_string();
        assert!(
            message.starts_with(&format!("invalid PORT {value:?}: ")),
            "message: {message}"
        );
    }
}

#[test]
fn flushes_every_30_seconds_unless_the_variable_holds_positive_milliseconds() {
    let default = Duration::from_secs(30);
    let cases = [
        (None, default),
        (variable("5000"), Duration::from_secs(5)),
        (variable("1"), Duration::from_millis(1)),
        (variable(""), default),
        (variable("0"), default),
        (variable("-5"), default),
        (variable("abc"), default),
        (variable("5000ms"), default),
    ];
    for (value, expected) in cases {
        assert_eq!(
            flush_interval(value.clone()),
            expected,
            "METRICS_FLUSH_INTERVAL: {value:?}"
        );
    }
}

#[test]
fn gives_an_upload_attempt_30_seconds_unless_the_variable_holds_positive_milliseconds() {
    let default = Duration::from_secs(30);
    let cases = [
        (None, default),
        (variable("200"), Duration::from_millis(200)),
        (variable("60000"), Duration::from_secs(60)),
        (variable(""), default),
        (variable("0"), default),
        (variable("-5"), default),
        (variable("30s"), default),
    ];
    for (value, expected) in cases {
        assert_eq!(
            request_timeout(value.clone()),
            expected,
            "CLOUDWATCH_REQUEST_TIMEOUT: {value:?}"
        );
    }
}

#[test]
fn accepts_bodies_of_one_megabyte_unless_the_variable_holds_positive_bytes() {
    let default = 1024 * 1024;
    let cases = [
        (None, default),
        (variable("1"), 1),
        (variable("10485760"), 10 * 1024 * 1024),
        (variable(""), default),
        (variable("0"), default),
        (variable("-1"), default),
        (variable("1m"), default),
        (variable("1.5"), default),
    ];
    for (value, expected) in cases {
        assert_eq!(
            max_body_size(value.clone()),
            expected,
            "MAX_BODY_SIZE: {value:?}"
        );
    }
}

#[test]
fn takes_a_memory_limit_only_from_a_variable_that_holds_positive_megabytes() {
    let cases = [
        (None, None),
        (variable("512"), Some(512)),
        (variable(""), None),
        (variable("0"), None),
        (variable("-512"), None),
        (variable("512MB"), None),
    ];
    for (value, expected) in cases {
        let limit: Option<usize> = positive_number(value.clone());
        assert_eq!(limit, expected, "MEMORY_LIMIT: {value:?}");
    }
}

#[test]
fn logs_debug_lines_of_the_gateway_only_when_debug_is_set() {
    let submodule = format!("{GATEWAY}::buffer");
    let cases = [
        (None, false),
        (Some(""), false),
        (Some("1"), true),
        (Some("false"), true),
    ];
    for (value, expected) in cases {
        let levels = log_levels(value.map(OsString::from));
        assert_eq!(
            levels.would_enable(GATEWAY, &Level::DEBUG),
            expected,
            "DEBUG: {value:?}"
        );
        assert_eq!(
            levels.would_enable(&submodule, &Level::DEBUG),
            expected,
            "DEBUG: {value:?}"
        );
        assert!(
            levels.would_enable(GATEWAY, &Level::INFO),
            "DEBUG: {value:?}"
        );
        assert!(
            !levels.would_enable(GATEWAY, &Level::TRACE),
            "DEBUG: {value:?}"
        );
        // The AWS SDK and the HTTP stack stay at info level either way.
        assert!(
            levels.would_enable("aws_sdk_cloudwatch", &Level::INFO),
            "DEBUG: {value:?}"
        );
        assert!(
            !levels.would_enable("aws_sdk_cloudwatch", &Level::DEBUG),
            "DEBUG: {value:?}"
        );
    }
}

#[tokio::test]
async fn listens_on_the_given_port_for_ipv4_clients() {
    let free_port = {
        let probe = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await;
        let probe = probe.expect("a local port is free");
        probe.local_addr().expect("listener has an address").port()
    };

    let listener = listen(free_port).await.expect("gateway listens");

    let address = listener.local_addr().expect("listener has an address");
    assert_eq!(address.port(), free_port);
    assert!(address.ip().is_unspecified(), "listens on every interface");
    let client = TcpStream::connect((Ipv4Addr::LOCALHOST, free_port)).await;
    assert!(client.is_ok(), "an IPv4 client connects");
}

#[tokio::test]
async fn fails_to_listen_on_a_port_that_is_taken() {
    let taken = listen(0).await.expect("gateway listens");
    let port = taken.local_addr().expect("listener has an address").port();

    let error = listen(port).await.expect_err("port is taken");

    assert_eq!(error.kind(), ErrorKind::AddrInUse);
}

#[tokio::test]
async fn serves_until_shutdown_and_then_uploads_what_is_buffered() {
    let logs = Logs::capture();
    let cloudwatch = FakeCloudWatch::accepting();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await;
    let listener = listener.expect("a local port is free");
    let address = listener.local_addr().expect("listener has an address");
    let (shutdown, shutdown_requested) = oneshot::channel::<()>();
    let running = tokio::spawn(run(listener, cloudwatch.api(), async {
        let _ = shutdown_requested.await;
    }));

    let body =
        r#"{"Namespace":"MyApp","MetricData":[{"MetricName":"BeforeShutdown","Unit":"Count"}]}"#;
    let request = format!(
        "POST /metrics HTTP/1.1\r\nHost: gateway\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let mut stream = TcpStream::connect(address)
        .await
        .expect("gateway accepts connections");
    stream
        .write_all(request.as_bytes())
        .await
        .expect("request is sent");
    let mut response = String::new();
    let read = stream.read_to_string(&mut response).await;
    read.expect("response is read");
    assert!(
        response.starts_with("HTTP/1.1 202 Accepted\r\n"),
        "response: {response}"
    );
    assert!(
        cloudwatch.uploads().is_empty(),
        "nothing is uploaded before the flush interval"
    );

    drop(shutdown);
    let result = running.await.expect("gateway does not panic");

    assert!(result.is_ok(), "result: {result:?}");
    let uploads = cloudwatch.uploads();
    assert_eq!(uploads.len(), 1);
    assert!(uploads[0].contains("BeforeShutdown"));
    assert_eq!(logs.lines_with("HTTP server closed").len(), 1);
    assert!(
        TcpStream::connect(address).await.is_err(),
        "the port is released"
    );
}

#[tokio::test]
async fn shuts_down_on_sigterm_and_on_sigint_only() {
    let logs = Logs::capture();
    // One signal after the other, in a single test: a signal reaches every listener in the
    // process, so tests that send signals must not run side by side.
    for (signal, name) in [(Signal::SIGTERM, "SIGTERM"), (Signal::SIGINT, "SIGINT")] {
        let shutdown = shutdown_signal();
        tokio::pin!(shutdown);
        let premature = tokio::time::timeout(QUIET_PERIOD, &mut shutdown).await;
        assert!(premature.is_err(), "no signal, no shutdown");

        send_to_this_process(signal);
        let received = tokio::time::timeout(SIGNAL_TIMEOUT, shutdown).await;

        assert!(received.is_ok(), "{name} requests the shutdown");
        let announcements = logs.lines_with("Shutting down gracefully");
        let last = announcements.last().expect("the shutdown is logged");
        assert_eq!(last["signal"], name);
    }
}

#[tokio::test]
#[should_panic(expected = "the signal can be handled by a process")]
async fn panics_when_asked_to_handle_a_signal_no_process_may_handle() {
    // SIGKILL ends a process without asking it, so nothing can handle it.
    let _signal = signal_handler(SignalKind::from_raw(Signal::SIGKILL as i32));
}
