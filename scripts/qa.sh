#!/bin/sh
set -eu

cargo fmt --check
cargo clippy --all-targets -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --locked
cargo test --locked
python3 scripts/check-code-quality.py

if command -v cargo-deny >/dev/null 2>&1; then
    cargo deny check bans licenses sources
fi

if command -v xiryu >/dev/null 2>&1; then
    xiryu check --json specs/xiryu/*.xry
elif [ -x "$HOME/.local/bin/xiryu" ]; then
    "$HOME/.local/bin/xiryu" check --json specs/xiryu/*.xry
fi
