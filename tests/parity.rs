//! Parity check for the port from TypeScript.
//!
//! `parity/corpus.json` holds requests together with the responses the original TypeScript
//! gateway (release 1.0.13) gave to them. This test replays every request against the real
//! binary and compares the responses. `PORTING.md` explains the parity levels used below.

mod support;

use serde::Deserialize;
use serde_json::Value;

use support::Gateway;

const CORPUS: &str = include_str!("parity/corpus.json");

/// The CORS headers the TypeScript gateway put on every single response.
const CORS_HEADERS: [(&str, &str); 3] = [
    ("access-control-allow-origin", "*"),
    ("access-control-allow-methods", "GET, POST, OPTIONS"),
    (
        "access-control-allow-headers",
        "Content-Type, X-Custom-User-Agent",
    ),
];

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Case {
    name: String,
    method: String,
    path: String,
    body: Option<String>,
    status: u16,
    content_type: Option<String>,
    response_body: String,
    #[serde(default)]
    parity: Parity,
}

#[derive(Deserialize, Default, PartialEq)]
#[serde(rename_all = "kebab-case")]
enum Parity {
    /// The whole response must be identical.
    #[default]
    Exact,
    /// The error text came from the JavaScript runtime, so only its shape is compared.
    ErrorWording,
    /// A difference that `PORTING.md` documents: input that Rust cannot represent, or a rule
    /// that was dropped on purpose. The case is not replayed.
    Diverges,
}

#[test]
fn responses_match_the_recorded_typescript_gateway() {
    let cases: Vec<Case> = serde_json::from_str(CORPUS).expect("corpus is valid JSON");
    let gateway = Gateway::start();

    let replayed: Vec<&Case> = cases
        .iter()
        .filter(|case| case.parity != Parity::Diverges)
        .collect();
    let differences: Vec<String> = replayed
        .iter()
        .filter_map(|case| difference(&gateway, case))
        .collect();
    let stopped = gateway.stop();

    println!(
        "{} recorded cases: {} replayed, {} differences",
        cases.len(),
        replayed.len(),
        differences.len()
    );
    assert!(differences.is_empty(), "{}", differences.join("\n"));
    assert!(stopped.status.success(), "gateway exits cleanly");
}

/// Describes how the gateway's response differs from the recorded one, if it does.
fn difference(gateway: &Gateway, case: &Case) -> Option<String> {
    let body = case.body.as_deref().unwrap_or_default();
    let mut response = match gateway.send(&case.method, &case.path, body) {
        Ok(response) => response,
        Err(error) => return Some(format!("[{}] request failed: {error}", case.name)),
    };
    let header = |name: &str| {
        let value = response.headers().get(name)?.to_str().ok()?;
        Some(value.to_owned())
    };

    let status = response.status().as_u16();
    let content_type = header("content-type");
    let cors_matches = CORS_HEADERS
        .iter()
        .all(|(name, value)| header(name).as_deref() == Some(value));
    let response_body = response.body_mut().read_to_string().unwrap_or_default();
    let body_matches = match case.parity {
        Parity::ErrorWording => is_error_message(&response_body),
        _ => response_body == case.response_body,
    };

    let matches =
        status == case.status && content_type == case.content_type && cors_matches && body_matches;
    (!matches).then(|| {
        format!(
            "[{}] expected {} {:?} {}\n  but got {status} {content_type:?} {response_body} (CORS headers match: {cors_matches})",
            case.name, case.status, case.content_type, case.response_body
        )
    })
}

/// Whether `body` is `{"error": "<some text>"}` and nothing else.
fn is_error_message(body: &str) -> bool {
    let Ok(Value::Object(fields)) = serde_json::from_str(body) else {
        return false;
    };
    fields.len() == 1
        && fields
            .get("error")
            .and_then(Value::as_str)
            .is_some_and(|message| !message.is_empty())
}
