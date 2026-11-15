//! `mare.test` Lua spec runner (SPEC §3.7.1 rule 12).
//!
//! Each directory under `crates/mare-plugin/preset/tests/<dir>/` has one Rust test entry here.
//! `lua_spec_inventory` ensures no directory is left without an entry.

use std::path::{Path, PathBuf};

use crate::common::{TestEnv, local};

const REGISTERED_DIRS: &[&str] = &["lib", "test_harness", "text"];

fn preset_tests_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../mare-plugin/preset/tests")
}

async fn try_run_spec_dir(dir: &Path) -> Result<usize, String> {
    if !dir.is_dir() {
        return Err(format!("missing spec directory {}: expected a directory of *_spec.lua files", dir.display()));
    }
    let mut specs: Vec<PathBuf> = std::fs::read_dir(dir)
        .map_err(|e| format!("reading spec directory {}: {e}", dir.display()))?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.is_file() && p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.ends_with("_spec.lua")))
        .collect();
    specs.sort();

    if specs.is_empty() {
        return Err(format!("empty spec directory {}: expected at least one *_spec.lua file", dir.display()));
    }

    let env = TestEnv::new().await;
    let host = env.host().build().await;

    let mut total_cases = 0usize;
    let mut failures = Vec::new();

    for spec in &specs {
        let label = spec.display().to_string();
        let source = match std::fs::read_to_string(spec) {
            Ok(s) => s,
            Err(e) => {
                failures.push(format!("{label}: failed to read spec file: {e}"));
                continue;
            }
        };
        match mare_plugin::run_spec(host.lua(), &label, &source).await {
            Ok(report) => {
                total_cases += report.total;
                if !report.failures.is_empty() {
                    for f in report.failures {
                        failures.push(format!("{label}: {}\n{}", f.name, f.error));
                    }
                } else if report.total == 0 {
                    failures.push(format!("{label}: spec file defined 0 test cases"));
                }
            }
            Err(e) => {
                failures.push(format!("{label}: runner error: {e}"));
            }
        }
    }

    host.shutdown().await;

    if failures.is_empty() {
        Ok(total_cases)
    } else {
        Err(format!("{} Lua spec failure(s) in {}:\n\n{}", failures.len(), dir.display(), failures.join("\n\n")))
    }
}

async fn run_spec_dir(name: &str) {
    let dir = preset_tests_dir().join(name);
    if let Err(report) = try_run_spec_dir(&dir).await {
        panic!("{report}");
    }
}

#[test]
fn lua_spec_inventory() {
    let root = preset_tests_dir();
    assert!(root.is_dir(), "missing preset/tests directory: {}", root.display());

    let mut actual_dirs = Vec::new();
    for entry in std::fs::read_dir(&root).unwrap().filter_map(Result::ok) {
        let path = entry.path();
        assert!(path.is_dir(), "unexpected non-directory entry in preset/tests: {}", path.display());
        let name = path.file_name().unwrap().to_str().unwrap().to_string();
        let has_spec = std::fs::read_dir(&path).unwrap().filter_map(Result::ok).any(|e| {
            e.path().is_file()
                && e.path().file_name().and_then(|n| n.to_str()).is_some_and(|n| n.ends_with("_spec.lua"))
        });
        assert!(has_spec, "empty spec directory in preset/tests: {}", path.display());
        actual_dirs.push(name);
    }
    actual_dirs.sort();

    let mut expected: Vec<String> = REGISTERED_DIRS.iter().map(|s| (*s).to_string()).collect();
    expected.sort();

    assert_eq!(actual_dirs, expected, "preset/tests directories and REGISTERED_DIRS in lua_specs.rs must match");
}

#[tokio::test]
async fn test_harness() {
    local(run_spec_dir("test_harness")).await;
}

#[tokio::test]
async fn lib() {
    local(run_spec_dir("lib")).await;
}

#[tokio::test]
async fn text() {
    local(run_spec_dir("text")).await;
}

#[tokio::test]
async fn empty_spec_directory_produces_diagnostic_failure() {
    local(async {
        let tmp = tempfile::tempdir().unwrap();
        let err = try_run_spec_dir(tmp.path()).await.unwrap_err();
        assert!(err.contains("empty spec directory"), "unexpected error: {err}");
    })
    .await;
}

#[tokio::test]
async fn spec_failures_continue_across_cases_and_files_with_file_and_line() {
    local(async {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("a_empty_spec.lua"), "local x = 1\n").unwrap();
        std::fs::write(
            tmp.path().join("b_fail_spec.lua"),
            concat!(
                "local describe, it, expect = mare.test.describe, mare.test.it, mare.test.expect\n",
                "describe('suite', function()\n",
                "  it('first', function()\n",
                "    expect.eq(1, 2)\n",
                "  end)\n",
                "  it('second', function()\n",
                "    expect.truthy(false)\n",
                "  end)\n",
                "end)\n",
            ),
        )
        .unwrap();
        std::fs::write(
            tmp.path().join("c_pass_spec.lua"),
            "mare.test.it('passes', function() mare.test.expect.eq(2 + 2, 4) end)\n",
        )
        .unwrap();

        let err = try_run_spec_dir(tmp.path()).await.unwrap_err();
        assert!(err.contains("a_empty_spec.lua: spec file defined 0 test cases"), "{err}");
        assert!(err.contains("b_fail_spec.lua:4:"), "missing line 4 in:\n{err}");
        assert!(err.contains("b_fail_spec.lua:7:"), "missing line 7 in:\n{err}");
        assert!(!err.contains("c_pass_spec.lua"), "passing file should not be in failures:\n{err}");
    })
    .await;
}
