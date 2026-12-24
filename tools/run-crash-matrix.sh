#!/usr/bin/env bash
# Reproduce the full published crash matrix into experiments/results/.
set -euo pipefail
cd "$(dirname "$0")/.."
mkdir -p experiments/results
BIN=target/release/strata-crash
if [[ ! -x "$BIN" ]]; then
  cargo build --release --bin strata-crash
fi
for w in smoke metadata truncate mixed data; do
  "$BIN" run --workload "$w" --out "experiments/results/crash-$w.json"
done
"$BIN" double-crash --workload smoke --cut1 66 --cut2 20 \
  --out experiments/results/double-crash-smoke.json
"$BIN" double-crash --workload metadata --cut1 272 --cut2 15 \
  --out experiments/results/double-crash-metadata.json
