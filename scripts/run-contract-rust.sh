#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."
source scripts/contract-env.sh
run_contract cargo test --locked -p mk-api --no-default-features --features "$contract_features" --test contract -- --nocapture
