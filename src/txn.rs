//! Transaction manager: explicit states and the journal/checkpoint protocol.
//!
//! ```text
//!              begin
//!   Idle ───────────────▶ Active ──abort──▶ Aborted ──▶ Idle
//!                             │
//!                  data barrier (flush Data)
//!                             ▼
//!                        Journaling ──error──▶ Aborted ──▶ Idle
//!                             │
//!                 commit block durable (flush Commit)
//!                             ▼
//!                        Committed ──checkpoint error──▶ retry on next op/unmount
//!                             │
//!               home writes + flush(Checkpoint)
//!                             ▼
//!                       Checkpointed
//!                             │
//!          JSB reset write + flush(JournalReset)
//!                             ▼
//!                           Idle (journal clean; overlay installed in cache)
//! ```
//!
//! The functions in this module implement the protocol steps without owning
//! the overlay; the filesystem calls them with its cache, layout and journal
//! state. See `docs/transaction-model.md` for the crash-point table.

use crate::cache::BlockCache;
use crate::device::{Block, BlockDevice, FlushTag};
use crate::error::{Error, Result};
use crate::format::Layout;
use crate::journal::{self, JournalSuperblock};
use crate::meta::Overlay;

/// Explicit transaction states.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TxnState {
    /// No transaction in flight; the journal is clean.
    Idle,
    /// Building the overlay; nothing has been written for this transaction.
    Active,
    /// Metadata is being written to the journal log (before the commit barrier).
    Journaling,
    /// The commit block is durable; the transaction survives a crash and must
    /// be checkpointed to home locations.
    Committed,
    /// Home locations were written and flushed; the journal reset is pending.
    Checkpointed,
    /// The transaction failed before the commit point; the overlay is discarded.
    Aborted,
}

impl TxnState {
    pub fn name(self) -> &'static str {
        match self {
            TxnState::Idle => "idle",
            TxnState::Active => "active",
            TxnState::Journaling => "journaling",
            TxnState::Committed => "committed",
            TxnState::Checkpointed => "checkpointed",
            TxnState::Aborted => "aborted",
        }
    }
}

/// Cumulative transaction counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TxnStats {
    /// Transactions that reached the commit point.
    pub committed: u64,
    /// Transactions aborted before the commit point (or whose commit barrier failed).
    pub aborted: u64,
    /// Metadata blocks written to the journal log.
    pub blocks_journaled: u64,
    /// Metadata blocks written to home locations during checkpoints.
    pub blocks_checkpointed: u64,
    /// Commit attempts rejected because the journal was too small.
    pub journal_full: u64,
    /// Checkpoint/reset retries after a post-commit device error.
    pub checkpoint_retries: u64,
}

fn overlay_entries(overlay: &Overlay) -> Vec<(u32, &Block)> {
    overlay.iter().collect()
}

fn validate_overlay(overlay: &Overlay, layout: &Layout) -> Result<()> {
    for (lba, _) in overlay.iter() {
        if u64::from(lba) >= layout.total_blocks {
            return Err(Error::Corrupt(format!(
                "transaction overlay references block {lba} outside device of {} blocks",
                layout.total_blocks
            )));
        }
    }
    Ok(())
}

/// Steps 1 and 2 of the commit protocol: the data barrier and the journal
/// write ending in the commit barrier.
///
/// On `Ok(seq)` the transaction is **committed**: the commit block for
/// sequence number `seq` is durable. The journal superblock is not yet reset.
/// On `Err`, the caller must treat the transaction as aborted and drop the
/// overlay, unless the error is returned by the commit barrier itself, in
/// which case the transaction may or may not have become durable (the caller
/// still reports failure and discards its in-memory state).
pub fn prepare_commit<D: BlockDevice>(
    cache: &mut BlockCache<D>,
    layout: &Layout,
    journal: &JournalSuperblock,
    stats: &mut TxnStats,
    state: &mut TxnState,
    overlay: &Overlay,
) -> Result<u64> {
    debug_assert!(matches!(*state, TxnState::Active | TxnState::Idle));
    validate_overlay(overlay, layout)?;

    // Step 1 — data barrier: every dirty data block reaches its home
    // location before any metadata referencing it can become durable.
    let seq = journal.seq_start;
    *state = TxnState::Journaling;
    cache.flush_dirty(FlushTag::Data)?;

    // Step 2 — journal write: descriptor(s) + metadata data + commit block.
    let entries = overlay_entries(overlay);
    let written =
        match journal::write_transaction(cache.device_mut(), layout, journal, seq, &entries) {
            Ok(n) => n,
            Err(e @ Error::JournalFull { .. }) => {
                stats.journal_full += 1;
                return Err(e);
            }
            Err(e) => return Err(e),
        };
    debug_assert!(written > 0);
    stats.blocks_journaled += entries.len() as u64;

    // Commit barrier: once this flush succeeds the transaction is durable.
    cache.device_mut().flush(FlushTag::Commit)?;
    *state = TxnState::Committed;
    stats.committed += 1;
    Ok(seq)
}

/// Steps 3 and 4: checkpoint the overlay to its home locations and reset the
/// journal superblock so the transaction is no longer pending.
///
/// Safe to call repeatedly for the same `(seq, overlay)` after a device error;
/// both the home writes and the journal reset are idempotent.
///
/// On success the in-memory `journal` reflects the clean post-transaction
/// state. On failure the transaction remains committed in the journal and
/// the caller must retry later.
pub fn checkpoint_and_reset<D: BlockDevice>(
    cache: &mut BlockCache<D>,
    layout: &Layout,
    journal: &mut JournalSuperblock,
    stats: &mut TxnStats,
    state: &mut TxnState,
    seq: u64,
    overlay: &Overlay,
) -> Result<()> {
    validate_overlay(overlay, layout)?;
    // Step 3 — checkpoint: copy metadata to home locations, then flush.
    for (lba, data) in overlay.iter() {
        cache.device_mut().write_block(u64::from(lba), data)?;
        stats.blocks_checkpointed += 1;
    }
    cache.device_mut().flush(FlushTag::Checkpoint)?;
    *state = TxnState::Checkpointed;

    // Step 4 — journal reset: mark the log empty and advance the sequence.
    // Both journal-superblock slots are written so a torn write of one slot
    // still leaves the other valid.
    let clean = JournalSuperblock::clean_after(layout.journal_blocks, seq);
    journal::write_journal_superblock(cache.device_mut(), layout, &clean)?;
    cache.device_mut().flush(FlushTag::JournalReset)?;
    *journal = clean;
    Ok(())
}

/// Map a protocol error after the commit point into the dedicated error.
pub fn committed_not_checkpointed(e: Error) -> Error {
    Error::CommittedNotCheckpointed(e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::CachePolicy;
    use crate::device::MemDevice;
    use crate::format::{plan_superblock, FormatOptions};

    fn setup() -> (
        BlockCache<MemDevice>,
        Layout,
        JournalSuperblock,
        TxnStats,
        TxnState,
    ) {
        let sb = plan_superblock(&FormatOptions::new(2).unwrap()).unwrap();
        let layout = sb.validate(512).unwrap();
        let mut dev = MemDevice::new(512).unwrap();
        let jsb = JournalSuperblock::initial(layout.journal_blocks);
        journal::write_journal_superblock(&mut dev, &layout, &jsb).unwrap();
        dev.flush(FlushTag::Manual).unwrap();
        let cache = BlockCache::new(dev, 16, CachePolicy::Lru).unwrap();
        (cache, layout, jsb, TxnStats::default(), TxnState::Active)
    }

    fn block(v: u8) -> Block {
        [v; crate::device::BLOCK_SIZE]
    }

    #[test]
    fn happy_path_end_to_end() {
        let (mut cache, layout, jsb0, mut stats, mut state) = setup();
        let mut ov = Overlay::new();
        let home = layout.data_start as u32 + 3;
        ov.put(home, &block(0x5A));
        // A dirty data block unrelated to the overlay must be flushed first.
        cache.write_block(77, &block(0x11), true).unwrap();
        let seq = prepare_commit(&mut cache, &layout, &jsb0, &mut stats, &mut state, &ov).unwrap();
        assert_eq!(seq, 1);
        assert_eq!(state, TxnState::Committed);
        assert_eq!(stats.committed, 1);
        assert_eq!(stats.blocks_journaled, 1);
        assert_eq!(cache.dirty_count(), 0, "data barrier flushed dirty data");
        let c = cache.device().counters();
        assert!(c.flushes_of(FlushTag::Data) >= 1);
        assert_eq!(c.flushes_of(FlushTag::Commit), 1);
        let mut jsb = jsb0.clone();
        checkpoint_and_reset(
            &mut cache, &layout, &mut jsb, &mut stats, &mut state, seq, &ov,
        )
        .unwrap();
        assert_eq!(state, TxnState::Checkpointed);
        assert_eq!(
            jsb,
            JournalSuperblock::clean_after(layout.journal_blocks, 1)
        );
        assert_eq!(jsb.seq_start, 2);
        assert_eq!(stats.blocks_checkpointed, 1);
        // Home block now carries the journaled content.
        let mut r = block(0);
        cache
            .device_mut()
            .read_block(u64::from(home), &mut r)
            .unwrap();
        assert_eq!(r, block(0x5A));
        // Data block 77 was written to the device by the data barrier.
        cache.device_mut().read_block(77, &mut r).unwrap();
        assert_eq!(r, block(0x11));
        // Journal log now holds a complete committed record.
        let scan = journal::scan_log(cache.device_mut(), &layout, &jsb0).unwrap();
        assert_eq!(scan.txns.len(), 1);
        assert_eq!(scan.txns[0].seq, 1);
        // Idempotent checkpoint retry: repeated checkpointing yields the same state.
        let before = cache.device().counters();
        checkpoint_and_reset(
            &mut cache, &layout, &mut jsb, &mut stats, &mut state, seq, &ov,
        )
        .unwrap();
        assert!(cache.device().counters().writes > before.writes);
        assert_eq!(jsb.seq_start, 2);
    }

    #[test]
    fn journal_full_aborts_without_touching_home() {
        let (mut cache, layout, jsb0, mut stats, mut state) = setup();
        // Capacity is journal_blocks-1; build an overlay one block too large.
        let too_big = (layout.journal_blocks as usize) + 4;
        let mut ov = Overlay::new();
        for i in 0..too_big {
            ov.put(layout.data_start as u32 + i as u32, &block(i as u8));
        }
        assert!(too_big < layout.data_blocks() as usize);
        let err =
            prepare_commit(&mut cache, &layout, &jsb0, &mut stats, &mut state, &ov).unwrap_err();
        assert!(matches!(err, Error::JournalFull { .. }));
        assert_eq!(stats.journal_full, 1);
        assert_eq!(stats.committed, 0);
        assert_eq!(state, TxnState::Journaling);
        // Home blocks were never written.
        let mut r = block(0);
        for i in 0..4 {
            cache
                .device_mut()
                .read_block(layout.data_start + i, &mut r)
                .unwrap();
            assert_eq!(r, block(0));
        }
        // Journal scan finds no complete transaction.
        let scan = journal::scan_log(cache.device_mut(), &layout, &jsb0).unwrap();
        assert!(scan.txns.is_empty());
    }

    #[test]
    fn state_names_and_error_mapping() {
        assert_eq!(TxnState::Idle.name(), "idle");
        assert_eq!(TxnState::Active.name(), "active");
        assert_eq!(TxnState::Journaling.name(), "journaling");
        assert_eq!(TxnState::Committed.name(), "committed");
        assert_eq!(TxnState::Checkpointed.name(), "checkpointed");
        assert_eq!(TxnState::Aborted.name(), "aborted");
        let e = committed_not_checkpointed(Error::Io("disk gone".into()));
        assert!(matches!(e, Error::CommittedNotCheckpointed(_)));
        assert!(e.to_string().contains("disk gone"));
    }

    #[test]
    fn out_of_range_overlay_is_rejected_before_writing() {
        let (mut cache, layout, jsb0, mut stats, mut state) = setup();
        let mut ov = Overlay::new();
        ov.put(u32::MAX, &block(1));
        let err =
            prepare_commit(&mut cache, &layout, &jsb0, &mut stats, &mut state, &ov).unwrap_err();
        assert!(matches!(err, Error::Corrupt(_)));
        assert_eq!(cache.device().counters().writes, 2); // only the two JSB slots from setup
    }
}
