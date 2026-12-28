# STRATA

[![CI](https://github.com/huxayfa/STRATA/actions/workflows/ci.yml/badge.svg)](https://github.com/huxayfa/STRATA/actions)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![Rust 1.74+](https://img.shields.io/badge/rust-1.74%2B-orange.svg)](https://rust-lang.org)

**An experimental transactional filesystem and storage engine focused on metadata integrity, crash consistency, and observable I/O behavior.**

STRATA is a userspace research filesystem written in Rust against an explicit block-device interface. It journals metadata with a physical redo journal (`data=ordered`), checksums every metadata structure, injects deterministic crashes at every recorded I/O operation, and ships a read-only consistency checker plus reproducible benchmarks. It has **zero runtime dependencies** and `#![forbid(unsafe_code)]`.

> Experimental software. Run all tools and tests **only on disposable virtual disk images**. Never point STRATA at production disks or files containing valuable data.

## Architecture overview

```text
CLI / tools / bench (strata, strata-crash, strata-bench)
        │
        ├── Fs API + transaction manager (overlay) ──▶ physical redo journal (dual JSB slots)
        │        │                                            │
        │        ├── allocator (bitmaps)                     │
        │        ├── inode / directory codecs                │
        │        └── block cache (LRU/FIFO/CLOCK, clean metadata, dirty data only)
        │                                                    │
        └── offline check / inspect (read-only) ────────────▶│
                                                             ▼
                             BlockDevice: MemDevice | FileDevice | RecordingDevice | TracingDevice
```

See [`diagrams/architecture.mmd`](diagrams/architecture.mmd),
[`diagrams/disk-layout.mmd`](diagrams/disk-layout.mmd),
[`diagrams/transaction-state.mmd`](diagrams/transaction-state.mmd),
[`diagrams/recovery-flow.mmd`](diagrams/recovery-flow.mmd), and
[`diagrams/cache-flow.mmd`](diagrams/cache-flow.mmd) (Mermaid, renders on GitHub).

### Feature status

| Subsystem | Status | Details |
|-----------|--------|---------|
| Block device | Implemented | `MemDevice`, `FileDevice` (`sync_data`), `RecordingDevice`, `TracingDevice`, flush tags, counters |
| On-disk format v1 | Implemented | 4096-byte blocks, primary + mirrored backup superblock, CRC32C metadata, strict codecs, `strata inspect` |
| Allocation | Implemented | Block/inode bitmaps, next-fit first-zero-bit allocation, free-space derived from bitmaps |
| Namespace | Implemented | Files + directories, hard links, linear variable-length directories, 12 direct + single/double indirect pointers, sparse holes |
| Transactions | Implemented | Physical redo journal, dual JSB slots, descriptor + metadata + `txn_crc` commit, synchronous checkpoint, `data=ordered` |
| Recovery | Implemented | Strict log scan, idempotent replay, torn-slot/torn-primary recovery, no silent home repair |
| Consistency checker | Implemented | Read-only `fsck` with classified `Error`/`Warning`/`Info` findings and stable codes (I1–I9, `SB_*`, `J_*`) |
| Cache | Implemented | Whole-block LRU/FIFO/CLOCK, dirty-data-only writeback, hit/miss/eviction/writeback stats |
| Crash injection | Implemented | `RecordingDevice`, 4 persistence models, per-transaction snapshot oracle, 12,690 cases + repeated crashes |
| Benchmarks | Implemented | 8 workloads, memory & file targets, latency percentiles, device/cache/txn counters, recovery timing |

**Not implemented (v1):** rename, symlinks, permissions enforcement, xattrs, concurrency, kernel driver, copy-on-write strategy, data checksums, online fsck/repair, encryption/compression, defragmentation, crash-atomic formatting.

## On-disk format overview

Image = `total_blocks * 4096` bytes (little-endian, `u32` block pointers, up to `u32::MAX` blocks; max file size 4,299,210,752 bytes):

```text
block 0                       primary superblock (CRC32C)
block 1                       reserved (zero)
block_bitmap_start ..         block allocation bitmap (1 bit/block, LSB first)
inode_bitmap_start ..         inode allocation bitmap (1 bit/inode)
inode_table_start ..          inode table (16 × 256 B per block, CRC32C per inode)
journal_start + 0, +1         two identical journal superblock slots
journal_start + 2 ..          log: descriptor(s) → metadata copies → commit (txn_crc)
data_start .. total-2         allocatable data, directory and indirect blocks
block total_blocks-1          backup superblock (byte-identical mirror of block 0)
```

Full byte maps, alignment rules, versioning and validation rules:
[`docs/on-disk-format.md`](docs/on-disk-format.md).

## Transaction and persistence model

One mutating API call = one transaction. Overlay `O` holds all modified metadata; dirty file data goes through the cache.

1. Write dirty data to home locations → `flush(Data)` (data ordered before commit).
2. Append descriptor(s) + copies of `O` + commit block with `txn_crc` → `flush(Commit)` **= commit point**.
3. Write `O` to home locations → `flush(Checkpoint)`.
4. Write both JSB slots (`seq_start = T+1`, `log_start = 2`) → `flush(JournalReset)`.
5. Install `O` into the cache as clean.

An `Ok` return means commit, checkpoint and reset all succeeded; the change is durable under the device flush contract. Errors before the commit barrier abort cleanly; a device error after commit returns `Error::CommittedNotCheckpointed` and recovery finishes the transaction. A checksum is an **integrity** field, not authentication. Full contract: [`docs/persistence-guarantees.md`](docs/persistence-guarantees.md), [`docs/transaction-model.md`](docs/transaction-model.md), [`docs/design-decisions.md`](docs/design-decisions.md).

## Crash recovery and consistency checking

`Fs::open` validates the primary superblock, chooses the valid JSB slot with the lower `last_committed_seq`, scans consecutive CRC-valid transactions, replays them to home locations, resets both slots and creates the cache. A torn primary superblock during checkpoint is recoverable through the journal using the backup as a read-only layout hint; the backup is never promoted over a valid primary nor used to silently overwrite corruption. `fsck` is strictly read-only and classifies pending/incomplete journal work (`Info`/`Warning`) separately from structural corruption (`Error`). See [`docs/recovery.md`](docs/recovery.md), [`docs/failure-model.md`](docs/failure-model.md), [`docs/threat-model.md`](docs/threat-model.md).

## Build and test

Requires Rust 1.74+ (tested with 1.100.1) and Cargo; no network access needed.

```sh
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo build --all-targets
cargo test                 # 121 unit tests + 6 integration tests, 0 failures
tools/verify.sh            # all of the above + crash smoke
```

`STRATA_TRACE=1` prints every block read/write/flush to stderr in `strata`.

### Command-line tools

```sh
# Disposable image workflow (format requires --force to overwrite an existing file)
target/debug/strata format /tmp/opencode/strata.img --blocks 512 --label demo --force
target/debug/strata inspect /tmp/opencode/strata.img
target/debug/strata check /tmp/opencode/strata.img --json
target/debug/strata mkdir /tmp/opencode/strata.img /d
echo hello > /tmp/opencode/hello.txt
target/debug/strata put /tmp/opencode/strata.img /tmp/opencode/hello.txt /d/hello
target/debug/strata cat /tmp/opencode/strata.img /d/hello
target/debug/strata recover /tmp/opencode/strata.img

# Deterministic crash injection (in-memory images)
target/debug/strata-crash list
target/debug/strata-crash run --workload smoke --ordered-suffix-loss
target/debug/strata-crash double-crash --workload smoke --cut1 66 --cut2 20

# Benchmarks (disposable memory or file images)
target/release/strata-bench list
target/release/strata-bench suite --target mem
target/release/strata-bench cache-compare
target/release/strata-bench recovery --pending-txns 20
```

## Reproducible experiments and actual results

Raw JSON and `experiments/analyze.py` are under [`experiments/`](experiments/); methodology and full tables are in [`docs/benchmarks.md`](docs/benchmarks.md) and [`docs/milestones.md`](docs/milestones.md).

### Crash injection (12,690 cases, 0 failures)

`strata-crash` records every write/flush of a clean workload and tests four explicit persistence models (`ordered_prefix`, `ordered_suffix_loss`, `torn`, `reordered`), then runs **recovery → fsck → byte-exact metadata and file-data snapshot comparison**. Repeated-crash continuation (crash → recover → continue → crash → recover) also passes.

| Workload | Transactions | Ops | Cases | Failed |
|----------|-------------:|----:|------:|-------:|
| smoke | 9 | 132 | 1,102 | 0 |
| metadata | 34 | 545 | 4,632 | 0 |
| truncate | 11 | 156 | 1,294 | 0 |
| mixed | 18 | 270 | 2,266 | 0 |
| data | 28 | 407 | 3,396 | 0 |

### Benchmark highlights (release, `MemDevice`, no host I/O)

| Workload | n | p50 (µs) | p99 (µs) | ops/s | Hit rate |
|----------|--:|---------:|---------:|------:|---------:|
| write_seq_4k | 1024 | 133.3 | 162.1 | 7413.9 | 0.8997 |
| overwrite_4k | 512 | 93.0 | 106.4 | 10636.1 | 0.8862 |
| create_unlink | 256 | 475.4 | 493.7 | 2181.3 | 0.9968 |
| read_seq_4k | 1024 | 17.9 | 31.4 | 52160.8 | 0.8563 |

`write_seq_4k` showed ~11× write amplification (11,240 block writes for 4 MiB payload) from metadata journaling, checkpointing and 4 flushes per transaction. On a disposable ext4 image with real `fsync`, the same workload's p50 varied between 0.44 ms and 83.0 ms across two runs — dominated by host storage state, **not** a physical-device or external-filesystem comparison. Recovery of 20 pending journal transactions on `MemDevice` took 4.569 ms (`fsck` 0.632 ms). Single-run measurements; tail percentiles carry host scheduling noise.

### Verified results

Full numbers, raw JSON, and methodology are in [`experiments/results/`](experiments/results/) and [`docs/release-report.md`](docs/release-report.md).

- **Crash consistency:** 12,690 deterministic crash cases across 5 workloads + 1,510 write/flush fault-injection cases, all passing recovery → fsck → exact snapshot comparison. Repeated-crash continuation also passes.
- **Malformed-image fuzzing:** deterministic seeded mutation campaigns (120 cases/seed) — every campaign finds structural corruption and rejects invalid images at mount; no panics, no overflow.
- **Differential testing:** real `Fs` vs an independent `BTreeMap` reference model over 250-op deterministic streams (5 seeds) — all operations match, final images pass `fsck`.
- **Tests:** 133 passing (127 unit + 6 integration), `clippy -D warnings` and `fmt --check` clean.

## Limitations and non-goals

No data checksums (torn committed file-data writes are outside the guarantee), no crash-atomic formatting, no lying-flush protection, no concurrency, no kernel integration, no rename/symlinks/permissions, no repair or compaction. See [`docs/threat-model.md`](docs/threat-model.md) and [`docs/failure-model.md`](docs/failure-model.md).

## Roadmap

1. Data checksums and optional read verification.
2. Rename and atomic multi-directory transactions.
3. Copy-on-write (Option B) as a research comparison against redo journaling.
4. Lazy checkpoints / batched transactions to reduce flush amplification.
5. Directory compaction and fragmentation measurement; online verification tools.

## License and contribution

MIT — see [`LICENSE`](LICENSE). Contributions and issue reports are welcome; read [`CONTRIBUTING.md`](CONTRIBUTING.md) and [`SECURITY.md`](SECURITY.md) first.

**Topics:** `filesystem`, `storage-engine`, `operating-systems`, `storage-systems`, `crash-consistency`, `journaling`, `block-device`, `rust`, `systems-programming`, `fault-injection`, `benchmarking`. (Copy-on-write is planned future work, not implemented.)
