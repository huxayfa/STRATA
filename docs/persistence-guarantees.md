# STRATA — Persistence Guarantees

This document states exactly what a successful API return means, what the crash
harness assumes about storage, and what is **not** guaranteed.

## 1. Device contract (`src/device.rs`)

| Operation | Meaning |
|-----------|---------|
| `read_block(lba, buf)` | Returns the current contents of block `lba` or `Error::OutOfRange`/`Error::Io`. |
| `write_block(lba, data)` | The device *accepted* the write. **Not durable.** May be buffered, reordered, lost or torn on crash. |
| `flush(tag)` | Barrier: when it returns `Ok`, all writes issued before it are durable and cannot be lost or reordered by the device. `tag` is diagnostic only. |

STRATA assumes a device that honors its own flush contract. It does **not**
assume single-block write atomicity: the crash harness explicitly injects torn
block writes at arbitrary byte prefixes. `#![forbid(unsafe_code)]` and checked
arithmetic apply throughout.

`MemDevice` implements the contract trivially (no host I/O). `FileDevice`
calls `File::sync_data()` on each flush; below that sit the host kernel,
filesystem and drive caches, whose honesty STRATA cannot enforce. All
experiments use disposable image files — never production disks.

## 2. What an `Ok` return means

| Call | Contract on `Ok` |
|------|------------------|
| `mkfs` / `strata format` | Image initialized with valid primary/backup superblocks, JSB slots, bitmaps, inode table and root directory. Formatting is **not** crash-atomic. |
| `create`, `mkdir`, `link`, `unlink`, `rmdir` | The namespace and allocation changes reached the commit point, were checkpointed to home locations, and the journal was reset. Durable. |
| `write`, `write_ino` | File data was written to home locations and flushed (`Data`) before the metadata commit; inode size/blocks and allocation changes were journaled, committed, checkpointed and reset. Durable. |
| `truncate`, `truncate_ino` | Same as `write` for metadata and any zeroed partial tail block. Durable. |
| `read`, `read_all`, `stat`, `readdir`, `statfs`, `lookup` | Consistent view of the last committed state, served through the cache/overlay. No durability claim. |
| `sync` | All dirty data blocks written to the device in ascending LBA order and `flush(Sync)` completed. |
| `unmount` | Calls `sync` then `flush(Unmount)` and releases the device. |

A failed call may still have written *unreferenced* data blocks (step 1 of the
commit protocol) or reached the commit point and failed during checkpoint
(`Error::CommittedNotCheckpointed`). See
[`transaction-model.md`](transaction-model.md) §3.

## 3. Crash-injection persistence models

`src/crash.rs` records every `write_block` (with full 4096-byte payload) and
every `flush` from a clean run into an op log, then builds a crash image from
the formatted baseline under one of four explicit models:

| Model | Definition |
|-------|------------|
| `ordered_prefix(cut)` | All writes with op index `< cut` are durable, in issue order. |
| `ordered_suffix_loss(cut, keep)` | Writes before the last completed flush before `cut` are durable; of the unflushed writes after that flush, only the first `keep` are durable. |
| `torn(op, bytes)` | All writes before `op` are durable; the write at `op` is torn after `bytes` bytes (a flush at `op` did not complete). |
| `reordered(cut, seed)` | Writes before the last completed flush are durable; unflushed writes are shuffled with `SplitMix64(seed)` and each is kept with probability 1/2. |

These are **models**, not measurements of a physical disk. A real device may
exhibit behaviors outside them (e.g. non-prefix tearing, silent bit rot, lying
flushes, power-loss across multiple cache levels).

## 4. Recovery contract

On `Fs::open` with `replay = true`:

1. Validate the primary superblock; use the backup as a read-only layout hint
   only if needed to locate journal records that may restore the primary.
2. Read the valid journal-superblock slot with the lower
   `last_committed_seq`; both invalid → `Error::JournalCorrupt`.
3. Scan from `log_start`, requiring consecutive sequence numbers, valid
   descriptor and commit CRC, valid `txn_crc`, and in-range unique home LBAs.
   Stop at the first invalid or incomplete record.
4. Replay every complete valid transaction's metadata blocks to home locations
   in log order, then `flush(Checkpoint)`.
5. Write both clean JSB slots (`log_start = 2`, `seq_start = last + 1`), then
   `flush(JournalReset)`.

Recovery never exposes an uncommitted transaction and never invents data.

## 5. Oracle used by the harness

For each crash image the harness:

1. Computes the expected committed snapshot index `k` from the number of
   `flush(Commit)` barriers strictly before the crash and the highest
   complete valid pending journal record present in the crash image.
2. Runs the real `Fs::open` mount path and clean unmount.
3. Runs read-only `fsck` (requires zero `Error` findings).
4. Compares **every metadata block** byte-for-byte with `snapshots[k]`
   (superblocks, reserved block, bitmaps, inode table, inode-referenced
   directory/indirect blocks, both JSB slots; stale log blocks ignored after
   reset).
5. Compares **every allocated file data block** referenced by `snapshots[k]`,
   except data blocks written by an in-flight transaction later than `k`
   (an in-place data write with no commit can legitimately contain old, new,
   or torn content). Free block contents are ignored.

## 6. Summary of guarantees and limitations

**Guaranteed under the model (tested):**

- Metadata durability and exact committed-prefix state after any crash cut,
  torn write, or unflushed-write reordering in the four models.
- At least one valid JSB slot after a torn reset; conservative selection.
- Recovery from a torn primary superblock checkpoint write via the journal.
- Recovery after repeated crashes with intervening operations.
- `fsck` detects structural corruption rather than silently repairing it.

**Not guaranteed:**

- Integrity of committed file data blocks (no data checksums).
- Durability of a partially formatted image.
- Protection against deliberate modification of an image (CRC32C is not a MAC).
- Concurrency, kernel page cache integration, or real-device latency predictions.
