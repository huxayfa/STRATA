# STRATA — Mount, Validation, and Recovery

## 1. Mount (`Fs::open`, `src/fs.rs`)

```text
                      ┌────────────────────────────────┐
                      │ read primary superblock (0)    │
                      └───────────────┬────────────────┘
                                      │ invalid?
                    ┌─────────────────┴───────────────────┐
                    ▼ yes                                 ▼ no
      ┌────────────────────────────────┐       ┌────────────────────────┐
      │ replay enabled AND backup SB   │       │ validate layout        │
      │ valid? use backup as read-only │       └───────────┬────────────┘
      │ hint to scan journal & replay  │                   ▼
      │ (may restore block 0); else    │       ┌────────────────────────┐
      │ return original primary error │       │ read both JSB slots    │
      └────────────────┬───────────────┘       │ choose conservative    │
                       └──────────────┬────────┴───────────┬────────────┘
                                      ▼                    ▼
                            ┌────────────────────────────────┐
                            │ scan_log from log_start        │
                            │ validate seq, CRCs, LBA range  │
                            │ stop at first invalid/incomplete│
                            └───────────────┬────────────────┘
                                            ▼
                            ┌────────────────────────────────┐
                            │ replay complete valid txns     │
                            │ to home + flush(Checkpoint)    │
                            └───────────────┬────────────────┘
                                            ▼
                            ┌────────────────────────────────┐
                            │ write both clean JSB slots     │
                            │ + flush(JournalReset)          │
                            └───────────────┬────────────────┘
                                            ▼
                            ┌────────────────────────────────┐
                            │ create BlockCache; validate    │
                            │ root inode 1 is a directory    │
                            └────────────────────────────────┘
```

The backup superblock is never promoted over a valid primary, and if the
primary is invalid with no journal replay available to restore it, mount fails
with the original `Error::InvalidSuperblock`. Read-only commands (`inspect`,
`check`, `cat`, `ls`, `stat`, `df`) open the image with a read-only
`FileDevice`: a clean image mounts normally, while an image needing journal
replay fails with an I/O error and instructs the user to run `strata recover`.

## 2. Journal scan (`journal::scan_log`)

Starting at `jsb.log_start` with `expected_seq = jsb.seq_start`:

1. The first log block must have `DESC_MAGIC` and decode as a valid descriptor:
   version 1, flags only `LAST`, zero reserved bytes/entry flags,
   `entry_count ≤ 507`, trailing padding zero, valid CRC32C.
2. `count` data blocks follow; `txn_crc` is updated over each descriptor and
   data block in log order.
3. The next block must be a valid commit block with matching `seq`,
   `entry_count == sum(descriptor counts)`, and matching `txn_crc`.
4. Home LBAs in descriptors must be `< total_blocks` and unique within the
   transaction.
5. Advance `pos` by `descriptor_count + entry_count + 1` and
   `expected_seq += 1`, continuing until end of log or a validation failure.

Failures map to `ScanStop::Incomplete` (invalid descriptor/commit with no prior
valid transactions in this scan), `ScanStop::Invalid` (invalid record after at
least one valid transaction), or `ScanStop::Empty`/`EndOfLog`. Only transactions
in `scan.txns` are replayed; the tail is discarded.

## 3. Replay and repair of the journal

`journal::recover` copies each replayed transaction's blocks to their home
LBAs in log order, then `flush(Checkpoint)`. It then writes both clean JSB
slots and `flush(JournalReset)`. Replay is idempotent; running recovery twice
yields the same image and the second run reports `clean = true` with no
replayed transactions.

A corrupt journal superblock (both slots invalid) is a hard `Error::JournalCorrupt`;
STRATA refuses to guess `log_start` or `seq_start`. Recoverable interrupted
journal tails are reported by `fsck` as `Warning` (`J_INVALID_TAIL`) or `Info`
(`J_PENDING`), never as corruption.

## 4. Consistency checker (`fsck`, `src/fsck.rs`)

`fsck` is **read-only**, uses raw `BlockDevice::read_block` (no cache, no
replay), and returns `FsckReport` with `Severity::{Info, Warning, Error}`
findings and stable codes. `ok()` means zero `Error` findings; `is_pristine()`
means zero findings of any severity. It does **not** repair anything.

Checks performed:

- Superblock magic/version/CRC/geometry and byte-identical backup (`SB_*`).
- Both JSB slots, journal scan, pending committed transactions and incomplete
  tails (`J_*`). One torn or disagreeing slot is a `Warning` (`J_SB_SLOT`);
  both invalid is an `Error` (`J_SB_INVALID`).
- Block/inode bitmap reserved bits, padding bits, allocation and leaks
  (`B_*`, `I1_DUPLICATE_OWNER`, `I2_*`, `I9_*`).
- Inode decode/CRC, type, link count, size and block-count limits (`I3_*`, `I5_*`).
- Pointer ranges, indirect block contents, EOF-zero pointers (`I4_*`).
- Directory parsing, `.`/`..`, duplicates, target types (`I6_*`).
- Link counts and parent pointers (`I7_*`).
- Reachability BFS from root inode 1 (`I8_*`).

`strata inspect` provides a read-only layout/journal/bitmap/inode summary and
reports backup/journal problems without failing; `strata check --json` emits
machine-readable findings for scripts.

## 5. Recovery verification

`strata-crash` drives the full matrix from `src/crash.rs` (1,102–4,632 cases
per workload; see [`../experiments/results/`](../experiments/results/)) and
`strata-crash double-crash` exercises crash → recover → continue → crash →
recover. `strata-bench recovery` times mount recovery for a controlled number
of pending journal transactions.
