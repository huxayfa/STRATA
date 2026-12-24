//! Physical redo journal: record codecs, log scanning and recovery.
//!
//! # On-disk layout of the journal region
//!
//! ```text
//! journal_start + 0                      journal superblock (JSB), slot A
//! journal_start + 1                      journal superblock (JSB), slot B
//! journal_start + log_start .. + N - 1   log records:
//!     descriptor block(s), data block(s), commit block
//! ```
//!
//! Two identical journal-superblock slots are kept so that a torn write of
//! one slot (for example while resetting the journal after a checkpoint) still
//! leaves a valid slot. Readers pick the valid slot with the lower
//! `last_committed_seq` (the conservative choice: replaying an
//! already-checkpointed transaction is idempotent, while skipping one is not).
//! A reset writes both slots before its flush; a corrupt journal superblock
//! means *both* slots are invalid, which is a hard mount error.
//!
//! A transaction with `n` metadata blocks is stored as `ceil(n/507)`
//! descriptor blocks, each immediately followed by the `n` data blocks it
//! describes, followed by one commit block. Descriptors other than the last
//! one carry `flags = 0`; the last carries `flags = LAST`. Every descriptor
//! and the commit block carry the transaction sequence number, and the commit
//! block carries a CRC32C (`txn_crc`) over every descriptor and data block of
//! the transaction in log order.
//!
//! # Recovery rules
//!
//! * At least one journal-superblock slot must decode and validate; if both
//!   fail, recovery returns [`Error::JournalCorrupt`] and the filesystem
//!   refuses to mount.
//! * Scanning starts at `log_start` expecting sequence number `seq_start`.
//! * Only transactions with matching sequence, valid descriptor and commit
//!   headers, a matching `entry_count`, a matching `txn_crc`, and in-range home
//!   LBAs are replayed. Replay is a plain copy of journaled bytes to home
//!   locations followed by a flush, then a journal reset and another flush.
//! * The scan stops at the first record that does not validate. An incomplete
//!   transaction at the head of the log was never committed and is discarded.
//! * Replay is idempotent: it writes the same bytes to the same locations.

use crate::codec::{get_u32, get_u64, is_zero_range, put_u32, put_u64};
use crate::device::{Block, BlockDevice, FlushTag, BLOCK_SIZE};
use crate::error::{Error, Result};
use crate::format::Layout;

/// Journal superblock magic.
pub const JOURNAL_MAGIC: [u8; 8] = *b"STRATAJ1";
/// Descriptor record magic.
pub const DESC_MAGIC: [u8; 8] = *b"STRATAD1";
/// Commit record magic.
pub const COMMIT_MAGIC: [u8; 8] = *b"STRATAC1";
/// Journal format version.
pub const JOURNAL_VERSION: u32 = 1;
/// Descriptor flag: last descriptor of the transaction.
pub const DESC_FLAG_LAST: u32 = 1;
const DESC_HEADER_LEN: usize = 32;
const OFF_CRC: usize = 4092;
/// Maximum number of block entries in one descriptor block.
pub const MAX_DESC_ENTRIES: usize = (OFF_CRC - DESC_HEADER_LEN) / 8;
/// Number of journal-superblock slots at the start of the journal region.
pub const JSB_SLOTS: u64 = 2;
/// Relative block index of the first log record after a reset.
pub const LOG_START_DEFAULT: u64 = 2;

// ---------------------------------------------------------------------------
// Journal superblock
// ---------------------------------------------------------------------------

/// Decoded journal superblock (journal block 0).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JournalSuperblock {
    pub version: u32,
    pub journal_blocks: u64,
    /// Relative block index of the first log record (1..journal_blocks).
    pub log_start: u64,
    /// Sequence number expected for the first transaction at `log_start`.
    pub seq_start: u64,
    /// Highest sequence number known to have been checkpointed.
    pub last_committed_seq: u64,
}

impl JournalSuperblock {
    /// Clean initial state: log starts at block 1, next transaction is seq 1.
    pub fn initial(journal_blocks: u64) -> Self {
        Self {
            version: JOURNAL_VERSION,
            journal_blocks,
            log_start: LOG_START_DEFAULT,
            seq_start: 1,
            last_committed_seq: 0,
        }
    }

    /// Clean state after committing transactions through `last_seq`.
    pub fn clean_after(journal_blocks: u64, last_seq: u64) -> Self {
        Self {
            version: JOURNAL_VERSION,
            journal_blocks,
            log_start: LOG_START_DEFAULT,
            seq_start: last_seq.saturating_add(1),
            last_committed_seq: last_seq,
        }
    }

    pub fn encode(&self) -> Block {
        let mut buf = [0u8; BLOCK_SIZE];
        buf[0..8].copy_from_slice(&JOURNAL_MAGIC);
        put_u32(&mut buf, 8, self.version);
        put_u32(&mut buf, 12, BLOCK_SIZE as u32);
        put_u64(&mut buf, 16, self.journal_blocks);
        put_u64(&mut buf, 24, self.log_start);
        put_u64(&mut buf, 32, self.seq_start);
        put_u64(&mut buf, 40, self.last_committed_seq);
        let crc = crate::crc32c::crc32c(&buf[..OFF_CRC]);
        put_u32(&mut buf, OFF_CRC, crc);
        buf
    }

    pub fn decode(buf: &[u8]) -> Result<Self> {
        if buf.len() != BLOCK_SIZE || buf[0..8] != JOURNAL_MAGIC {
            return Err(Error::JournalCorrupt("bad journal superblock magic".into()));
        }
        let version = get_u32(buf, 8).ok_or_else(|| Error::JournalCorrupt("truncated".into()))?;
        if version != JOURNAL_VERSION {
            return Err(Error::UnsupportedVersion(version));
        }
        let stored =
            get_u32(buf, OFF_CRC).ok_or_else(|| Error::JournalCorrupt("truncated".into()))?;
        let actual = crate::crc32c::crc32c(&buf[..OFF_CRC]);
        if stored != actual {
            return Err(Error::JournalCorrupt(format!(
                "journal superblock checksum mismatch (stored {stored:#010x}, computed {actual:#010x})"
            )));
        }
        if get_u32(buf, 12) != Some(BLOCK_SIZE as u32) {
            return Err(Error::JournalCorrupt(
                "unsupported journal block size".into(),
            ));
        }
        let g =
            |off: usize| get_u64(buf, off).ok_or_else(|| Error::JournalCorrupt("truncated".into()));
        let journal_blocks = g(16)?;
        let log_start = g(24)?;
        let seq_start = g(32)?;
        let last_committed_seq = g(40)?;
        if !is_zero_range(buf, 48, OFF_CRC) {
            return Err(Error::JournalCorrupt(
                "reserved journal superblock bytes not zero".into(),
            ));
        }
        let jsb = Self {
            version,
            journal_blocks,
            log_start,
            seq_start,
            last_committed_seq,
        };
        jsb.validate(journal_blocks.max(1))?;
        Ok(jsb)
    }

    /// Validate consistency with the layout's journal size.
    pub fn validate(&self, journal_blocks: u64) -> Result<()> {
        if self.version != JOURNAL_VERSION {
            return Err(Error::UnsupportedVersion(self.version));
        }
        if self.journal_blocks != journal_blocks {
            return Err(Error::JournalCorrupt(format!(
                "journal superblock says {} blocks, layout has {journal_blocks}",
                self.journal_blocks
            )));
        }
        if self.journal_blocks < 8 {
            return Err(Error::JournalCorrupt("journal region too small".into()));
        }
        if self.log_start < LOG_START_DEFAULT || self.log_start >= self.journal_blocks {
            return Err(Error::JournalCorrupt(format!(
                "log_start {} out of range",
                self.log_start
            )));
        }
        if self.seq_start == 0 {
            return Err(Error::JournalCorrupt("seq_start 0 is invalid".into()));
        }
        if self.seq_start != self.last_committed_seq.saturating_add(1)
            || self.last_committed_seq == u64::MAX
        {
            return Err(Error::JournalCorrupt(
                "seq_start does not follow last_committed_seq".into(),
            ));
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Descriptor records
// ---------------------------------------------------------------------------

/// A decoded descriptor record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Descriptor {
    pub seq: u64,
    pub last: bool,
    /// Home LBAs of the data blocks that follow this descriptor, in order.
    pub entries: Vec<u32>,
}

impl Descriptor {
    pub fn encode(&self) -> Result<Block> {
        if self.entries.len() > MAX_DESC_ENTRIES {
            return Err(Error::JournalFull {
                needed: self.entries.len(),
                capacity: MAX_DESC_ENTRIES,
            });
        }
        let mut buf = [0u8; BLOCK_SIZE];
        buf[0..8].copy_from_slice(&DESC_MAGIC);
        put_u32(&mut buf, 8, JOURNAL_VERSION);
        put_u32(&mut buf, 12, if self.last { DESC_FLAG_LAST } else { 0 });
        put_u64(&mut buf, 16, self.seq);
        put_u32(&mut buf, 24, self.entries.len() as u32);
        put_u32(&mut buf, 28, 0);
        for (i, lba) in self.entries.iter().enumerate() {
            put_u32(&mut buf, DESC_HEADER_LEN + i * 8, *lba);
            put_u32(&mut buf, DESC_HEADER_LEN + i * 8 + 4, 0);
        }
        let crc = crate::crc32c::crc32c(&buf[..OFF_CRC]);
        put_u32(&mut buf, OFF_CRC, crc);
        Ok(buf)
    }

    pub fn decode(buf: &[u8]) -> Result<Self> {
        if buf.len() != BLOCK_SIZE || buf[0..8] != DESC_MAGIC {
            return Err(Error::Corrupt("bad descriptor magic".into()));
        }
        let version =
            get_u32(buf, 8).ok_or_else(|| Error::Corrupt("descriptor truncated".into()))?;
        if version != JOURNAL_VERSION {
            return Err(Error::UnsupportedVersion(version));
        }
        let stored =
            get_u32(buf, OFF_CRC).ok_or_else(|| Error::Corrupt("descriptor truncated".into()))?;
        if stored != crate::crc32c::crc32c(&buf[..OFF_CRC]) {
            return Err(Error::Corrupt("descriptor checksum mismatch".into()));
        }
        let flags =
            get_u32(buf, 12).ok_or_else(|| Error::Corrupt("descriptor truncated".into()))?;
        if flags & !DESC_FLAG_LAST != 0 {
            return Err(Error::Corrupt(format!(
                "unknown descriptor flags {flags:#x}"
            )));
        }
        if get_u32(buf, 28) != Some(0) {
            return Err(Error::Corrupt("descriptor reserved field not zero".into()));
        }
        let seq = get_u64(buf, 16).ok_or_else(|| Error::Corrupt("descriptor truncated".into()))?;
        let count =
            get_u32(buf, 24).ok_or_else(|| Error::Corrupt("descriptor truncated".into()))? as usize;
        if count > MAX_DESC_ENTRIES {
            return Err(Error::Corrupt(format!(
                "descriptor entry count {count} exceeds {MAX_DESC_ENTRIES}"
            )));
        }
        let mut entries = Vec::with_capacity(count);
        for i in 0..count {
            let off = DESC_HEADER_LEN + i * 8;
            let lba =
                get_u32(buf, off).ok_or_else(|| Error::Corrupt("descriptor truncated".into()))?;
            let eflags = get_u32(buf, off + 4)
                .ok_or_else(|| Error::Corrupt("descriptor truncated".into()))?;
            if eflags != 0 {
                return Err(Error::Corrupt("descriptor entry flags not zero".into()));
            }
            entries.push(lba);
        }
        let used_end = DESC_HEADER_LEN + count * 8;
        if !is_zero_range(buf, used_end, OFF_CRC) {
            return Err(Error::Corrupt(
                "descriptor has non-zero unused bytes".into(),
            ));
        }
        Ok(Self {
            seq,
            last: flags & DESC_FLAG_LAST != 0,
            entries,
        })
    }
}

// ---------------------------------------------------------------------------
// Commit records
// ---------------------------------------------------------------------------

/// A decoded commit record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Commit {
    pub seq: u64,
    pub entry_count: u32,
    /// CRC32C over every descriptor and data block of the transaction, in log order.
    pub txn_crc: u32,
}

impl Commit {
    pub fn encode(&self) -> Block {
        let mut buf = [0u8; BLOCK_SIZE];
        buf[0..8].copy_from_slice(&COMMIT_MAGIC);
        put_u32(&mut buf, 8, JOURNAL_VERSION);
        put_u32(&mut buf, 12, self.entry_count);
        put_u64(&mut buf, 16, self.seq);
        put_u32(&mut buf, 24, self.txn_crc);
        put_u32(&mut buf, 28, 0);
        let crc = crate::crc32c::crc32c(&buf[..OFF_CRC]);
        put_u32(&mut buf, OFF_CRC, crc);
        buf
    }

    pub fn decode(buf: &[u8]) -> Result<Self> {
        if buf.len() != BLOCK_SIZE || buf[0..8] != COMMIT_MAGIC {
            return Err(Error::Corrupt("bad commit magic".into()));
        }
        let version = get_u32(buf, 8).ok_or_else(|| Error::Corrupt("commit truncated".into()))?;
        if version != JOURNAL_VERSION {
            return Err(Error::UnsupportedVersion(version));
        }
        let stored =
            get_u32(buf, OFF_CRC).ok_or_else(|| Error::Corrupt("commit truncated".into()))?;
        if stored != crate::crc32c::crc32c(&buf[..OFF_CRC]) {
            return Err(Error::Corrupt("commit checksum mismatch".into()));
        }
        if get_u32(buf, 28) != Some(0) || !is_zero_range(buf, 32, OFF_CRC) {
            return Err(Error::Corrupt("commit reserved bytes not zero".into()));
        }
        Ok(Self {
            seq: get_u64(buf, 16).ok_or_else(|| Error::Corrupt("commit truncated".into()))?,
            entry_count: get_u32(buf, 12)
                .ok_or_else(|| Error::Corrupt("commit truncated".into()))?,
            txn_crc: get_u32(buf, 24).ok_or_else(|| Error::Corrupt("commit truncated".into()))?,
        })
    }
}

// ---------------------------------------------------------------------------
// Encoding transactions
// ---------------------------------------------------------------------------

/// Number of descriptor blocks for `n` entries (at least one descriptor is
/// always emitted, even for an empty transaction).
pub fn descriptor_count(n: usize) -> usize {
    if n == 0 {
        1
    } else {
        n.div_ceil(MAX_DESC_ENTRIES)
    }
}

/// Total log blocks (descriptors + data + one commit) needed for `n` entries.
pub fn log_blocks_needed(n: usize) -> usize {
    descriptor_count(n) + n + 1
}

/// Encode a transaction into its log blocks in order: for each descriptor,
/// the descriptor block followed by its data blocks, then the commit block.
///
/// `entries` must be sorted by ascending home LBA and contain no duplicates
/// (the transaction manager's overlay guarantees both).
pub fn encode_transaction(seq: u64, entries: &[(u32, &Block)]) -> Result<Vec<Block>> {
    let n = entries.len();
    let n_desc = descriptor_count(n);
    let mut out = Vec::with_capacity(n_desc + n + 1);
    let mut txn_crc = 0u32;
    let chunks: Vec<&[(u32, &Block)]> = if entries.is_empty() {
        vec![&[][..]]
    } else {
        entries.chunks(MAX_DESC_ENTRIES).collect()
    };
    for (i, chunk) in chunks.iter().enumerate() {
        let desc = Descriptor {
            seq,
            last: i + 1 == chunks.len(),
            entries: chunk.iter().map(|(lba, _)| *lba).collect(),
        };
        let desc_block = desc.encode()?;
        txn_crc = crate::crc32c::crc32c_update(txn_crc, &desc_block);
        out.push(desc_block);
        for (_, data) in chunk.iter() {
            txn_crc = crate::crc32c::crc32c_update(txn_crc, *data);
            out.push(**data);
        }
    }
    let commit = Commit {
        seq,
        entry_count: n as u32,
        txn_crc,
    };
    out.push(commit.encode());
    Ok(out)
}

// ---------------------------------------------------------------------------
// Scanning the log
// ---------------------------------------------------------------------------

/// A complete, CRC-valid transaction read back from the log.
#[derive(Clone, Debug)]
pub struct ReplayedTxn {
    pub seq: u64,
    /// Home LBA and content of each journaled metadata block, in log order.
    pub blocks: Vec<(u32, Box<Block>)>,
}

/// Why the log scan stopped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScanStop {
    /// The first record position holds nothing that looks like a record for
    /// `seq_start` (clean journal, or stale records from earlier transactions).
    Empty,
    /// Records for earlier transactions ended and the next block is not a
    /// continuation (clean end of log).
    EndOfLog,
    /// A transaction started but was not completed (torn or missing commit).
    /// It is not replayed.
    Incomplete(String),
    /// A record for the expected sequence number was structurally invalid.
    /// It is not replayed.
    Invalid(String),
}

impl ScanStop {
    /// True if the log ended in a state where nothing was committed and no
    /// transaction is pending replay.
    pub fn is_clean(&self) -> bool {
        matches!(self, ScanStop::Empty | ScanStop::EndOfLog)
    }

    pub fn describe(&self) -> String {
        match self {
            ScanStop::Empty => "no pending transactions".to_string(),
            ScanStop::EndOfLog => "end of valid log records".to_string(),
            ScanStop::Incomplete(r) => format!("interrupted transaction (discarded): {r}"),
            ScanStop::Invalid(r) => format!("invalid record (discarded): {r}"),
        }
    }
}

/// Result of scanning the journal log.
#[derive(Clone, Debug)]
pub struct JournalScan {
    /// Complete valid transactions in log order (never includes a torn one).
    pub txns: Vec<ReplayedTxn>,
    pub stop: ScanStop,
    /// Sequence number expected for the next transaction after the scan.
    pub next_seq: u64,
    /// Log blocks examined.
    pub blocks_scanned: u64,
}

fn read_rel<D: BlockDevice>(dev: &mut D, layout: &Layout, rel: u64) -> Result<Block> {
    let lba = layout
        .journal_start
        .checked_add(rel)
        .ok_or_else(|| Error::JournalCorrupt("journal LBA overflow".into()))?;
    let mut buf = [0u8; BLOCK_SIZE];
    dev.read_block(lba, &mut buf)?;
    Ok(buf)
}

/// Scan the log starting at `jsb.log_start` expecting `jsb.seq_start`.
///
/// The scan never panics on arbitrary block content and never writes. It
/// validates home LBA ranges and rejects duplicate home LBAs within a
/// transaction.
pub fn scan_log<D: BlockDevice>(
    dev: &mut D,
    layout: &Layout,
    jsb: &JournalSuperblock,
) -> Result<JournalScan> {
    jsb.validate(layout.journal_blocks)?;
    let mut txns: Vec<ReplayedTxn> = Vec::new();
    let mut pos = jsb.log_start;
    let mut expected_seq = jsb.seq_start;
    let mut blocks_scanned = 0u64;
    let stop;

    'outer: loop {
        if pos >= layout.journal_blocks {
            stop = if txns.is_empty() {
                ScanStop::Empty
            } else {
                ScanStop::EndOfLog
            };
            break;
        }
        let first_block = read_rel(dev, layout, pos)?;
        blocks_scanned += 1;
        if first_block[0..8] != DESC_MAGIC {
            // Nothing (or stale data) where the next descriptor should be.
            stop = if txns.is_empty() {
                ScanStop::Empty
            } else {
                ScanStop::EndOfLog
            };
            break;
        }
        let first_desc = match Descriptor::decode(&first_block) {
            Ok(d) => d,
            Err(e) => {
                stop = if txns.is_empty() {
                    ScanStop::Empty
                } else {
                    ScanStop::Incomplete(format!("descriptor at log block {pos} invalid: {e}"))
                };
                break;
            }
        };
        if first_desc.seq != expected_seq {
            // A valid descriptor from a different (older) sequence: stale tail.
            stop = if txns.is_empty() {
                ScanStop::Empty
            } else {
                ScanStop::EndOfLog
            };
            break;
        }

        // Walk descriptors and data blocks of this transaction.
        let mut txn_crc = 0u32;
        let mut blocks: Vec<(u32, Box<Block>)> = Vec::new();
        let mut desc_block = first_block;
        let mut desc = first_desc;
        let mut cur = pos;
        loop {
            txn_crc = crate::crc32c::crc32c_update(txn_crc, &desc_block);
            let count = desc.entries.len() as u64;
            if cur
                .checked_add(1)
                .and_then(|v| v.checked_add(count))
                .map_or(true, |end| end > layout.journal_blocks)
            {
                stop = ScanStop::Incomplete(format!(
                    "transaction seq {expected_seq} at log block {pos} runs past the end of the journal"
                ));
                break 'outer;
            }
            for (i, home_lba) in desc.entries.iter().enumerate() {
                let data = read_rel(dev, layout, cur + 1 + i as u64)?;
                blocks_scanned += 1;
                txn_crc = crate::crc32c::crc32c_update(txn_crc, &data);
                if u64::from(*home_lba) >= layout.total_blocks {
                    stop = ScanStop::Invalid(format!(
                        "transaction seq {expected_seq} references out-of-range home block {home_lba}"
                    ));
                    break 'outer;
                }
                blocks.push((*home_lba, Box::new(data)));
            }
            cur += 1 + count;
            if desc.last {
                break;
            }
            // Continuation descriptor expected at `cur` with the same sequence.
            if cur >= layout.journal_blocks {
                stop = ScanStop::Incomplete(format!(
                    "transaction seq {expected_seq} is missing its final descriptor"
                ));
                break 'outer;
            }
            let next_block = read_rel(dev, layout, cur)?;
            blocks_scanned += 1;
            match Descriptor::decode(&next_block) {
                Ok(d) if d.seq == expected_seq => {
                    desc_block = next_block;
                    desc = d;
                }
                Ok(_) => {
                    stop = ScanStop::Incomplete(format!(
                        "transaction seq {expected_seq} has a continuation descriptor with wrong sequence"
                    ));
                    break 'outer;
                }
                Err(e) => {
                    stop = ScanStop::Incomplete(format!(
                        "transaction seq {expected_seq} continuation descriptor at log block {cur} invalid: {e}"
                    ));
                    break 'outer;
                }
            }
        }

        // Commit block must follow the final descriptor's data blocks.
        if cur >= layout.journal_blocks {
            stop = ScanStop::Incomplete(format!(
                "transaction seq {expected_seq} is missing its commit record (log full)"
            ));
            break;
        }
        let commit_block = read_rel(dev, layout, cur)?;
        blocks_scanned += 1;
        let commit = match Commit::decode(&commit_block) {
            Ok(c) => c,
            Err(e) => {
                stop = ScanStop::Incomplete(format!(
                    "transaction seq {expected_seq} commit record at log block {cur} invalid: {e}"
                ));
                break;
            }
        };
        if commit.seq != expected_seq {
            stop = ScanStop::Incomplete(format!(
                "commit record sequence {} does not match expected {expected_seq}",
                commit.seq
            ));
            break;
        }
        if commit.entry_count as usize != blocks.len() {
            stop = ScanStop::Incomplete(format!(
                "transaction seq {expected_seq}: commit says {} blocks, descriptors list {}",
                commit.entry_count,
                blocks.len()
            ));
            break;
        }
        if commit.txn_crc != txn_crc {
            stop = ScanStop::Incomplete(format!(
                "transaction seq {expected_seq}: transaction checksum mismatch (torn write)"
            ));
            break;
        }
        // Reject duplicate home blocks inside one transaction.
        let mut seen = std::collections::BTreeSet::new();
        if blocks.iter().any(|(lba, _)| !seen.insert(*lba)) {
            stop = ScanStop::Incomplete(format!(
                "transaction seq {expected_seq} lists the same home block more than once"
            ));
            break;
        }
        txns.push(ReplayedTxn {
            seq: expected_seq,
            blocks,
        });
        expected_seq += 1;
        pos = cur + 1;
        // Continue scanning for a following consecutive transaction.
    }

    Ok(JournalScan {
        txns,
        stop,
        next_seq: expected_seq,
        blocks_scanned,
    })
}

// ---------------------------------------------------------------------------
// Writing and recovery
// ---------------------------------------------------------------------------

/// Journal blocks available for log records (the two superblock slots are
/// excluded).
pub fn log_capacity(layout: &Layout) -> usize {
    (layout.journal_blocks - JSB_SLOTS) as usize
}

/// Write the log record of transaction `seq` starting at `jsb.log_start`.
/// Does not flush; the caller issues the commit flush.
///
/// Returns the number of log blocks written, or `Error::JournalFull` if the
/// record does not fit. Nothing is written when it does not fit.
pub fn write_transaction<D: BlockDevice>(
    dev: &mut D,
    layout: &Layout,
    jsb: &JournalSuperblock,
    seq: u64,
    entries: &[(u32, &Block)],
) -> Result<usize> {
    let needed = log_blocks_needed(entries.len());
    let avail_from_start = (layout.journal_blocks - jsb.log_start) as usize;
    if needed > avail_from_start {
        return Err(Error::JournalFull {
            needed,
            capacity: avail_from_start,
        });
    }
    let blocks = encode_transaction(seq, entries)?;
    debug_assert_eq!(blocks.len(), needed);
    for (i, blk) in blocks.iter().enumerate() {
        let lba = layout.journal_start + jsb.log_start + i as u64;
        dev.write_block(lba, blk)?;
    }
    Ok(needed)
}

fn read_jsb_slot<D: BlockDevice>(
    dev: &mut D,
    layout: &Layout,
    slot: u64,
) -> Result<JournalSuperblock> {
    let mut buf = [0u8; BLOCK_SIZE];
    dev.read_block(layout.journal_start + slot, &mut buf)?;
    let jsb = JournalSuperblock::decode(&buf)?;
    jsb.validate(layout.journal_blocks)?;
    Ok(jsb)
}

/// Read and validate the journal superblock.
///
/// Both slots are consulted. If only one is valid it is used; if both are
/// valid the one with the lower `last_committed_seq` is chosen (replaying a
/// completed transaction is idempotent; skipping a committed one is not).
/// Both invalid means [`Error::JournalCorrupt`].
pub fn read_journal_superblock<D: BlockDevice>(
    dev: &mut D,
    layout: &Layout,
) -> Result<JournalSuperblock> {
    let a = read_jsb_slot(dev, layout, 0);
    let b = read_jsb_slot(dev, layout, 1);
    match (a, b) {
        (Ok(a), Ok(b)) => {
            if b.last_committed_seq < a.last_committed_seq {
                Ok(b)
            } else {
                Ok(a)
            }
        }
        (Ok(a), Err(_)) => Ok(a),
        (Err(_), Ok(b)) => Ok(b),
        (Err(e), Err(_)) => Err(e),
    }
}

/// Write identical journal superblocks into both slots. Does not flush.
pub fn write_journal_superblock<D: BlockDevice>(
    dev: &mut D,
    layout: &Layout,
    jsb: &JournalSuperblock,
) -> Result<()> {
    jsb.validate(layout.journal_blocks)?;
    let block = jsb.encode();
    dev.write_block(layout.journal_start, &block)?;
    dev.write_block(layout.journal_start + 1, &block)?;
    Ok(())
}

/// Information about a recovery run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecoveryInfo {
    /// True if the journal had no pending committed transaction and nothing
    /// was written by recovery.
    pub clean: bool,
    /// Sequence numbers of replayed transactions, in order.
    pub replayed: Vec<u64>,
    /// Home blocks written during replay.
    pub home_writes: usize,
    /// How the log scan terminated.
    pub stop: ScanStop,
    /// Sequence number the journal now expects for the next transaction.
    pub next_seq: u64,
    /// Log blocks examined by the scan.
    pub blocks_scanned: u64,
    /// Journal superblock as left by recovery.
    pub journal: JournalSuperblock,
}

/// Replay committed transactions from the journal into their home locations
/// and leave the journal clean.
///
/// Steps: scan → validate everything → write home blocks → flush(Checkpoint)
/// → write journal superblock reset → flush(JournalReset). If nothing needs
/// replay and the superblock is already clean, nothing is written and
/// `RecoveryInfo::clean` is true. An interrupted (incomplete) transaction at
/// the head of the log is discarded without being replayed; the journal
/// superblock keeps `seq_start` so the next transaction overwrites it.
pub fn recover<D: BlockDevice>(dev: &mut D, layout: &Layout) -> Result<RecoveryInfo> {
    let jsb = read_journal_superblock(dev, layout)?;
    let scan = scan_log(dev, layout, &jsb)?;
    let has_pending_records = !scan.txns.is_empty();
    let mut home_writes = 0usize;
    if has_pending_records {
        // Validate is complete; now apply. Physical writes are idempotent.
        for txn in &scan.txns {
            for (lba, data) in &txn.blocks {
                dev.write_block(u64::from(*lba), data)?;
                home_writes += 1;
            }
        }
        dev.flush(FlushTag::Checkpoint)?;
    }
    let last_seq = scan
        .txns
        .last()
        .map(|t| t.seq)
        .unwrap_or(jsb.last_committed_seq);
    let next_seq = last_seq
        .checked_add(1)
        .ok_or_else(|| Error::JournalCorrupt("sequence overflow".into()))?;
    let new_jsb = JournalSuperblock::clean_after(layout.journal_blocks, last_seq);
    // Both slots must end up equal to the clean superblock; a single stale or
    // torn slot is enough to require the reset (the write is idempotent).
    let mut slots_clean = true;
    for slot in 0..JSB_SLOTS {
        let mut buf = [0u8; BLOCK_SIZE];
        dev.read_block(layout.journal_start + slot, &mut buf)?;
        if buf != new_jsb.encode() {
            slots_clean = false;
        }
    }
    let needs_reset = has_pending_records
        || !slots_clean
        || jsb.log_start != LOG_START_DEFAULT
        || jsb.seq_start != next_seq
        || jsb.last_committed_seq != last_seq;
    if needs_reset {
        write_journal_superblock(dev, layout, &new_jsb)?;
        dev.flush(FlushTag::JournalReset)?;
    }
    let clean = !needs_reset && scan.stop.is_clean() && scan.txns.is_empty();
    Ok(RecoveryInfo {
        clean,
        replayed: scan.txns.iter().map(|t| t.seq).collect(),
        home_writes,
        stop: scan.stop,
        next_seq: new_jsb.seq_start,
        blocks_scanned: scan.blocks_scanned,
        journal: new_jsb,
    })
}

/// Check that a journal superblock / log pair is clean without modifying the
/// device. Returns the scan result and the decoded journal superblock.
pub fn inspect_journal<D: BlockDevice>(
    dev: &mut D,
    layout: &Layout,
) -> Result<(JournalSuperblock, JournalScan)> {
    let jsb = read_journal_superblock(dev, layout)?;
    let scan = scan_log(dev, layout, &jsb)?;
    Ok((jsb, scan))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::MemDevice;
    use crate::format::{plan_superblock, FormatOptions};

    fn fixture() -> (Layout, MemDevice) {
        let sb = plan_superblock(&FormatOptions::new(4).unwrap()).unwrap();
        let layout = sb.validate(1024).unwrap();
        let dev = MemDevice::new(1024).unwrap();
        (layout, dev)
    }

    fn write_jsb(dev: &mut MemDevice, layout: &Layout, jsb: &JournalSuperblock) {
        write_journal_superblock(dev, layout, jsb).unwrap();
        dev.flush(FlushTag::Manual).unwrap();
    }

    fn blk(v: u8) -> Block {
        [v; BLOCK_SIZE]
    }

    #[test]
    fn journal_superblock_roundtrip_and_corruption() {
        let jsb = JournalSuperblock::initial(64);
        let enc = jsb.encode();
        assert_eq!(JournalSuperblock::decode(&enc).unwrap(), jsb);
        assert!(jsb.validate(64).is_ok());
        assert!(jsb.validate(65).is_err());

        for i in [0usize, 8, 16, 24, 32, 40, 100, 4092, 4095] {
            let mut b = enc;
            b[i] ^= 0x01;
            assert!(JournalSuperblock::decode(&b).is_err(), "flip at {i}");
        }
        // Structurally invalid fields with a recomputed CRC.
        let recrc = |b: &mut Block| {
            let c = crate::crc32c::crc32c(&b[..OFF_CRC]);
            put_u32(b, OFF_CRC, c);
        };
        let mut b = enc;
        put_u64(&mut b, 16, 32);
        recrc(&mut b);
        // Internally consistent (log_start 1 < 32), but inconsistent with the layout.
        let j = JournalSuperblock::decode(&b).unwrap();
        assert!(matches!(j.validate(64), Err(Error::JournalCorrupt(_))));
        let mut b = enc;
        put_u64(&mut b, 24, 0);
        recrc(&mut b);
        assert!(matches!(
            JournalSuperblock::decode(&b),
            Err(Error::JournalCorrupt(_))
        ));
        let mut b = enc;
        put_u64(&mut b, 24, 64);
        recrc(&mut b);
        assert!(JournalSuperblock::decode(&b).is_err());
        let mut b = enc;
        put_u64(&mut b, 32, 5);
        recrc(&mut b);
        assert!(JournalSuperblock::decode(&b).is_err());
        let mut b = enc;
        put_u32(&mut b, 8, 9);
        recrc(&mut b);
        assert_eq!(
            JournalSuperblock::decode(&b),
            Err(Error::UnsupportedVersion(9))
        );
    }

    #[test]
    fn descriptor_and_commit_codecs() {
        let entries: Vec<u32> = (0..MAX_DESC_ENTRIES as u32).map(|i| i * 3 + 7).collect();
        let d = Descriptor {
            seq: 42,
            last: true,
            entries: entries.clone(),
        };
        let enc = d.encode().unwrap();
        assert_eq!(Descriptor::decode(&enc).unwrap(), d);

        let too_many = Descriptor {
            seq: 1,
            last: false,
            entries: vec![0; MAX_DESC_ENTRIES + 1],
        };
        assert!(matches!(too_many.encode(), Err(Error::JournalFull { .. })));

        // Every byte flip must be rejected.
        for i in 0..BLOCK_SIZE {
            let mut b = enc;
            b[i] ^= 1;
            assert!(Descriptor::decode(&b).is_err(), "descriptor flip at {i}");
        }
        // Hostile fields with recomputed CRC.
        let recrc = |b: &mut Block| {
            let c = crate::crc32c::crc32c(&b[..OFF_CRC]);
            put_u32(b, OFF_CRC, c);
        };
        let mut b = enc;
        put_u32(&mut b, 12, 2);
        recrc(&mut b);
        assert!(Descriptor::decode(&b).is_err());
        let mut b = enc;
        put_u32(&mut b, 24, 9999);
        recrc(&mut b);
        assert!(Descriptor::decode(&b).is_err());
        let mut b = enc;
        put_u32(&mut b, 28, 1);
        recrc(&mut b);
        assert!(Descriptor::decode(&b).is_err());
        let mut b = enc;
        put_u32(&mut b, OFF_CRC - 4, 1);
        recrc(&mut b);
        assert!(Descriptor::decode(&b).is_err());
        let mut b = [0u8; BLOCK_SIZE];
        b[0..8].copy_from_slice(&DESC_MAGIC);
        assert!(Descriptor::decode(&b).is_err());

        let c = Commit {
            seq: 42,
            entry_count: 7,
            txn_crc: 0xDEAD_BEEF,
        };
        let cenc = c.encode();
        assert_eq!(Commit::decode(&cenc).unwrap(), c);
        for i in (0..BLOCK_SIZE).step_by(37) {
            let mut b = cenc;
            b[i] ^= 0x80;
            assert!(Commit::decode(&b).is_err(), "commit flip at {i}");
        }
        let mut b = cenc;
        put_u32(&mut b, 28, 1);
        recrc(&mut b);
        assert!(Commit::decode(&b).is_err());
    }

    #[test]
    fn encode_transaction_layout_for_small_and_multi_descriptor() {
        let a = blk(1);
        let b = blk(2);
        let entries = [(10u32, &a), (20u32, &b)];
        let blocks = encode_transaction(5, &entries).unwrap();
        assert_eq!(blocks.len(), 4); // desc + 2 data + commit
        let d = Descriptor::decode(&blocks[0]).unwrap();
        assert_eq!(
            d,
            Descriptor {
                seq: 5,
                last: true,
                entries: vec![10, 20]
            }
        );
        assert_eq!(blocks[1], a);
        assert_eq!(blocks[2], b);
        let c = Commit::decode(&blocks[3]).unwrap();
        assert_eq!(c.seq, 5);
        assert_eq!(c.entry_count, 2);
        let mut expect = crate::crc32c::crc32c(&blocks[0]);
        expect = crate::crc32c::crc32c_update(expect, &blocks[1]);
        expect = crate::crc32c::crc32c_update(expect, &blocks[2]);
        assert_eq!(c.txn_crc, expect);

        // > MAX_DESC_ENTRIES entries produce two descriptors.
        let data: Vec<Block> = (0..MAX_DESC_ENTRIES + 3).map(|_| blk(9)).collect();
        let entries: Vec<(u32, &Block)> = data
            .iter()
            .enumerate()
            .map(|(i, d)| (i as u32, d))
            .collect();
        let blocks = encode_transaction(6, &entries).unwrap();
        assert_eq!(blocks.len(), 2 + MAX_DESC_ENTRIES + 3 + 1);
        let d1 = Descriptor::decode(&blocks[0]).unwrap();
        assert!(!d1.last);
        assert_eq!(d1.entries.len(), MAX_DESC_ENTRIES);
        let d2 = Descriptor::decode(&blocks[1 + MAX_DESC_ENTRIES]).unwrap();
        assert!(d2.last);
        assert_eq!(d2.entries.len(), 3);
        assert_eq!(log_blocks_needed(0), 2);
        assert_eq!(log_blocks_needed(MAX_DESC_ENTRIES), MAX_DESC_ENTRIES + 2);
    }

    #[test]
    fn write_scan_replay_and_idempotence() {
        let (layout, mut dev) = fixture();
        let jsb = JournalSuperblock::initial(layout.journal_blocks);
        write_jsb(&mut dev, &layout, &jsb);
        // Clean journal: scan finds nothing, recovery writes nothing.
        let scan = scan_log(&mut dev, &layout, &jsb).unwrap();
        assert!(scan.txns.is_empty());
        assert_eq!(scan.stop, ScanStop::Empty);
        let info = recover(&mut dev, &layout).unwrap();
        assert!(info.clean);
        assert!(info.replayed.is_empty());
        assert_eq!(dev.counters().writes, 2); // only the two JSB slots written by the test

        // Write one transaction with two metadata blocks.
        let a = blk(0xA1);
        let b = blk(0xB2);
        let entries = [(100u32, &a), (200u32, &b)];
        let written = write_transaction(&mut dev, &layout, &jsb, 1, &entries).unwrap();
        assert_eq!(written, 4);
        dev.flush(FlushTag::Commit).unwrap();

        let scan = scan_log(&mut dev, &layout, &jsb).unwrap();
        assert_eq!(scan.txns.len(), 1);
        assert_eq!(scan.txns[0].seq, 1);
        assert_eq!(scan.txns[0].blocks.len(), 2);
        assert_eq!(scan.next_seq, 2);
        assert!(matches!(scan.stop, ScanStop::Empty | ScanStop::EndOfLog));

        // Recover replays the blocks to their home locations.
        let info = recover(&mut dev, &layout).unwrap();
        assert!(!info.clean);
        assert_eq!(info.replayed, vec![1]);
        assert_eq!(info.home_writes, 2);
        assert_eq!(info.next_seq, 2);
        assert_eq!(
            info.journal,
            JournalSuperblock::clean_after(layout.journal_blocks, 1)
        );
        let mut r = blk(0);
        dev.read_block(100, &mut r).unwrap();
        assert_eq!(r, a);
        dev.read_block(200, &mut r).unwrap();
        assert_eq!(r, b);

        // Second recovery is a no-op.
        let info2 = recover(&mut dev, &layout).unwrap();
        assert!(info2.clean);
        assert!(info2.replayed.is_empty());
        dev.read_block(100, &mut r).unwrap();
        assert_eq!(r, a);

        // Next transaction uses seq 2 and is not confused by stale records.
        let jsb2 = read_journal_superblock(&mut dev, &layout).unwrap();
        assert_eq!(jsb2.seq_start, 2);
        let c = blk(0xC3);
        write_transaction(&mut dev, &layout, &jsb2, 2, &[(300, &c)]).unwrap();
        dev.flush(FlushTag::Commit).unwrap();
        let info3 = recover(&mut dev, &layout).unwrap();
        assert_eq!(info3.replayed, vec![2]);
        dev.read_block(300, &mut r).unwrap();
        assert_eq!(r, c);
        // The old home block 100 was not re-touched by txn 2.
        dev.read_block(100, &mut r).unwrap();
        assert_eq!(r, a);
    }

    #[test]
    fn incomplete_transaction_is_never_replayed() {
        let (layout, mut dev) = fixture();
        let jsb = JournalSuperblock::initial(layout.journal_blocks);
        write_jsb(&mut dev, &layout, &jsb);
        let a = blk(0x11);
        let b = blk(0x22);
        let entries = [(120u32, &a), (121u32, &b)];
        let blocks = encode_transaction(1, &entries).unwrap();
        // Simulate a crash after writing only the first 3 of 4 log blocks
        // (descriptor, data, data) and no commit block.
        for (i, blk) in blocks[..3].iter().enumerate() {
            dev.write_block(layout.journal_start + jsb.log_start + i as u64, blk)
                .unwrap();
        }
        dev.flush(FlushTag::Commit).unwrap();
        let scan = scan_log(&mut dev, &layout, &jsb).unwrap();
        assert!(scan.txns.is_empty());
        assert!(
            matches!(scan.stop, ScanStop::Incomplete(_)),
            "stop was {:?}",
            scan.stop
        );
        let info = recover(&mut dev, &layout).unwrap();
        assert!(info.replayed.is_empty());
        let mut r = blk(0);
        dev.read_block(120, &mut r).unwrap();
        assert_eq!(r, blk(0)); // home untouched
        dev.read_block(121, &mut r).unwrap();
        assert_eq!(r, blk(0));

        // Overwriting the incomplete record with a fresh seq-1 transaction works.
        let jsb_now = read_journal_superblock(&mut dev, &layout).unwrap();
        assert_eq!(jsb_now.seq_start, 1);
        write_transaction(&mut dev, &layout, &jsb_now, 1, &entries).unwrap();
        dev.flush(FlushTag::Commit).unwrap();
        let info = recover(&mut dev, &layout).unwrap();
        assert_eq!(info.replayed, vec![1]);
        dev.read_block(121, &mut r).unwrap();
        assert_eq!(r, b);
    }

    #[test]
    fn torn_commit_checksum_is_rejected() {
        let (layout, mut dev) = fixture();
        let jsb = JournalSuperblock::initial(layout.journal_blocks);
        write_jsb(&mut dev, &layout, &jsb);
        let a = blk(0x33);
        let blocks = encode_transaction(1, &[(130, &a)]).unwrap();
        for (i, blk) in blocks.iter().enumerate() {
            let mut b = *blk;
            if i + 1 == blocks.len() {
                // Corrupt the commit block's txn_crc field but fix its header
                // CRC so only the transaction CRC check can catch it.
                put_u32(&mut b, 24, 0x1234_5678);
                let c = crate::crc32c::crc32c(&b[..OFF_CRC]);
                put_u32(&mut b, OFF_CRC, c);
            }
            dev.write_block(layout.journal_start + jsb.log_start + i as u64, &b)
                .unwrap();
        }
        dev.flush(FlushTag::Commit).unwrap();
        let scan = scan_log(&mut dev, &layout, &jsb).unwrap();
        assert!(scan.txns.is_empty());
        match &scan.stop {
            ScanStop::Incomplete(r) => assert!(r.contains("transaction checksum mismatch"), "{r}"),
            other => panic!("unexpected stop: {other:?}"),
        }
        let info = recover(&mut dev, &layout).unwrap();
        assert!(info.replayed.is_empty());
    }

    #[test]
    fn out_of_range_home_block_is_rejected() {
        let (layout, mut dev) = fixture();
        let jsb = JournalSuperblock::initial(layout.journal_blocks);
        write_jsb(&mut dev, &layout, &jsb);
        let a = blk(0x44);
        // 5000 is beyond the 1024-block device.
        let blocks = encode_transaction(1, &[(5000, &a)]).unwrap();
        for (i, blk) in blocks.iter().enumerate() {
            dev.write_block(layout.journal_start + jsb.log_start + i as u64, blk)
                .unwrap();
        }
        dev.flush(FlushTag::Commit).unwrap();
        let scan = scan_log(&mut dev, &layout, &jsb).unwrap();
        assert!(scan.txns.is_empty());
        assert!(matches!(scan.stop, ScanStop::Invalid(_)), "{:?}", scan.stop);
        let info = recover(&mut dev, &layout).unwrap();
        assert!(info.replayed.is_empty());
    }

    #[test]
    fn corrupt_journal_superblock_is_a_hard_error() {
        let (layout, mut dev) = fixture();
        // Zero JSB.
        assert!(matches!(
            recover(&mut dev, &layout),
            Err(Error::JournalCorrupt(_))
        ));
        // Flip a byte in both slots: both invalid -> hard error.
        let jsb = JournalSuperblock::initial(layout.journal_blocks);
        let mut enc = jsb.encode();
        enc[100] ^= 1;
        dev.write_block(layout.journal_start, &enc).unwrap();
        dev.write_block(layout.journal_start + 1, &enc).unwrap();
        assert!(matches!(
            recover(&mut dev, &layout),
            Err(Error::JournalCorrupt(_))
        ));
    }

    #[test]
    fn journal_capacity_is_enforced_before_writing() {
        let (layout, mut dev) = fixture();
        let jsb = JournalSuperblock::initial(layout.journal_blocks);
        write_jsb(&mut dev, &layout, &jsb);
        let before = dev.counters().writes;
        let data = vec![blk(5); log_capacity(&layout)];
        let entries: Vec<(u32, &Block)> = data
            .iter()
            .enumerate()
            .map(|(i, d)| (i as u32, d))
            .collect();
        // log_blocks_needed = n_desc + n + 1 > n for any n >= capacity-1.
        let err = write_transaction(&mut dev, &layout, &jsb, 1, &entries).unwrap_err();
        match err {
            Error::JournalFull { needed, capacity } => {
                assert!(needed > capacity);
                assert_eq!(capacity, log_capacity(&layout));
            }
            other => panic!("unexpected error: {other:?}"),
        }
        assert_eq!(
            dev.counters().writes,
            before,
            "capacity failure must not write"
        );

        // Exactly fitting: n entries with descriptor_count(n)+n+1 == capacity.
        let cap = log_capacity(&layout);
        let n = cap - 2; // fits in one descriptor
        let data = vec![blk(6); n];
        let entries: Vec<(u32, &Block)> = data
            .iter()
            .enumerate()
            .map(|(i, d)| (i as u32, d))
            .collect();
        assert_eq!(log_blocks_needed(n), cap);
        let written = write_transaction(&mut dev, &layout, &jsb, 1, &entries).unwrap();
        assert_eq!(written, cap);
        dev.flush(FlushTag::Commit).unwrap();
        let info = recover(&mut dev, &layout).unwrap();
        assert_eq!(info.replayed, vec![1]);
        assert_eq!(info.home_writes, n);
    }

    #[test]
    fn duplicate_home_blocks_in_one_transaction_are_rejected() {
        let (layout, mut dev) = fixture();
        let jsb = JournalSuperblock::initial(layout.journal_blocks);
        write_jsb(&mut dev, &layout, &jsb);
        let a = blk(1);
        let b = blk(2);
        let blocks = encode_transaction(1, &[(90, &a), (90, &b)]).unwrap();
        for (i, blk) in blocks.iter().enumerate() {
            dev.write_block(layout.journal_start + jsb.log_start + i as u64, blk)
                .unwrap();
        }
        dev.flush(FlushTag::Commit).unwrap();
        let scan = scan_log(&mut dev, &layout, &jsb).unwrap();
        assert!(scan.txns.is_empty());
        assert!(matches!(scan.stop, ScanStop::Incomplete(_)));
    }

    #[test]
    fn multi_descriptor_transaction_replays_completely() {
        // Larger image with a large journal so a 512-entry transaction fits.
        let opts = FormatOptions {
            total_blocks: 2048,
            journal_blocks: Some(600),
            ..FormatOptions::new(4).unwrap()
        };
        let sb = plan_superblock(&opts).unwrap();
        let layout2 = sb.validate(2048).unwrap();
        let mut dev = MemDevice::new(2048).unwrap();
        let jsb = JournalSuperblock::initial(layout2.journal_blocks);
        write_journal_superblock(&mut dev, &layout2, &jsb).unwrap();
        let n = MAX_DESC_ENTRIES + 5;
        let data: Vec<Block> = (0..n).map(|i| blk((i % 251) as u8)).collect();
        let entries: Vec<(u32, &Block)> = data
            .iter()
            .enumerate()
            .map(|(i, d)| (layout2.data_start as u32 + i as u32, d))
            .collect();
        let written = write_transaction(&mut dev, &layout2, &jsb, 1, &entries).unwrap();
        assert_eq!(written, n + 3); // 2 descriptors + 1 commit + n data
        dev.flush(FlushTag::Commit).unwrap();
        let info = recover(&mut dev, &layout2).unwrap();
        assert_eq!(info.replayed, vec![1]);
        assert_eq!(info.home_writes, n);
        let mut r = blk(0);
        dev.read_block(layout2.data_start + (n as u64 - 1), &mut r)
            .unwrap();
        assert_eq!(r, data[n - 1]);
    }

    #[test]
    fn one_torn_journal_superblock_slot_is_tolerated() {
        let (layout, mut dev) = fixture();
        let jsb = JournalSuperblock::initial(layout.journal_blocks);
        write_jsb(&mut dev, &layout, &jsb);
        // Tear slot A only.
        let mut enc = jsb.encode();
        enc[150] ^= 0x55;
        dev.write_block(layout.journal_start, &enc).unwrap();
        let read = read_journal_superblock(&mut dev, &layout).unwrap();
        assert_eq!(read, jsb);
        // Recovery repairs both slots and reports it wrote the reset.
        let info = recover(&mut dev, &layout).unwrap();
        assert!(!info.clean);
        assert!(info.replayed.is_empty());
        let mut a = [0u8; BLOCK_SIZE];
        let mut b = [0u8; BLOCK_SIZE];
        dev.read_block(layout.journal_start, &mut a).unwrap();
        dev.read_block(layout.journal_start + 1, &mut b).unwrap();
        assert_eq!(a, b);
        assert_eq!(a, jsb.encode());
        // Now clean.
        assert!(recover(&mut dev, &layout).unwrap().clean);

        // New slot A valid with a higher clean sequence, torn slot B (old):
        // the valid new slot is used; the stale slot is repaired on recovery.
        let new = JournalSuperblock::clean_after(layout.journal_blocks, 5);
        dev.write_block(layout.journal_start, &new.encode())
            .unwrap();
        let mut torn_b = jsb.encode();
        torn_b[10] ^= 1;
        dev.write_block(layout.journal_start + 1, &torn_b).unwrap();
        let read = read_journal_superblock(&mut dev, &layout).unwrap();
        assert_eq!(read, new);
        let info = recover(&mut dev, &layout).unwrap();
        assert!(!info.clean);
        assert!(info.replayed.is_empty());
        assert_eq!(info.next_seq, 6);
        assert!(recover(&mut dev, &layout).unwrap().clean);
    }

    #[test]
    fn lower_sequence_slot_is_chosen_when_both_valid() {
        let (layout, mut dev) = fixture();
        let old = JournalSuperblock::clean_after(layout.journal_blocks, 3);
        let new = JournalSuperblock::clean_after(layout.journal_blocks, 4);
        dev.write_block(layout.journal_start, &new.encode())
            .unwrap();
        dev.write_block(layout.journal_start + 1, &old.encode())
            .unwrap();
        let read = read_journal_superblock(&mut dev, &layout).unwrap();
        assert_eq!(read, old);
        // Flipping the slots must not change the conservative choice.
        dev.write_block(layout.journal_start, &old.encode())
            .unwrap();
        dev.write_block(layout.journal_start + 1, &new.encode())
            .unwrap();
        assert_eq!(read_journal_superblock(&mut dev, &layout).unwrap(), old);
    }
}
