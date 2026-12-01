#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."
cargo test --locked -p mk-api --test contract -- --nocapture
