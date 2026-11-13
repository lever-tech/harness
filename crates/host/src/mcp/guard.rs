//! Bounded inspection of borrowed MCP secrets; never rewrite or retain data.
//! Callers own credential/session validation, identity and protocol state. Scan
//! decoded JSON AND its final bounded serialization: a JSON escape's suffix can
//! recreate a secret absent from the decoded string (for example `\nTOKEN`).
use super::{Until, credentials};
use crate::{cancel::Flag, clock::Clock};
struct Budget<'a> {
    clock: &'a Clock,
    until: Until<'a>,
}
impl<'a> Budget<'a> {
    fn new(clock: &'a Clock, flag: &'a Flag, end: std::time::Instant) -> Self {
        Self {
            clock,
            until: (end, flag),
        }
    }
    fn check(&self) -> Result<()> {
        credentials::check(self.clock, self.until)
    }
}
use lh_core::{
    conversation::OUTPUT_LIMIT,
    error::{Error, Result},
};
use serde_json::Value;

/// Inspect bytes in overlapping windows, without allocating or requiring UTF-8.
/// Empty/oversized secrets fail closed; their protocol meaning is caller-owned.
fn bytes(input: &[u8], secrets: &[Option<&str>], budget: &Budget<'_>) -> Result<()> {
    budget.check()?;
    if input.len() > OUTPUT_LIMIT || secrets.len() > 65 {
        return Err(Error::new("McpInspectionLimit"));
    }
    for secret in secrets.iter().flatten() {
        if secret.is_empty() || secret.len() > 8192 {
            return Err(Error::new("McpInspectionLimit"));
        }
        let mut start = 0;
        loop {
            budget.check()?;
            let end = input.len().min(start + 32 * 1024);
            if input[start..end]
                .windows(secret.len())
                .any(|w| w == secret.as_bytes())
            {
                return Err(Error::new("McpCredentialEcho"));
            }
            if end == input.len() {
                break;
            }
            start = end - (secret.len() - 1);
        }
    }
    budget.check()
}

/// Inspect decoded keys, strings and scalar spellings with bounded traversal.
/// The depth bound also covers Values constructed without a bounded JSON parser.
fn inspect(value: &Value, secrets: &[Option<&str>], budget: &Budget<'_>) -> Result<()> {
    bytes(&[], secrets, budget)?;
    walk(value, secrets, budget, &mut { OUTPUT_LIMIT }, 128)
}

fn walk(
    value: &Value,
    secrets: &[Option<&str>],
    budget: &Budget<'_>,
    left: &mut usize,
    depth: usize,
) -> Result<()> {
    budget.check()?;
    *left = left
        .checked_sub(1)
        .ok_or_else(|| Error::new("McpInspectionLimit"))?;
    if depth == 0 {
        return Err(Error::new("McpInspectionLimit"));
    }
    match value {
        Value::String(text) => bytes(text.as_bytes(), secrets, budget)?,
        Value::Number(number) => bytes(number.to_string().as_bytes(), secrets, budget)?,
        Value::Bool(value) => bytes(if *value { b"true" } else { b"false" }, secrets, budget)?,
        Value::Null => bytes(b"null", secrets, budget)?,
        Value::Array(values) => {
            for value in values {
                walk(value, secrets, budget, left, depth - 1)?;
            }
        }
        Value::Object(values) => {
            for (key, value) in values {
                bytes(key.as_bytes(), secrets, budget)?;
                walk(value, secrets, budget, left, depth - 1)?;
            }
        }
    }
    Ok(())
}

/// Inspect only; the caller retains and forwards the original raw result bytes.
pub(super) fn check(
    input: &[u8],
    value: &Value,
    secrets: &[Option<&str>],
    clock: &Clock,
    until: Until<'_>,
) -> Result<()> {
    let budget = Budget::new(clock, until.1, until.0);
    bytes(input, secrets, &budget)?;
    strings(input, secrets, &budget)?;
    inspect(value, secrets, &budget)?;
    let rendered = lh_core::json::encode(value, OUTPUT_LIMIT)?;
    bytes(&rendered, secrets, &budget)
}

/// Inspect every original string, including duplicate members a Value discards.
fn strings(input: &[u8], secrets: &[Option<&str>], budget: &Budget<'_>) -> Result<()> {
    let mut at = 0;
    while at < input.len() {
        if input[at] != b'"' {
            at += 1;
            continue;
        }
        budget.check()?;
        let start = at;
        at += 1;
        while at < input.len() {
            match input[at] {
                b'\\' => at = (at + 2).min(input.len()),
                b'"' => {
                    at += 1;
                    break;
                }
                _ => at += 1,
            }
        }
        let decoded: String = serde_json::from_slice(&input[start..at])
            .map_err(|_| Error::new("McpInspectionLimit"))?;
        bytes(decoded.as_bytes(), secrets, budget)?;
    }
    budget.check()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{cancel::Flag, clock::Clock};
    use serde_json::json;
    use std::{sync::atomic::Ordering, time::Duration};

    fn fails(result: Result<()>, expected: &str) {
        assert_eq!(result.unwrap_err().name(), expected);
    }

    #[test]
    fn decoded_keys_strings_nesting_escapes_and_every_scalar_are_inspected_without_mutation() {
        let clock = Clock::test(None);
        let flag = Flag::new(false);
        let budget = Budget::new(&clock, &flag, clock.now() + Duration::from_secs(60));
        for secret in ["synthetic-access-secret", "synthetic-session-secret", "Z"] {
            let escaped = format!("\"\\u{:04x}{}\"", secret.as_bytes()[0], &secret[1..]);
            for value in [
                json!({"text":format!("prefix{secret}suffix")}),
                json!({secret:"key echo"}),
                json!({"nested":[{"text":secret}]}),
                serde_json::from_str(&escaped).unwrap(),
            ] {
                let original = value.clone();
                fails(
                    inspect(&value, &[None, Some(secret)], &budget),
                    "McpCredentialEcho",
                );
                assert_eq!(value, original, "never rewrite or redact the data");
            }
        }
        for (secret, value) in [
            ("123", json!(123)),
            ("true", json!(true)),
            ("false", json!(false)),
            ("null", Value::Null),
        ] {
            fails(
                inspect(&value, &[Some(secret)], &budget),
                "McpCredentialEcho",
            );
        }
        inspect(
            &json!({"safe":[7, true, false, null, "é"]}),
            &[Some("absent")],
            &budget,
        )
        .unwrap();
    }

    #[test]
    fn serialized_escape_suffixes_in_values_and_keys_need_the_byte_guard_too() {
        let clock = Clock::test(None);
        let flag = Flag::new(false);
        let budget = Budget::new(&clock, &flag, clock.now() + Duration::from_secs(60));
        for (prefix, control) in [("n", "\n"), ("t", "\t"), ("r", "\r"), ("u0000", "\0")] {
            let secret = format!("{prefix}synthetic-held-token");
            let text = format!("{control}synthetic-held-token");
            for value in [json!(text), json!({text:"value"})] {
                inspect(&value, &[Some(&secret)], &budget).unwrap();
                let encoded = lh_core::json::encode(&value, OUTPUT_LIMIT).unwrap();
                fails(
                    bytes(&encoded, &[Some(&secret)], &budget),
                    "McpCredentialEcho",
                );
            }
        }
    }

    #[test]
    fn short_and_maximum_secrets_overlap_windows_without_copying_or_utf8_assumptions() {
        let clock = Clock::test(None);
        let flag = Flag::new(false);
        let budget = Budget::new(&clock, &flag, clock.now() + Duration::from_secs(60));
        let text = "Z".repeat(OUTPUT_LIMIT - 128);
        let pointer = text.as_ptr();
        let value = Value::String(text);
        fails(inspect(&value, &[Some("Z")], &budget), "McpCredentialEcho");
        let Value::String(text) = &value else {
            panic!("string unchanged")
        };
        assert_eq!(text.len(), OUTPUT_LIMIT - 128);
        assert_eq!(text.as_ptr(), pointer);
        for secret in ["Z".into(), "synthetic-held-token".into(), "Z".repeat(8192)] {
            // The long UTF-8 prefix ends inside a 32 KiB window. Another
            // non-UTF-8 seam proves the matcher operates on bytes, not chars.
            for prefix in [
                "é".repeat(16383).into_bytes(),
                vec![0xff; 32 * 1024 - 3],
                vec![b'x'; 64 * 1024 - 1],
            ] {
                let mut boundary = prefix;
                boundary.extend_from_slice(secret.as_bytes());
                fails(
                    bytes(&boundary, &[Some(&secret)], &budget),
                    "McpCredentialEcho",
                );
            }
        }
        let clean = Value::String("é".repeat(OUTPUT_LIMIT / 2 - 128));
        inspect(&clean, &[Some("Z")], &budget).unwrap();
    }

    #[test]
    fn inspection_and_buffers_are_bounded_and_stopped_work_fails_even_without_secrets() {
        let clock = Clock::test(None);
        let flag = Flag::new(false);
        let budget = Budget::new(&clock, &flag, clock.now() + Duration::from_secs(60));
        for secret in ["".into(), "x".repeat(8193)] {
            fails(
                inspect(&json!({}), &[Some(&secret)], &budget),
                "McpInspectionLimit",
            );
        }
        fails(
            bytes(&vec![b'x'; OUTPUT_LIMIT + 1], &[], &budget),
            "McpInspectionLimit",
        );
        fails(bytes(&[], &[None; 66], &budget), "McpInspectionLimit");
        fails(
            walk(&json!([0]), &[], &budget, &mut 1, 128),
            "McpInspectionLimit",
        );
        let mut nested = Value::Null;
        for _ in 0..127 {
            nested = json!([nested]);
        }
        inspect(&nested, &[], &budget).unwrap();
        fails(
            inspect(&json!([nested]), &[], &budget),
            "McpInspectionLimit",
        );
        clock.advance(Duration::from_secs(60));
        fails(inspect(&json!({}), &[], &budget), "RequestTimeout");
        fails(bytes(b"ready but late", &[], &budget), "RequestTimeout");
        flag.store(true, Ordering::Relaxed);
        fails(inspect(&Value::Null, &[], &budget), Error::CANCELLED);
        fails(
            bytes(b"ready but cancelled", &[Some("absent")], &budget),
            Error::CANCELLED,
        );
    }
}
