//! Whole-block cache with configurable eviction policy and measurable behavior.
//!
//! The cache sits between the filesystem and a [`BlockDevice`]. It caches both
//! data and metadata blocks, but only **data** blocks are ever dirty: metadata
//! written by a committing transaction is installed as clean after the
//! checkpoint (the journal is the durability path for metadata). This keeps the
//! interaction between caching and crash consistency trivial to reason about.
//!
//! Policies: LRU (default), FIFO, and CLOCK (second chance). All bookkeeping is
//! O(1) per access except `flush_dirty`, which sorts dirty LBAs.

use crate::device::{Block, BlockDevice, FlushTag};
use crate::error::{Error, Result};
use std::collections::HashMap;

/// Eviction policy for the block cache.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CachePolicy {
    /// Least-recently-used: hits move the block to the back of the order.
    Lru,
    /// First-in-first-out: hits do not change eviction order.
    Fifo,
    /// CLOCK (second chance): a reference bit grants one extra round.
    Clock,
}

impl CachePolicy {
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "lru" => Some(CachePolicy::Lru),
            "fifo" => Some(CachePolicy::Fifo),
            "clock" => Some(CachePolicy::Clock),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            CachePolicy::Lru => "lru",
            CachePolicy::Fifo => "fifo",
            CachePolicy::Clock => "clock",
        }
    }
}

/// Counters describing cache behavior. Correctness never depends on these.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CacheStats {
    /// Reads served from the cache.
    pub hits: u64,
    /// Reads (including write-allocate of an absent block) that went to the device.
    pub misses: u64,
    /// Blocks evicted to make room.
    pub evictions: u64,
    /// Evictions of dirty blocks (writebacks triggered by pressure).
    pub dirty_evictions: u64,
    /// `write_block` calls (dirty or clean).
    pub writes: u64,
    /// Number of `flush_dirty` calls.
    pub flush_calls: u64,
    /// Dirty blocks written to the device by `flush_dirty`.
    pub blocks_written_by_flush: u64,
    /// Dirty blocks written to the device by eviction.
    pub blocks_written_by_eviction: u64,
    /// Explicit invalidations.
    pub invalidations: u64,
    /// Highest number of simultaneously dirty blocks observed.
    pub dirty_high_water: u64,
}

impl CacheStats {
    /// Read hit rate (0.0 when there were no lookups).
    pub fn hit_rate(&self) -> f64 {
        let total = self.hits + self.misses;
        if total == 0 {
            0.0
        } else {
            self.hits as f64 / total as f64
        }
    }

    /// Human-readable one-line summary used by benchmarks and logs.
    pub fn summary(&self) -> String {
        format!(
            "hits={} misses={} hit_rate={:.4} evictions={} dirty_evictions={} flushes={} flush_blocks={} writes={}",
            self.hits,
            self.misses,
            self.hit_rate(),
            self.evictions,
            self.dirty_evictions,
            self.flush_calls,
            self.blocks_written_by_flush,
            self.writes
        )
    }
}

struct Slot {
    lba: u64,
    data: Box<Block>,
    dirty: bool,
    ref_bit: bool,
    prev: Option<usize>,
    next: Option<usize>,
}

/// Block cache over a block device.
pub struct BlockCache<D: BlockDevice> {
    dev: D,
    cap: usize,
    policy: CachePolicy,
    slots: Vec<Slot>,
    index: HashMap<u64, usize>,
    head: Option<usize>,
    tail: Option<usize>,
    ring: Vec<usize>,
    hand: usize,
    len: usize,
    dirty_count: u64,
    stats: CacheStats,
}

impl<D: BlockDevice> BlockCache<D> {
    /// Create a cache with capacity `cap_blocks` (must be > 0) over `dev`.
    pub fn new(dev: D, cap_blocks: usize, policy: CachePolicy) -> Result<Self> {
        if cap_blocks == 0 {
            return Err(Error::OutOfRange(
                "cache capacity must be at least one block".into(),
            ));
        }
        Ok(Self {
            dev,
            cap: cap_blocks,
            policy,
            slots: Vec::new(),
            index: HashMap::new(),
            head: None,
            tail: None,
            ring: Vec::new(),
            hand: 0,
            len: 0,
            dirty_count: 0,
            stats: CacheStats::default(),
        })
    }

    pub fn capacity(&self) -> usize {
        self.cap
    }

    pub fn policy(&self) -> CachePolicy {
        self.policy
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn dirty_count(&self) -> u64 {
        self.dirty_count
    }

    pub fn stats(&self) -> &CacheStats {
        &self.stats
    }

    pub fn reset_stats(&mut self) {
        self.stats = CacheStats::default();
    }

    pub fn contains(&self, lba: u64) -> bool {
        self.index.contains_key(&lba)
    }

    pub fn is_dirty(&self, lba: u64) -> bool {
        self.index.get(&lba).is_some_and(|&i| self.slots[i].dirty)
    }

    pub fn device(&self) -> &D {
        &self.dev
    }

    pub fn device_mut(&mut self) -> &mut D {
        &mut self.dev
    }

    pub fn into_device(self) -> D {
        self.dev
    }

    // ---- order list helper (LRU / FIFO) ----

    fn detach(&mut self, idx: usize) {
        let prev = self.slots[idx].prev;
        let next = self.slots[idx].next;
        match prev {
            Some(p) => self.slots[p].next = next,
            None => self.head = next,
        }
        match next {
            Some(n) => self.slots[n].prev = prev,
            None => self.tail = prev,
        }
        self.slots[idx].prev = None;
        self.slots[idx].next = None;
    }

    fn append_tail(&mut self, idx: usize) {
        self.slots[idx].prev = self.tail;
        self.slots[idx].next = None;
        match self.tail {
            Some(t) => self.slots[t].next = Some(idx),
            None => self.head = Some(idx),
        }
        self.tail = Some(idx);
    }

    fn touch(&mut self, idx: usize) {
        match self.policy {
            CachePolicy::Lru => {
                self.detach(idx);
                self.append_tail(idx);
            }
            CachePolicy::Fifo => {}
            CachePolicy::Clock => self.slots[idx].ref_bit = true,
        }
    }

    /// Select and detach the next CLOCK victim. Advances the hand and clears
    /// reference bits as it scans; always terminates because every slot's bit
    /// is cleared at most once per revolution.
    fn clock_pick(&mut self) -> usize {
        let n = self.ring.len();
        debug_assert!(n > 0);
        loop {
            let idx = self.ring[self.hand % n];
            if !self.slots[idx].ref_bit {
                self.hand = (self.hand + 1) % n;
                return idx;
            }
            self.slots[idx].ref_bit = false;
            self.hand = (self.hand + 1) % n;
        }
    }

    fn insert_block(&mut self, lba: u64, data: &Block, dirty: bool) -> Result<()> {
        debug_assert!(!self.index.contains_key(&lba));
        let idx;
        if self.len == self.cap {
            let victim = match self.policy {
                CachePolicy::Lru | CachePolicy::Fifo => {
                    self.head.expect("non-empty cache has a head")
                }
                CachePolicy::Clock => self.clock_pick(),
            };
            let old_lba = self.slots[victim].lba;
            // Write back a dirty victim before we discard it. If the device
            // write fails the victim stays in place and the insert fails.
            if self.slots[victim].dirty {
                let old_data = *self.slots[victim].data;
                self.dev.write_block(old_lba, &old_data)?;
                self.stats.dirty_evictions += 1;
                self.stats.blocks_written_by_eviction += 1;
                self.dirty_count -= 1;
            }
            self.index.remove(&old_lba);
            self.stats.evictions += 1;
            match self.policy {
                CachePolicy::Lru | CachePolicy::Fifo => {
                    self.detach(victim);
                    self.append_tail(victim);
                }
                CachePolicy::Clock => {
                    // The new block takes the victim's ring position with a
                    // fresh reference bit.
                    self.slots[victim].ref_bit = true;
                }
            }
            idx = victim;
        } else {
            idx = self.slots.len();
            self.slots.push(Slot {
                lba: 0,
                data: Box::new([0u8; crate::device::BLOCK_SIZE]),
                dirty: false,
                ref_bit: true,
                prev: None,
                next: None,
            });
            self.len += 1;
            match self.policy {
                CachePolicy::Lru | CachePolicy::Fifo => self.append_tail(idx),
                CachePolicy::Clock => self.ring.push(idx),
            }
        }
        let slot = &mut self.slots[idx];
        slot.lba = lba;
        slot.data.copy_from_slice(data);
        slot.dirty = dirty;
        if self.policy != CachePolicy::Clock {
            slot.ref_bit = false;
        }
        self.index.insert(lba, idx);
        if dirty {
            self.dirty_count += 1;
            if self.dirty_count > self.stats.dirty_high_water {
                self.stats.dirty_high_water = self.dirty_count;
            }
        }
        Ok(())
    }

    /// Read a block, serving it from the cache when present.
    pub fn read_block(&mut self, lba: u64) -> Result<Block> {
        if let Some(&idx) = self.index.get(&lba) {
            self.stats.hits += 1;
            self.touch(idx);
            return Ok(*self.slots[idx].data);
        }
        self.stats.misses += 1;
        let mut data = Box::new([0u8; crate::device::BLOCK_SIZE]);
        self.dev.read_block(lba, &mut data)?;
        self.insert_block(lba, &data, false)?;
        Ok(*data)
    }

    /// Write a block into the cache. `dirty = true` marks it for writeback.
    /// Absent blocks are allocated in the cache (write-allocate) and counted as
    /// misses.
    pub fn write_block(&mut self, lba: u64, data: &Block, dirty: bool) -> Result<()> {
        self.stats.writes += 1;
        if let Some(&idx) = self.index.get(&lba) {
            let slot = &mut self.slots[idx];
            slot.data.copy_from_slice(data);
            if dirty && !slot.dirty {
                slot.dirty = true;
                self.dirty_count += 1;
                if self.dirty_count > self.stats.dirty_high_water {
                    self.stats.dirty_high_water = self.dirty_count;
                }
            }
            self.touch(idx);
            return Ok(());
        }
        self.stats.misses += 1;
        self.insert_block(lba, data, dirty)
    }

    /// Install a block whose durable home copy is already up to date (clean).
    pub fn install_clean(&mut self, lba: u64, data: &Block) -> Result<()> {
        if let Some(&idx) = self.index.get(&lba) {
            let slot = &mut self.slots[idx];
            if slot.dirty {
                // Should not happen: metadata blocks are never dirty in cache.
                slot.dirty = false;
                self.dirty_count -= 1;
            }
            slot.data.copy_from_slice(data);
            self.touch(idx);
            return Ok(());
        }
        self.insert_block(lba, data, false)
    }

    /// Write every dirty block to the device in ascending LBA order, then
    /// issue a device flush barrier with `tag`. The barrier is always issued,
    /// even if there was nothing dirty, so callers can rely on the flush tag.
    pub fn flush_dirty(&mut self, tag: FlushTag) -> Result<u64> {
        self.stats.flush_calls += 1;
        let mut dirty: Vec<(u64, usize)> = self
            .index
            .iter()
            .filter(|(_, &idx)| self.slots[idx].dirty)
            .map(|(&lba, &idx)| (lba, idx))
            .collect();
        dirty.sort_unstable();
        let mut written = 0u64;
        for (lba, idx) in dirty {
            let data = *self.slots[idx].data;
            self.dev.write_block(lba, &data)?;
            if self.slots[idx].dirty {
                self.slots[idx].dirty = false;
                self.dirty_count -= 1;
            }
            self.stats.blocks_written_by_flush += 1;
            written += 1;
        }
        self.dev.flush(tag)?;
        Ok(written)
    }

    /// Write back all dirty blocks and drop every cached block. Clean blocks
    /// are simply forgotten; dirty ones are written (without an extra flush)
    /// so no accepted write is lost.
    pub fn invalidate(&mut self) -> Result<()> {
        let mut dirty: Vec<(u64, usize)> = self
            .index
            .iter()
            .filter(|(_, &idx)| self.slots[idx].dirty)
            .map(|(&lba, &idx)| (lba, idx))
            .collect();
        dirty.sort_unstable();
        for (lba, idx) in dirty {
            let data = *self.slots[idx].data;
            self.dev.write_block(lba, &data)?;
            self.slots[idx].dirty = false;
            self.dirty_count -= 1;
            self.stats.blocks_written_by_eviction += 1;
        }
        self.index.clear();
        self.slots.clear();
        self.head = None;
        self.tail = None;
        self.ring.clear();
        self.hand = 0;
        self.len = 0;
        self.dirty_count = 0;
        self.stats.invalidations += 1;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::MemDevice;

    fn blk(v: u8) -> Block {
        [v; crate::device::BLOCK_SIZE]
    }

    fn cache(cap: usize, policy: CachePolicy) -> BlockCache<MemDevice> {
        BlockCache::new(MemDevice::new(64).unwrap(), cap, policy).unwrap()
    }

    #[test]
    fn read_hit_miss_and_stats() {
        let mut c = cache(4, CachePolicy::Lru);
        let a = blk(1);
        c.write_block(5, &a, false).unwrap();
        assert_eq!(c.read_block(5).unwrap(), a);
        let s = *c.stats();
        assert_eq!(s.misses, 1); // write-allocate
        assert_eq!(s.hits, 1);
        assert_eq!(s.writes, 1);
        assert_eq!(s.hit_rate(), 0.5);
        assert_eq!(c.read_block(6).unwrap(), blk(0));
        assert_eq!(c.stats().misses, 2);
        assert!(c.stats().summary().contains("hits=1"));
    }

    #[test]
    fn lru_evicts_least_recently_used() {
        let mut c = cache(2, CachePolicy::Lru);
        c.write_block(1, &blk(1), false).unwrap();
        c.write_block(2, &blk(2), false).unwrap();
        // Touch 1 so 2 becomes the least recently used.
        assert_eq!(c.read_block(1).unwrap(), blk(1));
        c.write_block(3, &blk(3), false).unwrap();
        assert!(c.contains(1));
        assert!(!c.contains(2));
        assert!(c.contains(3));
        assert_eq!(c.stats().evictions, 1);
        assert_eq!(c.len(), 2);
    }

    #[test]
    fn fifo_ignores_hits() {
        let mut c = cache(2, CachePolicy::Fifo);
        c.write_block(1, &blk(1), false).unwrap();
        c.write_block(2, &blk(2), false).unwrap();
        assert_eq!(c.read_block(1).unwrap(), blk(1));
        c.write_block(3, &blk(3), false).unwrap();
        assert!(!c.contains(1));
        assert!(c.contains(2));
        assert!(c.contains(3));
    }

    #[test]
    fn clock_gives_second_chance() {
        let mut c = cache(2, CachePolicy::Clock);
        c.write_block(1, &blk(1), false).unwrap();
        c.write_block(2, &blk(2), false).unwrap();
        // Both fresh entries have ref_bit set; one hit on 1 does not change
        // the outcome of the first eviction (both bits set -> 1 is evicted).
        assert_eq!(c.read_block(1).unwrap(), blk(1));
        c.write_block(3, &blk(3), false).unwrap();
        assert!(!c.contains(1));
        assert!(c.contains(2));
        assert!(c.contains(3));
        // Now: ring=[3,2] with hand after victim 0 -> hand points at 2.
        // Touch 2 so it gets a second chance, then touch 3 too; both set means
        // the hand at 2 clears 2, clears 3, and evicts 2.
        assert_eq!(c.read_block(2).unwrap(), blk(2));
        assert_eq!(c.read_block(3).unwrap(), blk(3));
        c.write_block(4, &blk(4), false).unwrap();
        assert!(!c.contains(2));
        assert!(c.contains(3));
        assert!(c.contains(4));
        assert_eq!(c.stats().evictions, 2);
    }

    #[test]
    fn dirty_blocks_write_back_on_eviction_and_flush() {
        let mut c = cache(2, CachePolicy::Lru);
        let a = blk(0xAA);
        let b = blk(0xBB);
        let d = blk(0xDD);
        c.write_block(1, &a, true).unwrap();
        c.write_block(2, &b, true).unwrap();
        assert_eq!(c.dirty_count(), 2);
        assert_eq!(c.stats().dirty_high_water, 2);
        // Evicting 1 writes it back immediately.
        c.write_block(3, &d, false).unwrap();
        assert_eq!(c.stats().dirty_evictions, 1);
        assert_eq!(c.stats().blocks_written_by_eviction, 1);
        assert_eq!(c.dirty_count(), 1);
        assert!(!c.is_dirty(1));
        // Dirty block 2 is flushed with a barrier.
        let n = c.flush_dirty(FlushTag::Data).unwrap();
        assert_eq!(n, 1);
        assert_eq!(c.dirty_count(), 0);
        assert_eq!(c.stats().blocks_written_by_flush, 1);
        assert_eq!(c.stats().flush_calls, 1);
        // The device counters prove the writeback reached the device.
        let dc = c.device().counters();
        assert_eq!(dc.writes, 2); // eviction of 1 + flush of 2
        assert_eq!(dc.flushes_of(FlushTag::Data), 1);
        // Device content is correct.
        let mem = c.device();
        assert_eq!(&mem.as_bytes()[4096..4100], &[0xAA; 4]);
        assert_eq!(&mem.as_bytes()[8192..8196], &[0xBB; 4]);
        // Flushing again still issues the barrier but writes nothing.
        assert_eq!(c.flush_dirty(FlushTag::Sync).unwrap(), 0);
        assert_eq!(c.device().counters().flushes, 2);
    }

    #[test]
    fn clean_install_marks_block_clean() {
        let mut c = cache(2, CachePolicy::Lru);
        c.write_block(7, &blk(1), true).unwrap();
        assert!(c.is_dirty(7));
        c.install_clean(7, &blk(9)).unwrap();
        assert!(!c.is_dirty(7));
        assert_eq!(c.dirty_count(), 0);
        assert_eq!(c.read_block(7).unwrap(), blk(9));
        c.install_clean(8, &blk(4)).unwrap();
        assert_eq!(c.read_block(8).unwrap(), blk(4));
        // install_clean on a full cache may evict a dirty victim and writes it back.
        let mut e = cache(2, CachePolicy::Lru);
        e.write_block(1, &blk(1), true).unwrap();
        e.write_block(2, &blk(2), false).unwrap();
        e.install_clean(3, &blk(3)).unwrap();
        assert_eq!(e.len(), 2);
        assert_eq!(e.stats().dirty_evictions, 1);
        assert!(!e.contains(1));
        assert!(e.contains(2) && e.contains(3));
    }

    #[test]
    fn invalidate_writes_back_dirty_and_clears() {
        let mut c = cache(4, CachePolicy::Lru);
        c.write_block(10, &blk(3), true).unwrap();
        c.write_block(11, &blk(4), false).unwrap();
        c.invalidate().unwrap();
        assert_eq!(c.len(), 0);
        assert!(!c.contains(10));
        assert_eq!(c.dirty_count(), 0);
        assert_eq!(c.stats().invalidations, 1);
        assert_eq!(c.device().counters().writes, 1);
        assert_eq!(&c.device().as_bytes()[10 * 4096..10 * 4096 + 4], &[3u8; 4]);
        // Cache still works after invalidation, and boundaries are clean.
        c.write_block(12, &blk(8), true).unwrap();
        assert_eq!(c.read_block(12).unwrap(), blk(8));
        assert_eq!(c.len(), 1);
    }

    #[test]
    fn zero_capacity_is_rejected() {
        let dev = MemDevice::new(4).unwrap();
        assert!(BlockCache::new(dev, 0, CachePolicy::Lru).is_err());
        assert_eq!(CachePolicy::parse("lru"), Some(CachePolicy::Lru));
        assert_eq!(CachePolicy::parse("FIFO"), Some(CachePolicy::Fifo));
        assert_eq!(CachePolicy::parse("clock"), Some(CachePolicy::Clock));
        assert_eq!(CachePolicy::parse("random"), None);
    }

    #[test]
    fn capacity_one_thrash_keeps_working() {
        for policy in [CachePolicy::Lru, CachePolicy::Fifo, CachePolicy::Clock] {
            let mut c = cache(1, policy);
            for i in 0..10u64 {
                c.write_block(i, &blk(i as u8), true).unwrap();
                assert_eq!(c.len(), 1);
                assert_eq!(c.read_block(i).unwrap(), blk(i as u8));
            }
            let n = c.flush_dirty(FlushTag::Data).unwrap();
            assert_eq!(n, 1);
            assert_eq!(c.stats().evictions, 9);
            assert_eq!(c.stats().dirty_evictions, 9);
        }
    }

    #[test]
    fn clock_full_ring_edge_cases() {
        // Fill and thrash CLOCK cache many times to exercise hand wrapping.
        let mut c = cache(3, CachePolicy::Clock);
        for i in 0..50u64 {
            c.write_block(i, &blk(i as u8), false).unwrap();
            // Touch the oldest cached block when possible.
            if i >= 2 && c.contains(i - 2) {
                let _ = c.read_block(i - 2).unwrap();
            }
            assert_eq!(c.len(), 3usize.min(i as usize + 1));
        }
        let s = c.stats();
        assert_eq!(s.evictions, 47);
        assert_eq!(c.len(), 3);
        // Every cached block still has correct contents.
        for lba in 0..50u64 {
            if c.contains(lba) {
                assert_eq!(c.read_block(lba).unwrap(), blk(lba as u8));
            }
        }
    }
}
