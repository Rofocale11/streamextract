#!/bin/sh
# Full regression suite: Rust unit tests + fault-injection e2e tests.
# Usage: ./scripts/test.sh
set -eu
cd "$(dirname "$0")/.."

echo "== cargo test (unit tests) =="
cargo test

echo "== cargo build --release =="
cargo build --release

echo "== e2e: zip extraction + resume (hostile server) =="
python3 tests/e2e.py

echo "== e2e: ZIP64 EOCD, download mode, stream mode =="
python3 tests/e2e_extra.py

echo "ALL TESTS PASS"
