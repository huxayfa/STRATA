# STRATA — Design Decisions

This is the decision log. Each entry records context, the decision, alternatives, and
consequences. Entries are appended as the project progresses; superseded entries are marked.

---

## D1 — Implementation language: Rust, zero runtime dependencies

**Status:** accepted (Milestone 1)

**Context.** The project needs safe parsing of untrusted on-disk bytes, deterministic crash
tests, and easy reproducibility on a clean checkout.

**Decision.** Rust 2021, standard library only. CRC32C, PRNG, CLI parsing, and benchmark
statistics are implemented in-tree and tested.

**Alternatives.** C (manual bounds checking, risk of UB on malformed images); Rust with
`crc32fast`/`serde`/`clap` (more supply-chain surface, network needed to build).

**Consequences.** Some boilerplate (CRC table, argument parsing, JSON output via a small
writer). The trusted computing base is the Rust toolchain and std. Builds work offline.

## D2 — Logical block size: 4096 bytes

**Decision.** Fixed 4096-byte logical blocks. All structures are block-aligned. Sector-level
(512 B) tearing is modeled by the crash harness as byte-prefix tearing inside a block.

**Consequences.** Images are `total_blocks * 4096` bytes. Small files waste up to 4096 bytes
unless sparse/hole-aware (holes are supported: unwritten ranges read as zeros).

## D3 — Transaction strategy: physical redo journaling (Option A), data=ordered

**Context.** Two candidate strategies were defined: journaling and copy-on-write with a
versioned root.

**Decision.** Journaling first. Every metadata block modified in a transaction is copied to a
journal record (descriptor + data + commit block with a transaction CRC), data blocks are
written to their home locations *before* the commit block is made durable, and metadata is
checkpointed to home locations after the commit point. Synchronous per-transaction checkpoint
and journal reset keeps the protocol small enough to verify exhaustively.

**Alternatives considered.**

- *Copy-on-write (Option B)*: needs a block-tree redesign, generation numbers, and root
  publishing; deferred to future research as a comparison point. Not implemented.
- *Undo journaling*: requires pinning old versions and writing home data in place before
  commit; harder to make replay idempotent.
- *Full data journaling*: doubles data write cost; the ordered mode already gives the key
  guarantee (no garbage in committed files) at lower cost.

**Consequences.**

- One transaction in flight at a time, with at most `2 + n_desc` flushes (data, commit,
  checkpoint, reset) per transaction.
- A transaction needs journal space for all of its metadata blocks at once. If the journal is
  too small, commit fails cleanly (`JournalFull`) and the in-memory overlay is discarded.
- Journal reuse cannot race with un-checkpointed transactions because the reset is durable
  before the next transaction writes.

## D4 — Synchronous checkpoint after every commit

**Decision.** Commit = data flush → journal record + commit flush → home writes + flush →
journal reset flush. No transaction begins until the previous one is fully reset.

**Alternatives.** Lazy checkpoints with per-transaction block versions and multiple pending
transactions in the log (higher throughput, but conflicts between a new transaction's overlay
and older un-checkpointed versions of the same block must be resolved).

**Consequences.** Worst-case crash test space is the full op sequence of each transaction and
is exhaustively enumerable. Throughput is limited by 3–4 flushes per transaction; this is
measured in benchmarks and stated as a limitation, not hidden.

## D5 — Data blocks bypass the journal; metadata is checksummed, data is not

**Decision.** File data goes directly to its home block (through the cache) and is flushed
before the transaction that references it commits. Data blocks carry no checksum.

**Consequences.** A crash in the middle of an in-place data write can leave old, new, or a
torn prefix/suffix in a block that was already part of a committed file. Metadata stays
consistent and no uninitialized block is exposed, because newly allocated blocks are written in
full (or zeroed first for partial writes). Data integrity is out of scope for v1.

## D6 — Transaction overlay instead of shadow copies in the cache

**Decision.** Metadata changes accumulate in a transaction-private `BTreeMap<lba, block>`.
Reads within the transaction check the overlay first. The cache is only updated after the
commit is checkpointed.

**Consequences.** Abort is `drop(overlay)`. The cache never contains dirty metadata, so cache
eviction and writeback only ever involve data blocks (simple correctness argument). Cost: a
copy of each dirty metadata block per transaction, and the byte-for-byte overlay blocks are
exactly what is journaled and checkpointed.

## D7 — Superblock contains no free counters

**Decision.** Free blocks/inodes are derived by scanning the bitmaps (fast: 1 bit per
block/inode). The superblock is immutable after format except for `next_generation` (incremented
when an inode is allocated, giving inodes a monotonic generation).

**Consequences.** One fewer counter to keep consistent; the superblock is still journaled when
`next_generation` changes. `statfs` is O(bitmap) — trivial for experimental image sizes.

## D8 — Hard links supported, directories linear, no rename in v1

**Decision.** Regular files can be hard-linked; `nlink` is maintained and verified. Directories
use a linear variable-length entry format with `.` and `..`, unsorted, no compaction, no
hashing. `rename` is not implemented in v1 (returns `Unsupported` rather than being silently
incorrect).

**Consequences.** Directory lookup is O(entries); link-count and reachability checking in fsck
needs a parent map and a BFS from the root. `rename` is the first candidate for post-v1 work
(needs atomic multi-directory transaction support and careful `".."`/`nlink` updates).

## D9 — Block pointers: 12 direct + single indirect + double indirect, `u32` LBAs

**Decision.** Inode data pointers are 32-bit block numbers; 0 means a hole. Max file size
= (12 + 1024 + 1024²) × 4096 = 4,299,210,752 bytes.

**Consequences.** Simple, cache-friendly walk; fsck can validate every pointer without a tree
structure. Files larger than ~4 GiB are rejected with `FileTooLarge`.

## D10 — Cache: whole-block write-back cache, dirty data only, policies LRU/FIFO/CLOCK

**Decision.** Default capacity 1024 blocks (4 MiB), configurable. Default policy LRU. FIFO and
CLOCK are included so hit-rate differences are measurable. Eviction of a dirty block writes it
to the device (not flushed). `flush_data` writes dirty blocks in ascending LBA order then
flushes the device.

**Consequences.** Write-back cache contains only data blocks; its correctness does not depend
on writeback timing because data is always flushed before the referencing metadata commits.
The cache can also be invalidated explicitly (`invalidate`, used by benchmarks to measure cold
behavior).

## D11 — Recovery: strict scan, stop at first invalid record, no guesswork

**Decision.** Recovery reads the journal superblock, expects transactions with consecutive
sequence numbers starting at `seq_start`, validates every record's magic, version, CRC and
length, and stops at the first record that fails any check. It replays only complete valid
transactions, then writes the reset journal superblock. Incomplete tails are discarded. A
corrupt journal superblock is a hard mount error.

**Consequences.** Interrupted transactions are recoverable; torn commit blocks are detected by
CRC and ignored; garbage appended after valid transactions never blocks replay of earlier
valid ones. Silent repair of inconsistent *home* metadata is out of scope for recovery.

## D12 — Crash harness: record-and-replay with explicit persistence models

**Decision.** A `RecordingDevice` records every write with its data and every flush with its
tag. Crash simulation replays a prefix of the log into a fresh in-memory device under one of
four explicit models:

- `ordered_prefix(cut)`: all writes with op index `< cut` are durable in issue order.
- `ordered_suffix_loss(cut, keep)`: writes before the last completed flush before `cut` are
  durable; of the unflushed writes that follow, the first `keep` are durable.
- `torn(op, bytes)`: all earlier writes are durable and the write at `op` is torn after
  `bytes` bytes (a flush at `op` simply did not complete).
- `reordered(cut, seed)`: writes before the last completed flush are durable; unflushed writes
  are shuffled and each kept with probability 1/2 using a seeded PRNG.

**Consequences.** No reliance on the host page cache or real crashes; every case is
reproducible from a model, an op index, byte length or seed. A clean run yields per-transaction
snapshots; recovery → `fsck` → exact metadata and referenceable file-data comparison is the
oracle. The model is an *assumption* about devices, stated in `persistence-guarantees.md`; real
devices may behave worse (e.g. lying flushes).

## D13 — Superblock backup is mirrored, checked, and never silently promoted

**Decision.** Format writes the superblock at block 0 and at `total_blocks - 1`. Post-format
mutations to block 0 (`next_generation`) are journaled together with the identical backup
bytes at `total_blocks - 1`, so on a clean image the two copies are byte-identical. Mount uses
the primary only. `fsck` and `inspect` validate both and report a mismatch or a corrupt
primary. There is no automatic superblock overwrite/promotion in v1. When the primary is
invalid, mount may use a valid backup **only as a read-only layout hint** to locate a pending
committed journal record whose replay can restore block 0; if no such replay exists, the
original primary error is returned.

**Consequences.** A torn primary superblock checkpoint write is recoverable through the
journal (explicitly crash-tested), while a genuinely corrupted primary with no pending journal
work is reported rather than hidden. Formatting itself is assumed to complete atomically (not
crash-tested).

## D14 — On-disk format versioning

**Decision.** Superblock `version = 1`. Mount rejects unknown versions with
`UnsupportedVersion`, rejects unknown feature-flag bits, rejects nonzero reserved bytes.
Journal and record magic numbers carry their own version field. Any future incompatible layout
change bumps `version`.

## D15 — Superblock `next_generation` is journaled

**Decision.** The only post-format superblock mutation is `next_generation`. It is updated in
the transaction overlay like any other metadata block and is protected by the same journal
protocol. Inode allocation reads the generation from the overlay so multiple allocations in
one transaction get distinct generations.

## D16 — Disposable images only

**Decision.** Every tool and test creates its own image inside temporary directories. No
component opens a block device path other than regular files, and tests assert that paths are
files they created. Documentation states this policy explicitly.

## D17 — Two journal-superblock slots, conservative selection

**Context.** A single journal superblock at `journal_start` is written during every journal
reset. A torn reset write could make the journal unreadable even though a valid committed
transaction is present.

**Decision.** Keep two identical JSB slots (`journal_start + 0` and `+ 1`), write both before
the `JournalReset` flush, and select the valid slot with the *lower* `last_committed_seq` when
both decode. One torn or stale slot is tolerated and repaired by the next recovery; both
invalid is a hard error.

**Alternatives.** A single JSB plus superblock fallback (still leaves the journal log
unlocatable after a torn reset); alternating slots without conservative selection (risks
skipping a committed transaction if a stale slot survives).

**Consequences.** Two extra metadata blocks per journal reset and a small extra read on mount;
torn JSB writes are covered by the crash matrix.

## D18 — Cache holds only dirty data blocks

**Decision.** Metadata in a transaction lives in the overlay; post-checkpoint metadata is
installed into the cache as clean. Only file data blocks are ever dirty in the cache.

**Consequences.** Cache eviction can never lose uncheckpointed metadata, and crash guarantees
are independent of cache capacity or eviction policy. Cache benchmarks therefore measure
policy effects on hit rate and data writeback frequency, not durability.
