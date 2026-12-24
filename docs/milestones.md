# STRATA — Milestone Reports

Each milestone records implemented functionality, changed files, tests actually
executed with their results, known defects, decisions, and the next milestone.
Commands are run from the repository root.

---

## Milestone 1 — Architecture

**Implemented:** `docs/architecture.md`, `docs/design-decisions.md`: target
environment, Rust/zero-dependency justification, nine subsystem interfaces,
ownership rules, invariants I1–I9 / T1–T6 / R1–R4, non-goals, persistence
assumptions, verification strategy.

**Files:** `docs/architecture.md`, `docs/design-decisions.md`.

**Tests:** none (documentation milestone).

**Decisions:** D1–D16; Option A physical redo journaling chosen over CoW;
4096-byte blocks; `data=ordered`; checksummed metadata, unchecksummed data.

**Known defects:** none. **Next:** block device layer.

**Commit:** `4c95ff0`.

---

## Milestones 2–3 — Virtual block device, on-disk format, allocator, cache

**Implemented:** `BlockDevice` trait, `MemDevice`, `FileDevice` (`File::sync_data`
flushes), `TracingDevice`; CRC32C with published check vector; little-endian
codecs; `Superblock`/`Layout` validation; `Inode`, `DirEntry`; `MetaCtx` and
transaction `Overlay`; bitmap block/inode allocator; `BlockCache` with
LRU/FIFO/CLOCK, dirty tracking, writeback and `CacheStats`; `Error` enum.

**Files:** `src/device.rs`, `src/crc32c.rs`, `src/codec.rs`, `src/format.rs`,
`src/inode.rs`, `src/dir.rs`, `src/meta.rs`, `src/alloc.rs`, `src/cache.rs`,
`src/error.rs`, `src/lib.rs`, `Cargo.toml`.

**Tests:** `cargo test --lib` (at that milestone): all unit tests passed;
`cargo fmt --check` and `cargo clippy --all-targets -- -D warnings` clean.

**Decisions:** D2, D5, D7, D9, D10, D14.

**Known defects:** none known at that checkpoint. **Next:** vertical filesystem
slice and journaling.

**Commit:** `3342a48`.

---

## Milestones 4–5 — Filesystem core, journal, transactions

**Implemented:** `mkfs`, `Fs::open`, path lookup, create/mkdir/rmdir/unlink/link,
read/write/truncate (12 direct + single- + double-indirect pointers, sparse
holes, partial-block zeroing), `stat`, `readdir`, `statfs`, `sync`,
`invalidate_cache`, `unmount`; `src/journal.rs` (JSB slots, descriptor/data/commit
codecs, `txn_crc`, `encode_transaction`, `scan_log`, `write_transaction`,
`recover`, `inspect_journal`); `src/txn.rs` (`prepare_commit`,
`checkpoint_and_reset`); dual JSB slots and mirrored backup superblock;
`src/util.rs`, `src/stats.rs`.

**Files:** `src/fs.rs`, `src/journal.rs`, `src/txn.rs`, `src/util.rs`,
`src/stats.rs`, plus edits to `src/meta.rs`, `src/alloc.rs`, `src/inode.rs`,
`src/device.rs`, `src/error.rs`, `src/lib.rs`.

**Tests:** `cargo test --lib` — 96 passed, 0 failed (including `journal` codec,
scan, replay, idempotence, torn commit, capacity, dual-JSB-slot tests; `fs`
create/write/read/link/truncate/recovery tests).

**Defects found and fixed:**
- `mkdir` created a new directory inode with `nlink = 1` instead of `2` (found
  by `fsck` link-count checks); fixed in `fs.rs`.
- Backup superblock diverged from primary after `next_generation` advanced;
  fixed by journaling both copies in `alloc_generation`.
- A single JSB slot left the journal unreadable after a torn reset; fixed with
  two identical slots, conservative lower-sequence selection, and two-slot
  reset (`D17`).

**Decisions:** D3, D4, D6, D8, D11, D13, D15, D17.

**Next:** consistency checker, inspection, deterministic crash injection.

---

## Milestone 6 — Recovery, consistency checker, crash injection

**Implemented:** `src/fsck.rs` (read-only checker with `Severity`, stable
`Finding` codes, `FsckReport::summary`/`to_json`, invariants I1–I9 and
`J_*`/`SB_*` checks); `src/inspect.rs` (read-only layout/journal/bitmap/inode
summary, text and JSON); `src/workload.rs` (five deterministic workloads with
read-back verification); `src/crash.rs` (`RecordingDevice`, op log, four
persistence models, per-transaction clean snapshots, recovery → fsck → exact
metadata/data oracle, full matrix, repeated-crash continuation);
`src/bin/strata-crash.rs`.

**Files:** `src/fsck.rs`, `src/inspect.rs`, `src/workload.rs`, `src/crash.rs`,
`src/bin/strata-crash.rs`, `src/cli.rs`, `src/lib.rs`.

**Tests executed and actual results:**
- `cargo test --lib` — 121 passed, 0 failed.
- `strata-crash run` (release/debug, default torn lengths
  `0,1,512,2048,4096`, 2 reorder seeds, non-exhaustive suffix loss), all
  passed with 0 failures:

| Workload | Transactions | Ops | Crash cases | Failed |
|----------|-------------:|----:|------------:|-------:|
| smoke | 9 | 132 | 1,102 | 0 |
| metadata | 34 | 545 | 4,632 | 0 |
| truncate | 11 | 156 | 1,294 | 0 |
| mixed | 18 | 270 | 2,266 | 0 |
| data | 28 | 407 | 3,396 | 0 |
| **Total** | | | **12,690** | **0** |

- `strata-crash run --workload smoke --ordered-suffix-loss` (unit test
  `full_crash_matrix_for_smoke_workload`, exhaustive suffix-loss counts):
  1,102 cases, 0 failures.
- `strata-crash double-crash` on `smoke` (cut1=66, cut2=20) and `metadata`
  (cut1=272, cut2=15): both passed; `repeated_crashes_recover_and_continue_correctly`
  also passed across multiple cut pairs for three workloads.

**Defects found and fixed:** test arithmetic for reserved inode 0; forged
oversized-inode expectation (decoder reports `I3_INODE_CORRUPT` before fsck's
`I5_SIZE_LIMIT`); directory record offset helper in corruption tests;
`MemDevice::PartialEq` for snapshot comparison.

**Decisions:** D12, D18.

**Next:** benchmark harness and full CLI, then research experiments.

---

## Milestones 7–8 — Cache measurement, benchmarks, CLI and research experiments

**Implemented:** `src/bench.rs` (8 workloads, `MemDevice` and `FileDevice`
targets, per-iteration latency, device/cache/transaction deltas, cache-policy
comparison, recovery timing, environment metadata, JSON/text reports);
`src/bin/strata.rs` (format, inspect, check, recover, ls, cat, get, put, mkdir,
rmdir, rm, link, truncate, stat, df, sync); `src/bin/strata-bench.rs`;
`STRATA_TRACE=1` tracing; `experiments/results/*.json` raw reports and
`experiments/analyze.py`.

**Files:** `src/bench.rs`, `src/cli.rs`, `src/bin/strata.rs`,
`src/bin/strata-bench.rs`, `src/bin/strata-crash.rs`, `experiments/`,
`benchmarks/`, `tools/`.

**Tests executed and actual results:**
- `cargo fmt --all -- --check` — clean.
- `cargo clippy --all-targets -- -D warnings` — clean.
- `cargo test` — 121 lib tests passed, 0 failed; 0 bin/doc tests failed.
- CLI end-to-end on a disposable 512-block image: format → inspect → check →
  df → mkdir → put → cat → ls → stat → check → get, `cmp` matched.
- `strata-bench suite --target mem` (release, 8 workloads): see
  [`benchmarks.md`](benchmarks.md); all 8 reports `fsck_ok: true`.
- `strata-bench cache-compare`: 6 reports, hit rates 0.8552–0.8639.
- `strata-bench recovery --pending-txns 20`: 20 replayed, 4.569 ms recovery,
  0.632 ms `fsck`.
- `strata-bench suite --target file:<ext4 disposable image>` (64 iterations):
  8 reports, all `fsck_ok: true`, dominated by host `fsync` latency.

**Defects found and fixed (CI):**
- `bench::tests::file_backed_benchmark_on_disposable_image` assumed a local
  `/tmp/opencode` directory; now uses a process-unique disposable temp directory.
- Wall-clock inode timestamps in `Fs` made repeated workload images differ when
  a run crossed a second boundary (`workloads_are_deterministic` failed on CI).
  Added `MountOptions::clock` (`Clock::Wall` for CLI, `Clock::Fixed(1000)` for
  workloads, crash harness and benchmarks), making image bytes reproducible.

**Known defects / limitations:** host scheduling noise in tail percentiles
(single run per configuration); no data checksums; no rename; no online fsck
or repair; formatting is not crash-atomic. See
[`threat-model.md`](threat-model.md) and [`failure-model.md`](failure-model.md).

**Next:** final documentation, diagrams, CI, security review, public release.

---

## Milestone 9 — Documentation, CI, clean-build verification, public release

**Implemented:** full documentation set, diagrams, README, LICENSE/CONTRIBUTING/
SECURITY, GitHub Actions CI, integration tests, release scripts.

**Tests:** recorded in [`../README.md`](../README.md) and the final release
report; the public repository URL, visibility, history and fresh-clone
verification are only claimed when actually confirmed by the release checks.
