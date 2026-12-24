# STRATA — Transaction Model

STRATA implements **Option A: physical redo journaling**, metadata-only, with
`data=ordered`. Copy-on-write is not implemented.

## 1. Transaction boundary and state machine

One transaction corresponds to one logical mutating API call (or one
`Fs::begin`/`apply`/`commit` group via `MetaCtx`). Only one transaction is in
flight at a time: `Fs` is single-threaded and holds no locks.

```text
                        commit fails
                        before barrier
   ┌─────────┐  begin   ┌────────┐ ───────────────┐
   │  Idle   │ ───────▶ │ Active │                ▼
   └─────────┘          └────────┘           ┌─────────┐
        ▲                   │                │ Aborted │
        │                   │ prepare_commit │ (overlay
        │                   ▼                │  dropped)
        │             ┌────────────┐         └─────────┘
        │             │ Journaling │
        │             └─────┬──────┘
        │                   │ flush(Commit) succeeds (COMMIT POINT)
        │                   ▼
        │             ┌────────────┐  device error after commit point
        │             │ Committed  │ ───────────────────────────────▶
        │             └─────┬──────┘    Error::CommittedNotCheckpointed
        │                   │ checkpoint + flush(Checkpoint)
        │                   ▼
        │             ┌──────────────┐
        │             │ Checkpointed │
        │             └─────┬──────┘
        │                   │ reset both JSB slots + flush(JournalReset)
        └───────────────────┘
```

The transaction-private **overlay** (`BTreeMap<u32, Box<[u8; 4096]>>`,
`src/meta.rs::Overlay`) holds the new content of every metadata block touched
by the transaction. Reads inside the transaction consult the overlay first, so
allocation bitmaps, inode slots and directory blocks observe the transaction's
own uncommitted changes. The block cache is **not** modified until after the
checkpoint.

## 2. Commit protocol (`src/txn.rs::prepare_commit`, `checkpoint_and_reset`)

Given overlay `O` (sorted by home LBA) and dirty data blocks `D`:

1. **Data ordering barrier**: write every dirty data block in `D` to its
   home location through the cache, then `flush(Data)`.
   - Newly allocated blocks are zeroed before a partial write; RMW extending
     a file zeroes the gap `[old_size, offset)`.
   - Data blocks bypass the journal.
2. **Journal append**: compute `log_blocks_needed(|O|) = ceil(|O|/507) + |O| + 1`.
   If this exceeds `journal_blocks - 2`, return `Error::JournalFull` and drop
   the overlay (nothing written to the journal or home metadata).
   Otherwise write descriptor(s), journaled copies of `O`'s blocks, and a
   commit block containing `seq`, `entry_count`, and `txn_crc` (CRC32C over
   all descriptor and data blocks in log order), then `flush(Commit)`.
   **This flush returning `Ok` is the commit point.**
3. **Checkpoint**: write every block of `O` to its home LBA, then
   `flush(Checkpoint)`.
4. **Journal reset**: write both journal-superblock slots with
   `log_start = 2`, `seq_start = seq + 1`, `last_committed_seq = seq`, then
   `flush(JournalReset)`.
5. **Cache install**: install every block of `O` into the cache as a *clean*
   entry; transaction returns to `Idle`.

Because the checkpoint is synchronous, the journal is always clean between API
calls, and the next transaction reuses the log from `log_start = 2`.

The only post-format superblock mutation, `next_generation`, is part of `O`;
when the primary superblock (block 0) is in `O`, the mirrored backup superblock
at `total_blocks - 1` is included in the same overlay.

## 3. Abort, errors, and the meaning of `Ok`

- **Error before the commit barrier** (including `JournalFull`, `NoSpace`,
  `InvalidName`, `Io` on data or journal writes): the overlay is dropped. No
  metadata block at its home location was changed by this transaction; dirty
  data blocks written in step 1 may have reached the device, but they are
  unreferenced free blocks or overwrites of already-committed file contents.
- **`Error::CommittedNotCheckpointed`**: a device error occurred after the
  commit barrier. The transaction *is* durable in the journal; the next
  `Fs::open` completes its checkpoint via recovery. The error is never hidden.
- **`Ok` from a mutating call**: step 2's commit barrier, step 3's checkpoint
  barrier and step 4's reset barrier all succeeded. The change is durable
  under the device flush contract and the journal is clean.

Inodes are never exposed to user space before commit; there is no open file
table, so an unlinked file cannot be written through a stale descriptor.

## 4. Enumerated crash points

For a transaction with `k` overlay metadata blocks, `d` dirty data blocks and
`m` descriptor blocks, the op stream contains these crash points:

| Crash window | Device state | Recovery result |
|--------------|--------------|-----------------|
| During step 1 (data writes) | Some/all dirty data written; no journal record for this transaction | No metadata references the new data; `fsck` clean; uncommitted file data may be old/new/torn |
| After `flush(Data)`, during step 2 | Data durable; partial descriptor/journal data, no valid commit | Scan rejects incomplete tail; discard; previous committed state |
| At/after `flush(Commit)` | Complete valid journal record, possibly torn commit CRC | Valid CRC → replay transaction; torn/invalid CRC → discard; never partial replay |
| During step 3 (checkpoint) | Valid journal record; some home copies updated | Replay overwrites home copies with identical journaled bytes (idempotent) |
| After `flush(Checkpoint)`, during step 4 | Home copies durable; one or both JSB slots stale/torn | Conservative slot selection replays or observes committed state; both slots repaired |
| During next transaction | Journal clean at `log_start = 2` | Same analysis applies to next transaction |

Repeated crashes (crash → recover → more operations → crash again) are covered
by `crash::run_double_crash` and `strata-crash double-crash`.

## 5. Invariants

- **T1 (Overlay isolation)**: an aborted transaction changes no metadata on the device.
- **T2 (Commit atomicity)**: after recovery, the visible metadata state equals the state after some prefix of committed transactions; no partially applied transaction is visible.
- **T3 (Durability)**: if `flush(Commit)` succeeded, recovery replays that transaction and all earlier ones.
- **T4 (Idempotence)**: replaying the journal any number of times produces byte-identical home metadata.
- **T5 (Data ordering)**: dirty data blocks are durable before the commit barrier; newly exposed blocks are fully written or zero-filled, so no stale bytes from another object appear in a committed file.
- **T6 (Journal reuse safety)**: the log is only reused after the checkpoint and both-slot JSB reset are durable.

## 6. Explicitly out of guarantee

- Torn in-place writes to **already committed data blocks**: data blocks have
  no checksum; content may be old, new, or a torn mix. The crash oracle allows
  differences only for data blocks written by an in-flight transaction that did
  not reach the expected committed snapshot.
- Formatting itself is assumed atomic; crashing during `mkfs` is not modeled.
- A device that returns `Ok` from `flush` without making writes durable
  ("lying flush") violates the `BlockDevice` contract and is outside the model.
