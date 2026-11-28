//! Frame construction and the serialized-line truncation budget.
//!
//! Wire format: one compact UTF-8 JSON object per line,
//! terminated by `\n`. Yerd drops any line longer than the cap, so truncation is
//! measured on the **encoded line** (post-JSON-escape), not on the raw fields —
//! escaping `value_html`/bindings expands the byte length.

use serde::Serialize;
use serde_json::Value;
use std::time::{SystemTime, UNIX_EPOCH};

/// Maximum serialized line length in bytes (incl. the trailing `\n`). Frames
/// larger than this are replaced by a compact "truncated" marker so a line is
/// never silently dropped by Yerd.
pub const MAX_LINE: usize = 256 * 1024;

/// Per-string-field soft cap applied by observers before building a frame, so
/// the common case never approaches [`MAX_LINE`]. Leaves headroom for escape
/// expansion and the surrounding JSON.
pub const FIELD_CAP: usize = 200 * 1024;

/// Truncate a string to at most `cap` bytes on a UTF-8 boundary, appending an
/// ellipsis marker when truncation occurs.
#[must_use]
pub fn truncate(s: &str, cap: usize) -> String {
    if s.len() <= cap {
        return s.to_owned();
    }
    let mut end = cap;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = s[..end].to_owned();
    out.push_str("…[truncated]");
    out
}

/// Current wall-clock time as epoch milliseconds. Saturates to 0 if the clock is
/// before the epoch (never panics).
#[must_use]
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// Current wall-clock time as epoch microseconds (saturating, never panics).
#[must_use]
pub fn now_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_micros()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// Protocol marker carried by every trace-mode frame (`v`).
pub const PROTOCOL_V: u32 = 2;

/// The trace-mode (protocol 2) envelope additions. Absent in legacy mode, so a
/// legacy frame serializes byte-for-byte as it always has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Trace {
    /// Per-request sequence number (1-based), assigned at build time.
    pub seq: u64,
    /// Microseconds from RINIT to the start of the event.
    pub t_us: u64,
}

#[derive(Serialize)]
struct Frame<'a> {
    category: &'a str,
    ts: u64,
    site: &'a str,
    request_id: &'a str,
    payload: &'a Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    v: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    seq: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    t_us: Option<u64>,
}

/// Build the newline-terminated JSON line for one legacy (protocol 1) frame.
#[must_use]
pub fn build_line(category: &str, ts: u64, site: &str, request_id: &str, payload: Value) -> String {
    build_line_with(category, ts, site, request_id, payload, None)
}

/// Build the newline-terminated JSON line for one frame, with the trace-mode
/// envelope keys (`v`, `seq`, `t_us`) when `trace` is `Some`.
///
/// If the encoded line exceeds [`MAX_LINE`], the payload is replaced with a
/// minimal marker so Yerd still receives a valid, in-budget line.
#[must_use]
pub fn build_line_with(
    category: &str,
    ts: u64,
    site: &str,
    request_id: &str,
    payload: Value,
    trace: Option<Trace>,
) -> String {
    let frame = |payload| Frame {
        category,
        ts,
        site,
        request_id,
        payload,
        v: trace.map(|_| PROTOCOL_V),
        seq: trace.map(|t| t.seq),
        t_us: trace.map(|t| t.t_us),
    };
    let mut line = serde_json::to_string(&frame(&payload)).unwrap_or_default();

    if line.len() + 1 > MAX_LINE {
        let marker = serde_json::json!({ "truncated": true });
        line = serde_json::to_string(&frame(&marker)).unwrap_or_default();
    }

    line.push('\n');
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_short_string_unchanged() {
        assert_eq!(truncate("hello", 100), "hello");
    }

    #[test]
    fn truncate_long_string_marks() {
        let out = truncate(&"a".repeat(50), 10);
        assert!(out.starts_with(&"a".repeat(10)));
        assert!(out.ends_with("[truncated]"));
    }

    #[test]
    fn truncate_respects_utf8_boundary() {
        // "é" is two bytes; cap of 1 must back off to 0 rather than split it.
        let out = truncate("é", 1);
        assert!(out.ends_with("[truncated]"));
        assert!(out.starts_with("…[truncated]") || !out.starts_with('é'));
    }

    #[test]
    fn build_line_is_single_newline_terminated_json() {
        let line = build_line(
            "dump",
            123,
            "blog.test",
            "abc",
            serde_json::json!({"value_text": "hi"}),
        );
        assert!(line.ends_with('\n'));
        assert_eq!(line.matches('\n').count(), 1);
        let parsed: Value = serde_json::from_str(line.trim_end()).unwrap();
        assert_eq!(parsed["category"], "dump");
        assert_eq!(parsed["payload"]["value_text"], "hi");
    }

    #[test]
    fn build_line_oversized_payload_falls_back_to_marker() {
        // A payload whose ESCAPED form blows past MAX_LINE (quotes everywhere).
        let huge = "\"".repeat(MAX_LINE);
        let line = build_line(
            "dump",
            1,
            "s",
            "r",
            serde_json::json!({ "value_html": huge }),
        );
        assert!(line.len() <= MAX_LINE);
        let parsed: Value = serde_json::from_str(line.trim_end()).unwrap();
        assert_eq!(parsed["payload"]["truncated"], true);
    }

    #[test]
    fn legacy_line_is_byte_identical_to_protocol_1_shape() {
        // Golden: the exact bytes protocol 1 has always produced (no v/seq/t_us).
        let line = build_line(
            "dump",
            1_700_000_000_000,
            "blog.test",
            "abc",
            serde_json::json!({"value_text": "hi"}),
        );
        assert_eq!(
            line,
            "{\"category\":\"dump\",\"ts\":1700000000000,\"site\":\"blog.test\",\"request_id\":\"abc\",\"payload\":{\"value_text\":\"hi\"}}\n"
        );
    }

    #[test]
    fn trace_line_appends_envelope_keys() {
        let line = build_line_with(
            "query",
            5,
            "blog",
            "0123456789abcdef0123456789abcdef",
            serde_json::json!({"sql": "select 1"}),
            Some(Trace { seq: 3, t_us: 1234 }),
        );
        assert_eq!(
            line,
            "{\"category\":\"query\",\"ts\":5,\"site\":\"blog\",\"request_id\":\"0123456789abcdef0123456789abcdef\",\"payload\":{\"sql\":\"select 1\"},\"v\":2,\"seq\":3,\"t_us\":1234}\n"
        );
    }

    #[test]
    fn trace_line_keeps_envelope_when_truncated() {
        let huge = "\"".repeat(MAX_LINE);
        let line = build_line_with(
            "dump",
            1,
            "s",
            "r",
            serde_json::json!({ "value_html": huge }),
            Some(Trace { seq: 7, t_us: 9 }),
        );
        assert!(line.len() <= MAX_LINE);
        let parsed: Value = serde_json::from_str(line.trim_end()).unwrap();
        assert_eq!(parsed["payload"]["truncated"], true);
        assert_eq!(parsed["v"], 2);
        assert_eq!(parsed["seq"], 7);
        assert_eq!(parsed["t_us"], 9);
    }
}
