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
    python3 scripts/lua_api_wrapper_lint.py --self-test
    python3 scripts/lua_api_wrapper_lint.py
    python3 scripts/check_lua_public_api.py --self-test
    python3 scripts/check_lua_public_api.py
    python3 scripts/check_file_size.py --self-test
    python3 scripts/check_file_size.py
    python3 scripts/check_i18n.py --self-test
    python3 scripts/check_i18n.py
    python3 scripts/check_release_gate.py --self-test
    python3 scripts/release_manifests.py --self-test
    python3 scripts/check_release_policy.py --self-test
    python3 scripts/check_release_policy.py

# Nextest is required so each test is started by the isolated-home wrapper.
# workspace tests through nextest, plus doctests
test *args:
    if ! command -v cargo-nextest >/dev/null; then echo "cargo-nextest 0.9.138 or newer is required" >&2; exit 1; fi
    cargo nextest run --workspace {{args}}
    python3 scripts/nextest_test_home.py --doc

# lint + test
check: lint test

# verify generated options, reference documentation and SDK types are up to date
docs-check:
    python3 scripts/gen_options.py --check
    cargo build -p mare-cli --bin mare
    python3 scripts/gen_docs.py --check
    python3 scripts/gen_sdk.py --check
    python3 -m unittest scripts/test_gen_docs.py scripts/test_docs_keymaps.py scripts/test_gen_sdk.py

# regenerate the client SDKs' wire types (sdk/) from `mare rpc schema`
sdk-gen:
    cargo build -p mare-cli --bin mare
    python3 scripts/gen_sdk.py

# verify client SDKs (generator check, unit tests, TypeScript build and tests, Python tests)
sdk:
    cargo build -p mare-cli --bin mare
    python3 scripts/gen_sdk.py --check
    python3 -m unittest scripts/test_gen_sdk.py
    cd sdk/typescript && npm ci --prefer-offline --ignore-scripts --no-audit --no-fund && npm run build && npm test
    python3 -c 'import sys; sys.exit(0) if sys.version_info >= (3, 11) else sys.exit(f"Python >= 3.11 required for sdk/python (found {sys.version.split()[0]})")'
    PYTHONPATH=sdk/python/src python3 -m unittest discover -s sdk/python/tests

# compare built-in provider presets and models_dev ids against models.dev (developer check; not in CI)
presets-drift *args:
    python3 scripts/presets_drift.py {{args}}

# debug builds read the preset (crates/mare-plugin/preset) from disk; /reload picks up edits
run *ARGS:
    cargo run --bin mare -- {{ARGS}}

# cargo build --release
release:
    cargo build --release

# vendored copy: crates/mare-kernel/lua/cordis/VENDOR; cordis-lua checkout: $CORDIS_LUA_REPO or
# ../cordis-lua; not part of `test`
# provenance check of the vendored cordis-lua; needs a cordis-lua checkout
vendor-check:
    scripts/vendor-cordis.sh --check
# needs a cordis-lua checkout, so it is not part of `test`
# cordis-lua's own test suite on the mlua executor against the vendored copy
cordis-suite *args:
    scripts/cordis-suite.sh {{args}}

# needs a mare-plugins checkout ($MARE_PLUGINS_REPO or ../mare-plugins), so it is not part of `test`
# mare-plugins specs, API rules and strict LuaLS typecheck against this tree's mare binary and types
plugins-suite *args:
    scripts/plugins-suite.sh {{args}}

# unused dependencies (cargo install cargo-shear)
shear:
    cargo shear

# licenses, advisories, bans and sources (deny.toml)
deny:
    if command -v cargo-deny >/dev/null; then cargo deny check; else echo "cargo-deny not installed (cargo install cargo-deny)" >&2; exit 1; fi

# Appends a per-platform section to ${XDG_CACHE_HOME:-~/.cache}/mare/acceptance/<YYYY-MM-DD>.md
# and never runs live tests (`just live`).
# local final acceptance on this platform: fmt, stylua, clippy, nextest, doctests, cargo-deny
accept *args:
    #!/usr/bin/env sh
    exec sh scripts/accept.sh {{args}}

# `just bench --check` fails only when measurements are incomplete or invalid
# performance reference values: startup, RSS, frame p99, plugin load (not in CI)
bench *args:
    #!/usr/bin/env bash
    set -euo pipefail
    cargo build --release -p mare-cli --bin mare --features faux
    target_dir="${CARGO_TARGET_DIR:-target}"
    case "$(uname -s)" in
        MINGW*|MSYS*) cargo run --release -p mare-cli --example bench_windows --features faux -- "$target_dir/release/mare.exe" {{args}} ;;
        *) python3 scripts/bench.py "$target_dir/release/mare" {{args}} ;;
    esac

# Linux only (the probes need an isolated network). The reference is built from `git archive` into
# target/bench-ref; `tar -m` keeps cargo from taking the older commit mtimes as already built.
# REF defaults to the newest v* tag before HEAD.
# same-machine A/B of the performance probes against a previous release
bench-compare ref="":
    #!/usr/bin/env bash
    set -euo pipefail
    ref={{ quote(ref) }}
    ref="${ref:-$(git describe --tags --abbrev=0 --match 'v*' HEAD^)}"
    sha="$(git rev-parse --short=12 "$ref^{commit}")"
    target_dir="$(pwd)/target/bench-ref"
    src="$(mktemp -d "${MARE_TMPDIR:-${TMPDIR:-/tmp}}/mare-bench-ref-$sha.XXXXXX")"
    trap 'rm -rf "$src"' EXIT
    git archive "$ref" | tar -x -m -C "$src"
    (cd "$src" && CARGO_TARGET_DIR="$target_dir" cargo build --release -p mare-cli --bin mare --features faux)
    cargo build --release -p mare-cli --bin mare --features faux
    echo "comparing with $ref ($sha)"
    python3 scripts/bench.py "${CARGO_TARGET_DIR:-target}/release/mare" --compare "$target_dir/release/mare"

# eval helpers: sync evals/lib/mare_log.py into every task's tests/ dir (for direct `harbor run`)
eval-sync:
    python3 -c 'from evals.run import sync_helpers; sync_helpers()'

# complex real-model evals through Harbor: evals/tasks (tool-use cases, dev-* development tasks)
# and fixed subsets of Terminal-Bench 2.0, SWE-bench Verified, FeatureBench-lite and Aider
# polyglot (evals/*.txt). One try per task, billed model: the table reports time and cost. Needs
# Docker and `uv tool install harbor`; not in CI. Default group: all.
# Harbor real-model evals: group own|tbench|dev|swebench|featurebench|polyglot|all
eval group="all" *args:
    #!/usr/bin/env bash
    set -euo pipefail
    export OPENCODE_API_KEY="${OPENCODE_API_KEY:-}"
    python3 evals/run.py {{group}} {{args}}

# interleaved same-scenario A/B eval on Harbor (builds, Lua overlays, or models)
eval-ab scenario *args:
    #!/usr/bin/env bash
    set -euo pipefail
    export OPENCODE_API_KEY="${OPENCODE_API_KEY:-}"
    python3 evals/ab.py {{scenario}} {{args}}

# re-score a saved A/B eval directory offline without running the agent
eval-rescore source *args:
    #!/usr/bin/env bash
    set -euo pipefail
    python3 evals/ab.py --rescore {{source}} {{args}}

# compaction summary quality on evals/compaction/cases: baseline vs candidate, blind judge, ab_rule
eval-compaction *args:
    #!/usr/bin/env bash
    set -euo pipefail
    export OPENCODE_API_KEY="${OPENCODE_API_KEY:-}"
    python3 evals/compaction_eval.py {{args}}

# real terminal through herdr (TUI e2e, local layer): skipped outside a herdr pane
tui-e2e:
    #!/usr/bin/env bash
    set -euo pipefail
    cargo build -p mare-cli
    if [ "${HERDR_ENV:-}" != 1 ] || ! command -v herdr >/dev/null; then
        echo "skipped: not inside a herdr pane"; exit 0
    fi
    export OPENCODE_API_KEY="${OPENCODE_API_KEY:-}"
    python3 scripts/tui_e2e.py

# opencode Go `glm-5.3-flash` (override with MARE_LIVE_MODEL; deepseek-v4.1-flash is only its
# per-test fallback when glm is unavailable). Accepts MARE_LIVE_OPENCODE_KEY instead of OPENCODE_API_KEY.
# end-to-end tests against a real model (needs OPENCODE_API_KEY; never in CI)
live *args:
    #!/usr/bin/env bash
    set -euo pipefail
    MARE_LIVE_OPENCODE_KEY="${MARE_LIVE_OPENCODE_KEY:-${OPENCODE_API_KEY:-}}"
    if [ -z "$MARE_LIVE_OPENCODE_KEY" ]; then
        echo "error: live key unavailable (set MARE_LIVE_OPENCODE_KEY or OPENCODE_API_KEY)" >&2
        exit 1
    fi
    export MARE_LIVE_OPENCODE_KEY
    filter='test(/suite::live::/)'
    if command -v cargo-nextest >/dev/null; then
        cargo nextest run -p mare-cli --profile live --run-ignored only --no-capture -E "$filter" {{args}}
    else
        cargo test -p mare-cli --test all -- --ignored --nocapture live:: {{args}}
    fi

# writes crates/mare-cli/tests/fixtures/cassettes/mare-record/ through mare's HTTP recorder; the
# cassette is replaced only after it replays. Defaults: glm-5.3-flash, anthropic route.
# re-record an opencode-go cassette (tool call, compaction, session resume)
record model="glm-5.3-flash" route="anthropic":
    #!/usr/bin/env bash
    set -euo pipefail
    export OPENCODE_API_KEY="${OPENCODE_API_KEY:-}" MARE_RECORD_MODEL={{model}} MARE_RECORD_ROUTE={{route}}
    cargo nextest run -p mare-cli --profile live --run-ignored only --no-capture -E 'test(=suite::replay_corpus::record_opencode_go_corpus)'
