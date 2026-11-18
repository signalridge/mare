//! Shared backend expectations for sandbox tests.

/// Backends a test can run on; an entry matches the selected mechanism when equal or a prefix ("landlock").
pub const ANY: &[&str] = &["bwrap", "landlock", "seatbelt", "windows-acl", "windows-user"];

/// Return whether a test can run, failing when its expected backend is missing.
#[cfg(any(debug_assertions, test))]
pub fn require(test: &str, actual: &str, accepted: &[&str]) -> bool {
    let expected = std::env::var_os("MARE_TEST_EXPECT_BACKEND").map(|value| value.to_string_lossy().into_owned());
    require_with_expected(test, actual, accepted, expected.as_deref())
}

/// Release builds never consult the test backend expectation seam.
#[cfg(not(any(debug_assertions, test)))]
pub fn require(_test: &str, actual: &str, accepted: &[&str]) -> bool {
    accepted.iter().any(|&entry| actual.starts_with(entry))
}

#[cfg(any(debug_assertions, test))]
fn require_with_expected(test: &str, actual: &str, accepted: &[&str], expected: Option<&str>) -> bool {
    let matches = |backend: &str| accepted.iter().any(|&entry| backend.starts_with(entry));
    if matches(actual) {
        return true;
    }
    let required = accepted.join("|");
    if let Some(expected) = expected.filter(|value| !value.is_empty()) {
        assert!(!matches(expected), "MARE_TEST_EXPECT_BACKEND={expected}, but this host selected {actual}: {test}");
        eprintln!("N/A[backend={required}]: {test} (expected backend here is {expected})");
    } else {
        eprintln!("SKIPPED[capability={required}]: {test} (backend is {actual})");
    }
    false
}

#[cfg(test)]
mod tests {
    use super::require_with_expected;

    #[test]
    fn matching_actual_backend_runs_even_with_another_expectation() {
        assert!(require_with_expected("test", "landlock-partial", &["landlock"], Some("bwrap")));
    }

    #[test]
    #[should_panic(expected = "MARE_TEST_EXPECT_BACKEND=bwrap, but this host selected none: example")]
    fn missing_expected_backend_fails() {
        require_with_expected("example", "none", &["bwrap"], Some("bwrap"));
    }

    #[test]
    #[should_panic(expected = "MARE_TEST_EXPECT_BACKEND=landlock-partial, but this host selected none: example")]
    fn expected_backend_prefix_also_requires_the_backend() {
        require_with_expected("example", "none", &["landlock"], Some("landlock-partial"));
    }

    #[test]
    fn other_platform_is_not_applicable() {
        assert!(!require_with_expected("test", "bwrap", &["seatbelt"], Some("bwrap")));
    }

    #[test]
    fn absent_or_empty_expectation_skips() {
        assert!(!require_with_expected("test", "none", &["bwrap"], None));
        assert!(!require_with_expected("test", "none", &["bwrap"], Some("")));
    }
}
