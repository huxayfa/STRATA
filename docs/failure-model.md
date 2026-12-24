# STRATA — Failure Model

## 1. Failure classes

| Class | Modeled? | Handling |
|-------|----------|----------|
| Crash before any write of a transaction | Yes (`ordered_prefix(cut=0)`, `torn(op=0, bytes=0)`) | Previous committed state intact. |
| Crash during dirty data writes (step 1) | Yes (all cuts, torn bytes) | New data unreferenced; committed file data may be old/new/torn; metadata unchanged. |
| Crash during journal descriptor/data writes (step 2) | Yes | Incomplete journal record fails CRC/sequence check; discarded. |
| Crash at/after commit barrier | Yes | Complete valid record replayed; torn commit CRC rejected. |
| Crash during checkpoint (step 3) | Yes | Replay overwrites home copies with identical journaled bytes (idempotent). |
| Torn journal superblock reset (step 4) | Yes | Two JSB slots; valid slot used, both slots repaired by recovery; conservative lower-sequence choice when both valid. |
| Torn primary superblock checkpoint write | Yes | Valid backup superblock used as a read-only layout hint to locate the journal and replay block 0; otherwise the original primary error is returned. |
| Unflushed write loss / reordering | Yes (`ordered_suffix_loss`, `reordered`) | Flush barriers bound what must persist; only unflushed writes may be lost/reordered. |
| Repeated crashes with intervening operations | Yes (`run_double_crash`) | Journal sequence continuity verified across recoveries. |
| Device I/O error during a call | Partially | Error returned; pre-commit aborts (overlay dropped), post-commit returns `CommittedNotCheckpointed` and recovery completes it. |
| Single-block tear (byte prefix) | Yes (`torn`) | Metadata protected by CRC; data not protected. |
| Non-prefix / multi-sector tear | Not modeled | Real devices may tear arbitrarily; CRC detects invalid metadata blocks, but recovery assumes valid commit record CRC means the whole record is intact. |
| Lying flush (returns `Ok` without durability) | Not modeled | Violates the `BlockDevice` contract; no software-only design can defend against it. |
| Bit rot / silent corruption of committed data | Not modeled | Data blocks are not checksummed; metadata corruption is detected by CRC/fsck, not repaired. |
| Failure during `mkfs` | Not modeled | Formatting is assumed atomic. |
| Host kernel/filesystem crash on `FileDevice` | Not directly modeled | `sync_data` is the only interface to host durability; host guarantees are outside STRATA. |

## 2. Explicit persistence assumptions

1. `write_block` may be buffered, reordered or lost until a `flush` barrier.
2. A `flush(tag)` returning `Ok` makes all prior writes durable in order.
3. A single 4096-byte write may be torn at an arbitrary byte boundary; the
   prefix is new bytes and the remainder is old bytes.
4. Flushes tagged `Data`, `Commit`, `Checkpoint`, `JournalReset`, `Sync`,
   `Unmount`, `Manual` all invoke the same underlying barrier; tags are
   diagnostic only.
5. No concurrent writers, no DMA, no partial-sector atomicity assumptions.

The crash harness implements these assumptions on `MemDevice` copies; it
never runs on real hardware. See
[`persistence-guarantees.md`](persistence-guarantees.md) for the oracle.

## 3. Detected vs. recoverable vs. outside guarantee

**Recoverable (tested):** incomplete journal tails, torn commit/descriptor
blocks, torn JSB slot, torn primary superblock during checkpoint, unflushed
write loss/reordering, repeated crashes.

**Detected (reported, not repaired):** corrupt primary/backup superblock with
no replayable journal, both JSB slots corrupt, corrupt inode/bitmap/directory
metadata, duplicate block ownership, leaks, broken links, unreachable inodes.

**Outside guarantee:** torn committed file data, silent data corruption,
lying flush, crash during formatting, deliberate image forgery, concurrent
access, kernel integration.

## 4. Residual risks

- With `data=ordered`, an in-place overwrite of a committed file's data block
  can be torn by a real device in a way the harness models but the filesystem
  cannot detect (no data checksum). Adding data checksums and verification on
  read is future work.
- A single metadata block whose bytes are forged with a recomputed CRC will
  pass codec validation; `fsck` structural checks (ownership, reachability,
  link counts) are the second line of defense, not cryptographic protection.
- A host `fsync` implementation with weaker durability than assumed will
  invalidate the `FileDevice` contract; `MemDevice` experiments isolate
  STRATA's own logic from this risk.
