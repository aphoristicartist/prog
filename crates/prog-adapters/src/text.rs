//! Normalization of non-JSON source output.
//!
//! Every captured line is kept, so later search, expansion, and selection see
//! the same bytes the source produced up to its byte limit. `head` and `tail`
//! only orient a bounded preview.

use prog_core::redact_sensitive_text;
use serde_json::{Value, json};

const WINDOW_LINES: usize = 10;

/// Normalize captured text. `total_bytes` is what the source produced;
/// `bytes` is what was kept under the byte limit.
pub(crate) fn normalize_text(bytes: &[u8], total_bytes: usize, truncated: bool) -> Value {
    let utf8_valid = std::str::from_utf8(bytes).is_ok()
        // A byte limit may split the last character; that is truncation, not
        // invalid input.
        || truncated
            && std::str::from_utf8(bytes).is_err_and(|error| error.error_len().is_none());
    // Redact the whole text first: a key and its value may sit on two lines.
    let (text, _) = redact_sensitive_text(&String::from_utf8_lossy(bytes));
    let lines = text.lines().collect::<Vec<_>>();
    let tail_start = lines
        .len()
        .saturating_sub(WINDOW_LINES)
        .max(WINDOW_LINES.min(lines.len()));
    json!({
        "format": "text",
        "head": lines[..WINDOW_LINES.min(lines.len())],
        "tail": lines[tail_start..],
        "lines": lines,
        "line_count": lines.len(),
        "byte_count": total_bytes,
        "captured_bytes": bytes.len(),
        "truncated": truncated,
        "utf8_valid": utf8_valid
    })
}

/// `normalize_text` output without the full `lines`, for diagnostics that ride
/// along in provenance beside the payload.
pub(crate) fn text_window(text: &Value) -> Value {
    let mut window = text.clone();
    if let Some(window) = window.as_object_mut() {
        window.remove("lines");
    }
    window
}

/// Lines a `text_window` leaves out.
pub(crate) fn hidden_lines(text: &Value) -> usize {
    let count = |field: &str| text[field].as_array().map_or(0, Vec::len);
    count("lines").saturating_sub(count("head") + count("tail"))
}

/// Parse one JSON document, or JSON Lines with at least two records. Truncated
/// output is never parsed: a cut stream must not read as a shorter complete
/// one.
pub(crate) fn parse_structured(bytes: &[u8], truncated: bool) -> Option<Value> {
    if truncated {
        return None;
    }
    // A byte order mark is not content.
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    if let Ok(value) = serde_json::from_slice(bytes) {
        return Some(value);
    }
    let text = std::str::from_utf8(bytes).ok()?;
    let mut records = Vec::new();
    for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
        if !line.starts_with(['{', '[']) {
            return None;
        }
        records.push(serde_json::from_str::<Value>(line).ok()?);
    }
    (records.len() >= 2).then_some(Value::Array(records))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_line_is_kept_and_windows_never_overlap() {
        for count in [0usize, 1, 9, 10, 11, 20, 21, 5_000] {
            let text = (0..count)
                .map(|line| format!("line {line}\n"))
                .collect::<String>();
            let value = normalize_text(text.as_bytes(), text.len(), false);
            assert_eq!(value["lines"].as_array().unwrap().len(), count);
            assert_eq!(value["line_count"], count);
            let head = value["head"].as_array().unwrap();
            let tail = value["tail"].as_array().unwrap();
            assert_eq!(head.len(), count.min(10));
            assert_eq!(tail.len(), count.saturating_sub(10).min(10));
            assert_eq!(value["utf8_valid"], true);
        }
    }

    #[test]
    fn a_byte_order_mark_does_not_turn_json_into_text() {
        let document = parse_structured("\u{feff}{\"a\":1}".as_bytes(), false);
        assert_eq!(document, Some(json!({"a": 1})));
        let lines = parse_structured("\u{feff}{\"a\":1}\n{\"a\":2}\n".as_bytes(), false);
        assert_eq!(lines, Some(json!([{"a": 1}, {"a": 2}])));
    }

    #[test]
    fn a_character_cut_by_the_byte_limit_is_truncation_not_invalid_text() {
        let bytes = "aé".as_bytes();
        let cut = normalize_text(&bytes[..2], bytes.len(), true);
        assert_eq!(cut["utf8_valid"], true);
        assert_eq!(cut["byte_count"], 3);
        assert_eq!(cut["captured_bytes"], 2);
        assert_eq!(normalize_text(b"a\xffb", 3, false)["utf8_valid"], false);
        assert_eq!(normalize_text(b"a\xffb", 9, true)["utf8_valid"], false);
    }

    #[test]
    fn json_lines_parse_only_when_every_record_is_whole() {
        assert_eq!(
            parse_structured(b"{\"a\":1}\n\n{\"a\":2}\n", false),
            Some(json!([{"a": 1}, {"a": 2}]))
        );
        assert_eq!(parse_structured(b"{\"a\":1}\n{\"a\":2}\n", true), None);
        assert_eq!(parse_structured(b"{\"a\":1}\n{\"a\":\n", false), None);
        assert_eq!(parse_structured(b"{\"a\":1}\nplain\n", false), None);
        assert_eq!(parse_structured(b"1\n2\n", false), None);
        assert_eq!(parse_structured(b"plain", false), None);
    }
}
