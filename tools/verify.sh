#!/usr/bin/env bash
# Run STRATA's documented correctness checks. Disposable in-memory images only.
set -euo pipefail
cd "$(dirname "$0")/.."

echo "== cargo fmt --all -- --check"
cargo fmt --all -- --check
echo "== cargo clippy --all-targets -- -D warnings"
cargo clippy --all-targets -- -D warnings
echo "== cargo build --all-targets"
cargo build --all-targets
echo "== cargo test"
cargo test
echo "== strata-crash run --workload smoke"
target/debug/strata-crash run --workload smoke
echo "== strata-crash double-crash --workload smoke --cut1 66 --cut2 20"
target/debug/strata-crash double-crash --workload smoke --cut1 66 --cut2 20
echo "ALL VERIFICATION CHECKS PASSED"
