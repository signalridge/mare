# mare dev tasks

default: check

# format Rust + Lua
fmt:
    cargo fmt
    stylua plugins types src/lua

# lint without modifying files (what CI runs)
lint:
    cargo fmt --check
    cargo clippy --all-targets -- -D warnings
    stylua --check plugins types src/lua

test:
    cargo test

check: lint test

# run against the in-tree plugins (debug builds read plugins/ directly)
run *ARGS:
    cargo run -- {{ARGS}}

release:
    cargo build --release
