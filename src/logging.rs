//! Structured JSON logs on standard output.
//!
//! One completion event per request. Fields are stable and low-cardinality;
//! response bodies and credentials are never logged. Source and processing
//! failures with an internal `detail` emit a separate diagnostic event
//! immediately before the completion line.

use std::io::Write;

use serde::{Serialize, Serializer};

use crate::errors::Outcome;
use crate::types::OutputFormat;

/// What one request established about itself, gathered while answering it
/// and written as its single completion event. Only fields that were
/// actually established are set; the event omits the rest.
#[derive(Debug, Serialize)]
pub struct Completion<'a> {
    pub outcome: Outcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mount: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format: Option<OutputFormat>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upstream_status: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_bytes: Option<u64>,
    /// Time spent resolving the upstream identity for `If-None-Match`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub identify_ms: Option<u64>,
    /// Time spent waiting for a derivation permit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wait_ms: Option<u64>,
    /// Time spent fetching the Source Object.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fetch_ms: Option<u64>,
    /// Time spent decoding and encoding, or waiting for it until the
    /// deadline.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub process_ms: Option<u64>,
    /// Where the request ran out of time, when `outcome` is `timeout`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_phase: Option<Phase>,
    /// Ties this line to the request's `source_error` / `process_error`
    /// lines. Set by the handler once the response is built.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
}

/// A stage of answering a request, for `timeout_phase`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Phase {
    /// Resolving the upstream identity for `If-None-Match`.
    Identify,
    /// Waiting for a derivation permit.
    Queue,
    /// Fetching the Source Object.
    Fetch,
    /// Decoding and encoding.
    Process,
}

impl<'a> Completion<'a> {
    pub fn new(outcome: Outcome) -> Self {
        Completion {
            outcome,
            mount: None,
            width: None,
            format: None,
            upstream_status: None,
            input_bytes: None,
            output_bytes: None,
            identify_ms: None,
            wait_ms: None,
            fetch_ms: None,
            process_ms: None,
            timeout_phase: None,
            request_id: None,
        }
    }

    /// Write the completion event as one JSON line to standard output, with
    /// the response status and the time the whole request took.
    pub fn emit(&self, status: u16, elapsed_ms: u64) {
        emit_json(&self.event(status, elapsed_ms));
    }

    fn event(&self, status: u16, elapsed_ms: u64) -> CompletionEvent<'_> {
        CompletionEvent {
            event: "request_completed",
            status,
            completion: self,
            elapsed_ms,
        }
    }
}

/// The completion event as it is written: the request's [`Completion`]
/// between the status and the elapsed time.
#[derive(Serialize)]
struct CompletionEvent<'a> {
    event: &'static str,
    status: u16,
    #[serde(flatten)]
    completion: &'a Completion<'a>,
    elapsed_ms: u64,
}

// The log spells an outcome and a format exactly as `as_str` does.
impl Serialize for Outcome {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl Serialize for OutputFormat {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

/// Diagnostic for a failed Source fetch or derivation. Carries the
/// internal `detail` string (already log-safe: no URLs, credentials, or
/// response bodies). Kept off [`Completion`] so that event's field set
/// stays closed and low-cardinality.
#[derive(Debug, Serialize)]
pub struct ErrorEvent {
    pub event: &'static str,
    pub level: &'static str,
    pub request_id: String,
    pub detail: String,
}

impl ErrorEvent {
    /// A Source failure: `source_error`, warn level.
    pub fn source(request_id: &str, detail: impl Into<String>) -> Self {
        ErrorEvent {
            event: "source_error",
            level: "warn",
            request_id: request_id.to_string(),
            detail: detail.into(),
        }
    }

    /// A processing failure: `process_error`, error level.
    pub fn process(request_id: &str, detail: impl Into<String>) -> Self {
        ErrorEvent {
            event: "process_error",
            level: "error",
            request_id: request_id.to_string(),
            detail: detail.into(),
        }
    }

    pub fn emit(&self) {
        emit_json(self);
    }
}

/// The readiness line: the socket is bound and requests are accepted.
pub fn emit_listening(address: std::net::SocketAddr) {
    emit_json(&serde_json::json!({
        "event": "listening",
        "address": address.to_string(),
    }));
}

fn emit_json<T: Serialize>(value: &T) {
    // serde_json can only fail here on non-string map keys; these structs
    // have none, so a failure is unreachable.
    let Ok(line) = serde_json::to_string(value) else {
        return;
    };
    // `println!` panics when stdout is gone (EPIPE once a log reader
    // exits); a lost log line must not fail the request it describes.
    let _ = writeln!(std::io::stdout().lock(), "{line}");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::errors::Outcome;

    #[test]
    fn completion_event_does_not_grow_a_detail_field() {
        let completion = Completion::new(Outcome::SourceUnavailable);
        let json = serde_json::to_value(completion.event(502, 12)).unwrap();
        assert!(json.get("detail").is_none());
        assert_eq!(json["event"], "request_completed");
        assert_eq!(json["outcome"], "source_unavailable");
    }
}
