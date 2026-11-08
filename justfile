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

test:
    cargo test --workspace

check: lint test

# debug builds read the preset (crates/mare-plugin/preset) from disk; /reload picks up edits
run *ARGS:
    cargo run -- {{ARGS}}

release:
    cargo build --release

# unused dependencies (cargo install cargo-shear)
shear:
    cargo shear
