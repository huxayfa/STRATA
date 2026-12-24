# STRATA — Benchmark Methodology and Results

## 1. Reproducibility

All results below were produced by `target/release/strata-bench` (release
profile, `opt-level = 3`) on:

- Linux x86-64, Rust 1.100.1 (`rustc --version` recorded in every JSON report),
  8 logical CPUs, ~7.6 GiB RAM, host filesystem ext4 on `/dev/sda1`
  (external USB-attached storage), plus `/tmp` tmpfs for a separate
  file-backed comparison.
- Each report embeds `environment` (OS, arch, pointer width, logical CPUs,
  build profile, crate version, rustc string, timestamp) and `config`
  (image blocks, cache blocks, policy, warm, iterations, seed).

Commands (from a clean checkout):

```sh
cargo build --release
target/release/strata-bench suite --target mem --out experiments/results/bench-mem-suite.json
target/release/strata-bench cache-compare --out experiments/results/bench-cache-compare.json
target/release/strata-bench recovery --total-blocks 4096 --journal-blocks 64 --pending-txns 20 \
  --out experiments/results/bench-recovery.json
# File-backed host-OS experiment (writes a disposable image, then remove it):
target/release/strata-bench suite --target file:<disposable-image-path> \
  --iterations 64 --total-blocks 4096 --out experiments/results/bench-file-suite.json
```

Raw JSON reports are committed under `experiments/results/`;
`experiments/analyze.py` prints a compact table from them.

## 2. Methodology

- **Unit of work**: `create_unlink` and `mkdir_rmdir` time one create+remove
  pair (2 transactions). `write_*` / `overwrite_4k` time one `write_ino`
  call (includes `flush(Data)`, journal commit, checkpoint and journal reset).
  `read_*` time one 4096-byte `read_ino`. `truncate_cycle` times one
  `truncate_ino` alternating between 16 and 256 blocks.
- **Excluded from timed samples**: `mkfs`, setup file creation/prefill,
  cache warming/cooling, stats reset, clean unmount and post-unmount `fsck`.
  Every report still verifies `fsck_ok: true` after unmount.
- **Latency**: per-iteration `Instant::elapsed().as_nanos()`; summary reports
  count, min, mean, p50, p90, p99, max (linear-interpolated percentiles).
  Raw per-iteration samples can be exported with `--raw-samples path.csv`.
- **Device targets**:
  - `mem` (`MemDevice`): measures STRATA's own CPU, metadata, journaling and
    cache logic. **Not physical-device performance.**
  - `file:<path>` (`FileDevice`): calls `File::sync_data()` on every flush
    (4 flushes per transaction). Measures STRATA plus the host kernel, host
    filesystem and storage device; **not** raw-block throughput or a fair
    comparison against a kernel filesystem. No external baseline is claimed.

## 3. In-memory results (release, default iterations)

Source: `experiments/results/bench-mem-suite.json` (cache 64 blocks, LRU,
cold reads, 16,384-block / 64 MiB image unless noted; `write_64k` writes
64 KiB per op).

| Workload | n | p50 (µs) | p99 (µs) | ops/s | Hit rate | Dev writes | Dev flushes |
|----------|--:|---------:|---------:|------:|---------:|-----------:|------------:|
| create_unlink | 256 | 470.5 | 754.5 | 2003.7 | 0.9968 | 7112 | 2048 |
| mkdir_rmdir | 256 | 426.2 | 667.5 | 2213.3 | 0.9974 | 8648 | 2048 |
| write_seq_4k | 1024 | 127.0 | 192.4 | 7556.4 | 0.8997 | 11240 | 4096 |
| write_64k | 128 | 275.4 | 543.0 | 3418.8 | 0.6072 | 3332 | 512 |
| overwrite_4k | 512 | 102.9 | 186.3 | 9005.6 | 0.8862 | 2560 | 2048 |
| read_seq_4k | 1024 | 18.5 | 45.2 | 49305.5 | 0.8563 | 0 | 0 |
| read_rand_4k | 1024 | 18.5 | 39.3 | 49404.2 | 0.8633 | 0 | 0 |
| truncate_cycle | 256 | 143.0 | 170.0 | 7333.7 | 0.9988 | 1794 | 1024 |

**Write amplification.** Every transaction flushes data, commits journal
records, checkpoints metadata and resets both JSB slots (4 flushes). For
`write_seq_4k` (1024 × 4096 = 4 MiB payload), the device saw 11,240 block
writes ≈ 43.9 MiB ≈ **11× write amplification** from metadata, journal copies,
checkpoints and bitmap/inode/superblock updates. For `write_64k`, 128 × 64 KiB
= 8 MiB payload produced 3,332 block writes ≈ 13.0 MiB ≈ 1.6×. This is the
direct cost of synchronous physical redo journaling with a metadata-only
journal and a 4-block flush protocol; it is measured, not optimized away.

**Metadata cost.** `create_unlink` (512 transactions) costs 7,112 writes
(~27.8 MiB of block writes) for 256 created files — ~13.9 block writes per
transaction, dominated by journaled metadata and dual-slot superblock updates.

**Cache hit rates.** Read hit rates ~0.86 reflect repeated metadata block
reads (inode table, bitmaps) under a 64-block cache while 1024 distinct 4 KiB
data blocks stream through. Write-heavy workloads show hits from repeated
metadata blocks between transactions.

## 4. Host file-backed results (ext4 on /dev/sda1, 64 iterations)

Source: `experiments/results/bench-file-suite.json` (image blocks = 4096,
cache 64 blocks, LRU, cold reads). These numbers include 4 `fsync()` calls per
transaction on the host's ext4 filesystem and are dominated by host storage
latency, not STRATA's CPU path.

| Workload | n | p50 (µs) | p99 (µs) | ops/s | Dev flushes |
|----------|--:|---------:|---------:|------:|------------:|
| create_unlink | 64 | 74784.8 | 157844.3 | 12.4 | 512 |
| mkdir_rmdir | 64 | 116251.2 | 239671.1 | 8.1 | 512 |
| write_seq_4k | 64 | 83036.0 | 181537.5 | 11.7 | 256 |
| write_64k | 64 | 83091.2 | 177501.7 | 11.2 | 256 |
| overwrite_4k | 64 | 24907.7 | 143867.8 | 35.8 | 256 |
| read_seq_4k | 64 | 63.5 | 235.8 | 13599.9 | 0 |
| read_rand_4k | 64 | 28.2 | 60.3 | 31840.1 | 0 |
| truncate_cycle | 64 | 29059.3 | 65098.0 | 32.9 | 256 |

A separate tmpfs image run (`bench-file-write32.json`, 32 × 4 KiB writes)
measured p50 = 491.0 µs — roughly 4× the in-memory p50 (127.0 µs) and ~170×
faster than the ext4-backed run, illustrating how much host storage dominates
`FileDevice` numbers. **These are host-stack measurements, not physical disk
benchmarks or a comparison against ext4 itself.**

## 5. Cache policy comparison and recovery time

`bench-cache-compare.json`: `read_rand_4k`, 1024 iterations, 32-block cache,
1024-block file, LRU/FIFO/CLOCK × cold/warm. Hit rates 0.8552–0.8639;
latency p50 15.9–35.1 µs, p99 32.1–84.8 µs. Policy differences are small
because most hits are on shared metadata blocks and the host scheduler adds
noise. See [`cache-design.md`](cache-design.md) for the table and caveats.

`bench-recovery.json`: 20 complete uncheckpointed journal transactions on a
4096-block in-memory image replayed in **2.337 ms**; post-recovery `fsck`
took **0.587 ms** (both clean). This is a controlled replay-time measurement
on `MemDevice`, not a disk recovery benchmark.

## 6. Limitations and threats to validity

- Single run per configuration (no confidence intervals); host scheduling
  noise affects tail percentiles, especially on `FileDevice`.
- No comparison against an external filesystem baseline is claimed.
- The `MemDevice` numbers exclude kernel I/O entirely; the `FileDevice`
  numbers conflate STRATA, the host filesystem and the drive.
- Fragmentation is not directly measured: block allocation uses next-fit
  first-zero-bit scan and v1 has no compaction or defragmentation tool;
  space overhead is visible via `statfs` and the bitmap accounting in `inspect`.
