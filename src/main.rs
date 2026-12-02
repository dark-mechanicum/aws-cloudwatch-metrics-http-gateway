//! HTTP gateway that accepts CloudWatch metrics, buffers them in memory, and uploads them to
//! the CloudWatch API in batches.

mod buffer;
mod memory;
mod payload;
mod server;
#[cfg(test)]
mod test_support;

use std::ffi::OsString;
use std::future::Future;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;
use std::{env, io};

use aws_config::BehaviorVersion;
use aws_sdk_cloudwatch::config::timeout::TimeoutConfig;
use tokio::net::TcpListener;
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::sync::oneshot;
use tracing::{Level, info};
use tracing_subscriber::filter::Targets;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

use crate::buffer::{MetricsBuffer, with_upload_retries};
use crate::memory::{MemoryFiles, memory_limit};
use crate::server::Api;

const BYTES_PER_MEGABYTE: usize = 1024 * 1024;

const DEFAULT_PORT: u16 = 3000;
const DEFAULT_FLUSH_INTERVAL: Duration = Duration::from_secs(30);

/// The same as the default of nginx, `client_max_body_size 1m`.
const DEFAULT_MAX_BODY_SIZE: usize = 1024 * 1024;

/// Long enough for the largest request on a slow network: an attempt that is cut off too early
/// is sent again, and CloudWatch then counts metrics twice if the first one did arrive.
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

#[tokio::main]
async fn main() -> io::Result<()> {
    init_logging(log_levels(env::var_os("DEBUG")));

    // Limits every attempt to reach AWS, so that a call that hangs is given up and retried.
    // The SDK adds its own default for connecting.
    let request_timeout = request_timeout(env::var("CLOUDWATCH_REQUEST_TIMEOUT").ok());
    let timeouts = TimeoutConfig::builder().operation_attempt_timeout(request_timeout);
    let aws_config = aws_config::defaults(BehaviorVersion::latest())
        .timeout_config(timeouts.build())
        .load()
        .await;
    let client_config = with_upload_retries((&aws_config).into()).build();
    let client = aws_sdk_cloudwatch::Client::from_conf(client_config);
    let flush_interval = flush_interval(env::var("METRICS_FLUSH_INTERVAL").ok());
    let configured_megabytes = positive_number(env::var("MEMORY_LIMIT").ok());
    let memory_limit = memory_limit(configured_megabytes, &MemoryFiles::default());
    let api = Api {
        buffer: MetricsBuffer::new(client, flush_interval, memory_limit),
        max_body_size: max_body_size(env::var("MAX_BODY_SIZE").ok()),
    };

    let port = port(env::var("PORT").ok())?;
    let listener = listen(port).await?;
    let shutdown = shutdown_signal();
    let memory_limit_megabytes = memory_limit.map(|bytes| bytes / BYTES_PER_MEGABYTE);
    info!(port, memory_limit_megabytes, "Server listening");

    run(listener, api, shutdown).await
}

/// Serves the API on `listener` until `shutdown` completes, then uploads what is still buffered.
async fn run(
    listener: TcpListener,
    api: Api,
    shutdown: impl Future<Output = ()>,
) -> io::Result<()> {
    let api = Arc::new(api);
    let (stop_flushing, flushing_stopped) = oneshot::channel::<()>();
    let flusher = tokio::spawn({
        let api = Arc::clone(&api);
        async move { api.buffer.flush_periodically(flushing_stopped).await }
    });

    server::serve(listener, api, shutdown).await;
    info!("HTTP server closed");

    // Dropping the sender ends the flush loop, which uploads what is still buffered.
    drop(stop_flushing);
    flusher.await.map_err(io::Error::from)
}

/// Logs JSON lines to stdout.
fn init_logging(levels: Targets) {
    let json_lines = tracing_subscriber::fmt::layer()
        .json()
        .flatten_event(true)
        .without_time()
        .with_current_span(false)
        .with_span_list(false);
    tracing_subscriber::registry()
        .with(json_lines)
        .with(levels)
        .init();
}

/// The log levels for the value of `DEBUG`: any non-empty value turns on the gateway's debug
/// logs. Only the gateway's, because the AWS SDK logs dozens of debug lines per upload.
fn log_levels(debug: Option<OsString>) -> Targets {
    let debug = debug.is_some_and(|value| !value.is_empty());
    let gateway_level = if debug { Level::DEBUG } else { Level::INFO };
    Targets::new()
        .with_default(Level::INFO)
        .with_target(env!("CARGO_CRATE_NAME"), gateway_level)
}

/// The port for the value of `PORT`, or the default one when it is unset or empty.
fn port(variable: Option<String>) -> io::Result<u16> {
    match variable {
        Some(port) if !port.is_empty() => port.parse().map_err(|error| {
            let message = format!("invalid PORT {port:?}: {error}");
            io::Error::new(io::ErrorKind::InvalidInput, message)
        }),
        _ => Ok(DEFAULT_PORT),
    }
}

/// The interval for the value of `METRICS_FLUSH_INTERVAL` in milliseconds, or the default one
/// when it is unset, zero, or not a number.
fn flush_interval(variable: Option<String>) -> Duration {
    positive_number(variable).map_or(DEFAULT_FLUSH_INTERVAL, Duration::from_millis)
}

/// How long one attempt to upload may take, for the value of `CLOUDWATCH_REQUEST_TIMEOUT` in
/// milliseconds, or the default when it is unset, zero, or not a number.
fn request_timeout(variable: Option<String>) -> Duration {
    positive_number(variable).map_or(DEFAULT_REQUEST_TIMEOUT, Duration::from_millis)
}

/// The largest request body in bytes for the value of `MAX_BODY_SIZE`, or the default when it
/// is unset, zero, or not a number.
fn max_body_size(variable: Option<String>) -> usize {
    positive_number(variable).unwrap_or(DEFAULT_MAX_BODY_SIZE)
}

/// The value of a variable that holds a number above zero.
fn positive_number<T: FromStr + PartialOrd + Default>(variable: Option<String>) -> Option<T> {
    variable
        .and_then(|number| number.parse().ok())
        .filter(|number| *number > T::default())
}

/// Listens on every interface: IPv6 and IPv4 together where the host has IPv6, IPv4 otherwise.
async fn listen(port: u16) -> io::Result<TcpListener> {
    let addresses: [SocketAddr; 2] = [
        (Ipv6Addr::UNSPECIFIED, port).into(),
        (Ipv4Addr::UNSPECIFIED, port).into(),
    ];
    // Binds the first address that works.
    TcpListener::bind(addresses.as_slice()).await
}

/// A future that completes when the process is asked to stop with SIGTERM or SIGINT. Both
/// signals are handled from the moment this function returns.
fn shutdown_signal() -> impl Future<Output = ()> {
    let mut terminate = signal_handler(SignalKind::terminate());
    let mut interrupt = signal_handler(SignalKind::interrupt());
    async move {
        let signal = tokio::select! {
            _ = terminate.recv() => "SIGTERM",
            _ = interrupt.recv() => "SIGINT",
        };
        info!(signal, "Shutting down gracefully");
    }
}

/// Starts handling a signal.
///
/// # Panics
///
/// Panics if the handler cannot be installed. That only happens for signals that no process
/// may handle, such as SIGKILL, so for SIGTERM and SIGINT it would be a bug in this program.
fn signal_handler(kind: SignalKind) -> Signal {
    signal(kind).expect("the signal can be handled by a process")
}

#[cfg(test)]
mod tests;
