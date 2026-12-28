# Experiments

This directory contains raw, machine-readable experiment artifacts and the
analysis script. All experiments run against **disposable in-memory images** or
**disposable image files** — never production disks.

## Reproduce

```sh
tools/run-crash-matrix.sh
tools/run-benchmarks.sh
python3 experiments/analyze.py
```

## Contents (`results/`)

| File | Experiment |
|------|------------|
| `crash-smoke.json`, `crash-metadata.json`, `crash-truncate.json`, `crash-mixed.json`, `crash-data.json` | Full deterministic crash matrices (12,690 cases total, 0 failures) |
| `double-crash-smoke.json`, `double-crash-metadata.json` | Crash → recover → continue → crash → recover |
| `bench-mem-suite.json` | 8 benchmark workloads on `MemDevice` (release) |
| `bench-file-suite.json` | 8 benchmark workloads on an ext4 disposable image (release, 64 iterations) |
| `bench-file-write32.json`, `bench-ext4-write32.json` | tmpfs file-backed write comparison (32 iterations) |
| `bench-cache-compare.json` | LRU/FIFO/CLOCK × cold/warm read workload |
| `bench-recovery.json` | Mount recovery timing for 20 pending journal transactions |
| `bench-fragmentation.json` | Data-range free-space fragmentation after create/delete churn |

Each report embeds environment and configuration metadata. See
[`../docs/benchmarks.md`](../docs/benchmarks.md),
[`../docs/recovery.md`](../docs/recovery.md), and
[`../docs/persistence-guarantees.md`](../docs/persistence-guarantees.md) for
interpretation and caveats.
