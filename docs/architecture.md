# STRATA — Architecture

Status: Milestone 1 baseline. This document defines the architecture, interfaces, ownership
rules, invariants, and persistence assumptions that the implementation must satisfy. Any change
to these contracts is recorded in [`design-decisions.md`](design-decisions.md) and
[`../docs/milestones.md`](milestones.md).

## 1. Purpose and scope

STRATA is an experimental, single-host, single-writer filesystem and storage engine used as a
research vehicle for:

- explicit on-disk metadata integrity (checksums on every metadata structure),
- a documented, testable crash-consistency contract (journaled metadata, ordered data),
- deterministic crash injection at arbitrary persistence points,
- a consistency checker that distinguishes structurally corrupt state from recoverable
  interrupted work,
- measurable cache and I/O behavior.

It is **not** a production filesystem. It has no kernel driver; it runs as a userspace library
and CLI against block devices.

## 2. Target environment

| Item | Value |
|------|-------|
| Language | Rust, edition 2021, `#![forbid(unsafe_code)]` |
| Runtime dependencies | none (Rust standard library only) |
| Build system | Cargo |
| Target platform | Linux x86-64 (primary, tested); any little-endian 64-bit platform with `std::fs` |
| Byte order on disk | little-endian |
| Logical block size | 4096 bytes |
| Addressing | `u64` block numbers in memory, `u32` on disk (images ≤ 16 TiB, single file ≤ 4 GiB) |
| Concurrency model | single-writer, single-threaded; one operation at a time |
| Devices | file-backed image, in-memory image, and crash-recording wrappers |

No part of the filesystem knows about Linux filesystems or host page caches. Hardware-specific
behavior is confined behind the `BlockDevice` trait.

### 2.1 Why Rust with zero dependencies

Rust gives memory safety without a garbage collector, exhaustive error handling, and a single
toolchain for library, CLI, crash harness, and benchmarks. A zero-dependency design means the
build is reproducible from a clean checkout without network access and the trusted computing
base is limited to core/std. CRC32C and PRNG helpers are implemented in-tree and unit-tested
against published check vectors.

## 3. Subsystem map

```
                    +--------------------------------------------------+
                    |                CLI / tools / bench               |
                    |  strata  strata-crash  strata-bench              |
                    +---------+---------------------+----------------+
                              |                     |
                    +---------v---------+  +--------v---------+
                    |   Filesystem API  |  |  Fsck / Inspect  |
                    | (fs.rs, txn.rs)   |  |  (read-only)     |
                    +---------+---------+  +--------+---------+
                              |                     |
        +---------------------+---------------------+
        |            |                |             |
 +------v-----+ +----v------+ +-------v------+ +----v---------+
 | Transaction| | Allocator | | Dir / Inode  | | Block cache  |
 | manager    | | (bitmaps) | | codec        | | LRU/FIFO/CLK |
 +------+-----+ +-----+-----+ +------+-------+ +----+---------+
        |             |              |              |
 +------v-------------v--------------v--------------v---------+
 |                  BlockDevice trait                          |
 |   MemDevice | FileDevice | RecordingDevice | counters/trace |
 +-------------------------------------------------------------+
```

| # | Interface | Module | Responsibility |
|---|-----------|--------|----------------|
| 1 | `BlockDevice` | `src/device.rs` | fixed-size block read/write, flush, geometry, error reporting, tracing |
| 2 | On-disk metadata (`Superblock`, `Layout`, `Inode`, `DirEntry`) | `src/format.rs`, `src/inode.rs`, `src/dir.rs` | encode/decode/checksum structures |
| 3 | Allocator | `src/alloc.rs` | block bitmap and inode bitmap allocation/release through the transaction overlay |
| 4 | Transaction manager | `src/txn.rs`, `src/journal.rs` | overlay, journal append, commit point, checkpoint, journal reset |
| 5 | Cache manager | `src/cache.rs` | block lookup, dirty tracking, eviction policy, writeback, flush |
| 6 | Journal engine | `src/journal.rs` | descriptor/data/commit record encoding, scan, replay, reset |
| 7 | Mount & recovery | `src/fs.rs` (`Fs::open`), `src/journal.rs` (`recover`) | validation, replay, clean unmount |
| 8 | Consistency checker | `src/fsck.rs` | offline structural validation, classification of findings |
| 9 | Instrumentation | `src/stats.rs`, `src/device.rs`, `src/cli.rs` | device counters, cache stats, flush tags, op recording, CLI parsing, tracing, fixed clock for reproducible images |

## 4. Core interfaces

### 4.1 Block device

```rust
pub const BLOCK_SIZE: usize = 4096;

pub trait BlockDevice {
    fn block_size(&self) -> u32;          // always BLOCK_SIZE for STRATA
    fn block_count(&self) -> u64;         // geometry
    fn read_block(&mut self, lba: u64, buf: &mut [u8; BLOCK_SIZE]) -> Result<()>;
    fn write_block(&mut self, lba: u64, data: &[u8; BLOCK_SIZE]) -> Result<()>;
    fn flush(&mut self, tag: FlushTag) -> Result<()>;
    fn counters(&self) -> DeviceCounters;
}
```

Semantics:

- A block write is all-or-nothing from the API's point of view; crash atomicity is **not**
  assumed (tearing is modeled by the crash harness).
- `write_block` returning `Ok` means the bytes were accepted by the device, **not** that they are
  durable. Durability is only established by a subsequent successful `flush`.
- `flush(tag)` is a barrier: when it returns `Ok`, every write issued before it is durable. The
  `tag` is diagnostic metadata (which protocol barrier this is) and never changes behavior.
- Read/write of an out-of-range LBA is an error (`Error::OutOfRange`), never a panic.
- The trait and all implementations forbid `unsafe`; a file device uses `std::fs::File` with
  positioned reads/writes (`std::os::unix::fs::FileExt`) and `sync_data()` for flush.

The crash harness and benchmarks wrap devices (`RecordingDevice`, counters). The filesystem is
generic over `D: BlockDevice` and never downcasts.

### 4.2 Filesystem metadata

`Superblock` (block 0 and backup at `total_blocks - 1`) carries magic, format version, block
size, geometry, UUID, label, and the layout of all regions. Every structure has an explicit
little-endian codec, and every metadata structure carries a CRC32C over its full encoded form
(with the checksum field zeroed).

`Layout` is derived from the superblock and validated at mount: all regions must be in bounds,
non-overlapping, correctly sized, and outside the allocatable data range.

### 4.3 Allocation

Allocation is a bitmap over all blocks (metadata blocks are pre-marked allocated at format) and
a bitmap over inodes. All bitmap mutations go through the transaction overlay; allocation
becomes durable only when the containing transaction commits.

- Block allocation: first-zero-bit scan starting from an in-memory cursor (next-fit), falling
  back to a full scan; free blocks are never returned; free-space accounting is derived by
  counting bits, not stored in the superblock.
- Inode allocation: first-zero-bit scan of the inode bitmap; inode numbers start at 1 (root = 1,
  inode 0 is reserved/invalid).
- Freeing clears the bit and zeroes on-disk metadata (inode slot, indirect blocks are freed).

### 4.4 Transaction manager

One transaction = one logical filesystem mutation (or a caller-composed group of `*_in`
operations). The transaction manager owns:

- an **overlay**: `BTreeMap<u32 /*lba*/, Box<[u8; 4096]>>` holding the new contents of every
  metadata block modified by the transaction. Nothing in the overlay is visible on the device
  until commit.
- the state machine `Active -> Journaling -> Committed -> Checkpointed -> (reset) Idle`, plus
  `Aborted` before the commit point.

Reads inside a transaction (`read_meta`) consult the overlay first, then the cache. Data blocks
bypass the overlay and go through the cache as dirty data.

### 4.5 Cache manager

`BlockCache<D: BlockDevice>` is a write-back cache of whole blocks with configurable capacity
and policy (LRU default; FIFO and CLOCK for research comparison). It is the only read path for
file data and for committed metadata outside a transaction. Metadata written by a committing
transaction is installed as clean entries after the checkpoint, so the cache never holds dirty
metadata: dirty entries are data blocks only. Evicting a dirty block writes it back to the
device. `flush_data()` writes all dirty blocks in ascending LBA order and then flushes the
device.

### 4.6 Journal engine

Physical redo journal in a fixed region. The first two blocks of the journal region are
identical **journal superblock (JSB) slots** (slot A at `journal_start`, slot B at
`journal_start + 1`). The log starts at relative block `LOG_START_DEFAULT = 2`.
Per transaction the journal holds: descriptor block(s) listing the home LBAs of the journaled
metadata blocks, the new contents of those blocks, and a commit block with a transaction CRC
over every descriptor and data block. The transaction is **committed** exactly when the commit
block's flush succeeds. Both JSB slots are written on format, on journal reset and on recovery;
if one slot is torn, the other remains valid. When both slots are valid but disagree, readers
choose the slot with the *lower* `last_committed_seq` (replaying an already-checkpointed
transaction is idempotent; skipping a committed one is not). Both slots invalid is a hard
`Error::JournalCorrupt`.

### 4.7 Mount and recovery

`Fs::open(device, options)` performs: primary superblock and layout validation, journal
superblock validation (dual slots), journal replay (if any complete valid transactions are
present), journal reset, cache creation. Recovery never guesses: an invalid or incomplete record
ends the scan. If the primary superblock is invalid, mount **does not** substitute the backup;
when replay is enabled and the backup superblock is valid, it is used only as a read-only hint
to locate the journal and replay pending committed records (which may restore block 0). If
nothing valid can be replayed, the original primary error is returned. Offline `fsck` and
`inspect` always validate both superblocks and report mismatch/corruption explicitly.

### 4.8 Consistency checker

`fsck(device) -> FsckReport` is read-only and works on raw block reads (no cache, no replay).
It validates the superblock(s) and layout, journal superblock, bitmaps, inode table, every block
reference, directory structure, link counts, reachability from the root, and bitmap ownership
(leaks). Findings are classified; recoverable interrupted work is reported as journal state, not
as corruption.

### 4.9 Instrumentation and tracing

- `DeviceCounters`: reads, writes, flushes, bytes read/written, flushes per `FlushTag`.
- `CacheStats`: hits, misses, evictions, dirty evictions/writebacks, flush calls, blocks written
  by flush, dirty high-water mark, inserts.
- `RecordingDevice`: captures every read/write/flush (with data) for crash simulation.
- Operation traces can be printed with the `STRATA_TRACE=1` environment variable in the CLI.
- `MountOptions::clock` selects wall-clock (`Clock::Wall`, CLI default) or a fixed
  timestamp (`Clock::Fixed(t)`), used by workloads, crash harness and benchmarks so
  that repeated runs produce byte-identical images despite wall-clock inode timestamps.

## 5. On-disk layout (v1)

```
block 0                 primary superblock
block 1                 reserved (zero)
block_bitmap_start ..   block allocation bitmap   (1 bit per block, LSB first)
inode_bitmap_start ..   inode allocation bitmap   (1 bit per inode)
inode_table_start ..    inode table               (16 inodes x 256 B per block)
journal_start           journal superblock slot A
journal_start + 1       journal superblock slot B
journal_start + 2 ..    journal log (descriptor/data/commit records)
data_start .. total-2   file data, indirect blocks, directory blocks (allocatable)
block total_blocks-1    backup superblock (byte-identical mirror of block 0)
```

Exact byte offsets are specified in [`on-disk-format.md`](on-disk-format.md).

## 6. Transaction and persistence model (summary)

Primary strategy: **journaling (Option A), physical redo, metadata-only, data=ordered**.

Commit protocol for transaction `T` with overlay `O`:

1. **Data barrier**: write every dirty data block to its home location; `flush(Data)`.
2. **Journal write**: append descriptor(s) + journaled metadata copies + commit block at the
   start of the journal log; `flush(Commit)` — **commit point**.
3. **Checkpoint**: write every overlay block to its home location; `flush(Checkpoint)`.
4. **Journal reset**: write both journal superblock slots with `seq_start = T+1`,
   `log_start = 2`; `flush(JournalReset)`.
5. Install overlay blocks into the cache as clean; transaction becomes idle.

`Superblock::next_generation` is the only post-format superblock field mutation. It is
journaled in the same overlay as the rest of the transaction, and the backup superblock
(`total_blocks - 1`) is mirrored with the same bytes so `fsck` can detect divergence.

Semantics of an API return:

- `Ok` from a mutating filesystem call means the transaction passed the commit point and the
  checkpoint and reset completed, i.e. the change is durable and the journal is clean.
- If the call fails before step 2's flush, the transaction is aborted: nothing is durable, and
  in-memory overlay state is discarded.
- If a device error occurs after the commit point, the call returns `Error::Io` but the
  transaction *is* committed; it is completed by recovery on the next open.

Full protocol, crash points and recovery behavior: [`transaction-model.md`](transaction-model.md),
[`persistence-guarantees.md`](persistence-guarantees.md), [`recovery.md`](recovery.md).

`sync()` flushes cache and device; because each transaction checkpoints synchronously there is
never un-checkpointed committed metadata between calls.

## 7. Invariants

Metadata invariants (checked by `fsck` and targeted by tests):

- **I1 (Ownership)**: each data-range block is owned by at most one object (inode data,
  indirect block, or nothing) and is marked allocated in the block bitmap iff it is owned.
  No inode may reference a block outside `[data_start, total_blocks-1)`.
- **I2 (Bitmap format)**: every metadata/reserved block and the backup superblock are marked
  allocated; padding bits beyond `total_blocks` in the last bitmap block are zero.
- **I3 (Inode validity)**: an inode is in use iff its inode-bitmap bit is set; an in-use inode
  has valid magic and CRC, a valid type, `nlink >= 1`, and size not exceeding the maximum
  addressable. A free inode slot is all zero.
- **I4 (Pointer validity)**: every nonzero block pointer in a file or indirect block is inside
  the data range, marked allocated, and owned by exactly one inode. Pointers at or beyond the
  file's block count are zero.
- **I5 (Size/accounting)**: `size <= (12 + 1024 + 1024*1024) * 4096`; `blocks` equals the number
  of data + indirect blocks actually referenced.
- **I6 (Directory format)**: every directory block parses completely into entries with valid
  `rec_len`, names, and types; `"."` and `".."` exist exactly once; names are unique; targets
  are in-use inodes of the recorded type.
- **I7 (Links)**: for a regular file, `nlink` equals the number of directory entries naming it;
  for a directory, `nlink = 2 + number of subdirectories whose `".."` names it`.
- **I8 (Reachability)**: every in-use inode is reachable from the root directory; the root is
  inode 1 and is a directory whose `".."` is itself; parent chain is consistent.
- **I9 (No leaks)**: an allocated data-range block is owned by some inode (no leaked blocks).

Transaction and persistence invariants:

- **T1 (Overlay isolation)**: an aborted transaction leaves no metadata change on the device.
- **T2 (Commit atomicity)**: after a crash, the visible metadata state is exactly the state after
  some prefix of committed transactions; no partially applied transaction is ever visible.
- **T3 (Durability)**: if the commit flush of transaction `T` completed, recovery replays `T`
  (and all earlier transactions).
- **T4 (Idempotence)**: replaying the journal any number of times yields the same state.
- **T5 (Data ordering)**: dirty data blocks of `T` are durable before `T`'s commit block is
  durable, so no block that becomes referenced by committed metadata contains stale bytes from
  an unrelated object (newly allocated blocks are zeroed before partial writes).
- **T6 (Journal reuse safety)**: journal log space is only reused after the journal reset
  (which follows a completed checkpoint) is durable.

Recovery invariants:

- **R1**: only transactions whose descriptor/data/commit records pass magic, sequence, header
  CRC, and transaction CRC checks are replayed.
- **R2**: the scan stops at the first invalid, incomplete, or non-consecutive record.
- **R3**: corrupted journal metadata is reported (`Error::JournalCorrupt` / fsck finding), never
  silently discarded and never partially applied.
- **R4**: recovery never invents data; replayed blocks are byte-identical copies of journaled
  content.

## 8. Namespace and object model

- Inodes: regular files and directories. Files have `nlink`, `size`, timestamps, `blocks`, and
  a block map of 12 direct pointers + single-indirect + double-indirect (max 1,049,612 blocks =
  4,299,210,752 bytes).
- Names: 1–255 bytes, any byte except `/` and NUL; `"."` and `".."` reserved. Linear
  (unsorted) directories with reusable variable-length entries, no hashing, no compaction.
- Paths are resolved lexically from the root (`/`), `.` and `..` included; `..` at the root is the
  root. No symlinks, no mount points, no permissions enforcement.

## 9. Non-goals (v1)

Kernel integration, page-cache integration, concurrency and SMP safety, asynchronous I/O,
multi-device/RAID, extended attributes, ACLs/permissions enforcement, symlinks, rename, sparse
file compaction, online fsck, snapshots or copy-on-write (Option B is future work),
data-block checksums, encryption, compression, quotas, quotas of directories of unbounded
size, hard-link-aware open-unlinked files (no open file table exists), and durability of
formatting itself.

## 10. Ownership rules

- The `Fs` value exclusively owns the cache, which exclusively owns the device, superblock and
  journal state. There is no shared state between threads.
- The overlay is owned by the transaction; metadata reads inside a transaction never mutate the
  cache.
- On-disk objects are owned according to the block bitmap; `fsck` is the arbiter of ownership
  violations.
- The journal region is owned by the journal engine; the data region is owned by inodes; the
  remaining regions are static after format (except the journal superblock, block/inode bitmap
  blocks and inode table blocks via transactions).

## 11. Error handling

Single `Error` enum (`src/error.rs`): `Io`, `Corrupt`, `InvalidSuperblock`,
`UnsupportedVersion`, `OutOfRange`, `NoSpace`, `NoInodes`, `NotFound`, `Exists`, `NotEmpty`,
`NotDir`, `IsDir`, `InvalidName`, `NameTooLong`, `FileTooLarge`, `JournalFull`,
`JournalCorrupt`, `CommittedNotCheckpointed`, `InvalidArgument`, `Unsupported`. All integer
arithmetic on untrusted on-disk values uses checked operations and explicit range checks. The
library forbids `unsafe` and uses `.expect()` only in tests; unit tests feed malformed
structures through every parser.

## 12. Verification strategy

- Unit tests per module (codecs, CRC vectors, bitmap, cache policies, journal records).
- Integration tests through the public `Fs` API (namespace, data, limits, errors).
- Malformed-image test corpus (truncation, bad CRC, overlapping regions, hostile inode fields).
- Deterministic crash-injection matrix: every device operation as a crash point × four
  persistence models (`ordered_prefix`, `ordered_suffix_loss`, `torn`, `reordered`) → recover →
  fsck → compare with expected committed snapshot; plus repeated-crash continuation tests.
- Benchmarks on the emulator (fast, deterministic, *not* a hardware prediction) and on a
  file-backed image with real `fsync` (host filesystem and drive dependent).
- CI: fmt, clippy (`-D warnings`), build, test, crash smoke.

## 13. Known limitations and risks

See [`threat-model.md`](threat-model.md) and [`failure-model.md`](failure-model.md). Highlights:
host filesystem and drive caches sit below `FileDevice` and can only be influenced through
`fsync`; data blocks are not checksummed (torn in-place data writes are detectable only as
content differences, not by the filesystem); inode generation resets are avoided via a
superblock counter; linear directories make large-directory lookup O(n); the synchronous
checkpoint makes each transaction cost at least four device flushes.
