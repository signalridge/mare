//! Shared diagnostic metadata helpers.

/// Whether `s` is safe to emit as a metadata-only identifier in debug logs.
///
/// Accepts 1–128 bytes of ASCII alphanumerics or `-`, `_`, `.`, `:`, `#`.
pub fn is_safe_metadata_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':' | b'#'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_id_predicate_enforces_byte_length_and_ascii_allowlist() {
        assert!(!is_safe_metadata_id(""));
        assert!(is_safe_metadata_id(&"a".repeat(128)));
        assert!(!is_safe_metadata_id(&"a".repeat(129)));
        assert!(!is_safe_metadata_id("dir/file"));
        assert!(!is_safe_metadata_id("with space"));
        assert!(!is_safe_metadata_id("with\ttab"));
        assert!(!is_safe_metadata_id("non_ascii_α"));
        assert!(is_safe_metadata_id("0195f1e2-0000-7000-8000-000000000001#550875178c0de9df:2"));
    }
}
