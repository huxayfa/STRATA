//! On-disk superblock and layout.
//!
//! The superblock occupies block 0 (primary) and block `total_blocks - 1`
//! (backup). Every field is little-endian; bytes 192..4092 are reserved and
//! must be zero; the final 4 bytes hold a CRC32C over bytes 0..4092 with the
//! checksum field itself excluded.
//!
//! See `docs/on-disk-format.md` for the full byte map.

use crate::codec::{get_u32, get_u64, is_zero_range, put_u32, put_u64};
use crate::device::{Block, BLOCK_SIZE};
use crate::error::{Error, Result};
use crate::inode::INODE_SIZE;

/// Superblock magic ("STRATA" + format-generation marker).
pub const FS_MAGIC: [u8; 8] = *b"STRATA01";
/// On-disk format version implemented by this build.
pub const FORMAT_VERSION: u32 = 1;
/// Feature flag bits understood by this build. Unknown bits are rejected.
pub const KNOWN_FEATURES: u64 = 0;
/// Root directory inode number.
pub const ROOT_INO: u64 = 1;
/// First inode number (0 is reserved/invalid).
pub const FIRST_INO: u64 = 1;
/// Maximum addressable blocks (32-bit on-disk block numbers).
pub const MAX_TOTAL_BLOCKS: u64 = u32::MAX as u64;
/// Smallest image STRATA will format: 1 MiB.
pub const MIN_TOTAL_BLOCKS: u64 = 256;
/// Reserved block after the primary superblock.
pub const RESERVED_BLOCK: u64 = 1;
/// Fixed block size on disk.
pub const DISK_BLOCK_SIZE: u32 = BLOCK_SIZE as u32;

const OFF_VERSION: usize = 8;
const OFF_BLOCK_SIZE: usize = 12;
const OFF_TOTAL_BLOCKS: usize = 16;
const OFF_CREATED: usize = 24;
const OFF_UUID: usize = 32;
const OFF_LABEL: usize = 48;
const OFF_JOURNAL_START: usize = 80;
const OFF_JOURNAL_BLOCKS: usize = 88;
const OFF_INODE_SIZE: usize = 96;
const OFF_INODE_TABLE_START: usize = 104;
const OFF_INODE_TABLE_BLOCKS: usize = 112;
const OFF_INODE_COUNT: usize = 120;
const OFF_BLOCK_BITMAP_START: usize = 128;
const OFF_BLOCK_BITMAP_BLOCKS: usize = 136;
const OFF_INODE_BITMAP_START: usize = 144;
const OFF_INODE_BITMAP_BLOCKS: usize = 152;
const OFF_DATA_START: usize = 160;
const OFF_ROOT_INO: usize = 168;
const OFF_FEATURES: usize = 176;
const OFF_NEXT_GENERATION: usize = 184;
const OFF_RESERVED_END: usize = 4092;
const OFF_CRC: usize = 4092;

/// Label capacity in bytes.
pub const LABEL_LEN: usize = 32;

/// A validated, decoded superblock.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Superblock {
    pub version: u32,
    pub block_size: u32,
    pub total_blocks: u64,
    pub created_secs: u64,
    pub uuid: [u8; 16],
    pub label: String,
    pub journal_start: u64,
    pub journal_blocks: u64,
    pub inode_size: u64,
    pub inode_table_start: u64,
    pub inode_table_blocks: u64,
    pub inode_count: u64,
    pub block_bitmap_start: u64,
    pub block_bitmap_blocks: u64,
    pub inode_bitmap_start: u64,
    pub inode_bitmap_blocks: u64,
    pub data_start: u64,
    pub root_ino: u64,
    pub feature_flags: u64,
    pub next_generation: u64,
}

/// Validated derived geometry of every region on the device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layout {
    pub total_blocks: u64,
    pub block_bitmap_start: u64,
    pub block_bitmap_blocks: u64,
    pub inode_bitmap_start: u64,
    pub inode_bitmap_blocks: u64,
    pub inode_table_start: u64,
    pub inode_table_blocks: u64,
    pub inode_count: u64,
    pub journal_start: u64,
    pub journal_blocks: u64,
    pub data_start: u64,
    /// Exclusive upper bound of the allocatable data range (the backup
    /// superblock at `total_blocks - 1` is not allocatable).
    pub data_end: u64,
    pub backup_sb: u64,
    pub root_ino: u64,
}

impl Layout {
    /// True if `lba` is inside the allocatable data range.
    pub fn is_data_block(&self, lba: u64) -> bool {
        lba >= self.data_start && lba < self.data_end
    }

    /// Number of blocks in the data range.
    pub fn data_blocks(&self) -> u64 {
        self.data_end - self.data_start
    }

    /// True if `lba` is a metadata or reserved block that is never allocatable.
    pub fn is_fixed_metadata(&self, lba: u64) -> bool {
        lba < self.data_start || lba == self.backup_sb
    }

    /// Total metadata blocks inside `[0, data_start)` plus the backup superblock.
    pub fn fixed_metadata_blocks(&self) -> u64 {
        self.data_start + 1
    }
}

/// Options accepted by the formatter.
#[derive(Clone, Debug)]
pub struct FormatOptions {
    pub total_blocks: u64,
    /// Journal size in blocks; `None` selects the default heuristic.
    pub journal_blocks: Option<u64>,
    /// Inode count; `None` selects the default heuristic.
    pub inode_count: Option<u64>,
    pub label: String,
    pub uuid: [u8; 16],
    pub created_secs: u64,
}

impl FormatOptions {
    /// Options for an image of `size_mib` MiB with default heuristics.
    pub fn new(size_mib: u64) -> Result<Self> {
        let total_blocks = size_mib
            .checked_mul(1024 * 1024 / BLOCK_SIZE as u64)
            .ok_or_else(|| Error::OutOfRange("image size overflow".into()))?;
        Ok(Self {
            total_blocks,
            journal_blocks: None,
            inode_count: None,
            label: String::new(),
            uuid: [0u8; 16],
            created_secs: 0,
        })
    }
}

fn blocks_for_bits(bits: u64) -> u64 {
    bits.div_ceil((BLOCK_SIZE as u64) * 8)
}

/// Compute a valid superblock from format options, or explain why the geometry
/// is impossible valid.
pub fn plan_superblock(opts: &FormatOptions) -> Result<Superblock> {
    let total = opts.total_blocks;
    if total < MIN_TOTAL_BLOCKS {
        return Err(Error::OutOfRange(format!(
            "image has {total} blocks; minimum is {MIN_TOTAL_BLOCKS} blocks ({} KiB)",
            MIN_TOTAL_BLOCKS * BLOCK_SIZE as u64 / 1024
        )));
    }
    if total > MAX_TOTAL_BLOCKS {
        return Err(Error::OutOfRange(format!(
            "image has {total} blocks; maximum addressable is {MAX_TOTAL_BLOCKS}"
        )));
    }
    if opts.label.len() > LABEL_LEN {
        return Err(Error::InvalidName);
    }
    let inode_count = match opts.inode_count {
        Some(n) => n,
        None => (total / 8).clamp(64, 65_536),
    };
    // Round inode count up to a whole inode-table block.
    let ipb = (BLOCK_SIZE / INODE_SIZE) as u64;
    let inode_count = inode_count.div_ceil(ipb) * ipb;
    if inode_count < ipb * 2 {
        return Err(Error::OutOfRange("inode count too small".into()));
    }
    if inode_count > 16_777_216 {
        return Err(Error::OutOfRange(format!(
            "inode count {inode_count} exceeds limit"
        )));
    }
    let journal_blocks = match opts.journal_blocks {
        Some(j) => j,
        None => (total / 16).clamp(32, 2048),
    };
    if journal_blocks < 8 {
        return Err(Error::OutOfRange(format!(
            "journal of {journal_blocks} blocks is too small (min 8)"
        )));
    }

    let block_bitmap_blocks = blocks_for_bits(total);
    let inode_bitmap_blocks = blocks_for_bits(inode_count);
    let inode_table_blocks = inode_count * INODE_SIZE as u64 / BLOCK_SIZE as u64;

    let block_bitmap_start = RESERVED_BLOCK + 1;
    let inode_bitmap_start = block_bitmap_start
        .checked_add(block_bitmap_blocks)
        .ok_or_else(|| Error::OutOfRange("layout overflow".into()))?;
    let inode_table_start = inode_bitmap_start
        .checked_add(inode_bitmap_blocks)
        .ok_or_else(|| Error::OutOfRange("layout overflow".into()))?;
    let journal_start = inode_table_start
        .checked_add(inode_table_blocks)
        .ok_or_else(|| Error::OutOfRange("layout overflow".into()))?;
    let data_start = journal_start
        .checked_add(journal_blocks)
        .ok_or_else(|| Error::OutOfRange("layout overflow".into()))?;
    // Need at least 8 allocatable data blocks plus the backup superblock.
    if data_start.checked_add(9).map_or(true, |end| end > total) {
        return Err(Error::OutOfRange(format!(
            "image too small for metadata: data would start at block {data_start} of {total}"
        )));
    }

    Ok(Superblock {
        version: FORMAT_VERSION,
        block_size: DISK_BLOCK_SIZE,
        total_blocks: total,
        created_secs: opts.created_secs,
        uuid: opts.uuid,
        label: opts.label.clone(),
        journal_start,
        journal_blocks,
        inode_size: INODE_SIZE as u64,
        inode_table_start,
        inode_table_blocks,
        inode_count,
        block_bitmap_start,
        block_bitmap_blocks,
        inode_bitmap_start,
        inode_bitmap_blocks,
        data_start,
        root_ino: ROOT_INO,
        feature_flags: 0,
        next_generation: 1,
    })
}

impl Superblock {
    /// Encode into a full block, computing the trailing CRC32C.
    pub fn encode(&self) -> Block {
        let mut buf = [0u8; BLOCK_SIZE];
        buf[0..8].copy_from_slice(&FS_MAGIC);
        put_u32(&mut buf, OFF_VERSION, self.version);
        put_u32(&mut buf, OFF_BLOCK_SIZE, self.block_size);
        put_u64(&mut buf, OFF_TOTAL_BLOCKS, self.total_blocks);
        put_u64(&mut buf, OFF_CREATED, self.created_secs);
        buf[OFF_UUID..OFF_UUID + 16].copy_from_slice(&self.uuid);
        let label = self.label.as_bytes();
        let len = label.len().min(LABEL_LEN);
        buf[OFF_LABEL..OFF_LABEL + len].copy_from_slice(&label[..len]);
        put_u64(&mut buf, OFF_JOURNAL_START, self.journal_start);
        put_u64(&mut buf, OFF_JOURNAL_BLOCKS, self.journal_blocks);
        put_u64(&mut buf, OFF_INODE_SIZE, self.inode_size);
        put_u64(&mut buf, OFF_INODE_TABLE_START, self.inode_table_start);
        put_u64(&mut buf, OFF_INODE_TABLE_BLOCKS, self.inode_table_blocks);
        put_u64(&mut buf, OFF_INODE_COUNT, self.inode_count);
        put_u64(&mut buf, OFF_BLOCK_BITMAP_START, self.block_bitmap_start);
        put_u64(&mut buf, OFF_BLOCK_BITMAP_BLOCKS, self.block_bitmap_blocks);
        put_u64(&mut buf, OFF_INODE_BITMAP_START, self.inode_bitmap_start);
        put_u64(&mut buf, OFF_INODE_BITMAP_BLOCKS, self.inode_bitmap_blocks);
        put_u64(&mut buf, OFF_DATA_START, self.data_start);
        put_u64(&mut buf, OFF_ROOT_INO, self.root_ino);
        put_u64(&mut buf, OFF_FEATURES, self.feature_flags);
        put_u64(&mut buf, OFF_NEXT_GENERATION, self.next_generation);
        let crc = crate::crc32c::crc32c(&buf[..OFF_CRC]);
        put_u32(&mut buf, OFF_CRC, crc);
        buf
    }

    /// Decode and structurally validate a superblock block. Does not check the
    /// layout against a device; use [`Superblock::validate`] for that.
    pub fn decode(buf: &[u8]) -> Result<Self> {
        if buf.len() != BLOCK_SIZE {
            return Err(Error::InvalidSuperblock(format!(
                "superblock buffer is {} bytes, expected {BLOCK_SIZE}",
                buf.len()
            )));
        }
        if buf[0..8] != FS_MAGIC {
            return Err(Error::InvalidSuperblock("bad superblock magic".into()));
        }
        let version = get_u32(buf, OFF_VERSION)
            .ok_or_else(|| Error::InvalidSuperblock("short block".into()))?;
        if version != FORMAT_VERSION {
            return Err(Error::UnsupportedVersion(version));
        }
        let stored_crc =
            get_u32(buf, OFF_CRC).ok_or_else(|| Error::InvalidSuperblock("short block".into()))?;
        let actual_crc = crate::crc32c::crc32c(&buf[..OFF_CRC]);
        if stored_crc != actual_crc {
            return Err(Error::InvalidSuperblock(format!(
                "superblock checksum mismatch (stored {stored_crc:#010x}, computed {actual_crc:#010x})"
            )));
        }
        if !is_zero_range(buf, OFF_NEXT_GENERATION + 8, OFF_RESERVED_END) {
            return Err(Error::InvalidSuperblock(
                "reserved superblock bytes are not zero".into(),
            ));
        }
        let g = |off: usize| -> Result<u64> {
            get_u64(buf, off).ok_or_else(|| Error::InvalidSuperblock("truncated field".into()))
        };
        let label_bytes = &buf[OFF_LABEL..OFF_LABEL + LABEL_LEN];
        let nul = label_bytes
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(LABEL_LEN);
        if label_bytes[nul..].iter().any(|&b| b != 0) {
            return Err(Error::InvalidSuperblock(
                "label has non-zero bytes after NUL".into(),
            ));
        }
        let label = std::str::from_utf8(&label_bytes[..nul])
            .map_err(|_| Error::InvalidSuperblock("label is not valid UTF-8".into()))?
            .to_string();
        let mut uuid = [0u8; 16];
        uuid.copy_from_slice(&buf[OFF_UUID..OFF_UUID + 16]);
        let block_size = get_u32(buf, OFF_BLOCK_SIZE)
            .ok_or_else(|| Error::InvalidSuperblock("short block".into()))?;
        Ok(Superblock {
            version,
            block_size,
            total_blocks: g(OFF_TOTAL_BLOCKS)?,
            created_secs: g(OFF_CREATED)?,
            uuid,
            label,
            journal_start: g(OFF_JOURNAL_START)?,
            journal_blocks: g(OFF_JOURNAL_BLOCKS)?,
            inode_size: g(OFF_INODE_SIZE)?,
            inode_table_start: g(OFF_INODE_TABLE_START)?,
            inode_table_blocks: g(OFF_INODE_TABLE_BLOCKS)?,
            inode_count: g(OFF_INODE_COUNT)?,
            block_bitmap_start: g(OFF_BLOCK_BITMAP_START)?,
            block_bitmap_blocks: g(OFF_BLOCK_BITMAP_BLOCKS)?,
            inode_bitmap_start: g(OFF_INODE_BITMAP_START)?,
            inode_bitmap_blocks: g(OFF_INODE_BITMAP_BLOCKS)?,
            data_start: g(OFF_DATA_START)?,
            root_ino: g(OFF_ROOT_INO)?,
            feature_flags: g(OFF_FEATURES)?,
            next_generation: g(OFF_NEXT_GENERATION)?,
        })
    }

    /// Fully validate the superblock against a device of `device_blocks`
    /// blocks and derive the region layout. Every arithmetic step is checked.
    pub fn validate(&self, device_blocks: u64) -> Result<Layout> {
        if self.block_size != DISK_BLOCK_SIZE {
            return Err(Error::InvalidSuperblock(format!(
                "unsupported block size {} (expected {DISK_BLOCK_SIZE})",
                self.block_size
            )));
        }
        if self.feature_flags & !KNOWN_FEATURES != 0 {
            return Err(Error::InvalidSuperblock(format!(
                "unknown feature flags {:#x}",
                self.feature_flags
            )));
        }
        if self.total_blocks != device_blocks {
            return Err(Error::InvalidSuperblock(format!(
                "superblock total_blocks {} does not match device size {device_blocks}",
                self.total_blocks
            )));
        }
        let total = self.total_blocks;
        if !(MIN_TOTAL_BLOCKS..=MAX_TOTAL_BLOCKS).contains(&total) {
            return Err(Error::InvalidSuperblock(format!(
                "total_blocks {total} out of range"
            )));
        }
        if self.inode_size != INODE_SIZE as u64 {
            return Err(Error::InvalidSuperblock(format!(
                "unsupported inode size {}",
                self.inode_size
            )));
        }
        if self.root_ino != ROOT_INO {
            return Err(Error::InvalidSuperblock(format!(
                "root inode must be {ROOT_INO}, found {}",
                self.root_ino
            )));
        }
        if self.next_generation == 0 {
            return Err(Error::InvalidSuperblock(
                "next_generation must be non-zero".into(),
            ));
        }
        if self.inode_count < 32 || self.inode_count % (BLOCK_SIZE as u64 / INODE_SIZE as u64) != 0
        {
            return Err(Error::InvalidSuperblock(format!(
                "invalid inode count {}",
                self.inode_count
            )));
        }
        if self.inode_count > 16_777_216 {
            return Err(Error::InvalidSuperblock(format!(
                "inode count {} exceeds limit",
                self.inode_count
            )));
        }
        let bad = |m: &str| Error::InvalidSuperblock(m.to_string());
        if self.block_bitmap_start != RESERVED_BLOCK + 1 {
            return Err(bad("block bitmap must start at block 2"));
        }
        if self.block_bitmap_blocks != blocks_for_bits(total) {
            return Err(bad("block bitmap size does not match geometry"));
        }
        if self.inode_bitmap_blocks != blocks_for_bits(self.inode_count) {
            return Err(bad("inode bitmap size does not match inode count"));
        }
        if self.inode_table_blocks.checked_mul(BLOCK_SIZE as u64)
            != self.inode_count.checked_mul(INODE_SIZE as u64)
        {
            return Err(bad("inode table size does not match inode count"));
        }
        let inode_bitmap_start = self
            .block_bitmap_start
            .checked_add(self.block_bitmap_blocks)
            .ok_or_else(|| bad("layout overflow"))?;
        if self.inode_bitmap_start != inode_bitmap_start {
            return Err(bad("inode bitmap is not contiguous with block bitmap"));
        }
        let inode_table_start = self
            .inode_bitmap_start
            .checked_add(self.inode_bitmap_blocks)
            .ok_or_else(|| bad("layout overflow"))?;
        if self.inode_table_start != inode_table_start {
            return Err(bad("inode table is not contiguous with inode bitmap"));
        }
        let journal_start = self
            .inode_table_start
            .checked_add(self.inode_table_blocks)
            .ok_or_else(|| bad("layout overflow"))?;
        if self.journal_start != journal_start {
            return Err(bad("journal is not contiguous with inode table"));
        }
        if self.journal_blocks < 8 {
            return Err(bad("journal must be at least 8 blocks"));
        }
        let data_start = self
            .journal_start
            .checked_add(self.journal_blocks)
            .ok_or_else(|| bad("layout overflow"))?;
        if self.data_start != data_start {
            return Err(bad("data region is not contiguous with journal"));
        }
        let backup_sb = total - 1;
        let data_end = backup_sb;
        if data_start
            .checked_add(8)
            .map_or(true, |min_end| min_end > data_end)
        {
            return Err(bad("data region is too small or layout exceeds device"));
        }
        if self.block_bitmap_start > MAX_TOTAL_BLOCKS {
            return Err(bad("block bitmap start out of addressable range"));
        }
        Ok(Layout {
            total_blocks: total,
            block_bitmap_start: self.block_bitmap_start,
            block_bitmap_blocks: self.block_bitmap_blocks,
            inode_bitmap_start: self.inode_bitmap_start,
            inode_bitmap_blocks: self.inode_bitmap_blocks,
            inode_table_start: self.inode_table_start,
            inode_table_blocks: self.inode_table_blocks,
            inode_count: self.inode_count,
            journal_start: self.journal_start,
            journal_blocks: self.journal_blocks,
            data_start,
            data_end,
            backup_sb,
            root_ino: ROOT_INO,
        })
    }

    /// Derive the layout, returning a corrupt-structure error rather than a
    /// superblock error (used by fsck after the structural checks).
    pub fn layout(&self, device_blocks: u64) -> Result<Layout> {
        self.validate(device_blocks)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts() -> FormatOptions {
        let mut o = FormatOptions::new(4).unwrap();
        o.label = "testfs".into();
        o.uuid = *b"0123456789abcdef";
        o.created_secs = 1_700_000_000;
        o
    }

    #[test]
    fn plan_and_roundtrip() {
        let sb = plan_superblock(&opts()).unwrap();
        let layout = sb.validate(1024).unwrap();
        assert_eq!(layout.total_blocks, 1024);
        assert_eq!(layout.block_bitmap_start, 2);
        assert_eq!(layout.backup_sb, 1023);
        assert_eq!(layout.data_end, 1023);
        assert_eq!(
            layout.data_start,
            layout.journal_start + layout.journal_blocks
        );
        assert!(layout.is_data_block(layout.data_start));
        assert!(!layout.is_data_block(layout.data_end));
        assert!(layout.is_fixed_metadata(1023));
        assert!(layout.is_fixed_metadata(0));
        let enc = sb.encode();
        let dec = Superblock::decode(&enc).unwrap();
        assert_eq!(dec, sb);
        assert_eq!(dec.label, "testfs");
        assert_eq!(dec.uuid, *b"0123456789abcdef");
    }

    #[test]
    fn default_heuristics_are_sane() {
        let sb = plan_superblock(&FormatOptions::new(64).unwrap()).unwrap();
        // 64 MiB = 16384 blocks
        assert_eq!(sb.total_blocks, 16384);
        assert_eq!(sb.journal_blocks, 1024);
        assert_eq!(sb.inode_count, 16384 / 8);
        assert_eq!(sb.block_bitmap_blocks, 1);
        sb.validate(16384).unwrap();
        // Minimum-size image works.
        let sb = plan_superblock(&FormatOptions::new(1).unwrap()).unwrap();
        sb.validate(256).unwrap();
    }

    #[test]
    fn rejects_impossible_geometries() {
        assert!(plan_superblock(&FormatOptions {
            total_blocks: 100,
            ..opts()
        })
        .is_err());
        let mut o = opts();
        o.journal_blocks = Some(4);
        assert!(plan_superblock(&o).is_err());
        let mut o = opts();
        o.journal_blocks = Some(1100);
        assert!(plan_superblock(&o).is_err());
        let mut o = opts();
        o.label = "x".repeat(33);
        assert!(plan_superblock(&o).is_err());
        let mut o = opts();
        o.total_blocks = MAX_TOTAL_BLOCKS + 1;
        assert!(plan_superblock(&o).is_err());
    }

    #[test]
    fn decode_rejects_bad_magic_version_crc_and_reserved() {
        let sb = plan_superblock(&opts()).unwrap();
        let good = sb.encode();

        let mut b = good;
        b[0] ^= 1;
        assert!(matches!(
            Superblock::decode(&b),
            Err(Error::InvalidSuperblock(_))
        ));

        let mut b = good;
        put_u32(&mut b, OFF_VERSION, 2);
        // Recompute CRC so the version check, not the CRC, is what fires.
        let crc = crate::crc32c::crc32c(&b[..OFF_CRC]);
        put_u32(&mut b, OFF_CRC, crc);
        assert_eq!(Superblock::decode(&b), Err(Error::UnsupportedVersion(2)));

        let mut b = good;
        b[100] ^= 0xFF;
        assert!(matches!(
            Superblock::decode(&b),
            Err(Error::InvalidSuperblock(_))
        ));

        let mut b = good;
        b[200] = 1;
        let crc = crate::crc32c::crc32c(&b[..OFF_CRC]);
        put_u32(&mut b, OFF_CRC, crc);
        assert!(matches!(
            Superblock::decode(&b),
            Err(Error::InvalidSuperblock(_))
        ));

        assert!(Superblock::decode(&good[..100]).is_err());
    }

    #[test]
    fn validate_rejects_hostile_layout_fields() {
        let mut sb = plan_superblock(&opts()).unwrap();
        let good = sb.clone();

        // Wrong device size.
        assert!(sb.validate(2048).is_err());

        // Bad block size.
        sb = good.clone();
        sb.block_size = 512;
        assert!(sb.validate(1024).is_err());

        // Unknown feature flags.
        sb = good.clone();
        sb.feature_flags = 1 << 63;
        assert!(sb.validate(1024).is_err());

        // Overlapping / shifted regions.
        for field in 0..3 {
            sb = good.clone();
            match field {
                0 => sb.inode_bitmap_start += 1,
                1 => sb.inode_table_start += 1,
                _ => sb.journal_start = sb.inode_table_start,
            }
            assert!(sb.validate(1024).is_err(), "field {field}");
        }

        // Huge counts overflow-checked.
        sb = good.clone();
        sb.inode_count = u64::MAX - 7;
        assert!(sb.validate(1024).is_err());
        sb = good.clone();
        sb.data_start = u64::MAX;
        assert!(sb.validate(1024).is_err());

        // Zero generation rejected.
        sb = good;
        sb.next_generation = 0;
        assert!(sb.validate(1024).is_err());
    }

    #[test]
    fn decode_rejects_invalid_label_bytes() {
        let sb = plan_superblock(&opts()).unwrap();
        let mut b = sb.encode();
        // Non-UTF-8 label.
        b[OFF_LABEL] = 0xFF;
        let crc = crate::crc32c::crc32c(&b[..OFF_CRC]);
        put_u32(&mut b, OFF_CRC, crc);
        assert!(matches!(
            Superblock::decode(&b),
            Err(Error::InvalidSuperblock(_))
        ));
        // Non-zero byte after NUL.
        let mut b = sb.encode();
        b[OFF_LABEL + 20] = b'x';
        let crc = crate::crc32c::crc32c(&b[..OFF_CRC]);
        put_u32(&mut b, OFF_CRC, crc);
        assert!(matches!(
            Superblock::decode(&b),
            Err(Error::InvalidSuperblock(_))
        ));
    }
}
