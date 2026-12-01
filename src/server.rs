//! The HTTP API: routing, request handling, and graceful shutdown.

use std::future::Future;
use std::pin::pin;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::header::{
    ACCESS_CONTROL_ALLOW_HEADERS, ACCESS_CONTROL_ALLOW_METHODS, ACCESS_CONTROL_ALLOW_ORIGIN,
    CONTENT_TYPE, HeaderValue,
};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::server::graceful::GracefulShutdown;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tracing::{debug, error, warn};

use crate::buffer::MetricsBuffer;
use crate::payload::MetricsPayload;

type Response = hyper::Response<Full<Bytes>>;

/// How long to wait before accepting connections again after accepting one has failed.
const ACCEPT_RETRY_DELAY: Duration = Duration::from_millis(100);

/// Serves the API on `listener` until `shutdown` completes, then waits for the requests that
/// are still in flight to finish.
pub async fn serve(
    listener: TcpListener,
    buffer: Arc<MetricsBuffer>,
    shutdown: impl Future<Output = ()>,
) {
    let mut http = http1::Builder::new();
    // The timer enables hyper's header read timeout, which also closes idle connections.
    http.timer(TokioTimer::new());
    let connections = GracefulShutdown::new();
    let mut shutdown = pin!(shutdown);

    loop {
        let accepted = tokio::select! {
            accepted = listener.accept() => accepted,
            () = &mut shutdown => break,
        };
        let stream = match accepted {
            Ok((stream, _)) => stream,
            Err(error) => {
                // Most often the process is out of file descriptors, so let connections close.
                error!(%error, "Failed to accept a connection");
                tokio::time::sleep(ACCEPT_RETRY_DELAY).await;
                continue;
            }
        };
        // Responses are small and complete, so waiting to coalesce packets only adds latency.
        // Setting the option can only fail on a connection that is already gone.
        let _ = stream.set_nodelay(true);

        let buffer = Arc::clone(&buffer);
        let service = service_fn(move |request| route(request, Arc::clone(&buffer)));
        let connection = connections.watch(http.serve_connection(TokioIo::new(stream), service));
        tokio::spawn(async move {
            if let Err(error) = connection.await {
                debug!(%error, "Connection closed with an error");
            }
        });
    }

    connections.shutdown().await;
}

/// Routes are matched on the exact request target, so any query string makes a route unknown.
async fn route(
    request: Request<Incoming>,
    buffer: Arc<MetricsBuffer>,
) -> Result<Response, hyper::Error> {
    let uri = request.uri();
    let response = match (request.method(), uri.path(), uri.query()) {
        (&Method::GET, "/healthcheck", None) => empty_response(StatusCode::OK),
        (&Method::OPTIONS, "/healthcheck" | "/metrics" | "/batch", None) => {
            empty_response(StatusCode::NO_CONTENT)
        }
        (&Method::POST, "/metrics", None) => accept_metrics(request, &buffer).await?,
        (&Method::POST, "/batch", None) => accept_batch(request, &buffer).await?,
        (method, ..) => {
            warn!(url = %uri, %method, "Invalid request URL or method");
            error_response(StatusCode::NOT_FOUND, "Not Found")
        }
    };
    Ok(response)
}

/// `POST /metrics`: the body is a single payload.
async fn accept_metrics(
    request: Request<Incoming>,
    buffer: &MetricsBuffer,
) -> Result<Response, hyper::Error> {
    let body = request.into_body().collect().await?.to_bytes();
    Ok(match parse_json(&body) {
        Ok(payload) => buffer_payloads([payload], buffer),
        Err(rejection) => rejection,
    })
}

/// `POST /batch`: the body is an array of payloads.
async fn accept_batch(
    request: Request<Incoming>,
    buffer: &MetricsBuffer,
) -> Result<Response, hyper::Error> {
    let body = request.into_body().collect().await?.to_bytes();
    Ok(match parse_json(&body) {
        Ok(Value::Array(payloads)) => buffer_payloads(payloads, buffer),
        Ok(_) => error_response(StatusCode::BAD_REQUEST, "Expected an array of metrics"),
        Err(rejection) => rejection,
    })
}

/// Parses a request body, or returns the response that rejects it.
///
/// Bytes that are not valid UTF-8 are replaced rather than rejected, as they always were.
fn parse_json(body: &[u8]) -> Result<Value, Response> {
    serde_json::from_str(&String::from_utf8_lossy(body))
        .map_err(|syntax_error| error_response(StatusCode::BAD_REQUEST, &syntax_error.to_string()))
}

/// Buffers every valid payload and reports the invalid ones by their position in the request.
///
/// A request with invalid payloads is rejected as a whole, but its valid payloads are still
/// buffered: clients have always been able to rely on that.
fn buffer_payloads(payloads: impl IntoIterator<Item = Value>, buffer: &MetricsBuffer) -> Response {
    let received_at = SystemTime::now().into();
    let mut accepted = Vec::new();
    let mut failures = Vec::new();
    for (index, json) in payloads.into_iter().enumerate() {
        match MetricsPayload::parse(json, received_at) {
            Ok(payload) => accepted.push(payload),
            Err(errors) => {
                failures.push(format!("Metric at index {index}: {}", errors.join(", ")));
            }
        }
    }
    buffer.add(accepted);

    if failures.is_empty() {
        empty_response(StatusCode::ACCEPTED)
    } else {
        let message = format!("Validation Errors: {}", failures.join("; "));
        error_response(StatusCode::BAD_REQUEST, &message)
    }
}

fn empty_response(status: StatusCode) -> Response {
    respond(status, Full::default())
}

fn error_response(status: StatusCode, message: &str) -> Response {
    let body = json!({ "error": message }).to_string();
    let mut response = respond(status, Full::from(body));
    let content_type = HeaderValue::from_static("application/json");
    response.headers_mut().insert(CONTENT_TYPE, content_type);
    response
}

/// Every response carries the CORS headers, so browsers can post metrics from any origin.
fn respond(status: StatusCode, body: Full<Bytes>) -> Response {
    let mut response = Response::new(body);
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
    headers.insert(
        ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET, POST, OPTIONS"),
    );
    headers.insert(
        ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static("Content-Type, X-Custom-User-Agent"),
    );
    response
}

#[cfg(test)]
mod tests;
