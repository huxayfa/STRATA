# STRATA — Release Report (v0.1.0)

This document records the verified state of the STRATA release: what was
implemented, how it was tested, the measured results, and the known
limitations. Every claim here is backed by committed code, passing tests, or
raw experiment JSON under `experiments/results/`.

**Repository:** https://github.com/huxayfa/STRATA (public)
**CI:** GitHub Actions — fmt, clippy (`-D warnings`), build, unit + integration
tests, crash smoke, double-crash, benchmark smoke. Green on HEAD.
**License:** MIT

---

## 1. Verified test results

`cargo test` from a clean checkout:

| Suite | Tests | Passed | Failed |
|-------|-------|--------|--------|
| Library unit tests | 127 | 127 | 0 |
| Integration tests | 6 | 6 | 0 |
| **Total** | **133** | **133** | **0** |

`cargo clippy --all-targets -- -D warnings`: clean.
`cargo fmt --all -- --check`: clean.
`cargo build --all-targets`: clean.

Fresh-clone verification (simulating a recruiter/outsider): `git clone`, then
`tools/verify.sh` (fmt + clippy + build + test + crash smoke + double-crash)
passes end-to-end.

---

## 2. Crash-injection evidence

`src/crash.rs` implements a record-and-replay deterministic crash harness with
four explicit persistence models (`ordered_prefix`, `ordered_suffix_loss`,
`torn`, `reordered`). For each workload it records every device operation from
a clean run, builds a crash image for every cut/op under each model, then runs
**recovery → fsck → byte-exact metadata and file-data snapshot comparison**.
Repeated crashes (crash → recover → continue → crash → recover) are also
tested (`strata-crash double-crash`).

Write/flush fault injection (`src/crash.rs::FaultDevice`, `strata-crash faults`)
injects an `Error::Io` at every write and flush op and verifies pre-commit abort
and post-commit recovery (`CommittedNotCheckpointed` → replay on next open).
Delayed device write-back is also verified byte-identical to the clean run.

| Workload | Transactions | Ops | Crash cases | Failed | Fault cases | Failed |
|----------|-------------:|----:|------------:|-------:|------------:|-------:|
| smoke | 9 | 132 | 1,102 | 0 | 132 | 0 |
| metadata | 34 | 545 | 4,632 | 0 | 545 | 0 |
| truncate | 11 | 156 | 1,294 | 0 | 156 | 0 |
| mixed | 18 | 270 | 2,266 | 0 | 270 | 0 |
| data | 28 | 407 | 3,396 | 0 | 407 | 0 |
| **Total** | | | **12,690** | **0** | **1,510** | **0** |

Raw JSON: `experiments/results/crash-*.json`, `experiments/results/faults-all.json`.
Reproduce: `tools/run-crash-matrix.sh`, `strata-crash faults --workload all`.

---

## 3. Deterministic malformed-image fuzzing

`src/fuzz.rs` applies seeded byte mutations (bit flips, block wipes, header
corruption, random-fill blocks) to formatted images and runs them through
`inspect`, `fsck`, and `Fs::open`/`unmount`. The invariant: no panic, no
integer overflow, no unbounded allocation, malformed images rejected or
classified, mounted images have a valid root and clean unmount.

Campaign: 120 cases per seed, deterministic and byte-reproducible
(`run_fuzz` is a pure function of `seed`). Every campaign finds structural
corruption (`fsck_corrupt > 0`) and rejects some images at mount
(`mount_rejected > 0`), confirming the harness actually exercises corruption
detection.

Raw JSON experiment: `malformed_image_fuzz` (in `src/fuzz.rs`; run via
`cargo test fuzz`).

---

## 4. Differential model testing

`src/differential.rs` applies the same deterministic operation stream (create,
mkdir, write, truncate, unlink, rmdir, link, read, readdir, stat with random
paths) to both the real `Fs` and an independent `ReferenceFs` (`BTreeMap`
model sharing no code with STRATA's allocator, journal, cache, or codecs).
Every operation's success/error variant must match, and periodic full-state
comparisons verify every file's bytes and every directory listing. The final
image must pass `fsck`.

Campaigns: seeds 1, 7, 42, 0xD1FF, 999983 at 250 ops each; reproducible
campaign at seed 0x5EED. All match; final image `fsck` clean.

---

## 5. Benchmarks (measured, honest)

All reports embed environment metadata (OS, arch, rustc, build profile, UTC
timestamp) and configuration. `MemDevice` results measure STRATA's own
CPU/metadata/journal/cache logic — **not** physical-device performance.
`FileDevice` results include the host kernel, filesystem, and `fsync` — **not**
a raw-disk or external-filesystem comparison. No external baseline comparison
is claimed.

### In-memory (release, `MemDevice`, 64-block cache, LRU)

| Workload | n | p50 (µs) | p99 (µs) | ops/s | Hit rate |
|----------|--:|---------:|---------:|------:|---------:|
| create_unlink | 256 | 475.4 | 493.7 | 2181.3 | 0.9968 |
| mkdir_rmdir | 256 | 633.4 | 653.8 | 1774.8 | 0.9974 |
| write_seq_4k | 1024 | 133.3 | 162.1 | 7413.9 | 0.8997 |
| write_64k | 128 | 237.7 | 306.8 | 4081.1 | 0.6072 |
| overwrite_4k | 512 | 93.0 | 106.4 | 10636.1 | 0.8862 |
| read_seq_4k | 1024 | 17.9 | 31.4 | 52160.8 | 0.8563 |
| read_rand_4k | 1024 | 33.3 | 53.7 | 28996.3 | 0.8633 |
| truncate_cycle | 256 | 298.2 | 343.3 | 3554.6 | 0.9988 |

`write_seq_4k` shows ~11× write amplification (11,240 block writes for 4 MiB
payload) from metadata journaling, checkpointing, and 4 flushes per
transaction — measured, stated as a limitation, not hidden.

### Host file-backed (ext4 disposable image, 64 iterations)

Dominated by host `fsync` latency; p50 varies run-to-run (0.44 ms – 83.0 ms for
`write_seq_4k`). Not physical-device performance.

### Cache policy comparison

`read_rand_4k`, 1024 iterations, 32-block cache: LRU/FIFO/CLOCK × cold/warm,
hit rates 0.8552–0.8639, p50 ≈ 33 µs. Policy differences are small (mostly
shared metadata-block hits) and within host scheduling noise.

### Recovery timing

20 pending journal transactions replayed in **4.569 ms**; post-recovery `fsck`
**0.632 ms** (clean), on `MemDevice`.

### Fragmentation

Create/delete churn (256 iterations) on a 4096-block image: 261 free blocks
split into 4 runs, fragmentation index 65.25 blocks/run, largest run 168
blocks. Live allocator measurement via `strata-bench fragmentation`.

Raw JSON: `experiments/results/bench-*.json`. Reproduce:
`tools/run-benchmarks.sh`, `python3 experiments/analyze.py`.

---

## 6. What is implemented

| Subsystem | Status |
|-----------|--------|
| Block device (`MemDevice`, `FileDevice`, `RecordingDevice`, `TracingDevice`) | Implemented, unit-tested |
| On-disk format v1 (superblock + mirrored backup, CRC32C metadata, strict codecs) | Implemented, documented byte map |
| Block/inode bitmap allocator (next-fit first-zero-bit) | Implemented |
| Namespace: files, dirs, hard links, linear dirs, 12 direct + single/double indirect, sparse holes | Implemented |
| Transactions: physical redo journal, dual JSB slots, `data=ordered`, sync checkpoint | Implemented |
| Recovery: strict scan, idempotent replay, torn-slot/torn-primary recovery | Implemented |
| `fsck` (read-only, classified `Error`/`Warning`/`Info` findings) | Implemented |
| `inspect` (read-only layout/journal/bitmap/inode dump, text + JSON) | Implemented |
| Block cache (LRU/FIFO/CLOCK, dirty-data-only writeback, stats) | Implemented |
| Crash harness (4 persistence models, snapshot oracle, repeated crashes) | Implemented |
| Fault injection (write/flush failure, delayed write-back) | Implemented |
| Malformed-image fuzzing | Implemented |
| Differential model testing | Implemented |
| Benchmarks (8 workloads, cache compare, recovery timing, fragmentation) | Implemented |
| CLI: `strata`, `strata-crash`, `strata-bench` | Implemented |
| CI (GitHub Actions) | Implemented |

### Not implemented (v1, documented)
Rename, symlinks, permissions enforcement, xattrs, concurrency/kernel driver,
copy-on-write (Option B deferred), data checksums, online fsck/repair,
encryption/compression, defragmentation, crash-atomic formatting, lying-flush
protection, external baseline comparison.

---

## 7. Known limitations

- Single run per benchmark configuration (no confidence intervals).
- Host scheduling noise affects tail percentiles.
- Data blocks are unchecksummed; torn committed file-data writes are outside the
  guarantee (documented in `docs/failure-model.md`).
- Formatting is not crash-atomic.
- A device that lies about flush durability violates the `BlockDevice` contract
  and is outside the model.
- No external filesystem baseline comparison is claimed.

See `docs/threat-model.md` and `docs/failure-model.md` for full details.

---

## 8. Release checklist

- [x] Architecture + persistence guarantees documented
- [x] Virtual block device works (mem + file)
- [x] On-disk format inspectable and validated (`strata inspect`, `strata check`)
- [x] Basic filesystem operations work (CLI + API)
- [x] Transaction invariants explicit (T1–T6) and tested
- [x] Crash injection + recovery run reproducibly (12,690 + 1,510 cases, 0 failures)
- [x] Consistency checker detects defined structural failures (I1–I9, `SB_*`, `J_*`)
- [x] Cache behavior measurable (hit rate, evictions, writeback, policy compare)
- [x] Benchmarks produce actual results (raw JSON + methodology)
- [x] Limitations clearly stated
- [x] Documentation matches implementation
- [x] Clean checkout reproduces build and tests (fresh clone verified)
- [x] Public GitHub release verified (CI green, fresh clone passes)
