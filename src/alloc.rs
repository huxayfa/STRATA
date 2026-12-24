//! Bitmap allocator for data blocks and inodes.
//!
//! Both bitmaps live on disk as arrays of blocks; every mutation goes through
//! [`MetaIo`] (the transaction overlay), so allocation becomes durable only
//! when the containing transaction commits. Free-space accounting is derived by
//! counting bits rather than stored in the superblock.
//!
//! Allocation is next-fit: an in-memory cursor (`hint`) is tried first and the
//! search wraps around once. The cursor is not persisted, so it restarts at the
//! beginning of the range after a remount.

use crate::device::{Block, BLOCK_SIZE};
use crate::error::{Error, Result};
use crate::format::Layout;
use crate::meta::MetaIo;

/// Bits represented by one bitmap block.
pub const BITS_PER_BLOCK: u64 = (BLOCK_SIZE as u64) * 8;

fn get_bit(buf: &Block, bit: usize) -> bool {
    (buf[bit / 8] >> (bit % 8)) & 1 != 0
}

fn set_bit(buf: &mut Block, bit: usize, value: bool) {
    if value {
        buf[bit / 8] |= 1 << (bit % 8);
    } else {
        buf[bit / 8] &= !(1 << (bit % 8));
    }
}

/// Find the first zero bit in `[a, b)` inside one bitmap block.
fn first_zero_bit(bm: &Block, mut a: usize, b: usize) -> Option<usize> {
    while a < b {
        let byte = a / 8;
        if a % 8 == 0 && b - a >= 8 && bm[byte] == 0xFF {
            a += 8;
            continue;
        }
        let end = b.min((byte + 1) * 8);
        while a < end {
            if bm[a / 8] & (1 << (a % 8)) == 0 {
                return Some(a);
            }
            a += 1;
        }
    }
    None
}

fn count_ones_in_range(bm: &Block, a: usize, b: usize) -> u64 {
    let mut n = 0u64;
    for bit in a..b {
        if get_bit(bm, bit) {
            n += 1;
        }
    }
    n
}

fn lba_for_bit(start: u64, bit_index: u64, region_blocks: u64) -> Result<u32> {
    let idx = bit_index / BITS_PER_BLOCK;
    if idx >= region_blocks {
        return Err(Error::OutOfRange(format!(
            "bitmap index {idx} exceeds region of {region_blocks} blocks"
        )));
    }
    let lba = start
        .checked_add(idx)
        .ok_or_else(|| Error::OutOfRange("bitmap LBA overflow".into()))?;
    u32::try_from(lba).map_err(|_| Error::OutOfRange(format!("bitmap LBA {lba} exceeds 32 bits")))
}

/// LBA of the block-bitmap block covering `block`.
pub fn block_bitmap_lba(layout: &Layout, block: u64) -> Result<u32> {
    if block >= layout.total_blocks {
        return Err(Error::OutOfRange(format!(
            "block {block} outside filesystem of {} blocks",
            layout.total_blocks
        )));
    }
    lba_for_bit(layout.block_bitmap_start, block, layout.block_bitmap_blocks)
}

/// LBA of the inode-bitmap block covering `ino`.
pub fn inode_bitmap_lba(layout: &Layout, ino: u64) -> Result<u32> {
    if ino >= layout.inode_count {
        return Err(Error::OutOfRange(format!(
            "inode {ino} outside table of {} inodes",
            layout.inode_count
        )));
    }
    lba_for_bit(layout.inode_bitmap_start, ino, layout.inode_bitmap_blocks)
}

// ---- block bitmap ----

/// True if block `block` is marked allocated.
pub fn block_allocated<M: MetaIo>(io: &mut M, layout: &Layout, block: u64) -> Result<bool> {
    let lba = block_bitmap_lba(layout, block)?;
    let bm = io.read_meta(lba)?;
    Ok(get_bit(&bm, (block % BITS_PER_BLOCK) as usize))
}

/// Set or clear the allocation bit of `block`.
pub fn set_block_allocated<M: MetaIo>(
    io: &mut M,
    layout: &Layout,
    block: u64,
    allocated: bool,
) -> Result<()> {
    let lba = block_bitmap_lba(layout, block)?;
    let mut bm = io.read_meta(lba)?;
    set_bit(&mut bm, (block % BITS_PER_BLOCK) as usize, allocated);
    io.write_meta(lba, &bm)
}

/// Find and allocate the first free block in `[lo, hi)`. Returns `None` when
/// the range is full.
fn alloc_in_range<M: MetaIo>(
    io: &mut M,
    bm_start: u64,
    bm_blocks: u64,
    lo: u64,
    hi: u64,
) -> Result<Option<u64>> {
    if lo >= hi {
        return Ok(None);
    }
    let mut pos = lo;
    while pos < hi {
        let bm_idx = pos / BITS_PER_BLOCK;
        let block_base = bm_idx * BITS_PER_BLOCK;
        let range_end = hi.min(block_base + BITS_PER_BLOCK);
        let lba = lba_for_bit(bm_start, block_base, bm_blocks)?;
        let mut bm = io.read_meta(lba)?;
        let a = (pos - block_base) as usize;
        let b = (range_end - block_base) as usize;
        if let Some(bit) = first_zero_bit(&bm, a, b) {
            set_bit(&mut bm, bit, true);
            io.write_meta(lba, &bm)?;
            return Ok(Some(block_base + bit as u64));
        }
        pos = range_end;
    }
    Ok(None)
}

/// Allocate one data block from `[data_start, data_end)` (next-fit from
/// `hint`, wrapping once). The allocated block's bitmap bit is set in the
/// current transaction. Returns `Ok(None)` when no space is left.
pub fn alloc_block<M: MetaIo>(io: &mut M, layout: &Layout, hint: &mut u64) -> Result<Option<u64>> {
    let (lo, hi) = (layout.data_start, layout.data_end);
    let cur = if *hint >= lo && *hint < hi { *hint } else { lo };
    let found = match alloc_in_range(
        io,
        layout.block_bitmap_start,
        layout.block_bitmap_blocks,
        cur,
        hi,
    )? {
        Some(b) => Some(b),
        None => alloc_in_range(
            io,
            layout.block_bitmap_start,
            layout.block_bitmap_blocks,
            lo,
            cur,
        )?,
    };
    if let Some(b) = found {
        *hint = if b + 1 < hi { b + 1 } else { lo };
    } else {
        *hint = lo;
    }
    Ok(found)
}

/// Free a data block. Fails with `Error::Corrupt` on a double free or when the
/// block is outside the allocatable data range (freeing metadata is a bug).
pub fn free_block<M: MetaIo>(io: &mut M, layout: &Layout, block: u64) -> Result<()> {
    if !layout.is_data_block(block) {
        return Err(Error::Corrupt(format!(
            "attempt to free block {block}, which is not in the data range"
        )));
    }
    let lba = block_bitmap_lba(layout, block)?;
    let mut bm = io.read_meta(lba)?;
    let bit = (block % BITS_PER_BLOCK) as usize;
    if !get_bit(&bm, bit) {
        return Err(Error::Corrupt(format!("double free of block {block}")));
    }
    set_bit(&mut bm, bit, false);
    io.write_meta(lba, &bm)
}

/// Number of free (zero) bits in the data range.
pub fn count_free_data_blocks<M: MetaIo>(io: &mut M, layout: &Layout) -> Result<u64> {
    let mut allocated = 0u64;
    let mut pos = layout.data_start;
    while pos < layout.data_end {
        let bm_idx = pos / BITS_PER_BLOCK;
        let block_base = bm_idx * BITS_PER_BLOCK;
        let range_end = layout.data_end.min(block_base + BITS_PER_BLOCK);
        let lba = lba_for_bit(
            layout.block_bitmap_start,
            block_base,
            layout.block_bitmap_blocks,
        )?;
        let bm = io.read_meta(lba)?;
        allocated += count_ones_in_range(
            &bm,
            (pos - block_base) as usize,
            (range_end - block_base) as usize,
        );
        pos = range_end;
    }
    Ok(layout.data_blocks() - allocated)
}

/// Number of allocated (one) bits among all blocks `[0, total_blocks)`.
pub fn count_allocated_blocks<M: MetaIo>(io: &mut M, layout: &Layout) -> Result<u64> {
    let mut n = 0u64;
    for bm_idx in 0..layout.block_bitmap_blocks {
        let lba = lba_for_bit(
            layout.block_bitmap_start,
            bm_idx * BITS_PER_BLOCK,
            layout.block_bitmap_blocks,
        )?;
        let bm = io.read_meta(lba)?;
        let base = bm_idx * BITS_PER_BLOCK;
        let end = layout.total_blocks.min(base + BITS_PER_BLOCK);
        n += count_ones_in_range(&bm, 0, (end - base) as usize);
    }
    Ok(n)
}

// ---- inode bitmap ----

/// True if inode `ino` is marked allocated.
pub fn inode_allocated<M: MetaIo>(io: &mut M, layout: &Layout, ino: u64) -> Result<bool> {
    let lba = inode_bitmap_lba(layout, ino)?;
    let bm = io.read_meta(lba)?;
    Ok(get_bit(&bm, (ino % BITS_PER_BLOCK) as usize))
}

/// Set or clear the allocation bit of `ino`.
pub fn set_inode_allocated<M: MetaIo>(
    io: &mut M,
    layout: &Layout,
    ino: u64,
    allocated: bool,
) -> Result<()> {
    let lba = inode_bitmap_lba(layout, ino)?;
    let mut bm = io.read_meta(lba)?;
    set_bit(&mut bm, (ino % BITS_PER_BLOCK) as usize, allocated);
    io.write_meta(lba, &bm)
}

/// Allocate one inode from `[1, inode_count)` (next-fit from `hint`, wrapping
/// once). Returns `Ok(None)` when the inode table is full.
pub fn alloc_inode<M: MetaIo>(io: &mut M, layout: &Layout, hint: &mut u64) -> Result<Option<u64>> {
    let lo = 1u64;
    let hi = layout.inode_count;
    let cur = if *hint >= lo && *hint < hi { *hint } else { lo };
    let found = match alloc_in_range(
        io,
        layout.inode_bitmap_start,
        layout.inode_bitmap_blocks,
        cur,
        hi,
    )? {
        Some(i) => Some(i),
        None => alloc_in_range(
            io,
            layout.inode_bitmap_start,
            layout.inode_bitmap_blocks,
            lo,
            cur,
        )?,
    };
    if let Some(i) = found {
        *hint = if i + 1 < hi { i + 1 } else { lo };
    } else {
        *hint = lo;
    }
    Ok(found)
}

/// Free inode `ino` (inode 0 and out-of-range inodes are rejected).
pub fn free_inode<M: MetaIo>(io: &mut M, layout: &Layout, ino: u64) -> Result<()> {
    if ino < 1 || ino >= layout.inode_count {
        return Err(Error::Corrupt(format!(
            "attempt to free invalid inode {ino}"
        )));
    }
    let lba = inode_bitmap_lba(layout, ino)?;
    let mut bm = io.read_meta(lba)?;
    let bit = (ino % BITS_PER_BLOCK) as usize;
    if !get_bit(&bm, bit) {
        return Err(Error::Corrupt(format!("double free of inode {ino}")));
    }
    set_bit(&mut bm, bit, false);
    io.write_meta(lba, &bm)
}

/// Number of free (zero) inodes in `[1, inode_count)`.
pub fn count_free_inodes<M: MetaIo>(io: &mut M, layout: &Layout) -> Result<u64> {
    let mut allocated = 0u64;
    for bm_idx in 0..layout.inode_bitmap_blocks {
        let lba = lba_for_bit(
            layout.inode_bitmap_start,
            bm_idx * BITS_PER_BLOCK,
            layout.inode_bitmap_blocks,
        )?;
        let bm = io.read_meta(lba)?;
        let base = bm_idx * BITS_PER_BLOCK;
        let a = if bm_idx == 0 { 1 } else { 0 };
        let end = layout.inode_count.min(base + BITS_PER_BLOCK);
        if end > base {
            allocated += count_ones_in_range(&bm, a, (end - base) as usize);
        }
    }
    Ok((layout.inode_count - 1) - allocated)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::{plan_superblock, FormatOptions};
    use std::collections::BTreeMap;

    struct TestIo {
        blocks: BTreeMap<u32, Block>,
        reads: usize,
        writes: usize,
    }

    impl TestIo {
        fn new() -> Self {
            Self {
                blocks: BTreeMap::new(),
                reads: 0,
                writes: 0,
            }
        }
    }

    impl MetaIo for TestIo {
        fn read_meta(&mut self, lba: u32) -> Result<Block> {
            self.reads += 1;
            if let Some(b) = self.blocks.get(&lba) {
                return Ok(*b);
            }
            if lba as u64 >= 1024 {
                return Err(Error::OutOfRange(format!("test io: lba {lba}")));
            }
            Ok([0u8; BLOCK_SIZE])
        }

        fn write_meta(&mut self, lba: u32, data: &Block) -> Result<()> {
            self.writes += 1;
            self.blocks.insert(lba, *data);
            Ok(())
        }
    }

    fn fixture() -> (Layout, TestIo) {
        let sb = plan_superblock(&FormatOptions::new(4).unwrap()).unwrap();
        let layout = sb.validate(1024).unwrap();
        let mut io = TestIo::new();
        // Mark all fixed metadata blocks and the backup superblock allocated.
        for b in 0..layout.data_start {
            set_block_allocated(&mut io, &layout, b, true).unwrap();
        }
        set_block_allocated(&mut io, &layout, layout.backup_sb, true).unwrap();
        set_inode_allocated(&mut io, &layout, 0, true).unwrap();
        (layout, io)
    }

    #[test]
    fn alloc_free_roundtrip_and_hint() {
        let (layout, mut io) = fixture();
        assert_eq!(
            count_free_data_blocks(&mut io, &layout).unwrap(),
            layout.data_blocks()
        );
        assert_eq!(layout.data_start, 76);
        let mut hint = 0;
        let a = alloc_block(&mut io, &layout, &mut hint).unwrap().unwrap();
        assert_eq!(a, layout.data_start);
        let b = alloc_block(&mut io, &layout, &mut hint).unwrap().unwrap();
        assert_eq!(b, layout.data_start + 1);
        assert!(block_allocated(&mut io, &layout, a).unwrap());
        assert_eq!(
            count_free_data_blocks(&mut io, &layout).unwrap(),
            layout.data_blocks() - 2
        );
        // Freeing a block and allocating again reuses it.
        free_block(&mut io, &layout, a).unwrap();
        assert!(!block_allocated(&mut io, &layout, a).unwrap());
        let c = alloc_block(&mut io, &layout, &mut hint).unwrap().unwrap();
        assert_eq!(c, layout.data_start + 2);
        // Hint at the end wraps to the freed block.
        hint = layout.data_end;
        let d = alloc_block(&mut io, &layout, &mut hint).unwrap().unwrap();
        assert_eq!(d, a);
        // Freeing the reallocated block works once; a second free is rejected.
        free_block(&mut io, &layout, d).unwrap();
        assert!(matches!(
            free_block(&mut io, &layout, a),
            Err(Error::Corrupt(_))
        ));
        // Freeing metadata is rejected.
        assert!(matches!(
            free_block(&mut io, &layout, 0),
            Err(Error::Corrupt(_))
        ));
        assert!(matches!(
            free_block(&mut io, &layout, layout.backup_sb),
            Err(Error::Corrupt(_))
        ));
    }

    #[test]
    fn exhaustion_and_no_overlap() {
        let (layout, mut io) = fixture();
        let mut hint = layout.data_start;
        let mut got = std::collections::BTreeSet::new();
        for _ in 0..layout.data_blocks() {
            let b = alloc_block(&mut io, &layout, &mut hint).unwrap().unwrap();
            assert!(layout.is_data_block(b));
            assert!(got.insert(b), "block {b} allocated twice");
        }
        assert_eq!(alloc_block(&mut io, &layout, &mut hint).unwrap(), None);
        assert_eq!(count_free_data_blocks(&mut io, &layout).unwrap(), 0);
        assert_eq!(got.len() as u64, layout.data_blocks());
        // Everything allocated must be unique and in range.
        assert_eq!(*got.iter().next().unwrap(), layout.data_start);
        assert_eq!(*got.iter().next_back().unwrap(), layout.data_end - 1);
        // Free everything and ensure we can allocate the full range again.
        for b in &got {
            free_block(&mut io, &layout, *b).unwrap();
        }
        assert_eq!(
            count_free_data_blocks(&mut io, &layout).unwrap(),
            layout.data_blocks()
        );
    }

    #[test]
    fn inode_allocation_respects_bounds_and_wrap() {
        let (layout, mut io) = fixture();
        assert_eq!(layout.inode_count, 128);
        assert_eq!(
            count_free_inodes(&mut io, &layout).unwrap(),
            layout.inode_count - 1
        );
        let mut hint = 0;
        let a = alloc_inode(&mut io, &layout, &mut hint).unwrap().unwrap();
        assert_eq!(a, 1, "inode 0 is reserved and must never be allocated");
        let b = alloc_inode(&mut io, &layout, &mut hint).unwrap().unwrap();
        assert_eq!(b, 2);
        assert!(inode_allocated(&mut io, &layout, 1).unwrap());
        assert!(!inode_allocated(&mut io, &layout, 3).unwrap());
        free_inode(&mut io, &layout, 1).unwrap();
        let mut i = 3;
        while let Some(x) = alloc_inode(&mut io, &layout, &mut i).unwrap() {
            assert!(x >= 1 && x < layout.inode_count);
        }
        assert_eq!(count_free_inodes(&mut io, &layout).unwrap(), 0);
        assert!(alloc_inode(&mut io, &layout, &mut i).unwrap().is_none());
        // Inode 0 and out-of-range inodes are never allocated.
        assert!(alloc_in_range(
            &mut io,
            layout.inode_bitmap_start,
            layout.inode_bitmap_blocks,
            0,
            1
        )
        .unwrap()
        .is_none());
        assert!(matches!(
            free_inode(&mut io, &layout, 0),
            Err(Error::Corrupt(_))
        ));
        assert!(matches!(
            free_inode(&mut io, &layout, layout.inode_count),
            Err(Error::Corrupt(_))
        ));
        // Inode 1 was reallocated by the wrap-around scan; freeing works once.
        assert!(inode_allocated(&mut io, &layout, 1).unwrap());
        free_inode(&mut io, &layout, 1).unwrap();
        assert!(matches!(
            free_inode(&mut io, &layout, 1),
            Err(Error::Corrupt(_))
        ));
    }

    #[test]
    fn bit_helpers() {
        let mut bm = [0u8; BLOCK_SIZE];
        assert_eq!(first_zero_bit(&bm, 0, 16), Some(0));
        set_bit(&mut bm, 0, true);
        assert_eq!(first_zero_bit(&bm, 0, 16), Some(1));
        bm[0] = 0xFF;
        assert_eq!(first_zero_bit(&bm, 0, 16), Some(8));
        bm[1] = 0xFF;
        assert_eq!(first_zero_bit(&bm, 0, 12), None);
        assert_eq!(first_zero_bit(&bm, 0, 16), None);
        bm[2] = 0xFE; // bits 16..23 set, bit 24 clear
        assert_eq!(first_zero_bit(&bm, 0, 32), Some(16));
        assert_eq!(count_ones_in_range(&bm, 0, 16), 16);
        assert_eq!(count_ones_in_range(&bm, 0, 24), 23);
    }

    #[test]
    fn out_of_range_requests_error() {
        let (layout, mut io) = fixture();
        assert!(block_bitmap_lba(&layout, layout.total_blocks).is_err());
        assert!(block_allocated(&mut io, &layout, layout.total_blocks).is_err());
        assert!(inode_allocated(&mut io, &layout, layout.inode_count).is_err());
        assert!(inode_bitmap_lba(&layout, u64::MAX).is_err());
    }
}
