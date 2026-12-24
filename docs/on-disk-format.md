# STRATA — On-Disk Format (v1)

All offsets are byte offsets from the start of a 4096-byte block. All multi-byte
integers are **little-endian**. The image is exactly `total_blocks * 4096` bytes;
`total_blocks` is in `[256, u32::MAX]`. Block numbers stored on disk are `u32`;
the code uses `u64` in memory and range-checks before narrowing.

Every metadata structure carries a **CRC32C** (Castagnoli, polynomial
`0x82F63B78`, reflected, initial value `0xFFFFFFFF`, final XOR `0xFFFFFFFF`)
computed over the encoded block up to the structure's CRC field, excluding the
CRC field itself. Directory blocks are the one exception: they have **no**
block-level checksum; their structure and padding are validated strictly by
`fsck` and the directory parser.

**A checksum is an integrity field, not authentication.** Anyone who can modify
the image can recompute the CRC. See [`threat-model.md`](threat-model.md).

## 1. Region layout

```text
block 0                       primary superblock
block 1                       reserved (must be all zero)
block_bitmap_start ..         block allocation bitmap (ceil(total_blocks/32768) blocks)
inode_bitmap_start ..         inode allocation bitmap (ceil(inode_count/32768) blocks)
inode_table_start ..          inode table (16 inodes x 256 bytes per block)
journal_start ..              journal region:
  journal_start + 0             journal superblock slot A
  journal_start + 1             journal superblock slot B
  journal_start + 2 .. + N-1    log records
data_start .. total_blocks-2  allocatable data range (file data, directory blocks, indirect blocks)
block total_blocks-1          backup superblock (byte-identical mirror of block 0)
```

Derived geometry (`src/format.rs::plan_superblock`, `Superblock::validate`):

| Region | Rule |
|--------|------|
| `block_bitmap_start` | `2` |
| `block_bitmap_blocks` | `ceil(total_blocks / 32768)` (32768 bits/block) |
| `inode_bitmap_start` | `block_bitmap_start + block_bitmap_blocks` |
| `inode_bitmap_blocks` | `ceil(inode_count / 32768)` |
| `inode_table_start` | `inode_bitmap_start + inode_bitmap_blocks` |
| `inode_table_blocks` | `ceil(inode_count / 16)` |
| `journal_start` | `inode_table_start + inode_table_blocks` |
| `journal_blocks` | user-supplied or default heuristic (≥ 12) |
| `data_start` | `journal_start + journal_blocks` |
| `data_end` | `total_blocks - 1` (exclusive); backup SB is not allocatable |
| `backup_sb` | `total_blocks - 1` |

Validation rejects overlapping or out-of-range regions, insufficient data
blocks, `block_size != 4096`, `inode_size != 256`, unknown version, nonzero
feature flags, nonzero reserved bytes, and any CRC mismatch.

## 2. Superblock (block 0 and `total_blocks - 1`)

| Offset | Size | Field | Notes |
|-------:|-----:|-------|-------|
| 0 | 8 | magic | `"STRATA01"` |
| 8 | 4 | version | `1` |
| 12 | 4 | block_size | `4096` |
| 16 | 8 | total_blocks | `[256, 4294967295]` |
| 24 | 8 | created_secs | Unix seconds at format |
| 32 | 16 | uuid | raw 16 bytes |
| 48 | 32 | label | bytes, zero-padded; must contain no NUL |
| 80 | 8 | journal_start | absolute block |
| 88 | 8 | journal_blocks | count ≥ 12 |
| 96 | 8 | inode_size | `256` |
| 104 | 8 | inode_table_start | absolute block |
| 112 | 8 | inode_table_blocks | count |
| 120 | 8 | inode_count | multiple of 16, `≥ 16` |
| 128 | 8 | block_bitmap_start | absolute block |
| 136 | 8 | block_bitmap_blocks | count |
| 144 | 8 | inode_bitmap_start | absolute block |
| 152 | 8 | inode_bitmap_blocks | count |
| 160 | 8 | data_start | absolute block |
| 168 | 8 | root_ino | `1` |
| 176 | 8 | feature_flags | `0` in v1; unknown bits rejected |
| 184 | 8 | next_generation | next inode generation; only post-format mutation |
| 192 | 3900 | reserved | must be zero |
| 4092 | 4 | crc32c | over bytes `0..4092` |

Both superblock copies are kept byte-identical during normal operation:
`next_generation` is incremented in the transaction overlay and the same
encoded block is written to block 0 and to `backup_sb` in that transaction.

## 3. Allocation bitmaps

Bitmaps are packed LSB-first: bit `b` of byte `b / 8` is `(byte >> (b % 8)) & 1`.
Bits beyond `total_blocks` (block bitmap) or `inode_count` (inode bitmap) in the
final block are padding and must be zero.

- **Block bitmap**: bit `lba` is 1 iff that block is allocated, for all
  `lba in [0, total_blocks)`. This includes the primary/backup superblocks,
  reserved block 1, all metadata regions, and all in-use data-range blocks.
  There are **no free counters** on disk; free space is computed by counting
  zero bits in `[data_start, data_end)`.
- **Inode bitmap**: bit `ino` is 1 iff inode `ino` is in use. Inode `0` is
  reserved and its bit must be 0. Inode `1` is the root directory.

## 4. Inode table and inode (256 bytes)

Inode `ino >= 1` lives at `inode_table_start + (ino - 1) / 16`, slot
`(ino - 1) % 16`, at offset `slot * 256`. An all-zero slot is free.

| Offset | Size | Field | Notes |
|-------:|-----:|-------|-------|
| 0 | 4 | magic | `0x53545241` (`"STRA"` little-endian) |
| 4 | 2 | type | `1` = regular file, `2` = directory |
| 6 | 2 | mode | permission bits (stored/displayed, not enforced in v1) |
| 8 | 4 | nlink | hard-link count (`≥ 1` when in use) |
| 12 | 4 | reserved | must be zero |
| 16 | 8 | generation | allocated from superblock `next_generation` |
| 24 | 8 | size | logical file size; `≤ 4,299,210,752` |
| 32 | 8 | blocks | count of allocated data + indirect blocks referenced |
| 40 | 8 | atime | Unix seconds |
| 48 | 8 | mtime | Unix seconds |
| 56 | 8 | ctime | Unix seconds |
| 64 | 48 | direct[12] | 12 `u32` block pointers |
| 112 | 4 | indirect | `u32` pointer to a single-indirect block |
| 116 | 4 | double | `u32` pointer to a double-indirect block |
| 120 | 132 | reserved | must be zero |
| 252 | 4 | crc32c | over bytes `0..252` |

A zero pointer means a hole; reads return zeros. Logical block `b` maps to:
`b < 12` → `direct[b]`; `12 <= b < 1036` → `indirect[b - 12]`;
`1036 <= b < 1,049,612` → `double[(b - 1036) / 1024][(b - 1036) % 1024]`.
Indirect blocks are 4096 bytes of `u32` pointers (1024 entries), not
checksummed individually (they are always referenced by a checksummed inode).
Maximum file size = `(12 + 1024 + 1024²) * 4096 = 4,299,210,752` bytes.

## 5. Directory blocks

A directory's data blocks form a linear sequence of variable-length records
that must exactly cover each 4096-byte block. There is no block checksum;
the parser enforces the structural invariants below.

| Offset | Size | Field | Notes |
|-------:|-----:|-------|-------|
| 0 | 4 | inode | target inode (`0` = free record) |
| 4 | 2 | rec_len | total record length, multiple of 4, `≥ 8` |
| 6 | 1 | name_len | `1..=255` for live entries |
| 7 | 1 | ftype | `1` = file, `2` = directory; `0` for free |
| 8 | name_len | name | no `/` or NUL; `"."` and `".."` only as special entries |
| 8+name_len | pad | zero padding | must be zero up to `rec_len` |

Every directory has exactly one `"."` pointing to itself and one `".."`
pointing to its parent (root's `".."` points to itself). Names are unique
within a directory. Free records may be reused; directory blocks are never
compacted in v1, so lookup is O(entries) and deletion does not reclaim the
directory block.

## 6. Journal region

### 6.1 Journal superblock (two slots)

Slots A and B are at `journal_start + 0` and `journal_start + 1`. Both are
written identically on format, journal reset and recovery.

| Offset | Size | Field | Notes |
|-------:|-----:|-------|-------|
| 0 | 8 | magic | `"STRATAJ1"` |
| 8 | 4 | version | `1` |
| 12 | 4 | block_size | `4096` |
| 16 | 8 | journal_blocks | must equal layout `journal_blocks` |
| 24 | 8 | log_start | relative start of log, `2 ≤ log_start < journal_blocks` |
| 32 | 8 | seq_start | expected sequence of first log transaction |
| 40 | 8 | last_committed_seq | highest checkpointed sequence |
| 48 | 4044 | reserved | must be zero |
| 4092 | 4 | crc32c | over bytes `0..4092` |

Slot selection: if both decode and validate, choose the slot with the lower
`last_committed_seq`; if only one is valid, use it; if neither is valid,
`Error::JournalCorrupt`.

### 6.2 Descriptor block (`"STRATAD1"`)

| Offset | Size | Field | Notes |
|-------:|-----:|-------|-------|
| 0 | 8 | magic | `"STRATAD1"` |
| 8 | 4 | version | `1` |
| 12 | 4 | flags | bit 0 = `LAST` descriptor of this transaction |
| 16 | 8 | seq | transaction sequence number |
| 24 | 4 | entry_count | number of entries in this descriptor (`≤ 507`) |
| 28 | 4 | reserved | zero |
| 32 | 8 × entry_count | entries | `u32` home LBA, `u32` flags (must be zero) |
| … | … | padding | zero up to 4092 |
| 4092 | 4 | crc32c | over bytes `0..4092` |

### 6.3 Journaled metadata block

Immediately follows its descriptor. Full 4096-byte copy of the home block's
new contents (no extra header/trailer). Home LBAs must be `< total_blocks` and
unique within a transaction.

### 6.4 Commit block (`"STRATAC1"`)

| Offset | Size | Field | Notes |
|-------:|-----:|-------|-------|
| 0 | 8 | magic | `"STRATAC1"` |
| 8 | 4 | version | `1` |
| 12 | 4 | entry_count | total metadata blocks in this transaction |
| 16 | 8 | seq | transaction sequence number |
| 24 | 4 | txn_crc | CRC32C over every descriptor and data block in log order |
| 28 | 4 | reserved | zero |
| 32 | 4060 | reserved | zero |
| 4092 | 4 | crc32c | over bytes `0..4092` |

A transaction with `n` metadata blocks occupies `ceil(n/507) + n + 1` log
blocks (at least one descriptor even for `n = 0`). The journal log capacity is
`journal_blocks - 2`.

## 7. Formatting and versioning

`strata format` / `mkfs` writes the primary and backup superblocks, both JSB
slots, the zeroed bitmaps with fixed metadata marked allocated, a zeroed inode
table containing the root directory inode, and the root directory block
(`"."` and `".."` both pointing to inode 1) at `data_start`. Formatting itself
is **not crash-atomic** and is not part of the crash-injection guarantee.

Version 1 has `feature_flags = 0`. An incompatible layout change must bump
`FORMAT_VERSION` and `JOURNAL_VERSION`; unknown versions are rejected with
`Error::UnsupportedVersion`.
