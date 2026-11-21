# mare dev tasks

default: check

# format Rust + Lua
fmt:
    cargo fmt
    stylua crates/mare-plugin/preset

# lint without modifying files (what `just accept` runs)
lint:
    cargo fmt --check
    cargo clippy --workspace --all-targets -- -D warnings
    stylua --check crates/mare-plugin/preset
    python3 scripts/check_lua_public_api.py --self-test
    python3 scripts/check_lua_public_api.py
    python3 scripts/check_core_literals.py --self-test
    python3 scripts/check_core_literals.py
    python3 scripts/check_projection_boundaries.py --self-test
    python3 scripts/check_projection_boundaries.py
    python3 scripts/check_ui_ratchet.py --self-test
    python3 scripts/check_ui_ratchet.py
    python3 scripts/check_exec_ctx_ratchet.py --self-test
    python3 scripts/check_exec_ctx_ratchet.py
    python3 scripts/check_persist.py --self-test
    python3 scripts/check_persist.py
    sh scripts/check_test_flags.sh
    sh scripts/check_no_js_in_tests.sh

# nextest when installed (a process per test, parallel); plain cargo test otherwise. The fallback
# passes libtest --show-output: a security test that lacks a capability passes and prints
# SKIPPED[capability=…], which libtest's capture would hide (WEB-A-c).
test *args:
    if command -v cargo-nextest >/dev/null; then cargo nextest run --workspace {{args}}; else echo "cargo-nextest is not installed: plain cargo test, passing tests' output shown so security-test skips (SKIPPED[capability=…]) stay visible" >&2; cargo test --workspace {{args}} -- --show-output; fi
    # nextest doesn't run doctests
    cargo test --workspace --doc

check: lint test

# debug builds read the preset (crates/mare-plugin/preset) from disk; /reload picks up edits
run *ARGS:
    cargo run -- {{ARGS}}

release:
    cargo build --release

# unused dependencies (cargo install cargo-shear)
# provenance of the vendored cordis-lua (crates/mare-kernel/lua/cordis/VENDOR); needs a cordis-lua
# checkout ($CORDIS_LUA_REPO or ../cordis-lua), so it is not part of `test`
vendor-check:
    scripts/vendor-cordis.sh --check
# cordis-lua's own test suite on the mlua executor against the vendored copy; needs a cordis-lua
# checkout, so it is not part of `test`
cordis-suite *args:
    scripts/cordis-suite.sh {{args}}

shear:
    cargo shear

# licenses, advisories, bans and sources (deny.toml)
deny:
    if command -v cargo-deny >/dev/null; then cargo deny check; else echo "cargo-deny not installed (cargo install cargo-deny)" >&2; exit 1; fi

# local final acceptance on this platform (CI is off while the repo is private): fmt, stylua,
# test flags, clippy, nextest, doctests, cargo-deny; never runs live tests (`just live`).
# Appends a per-platform section to ~/.cache/mare-dev/acceptance/<YYYY-MM-DD>.md
accept *args:
    #!/usr/bin/env sh
    exec sh scripts/accept.sh {{args}}

# run `just accept` on a remote over ssh (host = ssh alias, dir = its mare checkout) and copy the
# remote's section into the local acceptance file; e.g. `just accept-remote win 'C:/src/mare'`
accept-remote host dir=env_var_or_default("MARE_REMOTE_DIR", "") *args:
    #!/usr/bin/env sh
    set -eu
    [ -n "{{dir}}" ] || { echo "usage: just accept-remote HOST DIR (or set MARE_REMOTE_DIR)" >&2; exit 2; }
    out="$HOME/.cache/mare-dev/acceptance"
    mkdir -p "$out"
    tmp=$(mktemp "${TMPDIR:-/tmp}/mare-accept-remote.XXXXXX")
    trap 'rm -f "$tmp"' EXIT
    has_sleep_base=0
    for arg in {{args}}; do
        case "$arg" in
            --sleep-base|--sleep-base=*) has_sleep_base=1 ;;
        esac
    done
    if [ "$has_sleep_base" -eq 0 ] && [ -n "${MARE_SLEEP_BASE:-}" ]; then
        { ssh "{{host}}" just --justfile "{{dir}}/justfile" --working-directory "{{dir}}" accept --sleep-base "$MARE_SLEEP_BASE" {{args}}; echo $? > "$tmp.rc"; } | tee "$tmp"
    else
        { ssh "{{host}}" just --justfile "{{dir}}/justfile" --working-directory "{{dir}}" accept {{args}}; echo $? > "$tmp.rc"; } | tee "$tmp"
    fi
    rc=$(cat "$tmp.rc")
    rm -f "$tmp.rc"
    awk '/<!-- accept-section-begin -->/ {p=1} p {print} /<!-- accept-section-end -->/ {p=0}' "$tmp" >> "$out/$(date +%Y-%m-%d).md"
    exit "$rc"

# performance reference values (SPEC §6.7): startup, RSS, frame p99, plugin load — not run in CI
# `just bench --check` fails only when measurements are incomplete or invalid
bench *args:
    #!/usr/bin/env bash
    set -euo pipefail
    cargo build --release -p mare-cli --bin mare --features faux
    target_dir="${CARGO_TARGET_DIR:-target}"
    case "$(uname -s)" in
        MINGW*|MSYS*) cargo run --release -p mare-cli --example bench_windows --features faux -- "$target_dir/release/mare.exe" {{args}} ;;
        *) python3 scripts/bench.py "$target_dir/release/mare" {{args}} ;;
    esac

# end-to-end tests against a real model (SPEC §8): opencode Go `glm-5.3-flash` (override
# with MARE_LIVE_MODEL; candy, the reasoning task, uses the same default and takes
# MARE_LIVE_CANDY_MODEL / MARE_LIVE_CANDY_EFFORT; deepseek-v4.1-flash at `high` is only its
# per-test fallback when glm is unavailable). The key comes from gopass into the environment only; never in CI.
# complex real-model evals through Harbor (SPEC §8): evals/tasks (codexradar qin-shi-huang,
# pompeii, tool-use cases, dev-* development tasks) and fixed subsets of Terminal-Bench 2.0,
# SWE-bench Verified, FeatureBench-lite and Aider polyglot (evals/*.txt). One try per task, billed
# model: the table reports time and cost. Needs Docker and `uv tool install harbor`; not in CI.
# group: own | tbench | dev | swebench | featurebench | polyglot | all (default: all)
# eval helpers: sync evals/lib/mare_log.py into every task's tests/ dir (for direct `harbor run`)
eval-sync:
    python3 -c 'import pathlib, shutil; src = pathlib.Path("evals/lib/mare_log.py"); [shutil.copyfile(src, t / "tests" / "mare_log.py") for t in sorted(pathlib.Path("evals/tasks").iterdir()) if (t / "task.toml").is_file()]'

eval group="all" *args:
    #!/usr/bin/env bash
    set -euo pipefail
    OPENCODE_API_KEY="$(gopass show --password opencode-go/api_key)"
    export OPENCODE_API_KEY
    python3 evals/run.py {{group}} {{args}}

# real terminal through herdr (SPEC §8 TUI e2e, local layer): skipped outside a herdr pane
tui-e2e:
    #!/usr/bin/env bash
    set -euo pipefail
    cargo build -p mare-cli
    if [ "${HERDR_ENV:-}" != 1 ] || ! command -v herdr >/dev/null; then
        echo "skipped: not inside a herdr pane"; exit 0
    fi
    OPENCODE_API_KEY="$(gopass show --password opencode-go/api_key)"
    export OPENCODE_API_KEY
    python3 scripts/tui_e2e.py

live *args:
    #!/usr/bin/env bash
    set -euo pipefail
    MARE_LIVE_OPENCODE_KEY="$(gopass show --password opencode-go/api_key)"
    export MARE_LIVE_OPENCODE_KEY
    filter='test(/suite::live::/)'
    if command -v cargo-nextest >/dev/null; then
        cargo nextest run -p mare-cli --profile live --run-ignored only --no-capture -E "$filter" {{args}}
    else
        cargo test -p mare-cli --test all -- --ignored --nocapture live:: {{args}}
    fi

# re-record an opencode-go cassette (tool call, compaction, session resume) into
# crates/mare-cli/tests/fixtures/cassettes/mare-record/ through mare's HTTP recorder; replaced only
# after it replays. `just record [model] [route]` (default glm-5.3-flash anthropic)
record model="glm-5.3-flash" route="anthropic":
    #!/usr/bin/env bash
    set -euo pipefail
    OPENCODE_API_KEY="$(gopass show --password opencode-go/api_key)"
    export OPENCODE_API_KEY MARE_RECORD_MODEL={{model}} MARE_RECORD_ROUTE={{route}}
    cargo nextest run -p mare-cli --profile live --run-ignored only --no-capture -E 'test(=suite::replay_corpus::record_opencode_go_corpus)'
