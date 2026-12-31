//! Secret detection over JSON text.
//!
//! [`detect_secret`] reads plain text, where a value can run to the next space
//! or semicolon. In JSON text such a value also takes in the end of its string
//! and the fields after it: `KEY=«redacted:secret»` reads as
//! `KEY=«redacted:secret»","producer":{…`, a placeholder with a tail, which is
//! a secret. So each string is checked on its own, decoded.

use serde::de::IgnoredAny;

use super::{SecretClass, detect_secret};

/// Detects the first secret in a JSON document.
///
/// Returns its class and the byte offset in `json` of the string or value that
/// holds it.
///
/// Every string is checked, object keys too, and each `"key": value` member
/// also as the text `key: value`, so a header map (`{"x-api-key": "…"}`) is
/// found. It reads the text and not a parsed value, because parsing drops all
/// but one member of a repeated key. Text that is not JSON is checked as a
/// whole.
#[must_use]
pub fn detect_secret_in_json(json: &str) -> Option<(SecretClass, usize)> {
    if serde_json::from_str::<IgnoredAny>(json).is_err() {
        return detect_secret(json);
    }
    let mut from = 0;
    // In valid JSON, a quote outside a string opens one.
    while let Some(rel) = json[from..].find('"') {
        let open = from + rel;
        let end = open + string_len(&json[open..]);
        let text = decode(&json[open..end]);
        if let Some((class, _)) = detect_secret(&text) {
            return Some((class, open));
        }
        if let Some(value) = json[end..].trim_start().strip_prefix(':') {
            let value = value.trim_start();
            let value_at = json.len() - value.len();
            let value = if value.starts_with('"') {
                decode(&value[..string_len(value)])
            } else {
                // A number, `true`, `null`, or the start of a container.
                let len = value.find([',', '}', ']', '"']).unwrap_or(value.len());
                value[..len].to_owned()
            };
            if let Some((class, _)) = detect_secret(&format!("{text}: {value}")) {
                return Some((class, value_at));
            }
        }
        from = end;
    }
    None
}

/// The length of the string literal at the start of `json`, with its quotes.
fn string_len(json: &str) -> usize {
    let mut escaped = false;
    for (at, byte) in json.bytes().enumerate().skip(1) {
        match byte {
            _ if escaped => escaped = false,
            b'\\' => escaped = true,
            b'"' => return at + 1,
            _ => {}
        }
    }
    json.len()
}

/// The text of a string literal. One that has no text (half of a surrogate
/// pair) stays as it is written.
fn decode(literal: &str) -> String {
    serde_json::from_str(literal).unwrap_or_else(|_| literal.to_owned())
}

#[cfg(test)]
mod tests {
    use super::{SecretClass, detect_secret, detect_secret_in_json};
    use crate::redaction::{REDACTION_MARKER, redact_code_text};

    fn class(json: &str) -> Option<SecretClass> {
        detect_secret_in_json(json).map(|(class, _)| class)
    }

    #[test]
    fn a_masked_value_ends_where_its_string_ends() {
        for marker in [REDACTION_MARKER, "<REDACTED:env_secret:0123456789ab>"] {
            let json = format!(r#"{{"text":"GITHUB_TOKEN={marker}","producer":{{"name":"eg"}}}}"#);
            assert!(detect_secret(&json).is_some(), "the plain check: {json}");
            assert_eq!(class(&json), None, "{json}");
        }
        // Too short for a secret, also when more JSON follows.
        assert_eq!(class(r#"{"text":"TOKEN=abc","producer":"eg"}"#), None);
    }

    #[test]
    fn a_tail_after_the_mask_is_still_a_secret() {
        for tail in ["!tail", r#"\",\"x"#, "\\u0021tail"] {
            let json = format!(r#"{{"text":"PASSWORD={REDACTION_MARKER}{tail}"}}"#);
            assert_eq!(class(&json), Some(SecretClass::EnvSecret), "{json}");
        }
    }

    #[test]
    fn a_secret_is_found_wherever_it_stands() {
        const KEY: &str = "AKIAIOSFODNN7EXAMPLE";
        for json in [
            format!(r#""{KEY}""#),
            format!(r#"["a",["{KEY}"]]"#),
            format!(r#"{{"{KEY}":1}}"#),
            format!(r#"{{"a":{{"b":[{{"c":"x {KEY}"}}]}}}}"#),
            // A parsed value keeps only one of these.
            format!(r#"{{"a":"{KEY}","a":"clean"}}"#),
            format!(r#"{{"a":"clean","a":"{KEY}"}}"#),
            // Escapes that hide it from a check of the raw text.
            format!(r#"{{"a":"\u0041{}"}}"#, &KEY[1..]),
            // Half of a surrogate pair cannot be decoded.
            format!(r#"{{"a":"\ud800 {KEY}"}}"#),
            // Not JSON.
            format!(r#"{{"a":"{KEY}"#),
            format!("{KEY} {{}}"),
        ] {
            assert_eq!(class(&json), Some(SecretClass::CloudCredential), "{json}");
        }
    }

    #[test]
    fn a_header_map_is_read_as_key_and_value() {
        for json in [
            r#"{"x-api-key":"abcdefgh12345"}"#,
            r#"{"headers":{"X-Api-Key" : "abcdefgh12345"}}"#,
            r#"{"Authorization":"Basic d2FyZGVuOnB3"}"#,
            r#"{"x-api-key":1234567890}"#,
            r#"{"text":"{\"x-api-key\":\"abcdefgh12345\"}"}"#,
        ] {
            assert_eq!(class(json), Some(SecretClass::ApiToken), "{json}");
        }
        let masked = format!(r#"{{"x-api-key":"{REDACTION_MARKER}"}}"#);
        assert_eq!(class(&masked), None);
    }

    #[test]
    fn the_offset_is_that_of_the_string() {
        let json = r#"{"é\"":"ok","b":"AKIAIOSFODNN7EXAMPLE"}"#;
        let (_, offset) = detect_secret_in_json(json).unwrap();
        assert!(json[offset..].starts_with("\"AKIA"), "{offset}");
    }

    proptest::proptest! {
        /// Around any text, JSON changes nothing: a string is a secret exactly
        /// when its text is.
        #[test]
        fn json_around_a_text_does_not_change_the_answer(
            parts in proptest::collection::vec(proptest::sample::select(vec![
                "PASSWORD=", "GITHUB_TOKEN=", "session=", "Bearer ", "x-api-key: ",
                "postgres://u:p@h/d", "a@b.co", "abcdefgh12345", "\"", "'", "\\", "\n",
                " ", ";", ",", "}", "é", REDACTION_MARKER, "<REDACTED:secret>", "!tail",
            ]), 0..8),
        ) {
            let text = parts.concat();
            let json = serde_json::json!({ "a": 1, "text": text, "z": ["producer"] }).to_string();
            let (masked, _) = redact_code_text(text.clone(), REDACTION_MARKER);
            let masked_json = serde_json::json!({ "text": masked, "z": "producer" }).to_string();
            proptest::prop_assert_eq!(
                class(&json), detect_secret(&text).map(|(class, _)| class), "{}", json
            );
            proptest::prop_assert_eq!(
                class(&masked_json), detect_secret(&masked).map(|(class, _)| class), "{}", masked_json
            );
        }
    }
}
