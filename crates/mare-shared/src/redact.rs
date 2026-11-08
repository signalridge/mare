//! The one redactor (SPEC §3.3.1 / §5.1): crash reports (and later logs and session approval
//! records) pass through it before they're written. Key-name set and raw patterns translated
//! from Kimi Code `_base/log/formatter.ts` (MIT, Copyright (c) 2026 Moonshot AI); token patterns
//! from Codex `secrets/sanitizer.rs` (Apache-2.0) — see THIRD_PARTY_NOTICES.md.

use std::sync::LazyLock;

use regex::Regex;

pub const REDACTED: &str = "[REDACTED]";

/// JSON object keys whose values are always replaced (compared lowercased, without `_ - .`).
const REDACTED_KEYS: &[&str] = &[
    "authorization",
    "apikey",
    "token",
    "refreshtoken",
    "accesstoken",
    "idtoken",
    "password",
    "secret",
    "clientsecret",
    "apisecret",
    "cookie",
    "setcookie",
    "bearer",
];

static PATTERNS: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
    let re = |p: &str| Regex::new(p).expect("redaction pattern");
    vec![
        // Kimi formatter.ts RAW_SECRET_PATTERNS (keep the label, drop the value)
        (re(r#"(?i)\b(authorization\s*[:=]\s*bearer\s+)[^\s"'`]+"#), "${1}[REDACTED]"),
        (
            re(
                r#"(?i)\b((?:api[_-]?key|access[_-]?token|refresh[_-]?token|id[_-]?token|token|password|secret)\s*[:=]\s*)[^\s"'`]+"#,
            ),
            "${1}[REDACTED]",
        ),
        (re(r"(?i)\b(cookie\s*[:=]\s*)[^\r\n]+"), "${1}[REDACTED]"),
        // Codex sanitizer.rs
        (re(r"sk-[A-Za-z0-9_-]{20,}"), "[REDACTED]"),
        (re(r"\bAKIA[0-9A-Z]{16}\b"), "[REDACTED]"),
        (re(r"(?i)\bBearer\s+[A-Za-z0-9._\-]{16,}"), "Bearer [REDACTED]"),
    ]
});

/// Redact secrets in free text (best effort, pattern based).
pub fn redact_str(s: &str) -> String {
    let mut out = s.to_string();
    for (re, rep) in PATTERNS.iter() {
        out = re.replace_all(&out, *rep).into_owned();
    }
    out
}

fn sensitive_key(k: &str) -> bool {
    let n: String = k.chars().filter(|c| !matches!(c, '_' | '-' | '.')).flat_map(char::to_lowercase).collect();
    REDACTED_KEYS.contains(&n.as_str())
}

/// Redact a JSON value: sensitive keys lose their values, strings go through [`redact_str`].
pub fn redact_json(v: &serde_json::Value) -> serde_json::Value {
    use serde_json::Value;
    match v {
        Value::Object(m) => Value::Object(
            m.iter()
                .map(|(k, v)| {
                    (k.clone(), if sensitive_key(k) { Value::String(REDACTED.into()) } else { redact_json(v) })
                })
                .collect(),
        ),
        Value::Array(a) => Value::Array(a.iter().map(redact_json).collect()),
        Value::String(s) => Value::String(redact_str(s)),
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_are_redacted_in_text_and_json() {
        let t = redact_str(
            "Authorization: Bearer abcdefghijklmnopqrstuv api_key=xyz123456 sk-ABCDEFGHIJKLMNOPQRSTUVWX AKIAABCDEFGHIJKLMNOP cookie: a=b; c=d",
        );
        assert!(!t.contains("abcdefghijklmnop") && !t.contains("xyz123456") && !t.contains("sk-ABC"), "{t}");
        assert!(!t.contains("AKIAABCD") && !t.contains("a=b"), "{t}");
        let j = redact_json(
            &serde_json::json!({ "Api-Key": "k", "nested": { "refresh_token": "r", "note": "token=abc123" } }),
        );
        assert_eq!(j["Api-Key"], REDACTED);
        assert_eq!(j["nested"]["refresh_token"], REDACTED);
        assert_eq!(j["nested"]["note"], "token=[REDACTED]");
    }
}
