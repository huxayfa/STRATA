//! Inode structure: encoding, decoding, and limits.
//!
//! An inode is 256 bytes, 16 per 4096-byte block. All-zero slots are free.
//! See `docs/on-disk-format.md` for the byte map.

use crate::codec::{get_u16, get_u32, get_u64, is_zero_range, put_u16, put_u32, put_u64};
use crate::crc32c::crc32c;
use crate::device::{Block, BLOCK_SIZE};
use crate::error::{Error, Result};

/// Encoded inode size in bytes.
pub const INODE_SIZE: usize = 256;
/// Inodes per inode-table block.
pub const INODES_PER_BLOCK: usize = BLOCK_SIZE / INODE_SIZE;
/// Inode magic ("STRA" little-endian).
pub const INODE_MAGIC: u32 = 0x5354_5241;
/// Regular file type.
pub const TYPE_FILE: u16 = 1;
/// Directory type.
pub const TYPE_DIR: u16 = 2;
/// Direct block pointers in an inode.
pub const NDIRECT: usize = 12;
/// Pointers per indirect block (u32 each).
pub const INDIRECT_PTRS: usize = BLOCK_SIZE / 4; // 1024
/// Blocks addressable through the single-indirect pointer.
pub const SINGLE_INDIRECT_BLOCKS: u64 = INDIRECT_PTRS as u64;
/// Blocks addressable through the double-indirect pointer.
pub const DOUBLE_INDIRECT_BLOCKS: u64 = (INDIRECT_PTRS as u64) * (INDIRECT_PTRS as u64);
/// Maximum logical blocks in one file.
pub const MAX_LOGICAL_BLOCKS: u64 =
    NDIRECT as u64 + SINGLE_INDIRECT_BLOCKS + DOUBLE_INDIRECT_BLOCKS;
/// Maximum file size in bytes (4,299,210,752).
pub const MAX_FILE_SIZE: u64 = MAX_LOGICAL_BLOCKS * BLOCK_SIZE as u64;

const OFF_MAGIC: usize = 0;
const OFF_TYPE: usize = 4;
const OFF_MODE: usize = 6;
const OFF_NLINK: usize = 8;
const OFF_RESERVED: usize = 12;
const OFF_GENERATION: usize = 16;
const OFF_SIZE: usize = 24;
const OFF_BLOCKS: usize = 32;
const OFF_ATIME: usize = 40;
const OFF_MTIME: usize = 48;
const OFF_CTIME: usize = 56;
const OFF_DIRECT: usize = 64;
const OFF_INDIRECT: usize = 112;
const OFF_DOUBLE: usize = 116;
const OFF_TAIL: usize = 120;
const OFF_CRC: usize = 252;

/// A decoded inode.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Inode {
    pub itype: u16,
    /// Permission bits, stored for display only (never enforced in v1).
    pub mode: u16,
    pub nlink: u32,
    pub generation: u64,
    /// Logical size in bytes.
    pub size: u64,
    /// Number of allocated data + indirect blocks.
    pub blocks: u64,
    pub atime: u64,
    pub mtime: u64,
    pub ctime: u64,
    pub direct: [u32; NDIRECT],
    pub indirect: u32,
    pub double: u32,
}

impl Inode {
    /// Fresh regular file inode.
    pub fn new_file(now: u64, generation: u64) -> Self {
        Self {
            itype: TYPE_FILE,
            mode: 0o644,
            nlink: 1,
            generation,
            size: 0,
            blocks: 0,
            atime: now,
            mtime: now,
            ctime: now,
            direct: [0; NDIRECT],
            indirect: 0,
            double: 0,
        }
    }

    /// Fresh directory inode.
    pub fn new_dir(now: u64, generation: u64) -> Self {
        Self {
            itype: TYPE_DIR,
            mode: 0o755,
            ..Self::new_file(now, generation)
        }
    }

    pub fn is_dir(&self) -> bool {
        self.itype == TYPE_DIR
    }

    pub fn is_file(&self) -> bool {
        self.itype == TYPE_FILE
    }

    /// Number of data blocks the file's size requires (holes included).
    pub fn logical_blocks(&self) -> u64 {
        self.size.div_ceil(BLOCK_SIZE as u64)
    }

    /// Encode into `out` (exactly [`INODE_SIZE`] bytes).
    pub fn encode(&self, out: &mut [u8]) {
        debug_assert_eq!(out.len(), INODE_SIZE);
        out.fill(0);
        put_u32(out, OFF_MAGIC, INODE_MAGIC);
        put_u16(out, OFF_TYPE, self.itype);
        put_u16(out, OFF_MODE, self.mode);
        put_u32(out, OFF_NLINK, self.nlink);
        put_u32(out, OFF_RESERVED, 0);
        put_u64(out, OFF_GENERATION, self.generation);
        put_u64(out, OFF_SIZE, self.size);
        put_u64(out, OFF_BLOCKS, self.blocks);
        put_u64(out, OFF_ATIME, self.atime);
        put_u64(out, OFF_MTIME, self.mtime);
        put_u64(out, OFF_CTIME, self.ctime);
        for (i, p) in self.direct.iter().enumerate() {
            put_u32(out, OFF_DIRECT + i * 4, *p);
        }
        put_u32(out, OFF_INDIRECT, self.indirect);
        put_u32(out, OFF_DOUBLE, self.double);
        let crc = crc32c(&out[..OFF_CRC]);
        put_u32(out, OFF_CRC, crc);
    }

    /// Decode a 256-byte slot. Returns `Ok(None)` for an all-zero (free) slot.
    pub fn decode(slot: &[u8]) -> Result<Option<Self>> {
        if slot.len() != INODE_SIZE {
            return Err(Error::Corrupt(format!(
                "inode slot is {} bytes",
                slot.len()
            )));
        }
        if slot.iter().all(|&b| b == 0) {
            return Ok(None);
        }
        let bad = |m: &str| Error::Corrupt(format!("inode: {m}"));
        if get_u32(slot, OFF_MAGIC) != Some(INODE_MAGIC) {
            return Err(bad("bad magic"));
        }
        let stored = get_u32(slot, OFF_CRC).ok_or_else(|| bad("truncated"))?;
        if stored != crc32c(&slot[..OFF_CRC]) {
            return Err(bad("checksum mismatch"));
        }
        if get_u32(slot, OFF_RESERVED) != Some(0) || !is_zero_range(slot, OFF_TAIL, OFF_CRC) {
            return Err(bad("reserved bytes not zero"));
        }
        let itype = get_u16(slot, OFF_TYPE).ok_or_else(|| bad("truncated"))?;
        if itype != TYPE_FILE && itype != TYPE_DIR {
            return Err(bad("unknown inode type"));
        }
        let nlink = get_u32(slot, OFF_NLINK).ok_or_else(|| bad("truncated"))?;
        if nlink == 0 {
            return Err(bad("in-use inode has nlink 0"));
        }
        let g = |off: usize| get_u64(slot, off).ok_or_else(|| bad("truncated"));
        let size = g(OFF_SIZE)?;
        let blocks = g(OFF_BLOCKS)?;
        if size > MAX_FILE_SIZE {
            return Err(bad("size exceeds maximum file size"));
        }
        if blocks > MAX_LOGICAL_BLOCKS {
            return Err(bad("block count exceeds maximum"));
        }
        let mut direct = [0u32; NDIRECT];
        for (i, p) in direct.iter_mut().enumerate() {
            *p = get_u32(slot, OFF_DIRECT + i * 4).ok_or_else(|| bad("truncated"))?;
        }
        Ok(Some(Inode {
            itype,
            mode: get_u16(slot, OFF_MODE).ok_or_else(|| bad("truncated"))?,
            nlink,
            generation: g(OFF_GENERATION)?,
            size,
            blocks,
            atime: g(OFF_ATIME)?,
            mtime: g(OFF_MTIME)?,
            ctime: g(OFF_CTIME)?,
            direct,
            indirect: get_u32(slot, OFF_INDIRECT).ok_or_else(|| bad("truncated"))?,
            double: get_u32(slot, OFF_DOUBLE).ok_or_else(|| bad("truncated"))?,
        }))
    }
}

/// Encode an inode to its 256-byte representation.
pub fn encode_inode(inode: &Inode) -> [u8; INODE_SIZE] {
    let mut out = [0u8; INODE_SIZE];
    inode.encode(&mut out);
    out
}

/// Decode inode number `ino` (1-based) from a full inode-table block.
/// Returns `Ok(None)` for a free (zero) slot.
pub fn decode_inode_at(block: &Block, ino: u64) -> Result<Option<Inode>> {
    if ino < 1 {
        return Err(Error::Corrupt(format!("inode number {ino} is invalid")));
    }
    let idx = ((ino - 1) as usize) % INODES_PER_BLOCK;
    Inode::decode(&block[idx * INODE_SIZE..(idx + 1) * INODE_SIZE])
}

/// Copy inode bytes into slot `ino` (1-based) of a full inode-table block.
pub fn write_inode_at(block: &mut Block, ino: u64, encoded: &[u8; INODE_SIZE]) -> Result<()> {
    if ino < 1 {
        return Err(Error::Corrupt(format!("inode number {ino} is invalid")));
    }
    let idx = ((ino - 1) as usize) % INODES_PER_BLOCK;
    block[idx * INODE_SIZE..(idx + 1) * INODE_SIZE].copy_from_slice(encoded);
    Ok(())
}

/// Zero slot `ino` (1-based) of an inode-table block.
pub fn clear_inode_at(block: &mut Block, ino: u64) -> Result<()> {
    write_inode_at(block, ino, &[0u8; INODE_SIZE])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_file_and_dir() {
        let mut ino = Inode::new_file(1234, 7);
        ino.size = 9000;
        ino.blocks = 3;
        ino.nlink = 2;
        ino.direct[0] = 100;
        ino.direct[11] = 111;
        ino.indirect = 500;
        ino.double = 600;
        let mut buf = [0u8; INODE_SIZE];
        ino.encode(&mut buf);
        let dec = Inode::decode(&buf).unwrap().unwrap();
        assert_eq!(dec, ino);

        let dir = Inode::new_dir(99, 8);
        dir.encode(&mut buf);
        let dec = Inode::decode(&buf).unwrap().unwrap();
        assert!(dec.is_dir());
        assert_eq!(dec.mode, 0o755);
        assert_eq!(dec.generation, 8);
    }

    #[test]
    fn free_slot_is_all_zero() {
        let buf = [0u8; INODE_SIZE];
        assert!(Inode::decode(&buf).unwrap().is_none());
    }

    #[test]
    fn corruptions_are_rejected() {
        let ino = Inode::new_file(1, 1);
        let mut buf = [0u8; INODE_SIZE];
        ino.encode(&mut buf);
        for i in 0..INODE_SIZE {
            let mut b = buf;
            b[i] ^= 0x55;
            assert!(Inode::decode(&b).is_err(), "flip at byte {i} accepted");
        }
        // Wrong length.
        assert!(Inode::decode(&buf[..10]).is_err());
        // Valid CRC over illegal field values.
        let mut b = buf;
        put_u64(&mut b, OFF_SIZE, MAX_FILE_SIZE + 1);
        let crc = crc32c(&b[..OFF_CRC]);
        put_u32(&mut b, OFF_CRC, crc);
        assert!(Inode::decode(&b).is_err());
        // nlink 0.
        let mut b = buf;
        put_u32(&mut b, OFF_NLINK, 0);
        let crc = crc32c(&b[..OFF_CRC]);
        put_u32(&mut b, OFF_CRC, crc);
        assert!(Inode::decode(&b).is_err());
        // Unknown type.
        let mut b = buf;
        put_u16(&mut b, OFF_TYPE, 3);
        let crc = crc32c(&b[..OFF_CRC]);
        put_u32(&mut b, OFF_CRC, crc);
        assert!(Inode::decode(&b).is_err());
        // Nonzero reserved tail.
        let mut b = buf;
        b[OFF_TAIL] = 1;
        let crc = crc32c(&b[..OFF_CRC]);
        put_u32(&mut b, OFF_CRC, crc);
        assert!(Inode::decode(&b).is_err());
    }

    #[test]
    fn inode_table_slot_helpers() {
        let mut blk = [0u8; BLOCK_SIZE];
        let ino = Inode::new_file(5, 1);
        let enc = encode_inode(&ino);
        // Slot index within a block is (ino - 1) % 16; callers select the
        // inode-table block from (ino - 1) / 16.
        write_inode_at(&mut blk, 5, &enc).unwrap();
        assert_eq!(decode_inode_at(&blk, 5).unwrap().unwrap(), ino);
        assert_eq!(decode_inode_at(&blk, 21).unwrap().unwrap(), ino);
        assert!(decode_inode_at(&blk, 1).unwrap().is_none());
        assert!(decode_inode_at(&blk, 6).unwrap().is_none());
        clear_inode_at(&mut blk, 5).unwrap();
        assert!(decode_inode_at(&blk, 5).unwrap().is_none());
        assert!(write_inode_at(&mut blk, 0, &enc).is_err());
        assert!(decode_inode_at(&blk, 0).is_err());
    }

    #[test]
    fn limits() {
        assert_eq!(MAX_LOGICAL_BLOCKS, 12 + 1024 + 1024 * 1024);
        assert_eq!(MAX_FILE_SIZE, 4_299_210_752);
        let mut ino = Inode::new_file(0, 1);
        assert_eq!(ino.logical_blocks(), 0);
        ino.size = 1;
        assert_eq!(ino.logical_blocks(), 1);
        ino.size = 4096;
        assert_eq!(ino.logical_blocks(), 1);
        ino.size = 4097;
        assert_eq!(ino.logical_blocks(), 2);
    }
}
