//! Runs the real gateway binary for the process-level tests.

use std::env;
use std::io::{BufRead, BufReader, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::Duration;

use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use ureq::Agent;
use ureq::http::{Request, Response};

const STARTUP_ATTEMPTS: u32 = 200;
const STARTUP_RETRY_DELAY: Duration = Duration::from_millis(25);

/// What CloudWatch answers to a successful `PutMetricData`: an empty CBOR map.
pub const UPLOAD_ACCEPTED: &[u8] = b"HTTP/1.1 200 OK\r\nsmithy-protocol: rpc-v2-cbor\r\n\
    content-type: application/cbor\r\ncontent-length: 1\r\n\r\n\xa0";

/// The gateway binary running on a free local port.
pub struct Gateway {
    process: Option<Child>,
    port: u16,
    http: Agent,
}

impl Gateway {
    pub fn start() -> Self {
        Self::start_with(&[])
    }

    /// Starts the gateway with extra environment `variables`.
    pub fn start_with(variables: &[(&str, &str)]) -> Self {
        let port = free_port();
        let process = gateway_command()
            .env("PORT", port.to_string())
            .envs(variables.iter().copied())
            .stdout(Stdio::piped())
            .spawn()
            .expect("gateway binary starts");
        let http = Agent::config_builder()
            .http_status_as_error(false)
            .build()
            .into();
        let gateway = Self {
            process: Some(process),
            port,
            http,
        };
        gateway.wait_until_listening();
        gateway
    }

    fn wait_until_listening(&self) {
        for _ in 0..STARTUP_ATTEMPTS {
            if TcpStream::connect((Ipv4Addr::LOCALHOST, self.port)).is_ok() {
                return;
            }
            thread::sleep(STARTUP_RETRY_DELAY);
        }
        panic!("gateway did not start listening on port {}", self.port);
    }

    pub fn send(
        &self,
        method: &str,
        path: &str,
        body: &str,
    ) -> Result<Response<ureq::Body>, String> {
        let request = Request::builder()
            .method(method)
            .uri(format!("http://127.0.0.1:{}{path}", self.port))
            .body(body)
            .map_err(|error| error.to_string())?;
        self.http.run(request).map_err(|error| error.to_string())
    }

    /// Asks the gateway to stop with SIGTERM and returns its exit status and output.
    pub fn stop(mut self) -> Output {
        let process = self.process.take().expect("gateway is running");
        let pid = i32::try_from(process.id()).expect("process id fits a pid");
        kill(Pid::from_raw(pid), Signal::SIGTERM).expect("SIGTERM is delivered");
        process.wait_with_output().expect("gateway exits")
    }
}

impl Drop for Gateway {
    fn drop(&mut self) {
        // Only reached with a process when a test failed before stopping the gateway.
        if let Some(mut process) = self.process.take() {
            let _ = process.kill();
            let _ = process.wait();
        }
    }
}

/// The gateway binary with an environment that keeps it away from any real AWS account:
/// fake credentials, a local stand-in for CloudWatch that accepts every upload, and a flush
/// interval longer than a test. Coverage runs still see the binary, because the profile
/// location is passed on.
pub fn gateway_command() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_aws-cloudwatch-metrics-http-gateway"));
    command
        .env_clear()
        .envs(env::vars().filter(|(name, _)| name == "LLVM_PROFILE_FILE"))
        .env("METRICS_FLUSH_INTERVAL", "3600000")
        .env("AWS_REGION", "us-east-1")
        .env("AWS_ACCESS_KEY_ID", "test")
        .env("AWS_SECRET_ACCESS_KEY", "test")
        .env("AWS_ENDPOINT_URL", accepting_cloudwatch())
        .env("AWS_EC2_METADATA_DISABLED", "true")
        .env("AWS_CONFIG_FILE", "/dev/null")
        .env("AWS_SHARED_CREDENTIALS_FILE", "/dev/null");
    command
}

pub fn free_port() -> u16 {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("a local port is free");
    let address = listener.local_addr().expect("listener has an address");
    address.port()
}

/// Starts a local stand-in for CloudWatch that accepts every upload, and returns its URL. A
/// gateway that stops with metrics in its buffer can upload them at once, where an endpoint
/// that is out of reach would keep it retrying.
fn accepting_cloudwatch() -> String {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("a local port is free");
    let address = listener.local_addr().expect("listener has an address");
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            thread::spawn(move || accept_uploads(stream));
        }
    });
    format!("http://{address}")
}

/// Accepts the uploads of one connection until the gateway closes it.
fn accept_uploads(mut stream: TcpStream) {
    let mut requests = BufReader::new(stream.try_clone().expect("connection is shared"));
    while read_request(&mut requests).is_some() {
        if stream.write_all(UPLOAD_ACCEPTED).is_err() {
            break;
        }
    }
}

/// Reads the head and the body of one HTTP request with a `Content-Length` body, or nothing
/// from a connection that was closed before a request was complete.
pub fn read_request(stream: &mut impl BufRead) -> Option<(String, Vec<u8>)> {
    let mut head = String::new();
    while !head.ends_with("\r\n\r\n") {
        if stream.read_line(&mut head).ok()? == 0 {
            return None;
        }
    }
    let content_length = head
        .lines()
        .filter_map(|line| line.split_once(": "))
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .map(|(_, value)| value.parse::<usize>().expect("content length is a number"))
        .expect("request has a content length");
    let mut body = vec![0; content_length];
    stream.read_exact(&mut body).ok()?;
    Some((head, body))
}
