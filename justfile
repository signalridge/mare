# mare dev tasks

default: check

# format Rust + Lua
fmt:
    cargo fmt
    stylua crates/mare-plugin/preset

# lint without modifying files (what CI runs)
lint:
    cargo fmt --check
    cargo clippy --workspace --all-targets -- -D warnings
    stylua --check crates/mare-plugin/preset

# nextest when installed (a process per test, parallel); plain cargo test otherwise
test *args:
    if command -v cargo-nextest >/dev/null; then cargo nextest run --workspace {{args}}; else cargo test --workspace {{args}}; fi

check: lint test

# debug builds read the preset (crates/mare-plugin/preset) from disk; /reload picks up edits
run *ARGS:
    cargo run -- {{ARGS}}

release:
    cargo build --release

# unused dependencies (cargo install cargo-shear)
shear:
    cargo shear

# performance budgets (SPEC §6.7): startup, RSS, frame p99, plugin load — not run in CI
bench:
    cargo build --release --features faux
    python3 scripts/bench.py target/release/mare
