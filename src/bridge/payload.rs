//! Parsing payloads as JSON.

use serde_json::Value;
use std::borrow::Cow;

/// Parse a payload: JSON if it is valid JSON, otherwise the text itself, or `null` if it is
/// empty. If the text looks like JSON but is not, the parser's message is returned too.
pub(super) fn parse_payload(text: Cow<'_, str>) -> (Value, Option<String>) {
    if text.is_empty() {
        return (Value::Null, None);
    }
    let error = match serde_json::from_str(&text) {
        Ok(value) => return (value, None),
        Err(e) => e,
    };
    if let Some(value) =
        replace_unsupported_values(&text).and_then(|json| serde_json::from_str(&json).ok())
    {
        return (value, None);
    }
    let error = text
        .trim_start()
        .starts_with(['{', '['])
        .then(|| error.to_string());
    (Value::String(text.into_owned()), error)
}

/// Replace what some JSON writers produce although JSON does not allow it, or `serde_json`
/// does not accept it. Returns `None` if there is nothing to replace.
///
/// - `NaN`, `Infinity` and `-Infinity`, which Python writes for such floats, and numbers out
///   of the range of a float become `null`.
/// - One half of a surrogate pair (`"\ud83d"`), left when a program cuts a text in the
///   middle of an emoji, becomes the replacement character.
fn replace_unsupported_values(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut result = String::new();
    let mut copied = 0; // end of the part of `text` that is already in `result`
    let mut replace = |start: usize, end: usize, with: &str| {
        result.push_str(&text[copied..start]);
        result.push_str(with);
        copied = end;
    };

    let mut i = 0;
    let mut in_string = false;
    // Only ASCII characters are looked at, so every index used is a character boundary.
    while let Some(&byte) = bytes.get(i) {
        if in_string {
            match byte {
                b'"' => {
                    in_string = false;
                    i += 1;
                }
                b'\\' => {
                    let (end, valid) = escape_end(text, i);
                    if !valid {
                        replace(i, end, "\\ufffd");
                    }
                    i = end;
                }
                _ => i += 1,
            }
        } else if byte == b'"' {
            in_string = true;
            i += 1;
        } else if byte == b'-' || byte.is_ascii_alphanumeric() {
            let end = bytes[i..]
                .iter()
                .position(|b| !(b.is_ascii_alphanumeric() || matches!(b, b'-' | b'+' | b'.')))
                .map_or(bytes.len(), |length| i + length);
            let token = &text[i..end];
            let is_number = token.ends_with(|c: char| c.is_ascii_digit())
                && token
                    .trim_start_matches('-')
                    .starts_with(|c: char| c.is_ascii_digit());
            if matches!(token, "NaN" | "Infinity" | "-Infinity")
                || (is_number && token.parse().is_ok_and(f64::is_infinite))
            {
                replace(i, end, "null");
            }
            i = end;
        } else {
            i += 1;
        }
    }

    (copied > 0).then(|| {
        result.push_str(&text[copied..]);
        result
    })
}

/// The end of the escape sequence at `start`, and whether it is something other than one
/// half of a surrogate pair.
fn escape_end(text: &str, start: usize) -> (usize, bool) {
    let code_unit = |at: usize| {
        let hex = text.get(at..at + 6)?.strip_prefix("\\u")?;
        u16::from_str_radix(hex, 16).ok()
    };
    match code_unit(start) {
        Some(0xd800..=0xdbff) => match code_unit(start + 6) {
            Some(0xdc00..=0xdfff) => (start + 12, true),
            _ => (start + 6, false),
        },
        Some(0xdc00..=0xdfff) => (start + 6, false),
        Some(_) => (start + 6, true),
        // The escaped character can be longer than one byte, which JSON does not allow.
        None => {
            let escaped = text[start + 1..].chars().next().map_or(0, char::len_utf8);
            (start + 1 + escaped, true)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse(text: &str) -> Value {
        parse_payload(Cow::Borrowed(text)).0
    }

    #[test]
    fn test_valid_payloads_are_kept() {
        for (text, value) in [
            ("", Value::Null),
            ("25.5", json!(25.5)),
            (r#""NaN""#, json!("NaN")),
            ("ON", json!("ON")),
            ("NaN sensor", json!("NaN sensor")),
            ("Nancy", json!("Nancy")),
            ("1.2.3", json!("1.2.3")),
            (r#"{"a": "\ud83d\ude00"}"#, json!({"a": "😀"})),
        ] {
            assert_eq!(parse(text), value, "{text}");
        }
    }

    #[test]
    fn test_unsupported_numbers_become_null() {
        assert_eq!(
            parse(r#"{"a": NaN, "b":-Infinity,"c": [Infinity, 1e400, -1E+999], "d": 40}"#),
            json!({"a": null, "b": null, "c": [null, null, null], "d": 40})
        );
        for text in ["NaN", "Infinity", "-Infinity", " 1e400 "] {
            assert_eq!(parse(text), Value::Null, "{text}");
        }
    }

    #[test]
    fn test_strings_are_not_changed_by_the_replacement() {
        assert_eq!(
            parse(r#"{"a": "NaN, \"Infinity\" 1e400 ž \\", "b": NaN, "NaN": "é"}"#),
            json!({"a": "NaN, \"Infinity\" 1e400 ž \\", "b": null, "NaN": "é"})
        );
    }

    #[test]
    fn test_half_of_a_surrogate_pair_is_replaced() {
        assert_eq!(
            parse(r#"{"a": "x\ud83d", "b": "\ude00y", "c": "\ud83d\ud83d\ude00", "d": 1}"#),
            json!({"a": "x\u{fffd}", "b": "\u{fffd}y", "c": "\u{fffd}😀", "d": 1})
        );
    }

    #[test]
    fn test_error_only_for_what_looks_like_json() {
        let error = |text: &str| parse_payload(Cow::Borrowed(text)).1;
        assert!(error(r#" {"a": 1"#).is_some_and(|e| e.contains("EOF")));
        assert!(error("[INFO] started").is_some());
        assert!(error("ON").is_none());
        assert!(error(r#"{"a": NaN}"#).is_none());
    }

    #[test]
    fn test_odd_input_does_not_panic() {
        for text in [
            "\"",
            "\"\\",
            "\"\\u",
            "\"\\ud83",
            "\"\\ud83d",
            "\"\\ud83d\\u12",
            "\"\\é",
            "\"\\ud83é",
            "-",
            "--",
            "N",
            "é-é",
            "{\"a\": \"\\ud83d",
            "1e",
            "Infinity-",
        ] {
            assert_eq!(parse(text), Value::String(text.to_string()), "{text}");
        }
    }
}
