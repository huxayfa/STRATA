# STRATA — Threat Model

## 1. Assumptions and trust boundary

STRATA is a userspace library and CLI operating on **disposable image files**.
It has no kernel privileges, no authentication, no encryption, and no access
control enforcement (`mode` is stored for display only). The image file is
treated as **untrusted input** to `Fs::open`, `fsck`, `inspect`, and all
parsers; a malicious or corrupted image must never cause a panic, undefined
behavior, unbounded allocation, or silent acceptance of invalid metadata.

Trusted:
- the Rust toolchain and standard library (build offline, zero runtime deps);
- the host process and its filesystem (for image file access);
- the `BlockDevice` flush contract (see [`failure-model.md`](failure-model.md)).

Untrusted:
- every byte read from an image file, including superblocks, bitmaps, inode
  slots, directory entries, journal records, indirect blocks and data;
- CLI arguments and environment variables (`STRATA_TRACE`);
- host files passed to `put`/`get` (size and content).

## 2. Checksums are integrity, not authenticity

CRC32C detects accidental corruption and torn writes in metadata structures.
It is **not** a cryptographic hash or MAC: anyone able to write the image can
recompute a valid CRC over forged metadata. STRATA makes no claim of protection
against a deliberate attacker who can modify the image. File data blocks have
**no checksum at all**.

## 3. Attack / fault surface and mitigations

| Surface | Risk | Mitigation in code |
|---------|------|--------------------|
| Malformed superblock | bogus geometry, overlapping regions, integer overflow | checked arithmetic, explicit region validation, version/feature/reserved/zero checks, CRC (`format.rs`) |
| Unknown format version | misinterpreted structures | `Error::UnsupportedVersion` (`format.rs`, `journal.rs`, `inode.rs`) |
| Bitmap length/overflow | out-of-bounds indexing, phantom allocations | bitmap reads bounded by `total_blocks`/`inode_count`; padding bits must be zero; bitmap size derived from geometry (`alloc.rs`, `fsck.rs`) |
| Inode fields | size > max, bogus `blocks`, bad type, bad nlink | CRC, reserved-zero checks, `MAX_FILE_SIZE`, `MAX_LOGICAL_BLOCKS`, pointer count accounting (`inode.rs`, `fsck.rs`) |
| Block pointers | out-of-range LBA, aliasing, cycles in indirect tree | every pointer checked `< total_blocks` and inside data range; indirect/double-indirect tree walked with depth bounds; duplicate ownership detected by `fsck` (`fsck.rs`) |
| Directory blocks | infinite loops, out-of-bounds record length, duplicate names | `rec_len >= 8`, multiple of 4, fits block; name length/padding validated; strict `.`/`..` and uniqueness checks (`dir.rs`, `fsck.rs`) |
| Journal records | forged commit, huge count, replay to arbitrary LBA | magic/version/flags/reserved zero, CRC per block, `txn_crc` over whole transaction, consecutive `seq`, `entry_count ≤ 507`, home LBA `< total_blocks`, unique home LBAs, bounded log capacity (`journal.rs`) |
| Journal superblock | unknown `log_start`, bad `journal_blocks` | dual slots, version/CRC/reserved checks, `log_start ≥ 2`, `seq_start == last_committed_seq + 1`, `journal_blocks == layout` (`journal.rs`) |
| Recovery loops | replay never terminates | linear scan bounded by `journal_blocks`, strictly increasing sequence, no retry loops (`journal.rs`) |
| Path/name input | traversal, overly long names, NUL | lexical path resolution, `validate_user_name` rejects `/`, NUL, `.`, `..`, empty and `> 255` bytes (`dir.rs`, `fs.rs`) |
| Resource exhaustion | huge `cache_blocks`, `total_blocks`, `iterations` | `NoSpace`/`NoInodes`/`JournalFull`/`OutOfRange`/`InvalidArgument`; formatter caps `total_blocks ≤ u32::MAX`; in-memory benchmark caps image size (CLI) |
| CLI image overwrite | accidental destruction of data | `format` requires `--force` for an existing path; all tools document disposable-image-only policy; no raw block devices are opened |
| Integer overflow | wraparound in byte/offset math | checked add/mul in layout, offset, transaction and pointer calculations; `#[forbid(unsafe_code)]` |

## 4. What the checker does and does not do

`fsck` classifies findings into `Error` (structural corruption, violates
I1–I9), `Warning` (recoverable interrupted journal tail) and `Info` (pending
committed transactions). It is read-only and never repairs. `inspect` is
read-only and reports backup/journal problems without failing. `Fs::open`
performs journal replay (a documented recovery action) but does **not**
silently repair inconsistent home metadata; structural corruption surfaces as
an `Error` from decode/codec checks.

## 5. Reporting

See [`../SECURITY.md`](../SECURITY.md) for the vulnerability reporting process.
