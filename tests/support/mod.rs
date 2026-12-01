//! Runs the real gateway binary for the process-level tests.

use std::env;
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
/// fake credentials, an unreachable CloudWatch endpoint, and a flush interval longer than a
/// test. Coverage runs still see the binary, because the profile location is passed on.
pub fn gateway_command() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_aws-cloudwatch-metrics-http-gateway"));
    command
        .env_clear()
        .envs(env::vars().filter(|(name, _)| name == "LLVM_PROFILE_FILE"))
        .env("METRICS_FLUSH_INTERVAL", "3600000")
        .env("AWS_REGION", "us-east-1")
        .env("AWS_ACCESS_KEY_ID", "test")
        .env("AWS_SECRET_ACCESS_KEY", "test")
        .env("AWS_ENDPOINT_URL", "http://127.0.0.1:1")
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
