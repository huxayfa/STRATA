//! Metadata I/O abstraction: the transaction overlay over the block cache.
//!
//! Filesystem code never touches the device directly for metadata. It reads
//! through [`MetaCtx`], which serves blocks from the transaction overlay first
//! and from the cache otherwise. All metadata writes land in the overlay and
//! only reach the device through the journal/checkpoint protocol.

use crate::cache::BlockCache;
use crate::device::{Block, BlockDevice, BLOCK_SIZE};
use crate::error::Result;
use std::collections::BTreeMap;

/// Transaction-private overlay of metadata blocks keyed by home LBA.
///
/// An overlay is created when a transaction starts and dropped if it aborts.
/// Nothing is durable (or even visible outside the transaction) until commit.
#[derive(Default, Debug)]
pub struct Overlay {
    blocks: BTreeMap<u32, Box<Block>>,
}

impl Overlay {
    pub fn new() -> Self {
        Self { blocks: BTreeMap::new() }
    }

    /// Number of metadata blocks modified by this transaction.
    pub fn len(&self) -> usize {
        self.blocks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }

    /// Overlay content for `lba`, if modified in this transaction.
    pub fn get(&self, lba: u32) -> Option<&Block> {
        self.blocks.get(&lba).map(|b| &**b)
    }

    /// Insert or replace the overlay copy of `lba`.
    pub fn put(&mut self, lba: u32, data: &Block) {
        self.blocks.insert(lba, Box::new(*data));
    }

    /// Iterate over (home LBA, block) in ascending LBA order.
    pub fn iter(&self) -> impl Iterator<Item = (u32, &Block)> {
        self.blocks.iter().map(|(lba, b)| (*lba, &**b))
    }
}

/// Metadata block access used by allocator, inode and directory layers.
pub trait MetaIo {
    /// Read the current (transaction-visible) content of metadata block `lba`.
    fn read_meta(&mut self, lba: u32) -> Result<Box<Block>>;
    /// Stage new content for metadata block `lba` in the current transaction.
    fn write_meta(&mut self, lba: u32, data: &Block) -> Result<()>;
}

/// Overlay-over-cache implementation of [`MetaIo`].
pub struct MetaCtx<'a, D: BlockDevice> {
    pub cache: &'a mut BlockCache<D>,
    pub overlay: &'a mut Overlay,
}

impl<D: BlockDevice> MetaIo for MetaCtx<'_, D> {
    fn read_meta(&mut self, lba: u32) -> Result<Box<Block>> {
        if let Some(b) = self.overlay.get(lba) {
            return Ok(Box::new(*b));
        }
        self.cache.read_block(lba as u64).map(Box::new)
    }

    fn write_meta(&mut self, lba: u32, data: &Block) -> Result<()> {
        self.overlay.put(lba, data);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlay_put_get_sorted_iteration() {
        let mut ov = Overlay::new();
        assert!(ov.is_empty());
        let mut a = [0u8; BLOCK_SIZE];
        a[0] = 1;
        let mut b = [0u8; BLOCK_SIZE];
        b[0] = 2;
        ov.put(9, &a);
        ov.put(3, &b);
        assert_eq!(ov.len(), 2);
        assert_eq!(ov.get(9).unwrap()[0], 1);
        assert!(ov.get(4).is_none());
        let order: Vec<u32> = ov.iter().map(|(l, _)| l).collect();
        assert_eq!(order, vec![3, 9]);
        // Replacing a block keeps the count stable.
        ov.put(9, &b);
        assert_eq!(ov.len(), 2);
        assert_eq!(ov.get(9).unwrap()[0], 2);
    }
}
