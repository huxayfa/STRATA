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
| create_unlink | 256 | 475.4 | 493.7 | 2181.3 | 0.9968 | 7112 | 2048 |
| mkdir_rmdir | 256 | 633.4 | 653.8 | 1774.8 | 0.9974 | 8648 | 2048 |
| write_seq_4k | 1024 | 133.3 | 162.1 | 7413.9 | 0.8997 | 11240 | 4096 |
| write_64k | 128 | 237.7 | 306.8 | 4081.1 | 0.6072 | 3332 | 512 |
| overwrite_4k | 512 | 93.0 | 106.4 | 10636.1 | 0.8862 | 2560 | 2048 |
| read_seq_4k | 1024 | 17.9 | 31.4 | 52160.8 | 0.8563 | 0 | 0 |
| read_rand_4k | 1024 | 33.3 | 53.7 | 28996.3 | 0.8633 | 0 | 0 |
| truncate_cycle | 256 | 298.2 | 343.3 | 3554.6 | 0.9988 | 1794 | 1024 |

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
| create_unlink | 64 | 743.2 | 762.4 | 1370.0 | 512 |
| mkdir_rmdir | 64 | 1447.5 | 1545.3 | 721.4 | 512 |
| write_seq_4k | 64 | 442.1 | 493.7 | 2299.9 | 256 |
| write_64k | 64 | 778.9 | 926.8 | 1277.2 | 256 |
| overwrite_4k | 64 | 253.2 | 282.1 | 3864.7 | 256 |
| read_seq_4k | 64 | 39.4 | 65.5 | 24235.8 | 0 |
| read_rand_4k | 64 | 20.1 | 36.2 | 48465.4 | 0 |
| truncate_cycle | 64 | 133.7 | 218.5 | 7460.1 | 256 |

An earlier run of the same ext4 command measured `write_seq_4k` p50 =
83.0 ms and `create_unlink` p50 = 74.8 ms, illustrating large run-to-run host
storage variance (single-run samples, no confidence intervals). A tmpfs image
run (`bench-file-write32.json`, 32 × 4 KiB writes) measured p50 = 491.0 µs.
**These are host-stack measurements, not physical disk benchmarks or a
comparison against ext4 itself.**

## 5. Cache policy comparison and recovery time

`bench-cache-compare.json`: `read_rand_4k`, 1024 iterations, 32-block cache,
1024-block file, LRU/FIFO/CLOCK × cold/warm. Hit rates 0.8552–0.8639;
latency p50 33.3–33.5 µs, p99 49.9–55.6 µs. Policy differences are small
because most hits are on shared metadata blocks and the host scheduler adds
noise. See [`cache-design.md`](cache-design.md) for the table and caveats.

`bench-recovery.json`: 20 complete uncheckpointed journal transactions on a
4096-block in-memory image replayed in **4.569 ms**; post-recovery `fsck`
took **0.632 ms** (both clean). This is a controlled replay-time measurement
on `MemDevice`, not a disk recovery benchmark.

### Fragmentation

`bench-fragmentation.json`: a create/delete churn workload (256 iterations,
files of 1–256 blocks) on a 4096-block in-memory image. After churn, the block
bitmap over the data range is walked to count free blocks and contiguous free
runs.

| Metric | Value |
|--------|-------|
| Free blocks | 261 |
| Free runs | 4 |
| Fragmentation index (blocks/run) | 65.25 |
| Largest free run | 168 blocks |
| Files created / deleted / live | 130 / 100 / 30 |

The **fragmentation index** = free blocks / free runs. A freshly formatted
image has one run (index = free block count). After churn the index drops to
65.25, showing free space is split into scattered runs by live files. The
fragmentation measurement is run with `strata-bench fragmentation` and is part
of `tools/run-benchmarks.sh`. It is a structural measurement of the allocator,
not a performance prediction.

## 6. Limitations and threats to validity

- Single run per configuration (no confidence intervals); host scheduling
  noise affects tail percentiles, especially on `FileDevice`.
- No comparison against an external filesystem baseline is claimed.
- The `MemDevice` numbers exclude kernel I/O entirely; the `FileDevice`
  numbers conflate STRATA, the host filesystem and the drive.
- Block allocation uses next-fit first-zero-bit scan; v1 has no compaction or
  defragmentation tool. Space overhead is visible via `statfs` and the bitmap
  accounting in `inspect`.
