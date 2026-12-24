# Benchmarks

STRATA's benchmark harness lives in `src/bench.rs` with the CLI
`target/release/strata-bench`. Raw results and the analysis script live in
[`../experiments/`](../experiments/); the methodology and measured tables are
in [`../docs/benchmarks.md`](../docs/benchmarks.md).

Quick reproduction (from the repository root):

```sh
cargo build --release
target/release/strata-bench list
target/release/strata-bench suite --target mem --out experiments/results/bench-mem-suite.json
target/release/strata-bench cache-compare --out experiments/results/bench-cache-compare.json
target/release/strata-bench recovery --total-blocks 4096 --journal-blocks 64 --pending-txns 20 \
  --out experiments/results/bench-recovery.json
# Host-filesystem experiment on a disposable image (removed afterwards):
target/release/strata-bench suite --target file:/tmp/opencode/strata-bench-suite.img \
  --iterations 64 --total-blocks 4096 --out experiments/results/bench-file-suite.json
```

Or run `tools/run-benchmarks.sh`, which does all of the above and prints the
analysis table.

**Important:** `mem` measures STRATA's logic without kernel/disk I/O; `file:`
includes the host kernel, filesystem and `fsync` implementation. Neither is a
physical-device throughput measurement or a comparison against an external
filesystem. Every report includes environment metadata, device counters,
cache statistics and transaction counters, and verifies `fsck` after unmount.
