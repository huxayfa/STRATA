//! Deterministic crash-injection harness.
//!
//! # Model
//!
//! A workload runs inside a filesystem mounted on a [`RecordingDevice`]. The
//! recording wrapper logs every block write (with its full 4096-byte payload)
//! and every flush barrier (with its [`FlushTag`]). Reads, timing and host
//! scheduling are not part of the log, so every crash case is reproducible from
//! the log plus a [`CrashModel`].
//!
//! A crash image is produced from the formatted baseline image by replaying a
//! prefix of the log under one explicit persistence assumption:
//!
//! * [`CrashModel::Prefix`] — every write issued before `cut` reaches the
//!   device, in order, with no tearing. (`cut = 0` is a crash before the first
//!   operation; `cut = ops.len()` is a crash after the last one.)
//! * [`CrashModel::Ordered`] — every write before the last completed flush
//!   before `cut` is durable; of the unflushed writes that follow that flush
//!   (all *before* `cut`), only the first `keep` are durable. This models a
//!   device that does not reorder writes but may lose a suffix of its
//!   write-back cache after a barrier.
//! * [`CrashModel::Torn`] — every write before operation `op` is durable, and
//!   the write at `op` is torn after `bytes` bytes (the remainder of the block
//!   keeps its old contents). If `op` is a flush, the flush simply did not
//!   happen.
//! * [`CrashModel::Reordered`] — writes before the last completed flush
//!   before `cut` are durable; the unflushed writes after that flush are
//!   shuffled with a seeded PRNG and each is kept with probability 1/2. This
//!   models arbitrary reordering and loss of unflushed write-back data. It
//!   respects completed flush barriers (writes before a completed flush are
//!   never dropped).
//!
//! Flush completion is assumed for a flush op strictly before `cut` (or before
//! `op` in the torn model). In particular a crash at `cut` equal to the index
//! of `Flush(Commit)` happens *before* that flush completes; the commit is then
//! durable only if its journal record happens to be fully persisted (which the
//! oracle allows for).
//!
//! # Oracle
//!
//! The clean (uncrashed) run yields one snapshot after every completed
//! transaction: `snapshots[k]` is the image after the journal reset of
//! transaction `k`, with `snapshots[0]` the formatted baseline.
//!
//! For a crash image the expected committed index `k` is the larger of
//! (a) the number of commit flushes strictly before the crash, and (b) the
//! highest sequence number of a complete, CRC-valid pending journal record in
//! the crash image. Pending journal records are replayed by recovery, so (b)
//! covers the case where a complete record reached the device before its commit
//! flush completed.
//!
//! After recovery the harness requires:
//!
//! 1. recovery (opening the filesystem) succeeds;
//! 2. `fsck` reports no errors (no leaked, duplicated, dangling or corrupt
//!    metadata);
//! 3. every metadata block matches `snapshots[k]` exactly — superblock and
//!    backup, reserved block, bitmaps, inode table, journal superblocks,
//!    directory blocks and indirect blocks. Journal log blocks are ignored
//!    after recovery (they are stale once the journal is reset);
//! 4. every allocated data block referenced by `snapshots[k]` matches, except
//!    data blocks written in the data phase of a transaction *later* than `k`
//!    (an in-flight transaction may have overwritten an existing file block,
//!    and data blocks are not checksummed or journaled); free blocks are
//!    ignored.
//!
//! The harness never touches real disks: all images are in-memory devices.

use std::collections::HashSet;

use crate::cache::CachePolicy;
use crate::device::{Block, BlockDevice, DeviceCounters, FlushTag, MemDevice, BLOCK_SIZE};
use crate::error::{Error, Result};
use crate::format::{FormatOptions, Layout, Superblock};
use crate::fs::{mkfs, Fs, MountOptions};
use crate::fsck;
use crate::inode::{self, Inode, INODES_PER_BLOCK, INODE_SIZE};
use crate::journal;
use crate::util::SplitMix64;

// ---------------------------------------------------------------------------
// RecordingDevice
// ---------------------------------------------------------------------------

/// One recorded device operation.
///
/// Full 4096-byte payloads are stored inline: boxing each payload would add an
/// allocation per write for a small enum-size reduction, a poor trade here.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpKind {
    Write { lba: u64, data: Block },
    Flush(FlushTag),
}

/// A recorded write or flush with its position in the operation stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordedOp {
    pub index: usize,
    pub kind: OpKind,
}

/// Wrapper that logs every write (including full block data) and flush while
/// forwarding operations to the inner device. Reads are forwarded but not
/// logged as crash points.
pub struct RecordingDevice<D: BlockDevice> {
    inner: D,
    ops: Vec<RecordedOp>,
}

impl<D: BlockDevice> RecordingDevice<D> {
    pub fn new(inner: D) -> Self {
        Self {
            inner,
            ops: Vec::new(),
        }
    }

    /// The recorded write/flush operations in issue order.
    pub fn ops(&self) -> &[RecordedOp] {
        &self.ops
    }

    /// Consume the wrapper and return the inner device.
    pub fn into_inner(self) -> D {
        self.inner
    }

    pub fn inner(&self) -> &D {
        &self.inner
    }

    pub fn inner_mut(&mut self) -> &mut D {
        &mut self.inner
    }

    /// Drop the recorded log (counters keep accumulating).
    pub fn clear_ops(&mut self) {
        self.ops.clear();
    }
}

impl<D: BlockDevice> BlockDevice for RecordingDevice<D> {
    fn block_count(&self) -> u64 {
        self.inner.block_count()
    }

    fn read_block(&mut self, lba: u64, buf: &mut Block) -> Result<()> {
        self.inner.read_block(lba, buf)
    }

    fn write_block(&mut self, lba: u64, data: &Block) -> Result<()> {
        let r = self.inner.write_block(lba, data);
        if r.is_ok() {
            let index = self.ops.len();
            self.ops.push(RecordedOp {
                index,
                kind: OpKind::Write { lba, data: *data },
            });
        }
        r
    }

    fn flush(&mut self, tag: FlushTag) -> Result<()> {
        let r = self.inner.flush(tag);
        if r.is_ok() {
            let index = self.ops.len();
            self.ops.push(RecordedOp {
                index,
                kind: OpKind::Flush(tag),
            });
        }
        r
    }

    fn counters(&self) -> DeviceCounters {
        self.inner.counters()
    }
}

// ---------------------------------------------------------------------------
// Persistence models
// ---------------------------------------------------------------------------

/// Explicit persistence assumption for one crash case.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CrashModel {
    /// All writes with op index `< cut` are durable, in order.
    Prefix { cut: usize },
    /// All writes before the last flush before `cut` are durable, plus the
    /// first `keep` writes after that flush and before `cut`.
    Ordered { cut: usize, keep: usize },
    /// Crash during operation `op`: all earlier writes durable, write at `op`
    /// (if it is a write) torn after `bytes` bytes.
    Torn { op: usize, bytes: usize },
    /// Flushed writes durable; unflushed writes after the last flush before
    /// `cut` shuffled and kept with probability 1/2 (seeded).
    Reordered { cut: usize, seed: u64 },
}

impl CrashModel {
    /// Short model name used in reports.
    pub fn name(&self) -> &'static str {
        match self {
            CrashModel::Prefix { .. } => "ordered_prefix",
            CrashModel::Ordered { .. } => "ordered_suffix_loss",
            CrashModel::Torn { .. } => "torn",
            CrashModel::Reordered { .. } => "reordered",
        }
    }

    /// Operations with index `< flush_cut` have completed their flushes.
    pub fn flush_cut(&self) -> usize {
        match self {
            CrashModel::Prefix { cut }
            | CrashModel::Ordered { cut, .. }
            | CrashModel::Reordered { cut, .. } => *cut,
            CrashModel::Torn { op, .. } => *op,
        }
    }

    /// Operations with index `< write_cut` may have written data.
    pub fn write_cut(&self) -> usize {
        match self {
            CrashModel::Prefix { cut }
            | CrashModel::Ordered { cut, .. }
            | CrashModel::Reordered { cut, .. } => *cut,
            CrashModel::Torn { op, .. } => op.saturating_add(1),
        }
    }

    pub fn describe(&self) -> String {
        match self {
            CrashModel::Prefix { cut } => format!("prefix(cut={cut})"),
            CrashModel::Ordered { cut, keep } => format!("ordered(cut={cut},keep={keep})"),
            CrashModel::Torn { op, bytes } => format!("torn(op={op},bytes={bytes})"),
            CrashModel::Reordered { cut, seed } => format!("reordered(cut={cut},seed={seed})"),
        }
    }
}

fn out_of_range(msg: impl Into<String>) -> Error {
    Error::OutOfRange(msg.into())
}

fn last_flush_before(ops: &[RecordedOp], cut: usize) -> Option<usize> {
    (0..cut.min(ops.len()))
        .rev()
        .find(|&i| matches!(ops[i].kind, OpKind::Flush(_)))
}

fn apply_write(img: &mut MemDevice, lba: u64, data: &Block) -> Result<()> {
    img.write_block(lba, data)
}

/// Replay the log prefix selected by `model` onto a copy of `base`.
pub fn simulate_crash(
    base: &MemDevice,
    ops: &[RecordedOp],
    model: &CrashModel,
) -> Result<MemDevice> {
    let len = ops.len();
    let mut img = base.clone();
    match model {
        CrashModel::Prefix { cut } => {
            if *cut > len {
                return Err(out_of_range(format!(
                    "prefix cut {cut} exceeds op count {len}"
                )));
            }
            for op in &ops[..*cut] {
                if let OpKind::Write { lba, data } = &op.kind {
                    apply_write(&mut img, *lba, data)?;
                }
            }
        }
        CrashModel::Ordered { cut, keep } => {
            if *cut > len {
                return Err(out_of_range(format!(
                    "ordered cut {cut} exceeds op count {len}"
                )));
            }
            let f = last_flush_before(ops, *cut);
            let start = f.map(|i| i + 1).unwrap_or(0);
            for op in &ops[..start] {
                if let OpKind::Write { lba, data } = &op.kind {
                    apply_write(&mut img, *lba, data)?;
                }
            }
            let unflushed: Vec<&RecordedOp> = ops[start..*cut]
                .iter()
                .filter(|o| matches!(o.kind, OpKind::Write { .. }))
                .collect();
            if *keep > unflushed.len() {
                return Err(out_of_range(format!(
                    "ordered keep {keep} exceeds {} unflushed write(s) before cut {cut}",
                    unflushed.len()
                )));
            }
            for op in unflushed.iter().take(*keep) {
                if let OpKind::Write { lba, data } = &op.kind {
                    apply_write(&mut img, *lba, data)?;
                }
            }
        }
        CrashModel::Torn { op, bytes } => {
            if *op > len || (*op == len && *bytes > 0) {
                return Err(out_of_range(format!(
                    "torn op {op} outside op log of {len}"
                )));
            }
            if *bytes > BLOCK_SIZE {
                return Err(out_of_range(format!(
                    "torn bytes {bytes} exceeds block size {BLOCK_SIZE}"
                )));
            }
            for rec in &ops[..*op] {
                if let OpKind::Write { lba, data } = &rec.kind {
                    apply_write(&mut img, *lba, data)?;
                }
            }
            if *op < len {
                if let OpKind::Write { lba, data } = &ops[*op].kind {
                    let mut old = [0u8; BLOCK_SIZE];
                    img.read_block(*lba, &mut old)?;
                    let n = (*bytes).min(BLOCK_SIZE);
                    old[..n].copy_from_slice(&data[..n]);
                    img.write_block(*lba, &old)?;
                }
                // A torn flush is simply not performed.
            }
        }
        CrashModel::Reordered { cut, seed } => {
            if *cut > len {
                return Err(out_of_range(format!(
                    "reordered cut {cut} exceeds op count {len}"
                )));
            }
            let f = last_flush_before(ops, *cut);
            let start = f.map(|i| i + 1).unwrap_or(0);
            for op in &ops[..start] {
                if let OpKind::Write { lba, data } = &op.kind {
                    apply_write(&mut img, *lba, data)?;
                }
            }
            let mut unflushed: Vec<(u64, Block)> = ops[start..*cut]
                .iter()
                .filter_map(|o| match &o.kind {
                    OpKind::Write { lba, data } => Some((*lba, *data)),
                    OpKind::Flush(_) => None,
                })
                .collect();
            let mut rng = SplitMix64::new(seed.wrapping_add(0x9E37_79B9_7F4A_7C15));
            rng.shuffle(&mut unflushed);
            for (lba, data) in unflushed {
                if rng.chance(1, 2) {
                    apply_write(&mut img, lba, &data)?;
                }
            }
        }
    }
    Ok(img)
}

// ---------------------------------------------------------------------------
// Transaction phases and clean-run snapshots
// ---------------------------------------------------------------------------

/// Role of an operation within its transaction, derived from the flush tags
/// emitted by the commit protocol.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// Before `Flush(Data)`: dirty file data blocks written to home locations.
    Data,
    /// Between `Flush(Data)` and `Flush(Commit)`: journal records.
    Journal,
    /// Between `Flush(Commit)` and `Flush(Checkpoint)`: journaled metadata
    /// written to home locations.
    Checkpoint,
    /// Between `Flush(Checkpoint)` and `Flush(JournalReset)`: the reset of the
    /// journal superblocks.
    Reset,
}

/// Per-operation annotation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OpAnnotation {
    /// 1-based transaction number relative to the start of the run.
    pub txn: usize,
    pub phase: Phase,
}

/// Derive transaction numbers and phases from a recorded op log.
///
/// The protocol emits, per transaction: optional data writes,
/// `flush(Data)`, journal writes, `flush(Commit)`, optional checkpoint writes,
/// `flush(Checkpoint)`, journal-superblock reset writes,
/// `flush(JournalReset)`. Other tags (`Sync`, `Unmount`, `Manual`) leave the
/// current phase unchanged.
pub fn annotate_ops(ops: &[RecordedOp]) -> Vec<OpAnnotation> {
    let mut out = Vec::with_capacity(ops.len());
    let mut txn = 1usize;
    let mut phase = Phase::Data;
    for op in ops {
        out.push(OpAnnotation { txn, phase });
        if let OpKind::Flush(tag) = op.kind {
            match tag {
                FlushTag::Data => phase = Phase::Journal,
                FlushTag::Commit => phase = Phase::Checkpoint,
                FlushTag::Checkpoint => phase = Phase::Reset,
                FlushTag::JournalReset => {
                    txn += 1;
                    phase = Phase::Data;
                }
                _ => {}
            }
        }
    }
    out
}

/// Result of a clean (no crash) run of a workload on a recording device.
pub struct CleanRun {
    /// Formatted baseline image (transaction 0).
    pub base: MemDevice,
    /// Recorded operations after the baseline.
    pub ops: Vec<RecordedOp>,
    /// `snapshots[k]` is the image after `k` completed transactions.
    pub snapshots: Vec<MemDevice>,
    /// Number of completed transactions.
    pub txns: usize,
    /// Journal `seq_start` at the baseline (normally 1).
    pub base_seq_start: u64,
}

impl CleanRun {
    pub fn annotations(&self) -> Vec<OpAnnotation> {
        annotate_ops(&self.ops)
    }

    pub fn commit_flushes(&self) -> Vec<usize> {
        self.ops
            .iter()
            .filter_map(|o| match o.kind {
                OpKind::Flush(FlushTag::Commit) => Some(o.index),
                _ => None,
            })
            .collect()
    }
}

fn read_layout(dev: &mut MemDevice) -> Result<Layout> {
    let mut buf = [0u8; BLOCK_SIZE];
    dev.read_block(0, &mut buf)?;
    let sb = Superblock::decode(&buf)?;
    sb.validate(dev.block_count())
}

/// Run `job` on a filesystem mounted over a recording wrapper on a copy of
/// `base`. The workload must not unmount the filesystem itself. Returns the
/// recorded log and per-transaction snapshots.
pub fn run_clean<F>(base: MemDevice, job: F) -> Result<CleanRun>
where
    F: FnOnce(&mut Fs<RecordingDevice<MemDevice>>) -> Result<()>,
{
    let base_seq_start = {
        let mut b = base.clone();
        let layout = read_layout(&mut b)?;
        journal::read_journal_superblock(&mut b, &layout)?.seq_start
    };
    let rec = RecordingDevice::new(base.clone());
    let opts = MountOptions {
        cache_blocks: 64,
        cache_policy: CachePolicy::Lru,
        replay: true,
        clock: crate::fs::Clock::Fixed(1000),
    };
    let mut fs = Fs::open(rec, opts)?;
    job(&mut fs)?;
    let rec = fs.unmount()?;
    let ops = rec.ops().to_vec();

    // Replay the log on the baseline to build snapshots at every journal reset.
    let mut img = base.clone();
    let mut snapshots = vec![base.clone()];
    for op in &ops {
        match &op.kind {
            OpKind::Write { lba, data } => {
                img.write_block(*lba, data)?;
            }
            OpKind::Flush(FlushTag::JournalReset) => snapshots.push(img.clone()),
            OpKind::Flush(_) => {}
        }
    }
    let txns = snapshots.len() - 1;
    let commits = ops
        .iter()
        .filter(|o| matches!(o.kind, OpKind::Flush(FlushTag::Commit)))
        .count();
    if commits != txns {
        return Err(Error::Corrupt(format!(
            "clean run recorded {commits} commit flush(es) but {txns} journal reset(s)"
        )));
    }
    Ok(CleanRun {
        base,
        ops,
        snapshots,
        txns,
        base_seq_start,
    })
}

// ---------------------------------------------------------------------------
// Snapshot comparison
// ---------------------------------------------------------------------------

fn block_bit(bytes: &[u8], bit: u64) -> bool {
    let byte = (bit / 8) as usize;
    byte < bytes.len() && (bytes[byte] >> (bit % 8)) & 1 != 0
}

fn read_bitmaps(snap: &mut MemDevice, layout: &Layout) -> Result<(Vec<u8>, Vec<u8>)> {
    let mut bbm = Vec::with_capacity((layout.block_bitmap_blocks as usize) * BLOCK_SIZE);
    for i in 0..layout.block_bitmap_blocks {
        let mut buf = [0u8; BLOCK_SIZE];
        snap.read_block(layout.block_bitmap_start + i, &mut buf)?;
        bbm.extend_from_slice(&buf);
    }
    let mut ibm = Vec::with_capacity((layout.inode_bitmap_blocks as usize) * BLOCK_SIZE);
    for i in 0..layout.inode_bitmap_blocks {
        let mut buf = [0u8; BLOCK_SIZE];
        snap.read_block(layout.inode_bitmap_start + i, &mut buf)?;
        ibm.extend_from_slice(&buf);
    }
    Ok((bbm, ibm))
}

/// Collect the sets of data-range blocks used as metadata (directory data and
/// indirect blocks) and as regular-file data in `snap`.
fn classify_snapshot_blocks(
    snap: &mut MemDevice,
    layout: &Layout,
) -> Result<(HashSet<u64>, HashSet<u64>)> {
    let (_bbm, ibm) = read_bitmaps(snap, layout)?;
    let mut meta_extra: HashSet<u64> = HashSet::new();
    let mut file_data: HashSet<u64> = HashSet::new();
    let mut cached_idx: Option<u64> = None;
    let mut cached = [0u8; BLOCK_SIZE];
    for ino in 1..layout.inode_count {
        if !block_bit(&ibm, ino) {
            continue;
        }
        let idx = (ino - 1) / INODES_PER_BLOCK as u64;
        if cached_idx != Some(idx) {
            snap.read_block(layout.inode_table_start + idx, &mut cached)?;
            cached_idx = Some(idx);
        }
        let slot = ((ino - 1) as usize) % INODES_PER_BLOCK;
        let raw = &cached[slot * INODE_SIZE..(slot + 1) * INODE_SIZE];
        let Some(inode) = Inode::decode(raw)? else {
            continue;
        };
        let is_dir = inode.is_dir();
        let add_data = |p: u32, meta_extra: &mut HashSet<u64>, file_data: &mut HashSet<u64>| {
            if p != 0 {
                if is_dir {
                    meta_extra.insert(u64::from(p));
                } else {
                    file_data.insert(u64::from(p));
                }
            }
        };
        for &p in &inode.direct {
            add_data(p, &mut meta_extra, &mut file_data);
        }
        if inode.indirect != 0 {
            meta_extra.insert(u64::from(inode.indirect));
            let mut blk = [0u8; BLOCK_SIZE];
            snap.read_block(u64::from(inode.indirect), &mut blk)?;
            for j in 0..inode::INDIRECT_PTRS {
                let p = crate::codec::get_u32(&blk, j * 4).unwrap_or(0);
                add_data(p, &mut meta_extra, &mut file_data);
            }
        }
        if inode.double != 0 {
            meta_extra.insert(u64::from(inode.double));
            let mut dblk = [0u8; BLOCK_SIZE];
            snap.read_block(u64::from(inode.double), &mut dblk)?;
            for k in 0..inode::INDIRECT_PTRS {
                let s = crate::codec::get_u32(&dblk, k * 4).unwrap_or(0);
                if s == 0 {
                    continue;
                }
                meta_extra.insert(u64::from(s));
                let mut sblk = [0u8; BLOCK_SIZE];
                snap.read_block(u64::from(s), &mut sblk)?;
                for j in 0..inode::INDIRECT_PTRS {
                    let p = crate::codec::get_u32(&sblk, j * 4).unwrap_or(0);
                    add_data(p, &mut meta_extra, &mut file_data);
                }
            }
        }
    }
    // Metadata classification wins if a block somehow appears in both sets;
    // a clean snapshot never has such aliasing.
    for lba in &meta_extra {
        file_data.remove(lba);
    }
    Ok((meta_extra, file_data))
}

/// Outcome of comparing a recovered image with an expected snapshot.
pub fn compare_snapshot(
    snap: &mut MemDevice,
    recovered: &mut MemDevice,
    tainted_data_blocks: &HashSet<u64>,
    layout: &Layout,
) -> std::result::Result<(), String> {
    if snap.block_count() != recovered.block_count() {
        return Err(format!(
            "block count differs: snapshot {} vs recovered {}",
            snap.block_count(),
            recovered.block_count()
        ));
    }
    let (meta_extra, file_data) = classify_snapshot_blocks(snap, layout)
        .map_err(|e| format!("classifying snapshot failed: {e}"))?;
    let log_skip_start = layout.journal_start + journal::JSB_SLOTS;
    let log_skip_end = layout.journal_start + layout.journal_blocks;
    let mut a = [0u8; BLOCK_SIZE];
    let mut b = [0u8; BLOCK_SIZE];
    for lba in 0..=layout.backup_sb {
        if lba >= log_skip_start && lba < log_skip_end {
            continue;
        }
        let is_meta =
            lba < layout.data_start || lba == layout.backup_sb || meta_extra.contains(&lba);
        let is_file_data = !is_meta && file_data.contains(&lba);
        if !is_meta && !is_file_data {
            continue; // free block: content irrelevant
        }
        if is_file_data && tainted_data_blocks.contains(&lba) {
            continue; // in-flight data write may be old/new/torn
        }
        snap.read_block(lba, &mut a)
            .map_err(|e| format!("snapshot read {lba}: {e}"))?;
        recovered
            .read_block(lba, &mut b)
            .map_err(|e| format!("recovered read {lba}: {e}"))?;
        if a != b {
            let diff = a
                .iter()
                .zip(b.iter())
                .position(|(x, y)| x != y)
                .unwrap_or(0);
            let kind = if is_meta { "metadata" } else { "file data" };
            return Err(format!(
                "{kind} block {lba} differs from expected snapshot at byte {diff} (expected {:#04x}, got {:#04x})",
                a[diff], b[diff]
            ));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Verifying one crash case
// ---------------------------------------------------------------------------

/// Result of one crash case.
#[derive(Clone, Debug)]
pub struct CrashOutcome {
    pub model: CrashModel,
    /// Snapshot index expected after recovery.
    pub expected_snapshot: usize,
    /// `fsck` error count on the recovered image (0 when recovery failed
    /// before fsck ran).
    pub fsck_errors: usize,
    pub passed: bool,
    pub failure: Option<String>,
}

impl CrashOutcome {
    fn fail(
        model: CrashModel,
        expected_snapshot: usize,
        fsck_errors: usize,
        msg: impl Into<String>,
    ) -> Self {
        Self {
            model,
            expected_snapshot,
            fsck_errors,
            passed: false,
            failure: Some(msg.into()),
        }
    }
}

fn tainted_blocks(
    ops: &[RecordedOp],
    ann: &[OpAnnotation],
    model: &CrashModel,
    expected_k: usize,
) -> HashSet<u64> {
    let mut set = HashSet::new();
    let bound = model.write_cut().min(ops.len());
    for (i, op) in ops.iter().enumerate().take(bound) {
        if let OpKind::Write { lba, .. } = &op.kind {
            let a = ann[i];
            if a.phase == Phase::Data && a.txn > expected_k {
                set.insert(*lba);
            }
        }
    }
    set
}

/// Simulate one crash model, recover the image through the public mount path,
/// run `fsck`, and compare with the expected clean snapshot.
pub fn verify_crash(run: &CleanRun, model: &CrashModel) -> CrashOutcome {
    // 1. Crash image.
    let crash = match simulate_crash(&run.base, &run.ops, model) {
        Ok(img) => img,
        Err(e) => {
            return CrashOutcome::fail(model.clone(), 0, 0, format!("crash simulation error: {e}"))
        }
    };

    // 2. Determine expected committed index.
    let layout = match read_layout(&mut run.base.clone()) {
        Ok(l) => l,
        Err(e) => {
            return CrashOutcome::fail(model.clone(), 0, 0, format!("base layout error: {e}"))
        }
    };
    let flush_cut = model.flush_cut().min(run.ops.len());
    let k_base = run
        .ops
        .iter()
        .take(flush_cut)
        .filter(|o| matches!(o.kind, OpKind::Flush(FlushTag::Commit)))
        .count();

    // Scan the crash image's journal *before* recovery. Pending committed
    // records there will be replayed and therefore define the resulting state.
    let mut pre = crash.clone();
    let pending_rel = match journal::read_journal_superblock(&mut pre, &layout) {
        Err(e) => {
            return CrashOutcome::fail(
                model.clone(),
                k_base,
                0,
                format!("journal superblock unreadable before recovery: {e}"),
            )
        }
        Ok(jsb) => match journal::scan_log(&mut pre, &layout, &jsb) {
            Err(e) => {
                return CrashOutcome::fail(
                    model.clone(),
                    k_base,
                    0,
                    format!("journal scan failed before recovery: {e}"),
                )
            }
            Ok(scan) => scan
                .txns
                .last()
                .map(|t| {
                    if t.seq < run.base_seq_start {
                        0usize
                    } else {
                        (t.seq - run.base_seq_start + 1) as usize
                    }
                })
                .unwrap_or(0),
        },
    };
    let expected_k = k_base.max(pending_rel);
    if expected_k > run.txns || expected_k >= run.snapshots.len() {
        return CrashOutcome::fail(
            model.clone(),
            expected_k,
            0,
            format!(
                "expected snapshot index {expected_k} outside 0..={} (k_base={k_base}, pending_rel={pending_rel})",
                run.txns
            ),
        );
    }

    // 3. Recover via the real mount path, then unmount cleanly.
    let mount_opts = MountOptions {
        cache_blocks: 16,
        cache_policy: CachePolicy::Lru,
        replay: true,
        clock: crate::fs::Clock::Fixed(1000),
    };
    let recovered_dev = match Fs::open(crash, mount_opts) {
        Err(e) => {
            return CrashOutcome::fail(
                model.clone(),
                expected_k,
                0,
                format!("recovery via Fs::open failed: {e}"),
            )
        }
        Ok(fs) => match fs.unmount() {
            Ok(dev) => dev,
            Err(e) => {
                return CrashOutcome::fail(
                    model.clone(),
                    expected_k,
                    0,
                    format!("clean unmount after recovery failed: {e}"),
                )
            }
        },
    };

    // 4. fsck on the recovered image.
    let mut recovered = recovered_dev;
    let report = match fsck::fsck(&mut recovered) {
        Ok(r) => r,
        Err(e) => {
            return CrashOutcome::fail(model.clone(), expected_k, 0, format!("fsck i/o error: {e}"))
        }
    };
    if !report.ok() {
        return CrashOutcome::fail(
            model.clone(),
            expected_k,
            report.errors(),
            format!("fsck found errors: {}", report.summary()),
        );
    }

    // 5. Compare with the expected clean snapshot.
    let ann = run.annotations();
    let tainted = tainted_blocks(&run.ops, &ann, model, expected_k);
    let mut snap = run.snapshots[expected_k].clone();
    if let Err(msg) = compare_snapshot(&mut snap, &mut recovered, &tainted, &layout) {
        return CrashOutcome::fail(model.clone(), expected_k, report.errors(), msg);
    }

    CrashOutcome {
        model: model.clone(),
        expected_snapshot: expected_k,
        fsck_errors: report.errors(),
        passed: true,
        failure: None,
    }
}

// ---------------------------------------------------------------------------
// Repeated crashes and workload helpers
// ---------------------------------------------------------------------------

/// Run one named deterministic workload on a baseline image and record its
/// complete operation log and per-transaction snapshots.
pub fn run_workload(base: MemDevice, workload: crate::workload::Workload) -> Result<CleanRun> {
    run_clean(base, |fs| workload.run(fs))
}

/// Deterministic operations performed after the first crash has been recovered.
fn continuation<D: BlockDevice>(fs: &mut Fs<D>) -> Result<()> {
    fs.mkdir("/after")?;
    let ino = fs.create("/after/f")?;
    let data = crate::workload::pattern(0x7777, 9000);
    crate::workload::write_chunked(fs, ino, 0, &data, 4096)?;
    fs.link("/after/f", "/after/hard")?;
    let mut buf = [0u8; 9000];
    let mut done = 0usize;
    while done < buf.len() {
        let n = fs.read_ino(ino, done as u64, &mut buf[done..])?;
        if n == 0 {
            break;
        }
        done += n;
    }
    if &buf[..] != data.as_slice() {
        return Err(Error::Corrupt(
            "double-crash continuation read-back mismatch".into(),
        ));
    }
    fs.unlink("/after/f")?;
    Ok(())
}

/// Outcome of two consecutive crashes with recovery in between.
#[derive(Clone, Debug)]
pub struct DoubleCrashOutcome {
    pub first_model: CrashModel,
    pub first_recovered: bool,
    pub second: CrashOutcome,
}

impl DoubleCrashOutcome {
    pub fn ok(&self) -> bool {
        self.first_recovered && self.second.passed
    }
}

/// Crash at `cut1` in `workload`, recover, run a fresh continuation workload,
/// crash at `cut2` in that continuation, recover again and apply the full
/// oracle. Tests recovery-after-recovery (including journal sequence continuity
/// across two recoveries).
pub fn run_double_crash(
    base: MemDevice,
    workload: crate::workload::Workload,
    cut1: usize,
    cut2: usize,
) -> Result<DoubleCrashOutcome> {
    let run1 = run_workload(base, workload)?;
    let first = CrashModel::Prefix { cut: cut1 };
    let crash1 = simulate_crash(&run1.base, &run1.ops, &first)?;
    let opts = MountOptions {
        cache_blocks: 16,
        cache_policy: CachePolicy::Lru,
        replay: true,
        clock: crate::fs::Clock::Fixed(1000),
    };
    let recovered1 = match Fs::open(crash1, opts) {
        Ok(fs) => fs.unmount()?,
        Err(e) => {
            return Ok(DoubleCrashOutcome {
                first_model: first,
                first_recovered: false,
                second: CrashOutcome::fail(
                    CrashModel::Prefix { cut: cut2 },
                    0,
                    0,
                    format!("first recovery failed: {e}"),
                ),
            })
        }
    };
    let mut check = recovered1.clone();
    let rep = fsck::fsck(&mut check)?;
    if !rep.ok() {
        return Ok(DoubleCrashOutcome {
            first_model: first,
            first_recovered: false,
            second: CrashOutcome::fail(
                CrashModel::Prefix { cut: cut2 },
                0,
                rep.errors(),
                format!("fsck after first recovery: {}", rep.summary()),
            ),
        });
    }
    let run2 = run_clean(recovered1, continuation)?;
    if cut2 > run2.ops.len() {
        return Err(out_of_range(format!(
            "second crash cut {cut2} exceeds continuation op count {}",
            run2.ops.len()
        )));
    }
    let second = verify_crash(&run2, &CrashModel::Prefix { cut: cut2 });
    Ok(DoubleCrashOutcome {
        first_model: first,
        first_recovered: true,
        second,
    })
}

// ---------------------------------------------------------------------------
// Reproducible baseline image
// ---------------------------------------------------------------------------

/// Formatted in-memory baseline used by the crash, fault and workload harnesses
/// (512 blocks, 48-block journal, 96 inodes, fixed UUID and timestamp).
pub fn baseline_image() -> Result<MemDevice> {
    let opts = FormatOptions {
        total_blocks: 512,
        journal_blocks: Some(48),
        inode_count: Some(96),
        label: "crash".into(),
        uuid: [9; 16],
        created_secs: 7,
    };
    let mut dev = MemDevice::new(opts.total_blocks)?;
    mkfs(&mut dev, &opts)?;
    Ok(dev)
}

// ---------------------------------------------------------------------------
// Write/flush failure injection and delayed write-back
// ---------------------------------------------------------------------------

/// Fault configuration for [`FaultDevice`].
#[derive(Clone, Debug, Default)]
pub struct FaultConfig {
    /// Inject one `Error::Io` failure at this 0-based write/flush op index.
    pub fail_op: Option<usize>,
    /// Capacity of the device's delayed write-back buffer, in blocks.
    /// `0` means write-through (no delay). Reads see buffered writes first.
    pub writeback_buffer: usize,
}

/// A deterministic block device that injects a single failed write/flush and/or
/// delays write-back until a flush or buffer pressure.
///
/// Unlike the crash models (which drop/reorder writes *after* a crash), this
/// device returns `Error::Io` to the running filesystem, exercising its
/// pre-commit abort and post-commit `CommittedNotCheckpointed` paths.
/// `op_index` counts only writes and flushes, matching [`RecordingDevice`].
pub struct FaultDevice<D: BlockDevice> {
    inner: D,
    cfg: FaultConfig,
    op_index: usize,
    pending: Vec<(u64, Block)>,
    faults_injected: usize,
}

impl<D: BlockDevice> FaultDevice<D> {
    pub fn new(inner: D, cfg: FaultConfig) -> Self {
        Self {
            inner,
            cfg,
            op_index: 0,
            pending: Vec::new(),
            faults_injected: 0,
        }
    }

    pub fn into_inner(self) -> D {
        self.inner
    }

    pub fn faults_injected(&self) -> usize {
        self.faults_injected
    }

    pub fn pending_writes(&self) -> usize {
        self.pending.len()
    }

    fn next_op(&mut self, label: &str) -> Result<()> {
        let idx = self.op_index;
        self.op_index += 1;
        if self.cfg.fail_op == Some(idx) {
            self.faults_injected += 1;
            return Err(Error::Io(format!("injected {label} failure at op {idx}")));
        }
        Ok(())
    }

    fn drain_pending(&mut self) -> Result<()> {
        for (lba, data) in self.pending.drain(..) {
            self.inner.write_block(lba, &data)?;
        }
        Ok(())
    }
}

impl<D: BlockDevice> BlockDevice for FaultDevice<D> {
    fn block_count(&self) -> u64 {
        self.inner.block_count()
    }

    fn read_block(&mut self, lba: u64, buf: &mut Block) -> Result<()> {
        self.inner.read_block(lba, buf)?;
        // Serve the most recent buffered write for this LBA (write-back buffer
        // is visible to reads, as on a real device with a write-back cache).
        for (p_lba, data) in &self.pending {
            if *p_lba == lba {
                *buf = *data;
            }
        }
        Ok(())
    }

    fn write_block(&mut self, lba: u64, data: &Block) -> Result<()> {
        self.next_op("write")?;
        if self.cfg.writeback_buffer == 0 {
            return self.inner.write_block(lba, data);
        }
        self.pending.push((lba, *data));
        if self.pending.len() > self.cfg.writeback_buffer {
            let (old_lba, old_data) = self.pending.remove(0);
            self.inner.write_block(old_lba, &old_data)?;
        }
        Ok(())
    }

    fn flush(&mut self, tag: FlushTag) -> Result<()> {
        self.next_op("flush")?;
        self.drain_pending()?;
        self.inner.flush(tag)
    }

    fn counters(&self) -> DeviceCounters {
        self.inner.counters()
    }
}

/// Outcome of one injected write/flush failure.
#[derive(Clone, Debug)]
pub struct FaultOutcome {
    pub op: usize,
    pub kind: &'static str,
    pub error: Option<String>,
    /// Committed snapshot indices consistent with the injected failure.
    /// A failed `flush(Commit)` is ambiguous: the commit record may have
    /// reached the device before the barrier failed, so both the pre- and
    /// post-transaction states are valid recoveries.
    pub expected_snapshots: Vec<usize>,
    /// Snapshot index actually observed after recovery (when passed).
    pub observed_snapshot: Option<usize>,
    pub passed: bool,
    pub failure: Option<String>,
}

/// Aggregate result of injecting a failure into every write and flush of a
/// workload, plus delayed write-back verification.
#[derive(Clone, Debug, Default)]
pub struct FaultMatrixReport {
    pub workload: String,
    pub ops: usize,
    pub cases: usize,
    pub passed: usize,
    pub failed: usize,
    pub pre_commit_aborts: usize,
    pub post_commit_recoveries: usize,
    pub delayed_writeback_passed: bool,
    pub failures: Vec<FaultOutcome>,
    pub sample: Vec<FaultOutcome>,
}

impl FaultMatrixReport {
    pub fn ok(&self) -> bool {
        self.failed == 0 && self.delayed_writeback_passed
    }

    pub fn to_json(&self) -> String {
        let mut s = String::new();
        s.push_str(&format!(
            "{{\n  \"experiment\": \"fault_injection\", \"workload\": {}, \"ops\": {}, \"cases\": {}, \"passed\": {}, \"failed\": {}, \"pre_commit_aborts\": {}, \"post_commit_recoveries\": {}, \"delayed_writeback_passed\": {},\n",
            crate::stats::json_str(&self.workload),
            self.ops,
            self.cases,
            self.passed,
            self.failed,
            self.pre_commit_aborts,
            self.post_commit_recoveries,
            self.delayed_writeback_passed
        ));
        let items: Vec<String> = self
            .sample
            .iter()
            .map(|o| {
                let allowed = o
                    .expected_snapshots
                    .iter()
                    .map(|k| k.to_string())
                    .collect::<Vec<_>>()
                    .join(", ");
                let observed = match o.observed_snapshot {
                    Some(k) => k.to_string(),
                    None => "null".into(),
                };
                let err = match &o.error {
                    Some(e) => crate::stats::json_str(e),
                    None => "null".into(),
                };
                let failure = match &o.failure {
                    Some(f) => crate::stats::json_str(f),
                    None => "null".into(),
                };
                format!(
                    "{{\"op\": {}, \"kind\": {}, \"error\": {}, \"expected_snapshots\": [{}], \"observed_snapshot\": {}, \"passed\": {}, \"failure\": {}}}",
                    o.op,
                    crate::stats::json_str(o.kind),
                    err,
                    allowed,
                    observed,
                    o.passed,
                    failure
                )
            })
            .collect();
        s.push_str(&format!(
            "  \"sample_outcomes\": [{}]\n}}\n",
            items.join(", ")
        ));
        s
    }
}

/// Inject an `Error::Io` failure at every write and flush op of `workload`,
/// recover after each failure, and verify that the recovered state equals the
/// exact committed prefix determined by the failing op's transaction phase.
/// Also verifies byte-identical results under delayed device write-back.
pub fn run_fault_matrix(
    base: MemDevice,
    workload: crate::workload::Workload,
) -> Result<FaultMatrixReport> {
    let run = run_workload(base.clone(), workload)?;
    let ann = run.annotations();
    let layout = read_layout(&mut base.clone())?;
    let mut rep = FaultMatrixReport {
        workload: workload.name().into(),
        ops: run.ops.len(),
        cases: run.ops.len(),
        ..FaultMatrixReport::default()
    };
    let opts = MountOptions {
        cache_blocks: 64,
        cache_policy: CachePolicy::Lru,
        replay: true,
        clock: crate::fs::Clock::Fixed(1000),
    };
    let last_reset = run
        .ops
        .iter()
        .rposition(|o| matches!(o.kind, OpKind::Flush(FlushTag::JournalReset)))
        .unwrap_or(0);
    for i in 0..run.ops.len() {
        let a = ann[i];
        let is_unmount_barrier = i > last_reset;
        let is_commit_flush = matches!(&run.ops[i].kind, OpKind::Flush(FlushTag::Commit));
        let allowed: Vec<usize> = if is_unmount_barrier {
            vec![run.txns]
        } else if is_commit_flush {
            // Failed commit barrier: the commit record may or may not have
            // reached durable storage before the flush failed.
            vec![a.txn - 1, a.txn]
        } else if matches!(a.phase, Phase::Checkpoint | Phase::Reset) {
            vec![a.txn]
        } else {
            vec![a.txn - 1]
        };
        let kind = match &run.ops[i].kind {
            OpKind::Write { .. } => "write",
            OpKind::Flush(_) => "flush",
        };
        let faults = RecordingDevice::new(FaultDevice::new(
            base.clone(),
            FaultConfig {
                fail_op: Some(i),
                writeback_buffer: 0,
            },
        ));
        let mut outcome = FaultOutcome {
            op: i,
            kind,
            error: None,
            expected_snapshots: allowed.clone(),
            observed_snapshot: None,
            passed: true,
            failure: None,
        };
        let result = (|| -> Result<usize> {
            let mut fs = Fs::open(faults, opts.clone())?;
            let err = if is_unmount_barrier {
                workload.run(&mut fs)?;
                fs.try_unmount().err()
            } else {
                match workload.run(&mut fs) {
                    Ok(()) => {
                        return Err(Error::Corrupt(format!(
                            "workload succeeded despite injected fault at op {i}"
                        )))
                    }
                    Err(e) => {
                        fs.try_unmount().ok();
                        Some(e)
                    }
                }
            };
            let err = err.ok_or_else(|| {
                Error::Corrupt(format!("injected fault at op {i} did not surface an error"))
            })?;
            outcome.error = Some(err.to_string());
            let faulty = fs.into_device();
            if faulty.inner().faults_injected() != 1 {
                return Err(Error::Corrupt("injected fault was not triggered".into()));
            }
            let mut recovered =
                Fs::open(faulty.into_inner().into_inner(), opts.clone())?.unmount()?;
            let report = fsck::fsck(&mut recovered)?;
            if !report.ok() {
                return Err(Error::Corrupt(format!(
                    "fsck after fault: {}",
                    report.summary()
                )));
            }
            let mut last_err = String::new();
            for &k in &allowed {
                let mut tainted = tainted_blocks(&run.ops, &ann, &CrashModel::Prefix { cut: i }, k);
                // An aborted transaction's data-phase writes are not journaled
                // and may still reach home blocks (in-place overwrite or later
                // cache flush); allow them only for the pre-transaction state.
                if !is_unmount_barrier && k == a.txn - 1 {
                    for (j, op) in run.ops.iter().enumerate() {
                        if ann[j].phase == Phase::Data && ann[j].txn == a.txn {
                            if let OpKind::Write { lba, .. } = &op.kind {
                                tainted.insert(*lba);
                            }
                        }
                    }
                }
                let mut snap = run.snapshots[k].clone();
                match compare_snapshot(&mut snap, &mut recovered, &tainted, &layout) {
                    Ok(()) => return Ok(k),
                    Err(msg) => last_err = msg,
                }
            }
            Err(Error::Corrupt(format!(
                "recovered state matched none of {allowed:?}: {last_err}"
            )))
        })();
        match result {
            Ok(observed) => {
                rep.passed += 1;
                outcome.observed_snapshot = Some(observed);
                if observed == run.txns {
                    rep.post_commit_recoveries += 1;
                } else {
                    rep.pre_commit_aborts += 1;
                }
            }
            Err(e) => {
                rep.failed += 1;
                outcome.passed = false;
                outcome.failure = Some(e.to_string());
                if rep.failures.len() < 50 {
                    rep.failures.push(outcome.clone());
                }
            }
        }
        if rep.sample.len() < 24 {
            rep.sample.push(outcome);
        }
    }

    // Delayed write-back: reads must see buffered writes and flushes must
    // eventually make every block durable, yielding the identical clean image.
    let delayed = FaultDevice::new(
        base.clone(),
        FaultConfig {
            fail_op: None,
            writeback_buffer: 3,
        },
    );
    let delayed_result = (|| -> Result<()> {
        let mut fs = Fs::open(delayed, opts.clone())?;
        workload.run(&mut fs)?;
        let dev = fs.unmount()?;
        let mut img = dev.into_inner();
        let report = fsck::fsck(&mut img)?;
        if !report.ok() {
            return Err(Error::Corrupt(format!(
                "delayed writeback fsck: {}",
                report.summary()
            )));
        }
        if img.as_bytes() != run.snapshots[run.txns].as_bytes() {
            return Err(Error::Corrupt(
                "delayed writeback image differs from clean run".into(),
            ));
        }
        Ok(())
    })();
    rep.delayed_writeback_passed = delayed_result.is_ok();
    Ok(rep)
}

// ---------------------------------------------------------------------------
// Matrix generation and reporting
// ---------------------------------------------------------------------------

/// Build a crash model list covering every cut/op for the requested families.
///
/// * `ordered_keeps`: for each cut, include `Ordered { keep }` for every
///   `keep` in `0..=unflushed_writes` when true, or just `keep = 0` and the
///   full count when false.
/// * `torn_lengths`: byte-prefix lengths tested for every write op.
/// * `reorder_seeds`: number of seeds tested per cut (0 disables the family).
pub fn matrix_models(
    ops: &[RecordedOp],
    include_ordered_suffix_loss: bool,
    torn_lengths: &[usize],
    reorder_seeds: u64,
) -> Vec<CrashModel> {
    let len = ops.len();
    let mut models = Vec::new();
    for cut in 0..=len {
        models.push(CrashModel::Prefix { cut });
    }
    for cut in 0..=len {
        let f = last_flush_before(ops, cut);
        let start = f.map(|i| i + 1).unwrap_or(0);
        let unflushed = ops[start..cut]
            .iter()
            .filter(|o| matches!(o.kind, OpKind::Write { .. }))
            .count();
        if include_ordered_suffix_loss {
            for keep in 0..=unflushed {
                models.push(CrashModel::Ordered { cut, keep });
            }
        } else {
            models.push(CrashModel::Ordered { cut, keep: 0 });
            if unflushed > 0 {
                models.push(CrashModel::Ordered {
                    cut,
                    keep: unflushed,
                });
            }
        }
    }
    for op in ops {
        if matches!(op.kind, OpKind::Write { .. }) {
            for &bytes in torn_lengths {
                models.push(CrashModel::Torn {
                    op: op.index,
                    bytes,
                });
            }
        }
    }
    if reorder_seeds > 0 {
        for cut in 0..=len {
            for seed in 0..reorder_seeds {
                models.push(CrashModel::Reordered { cut, seed });
            }
        }
    }
    models
}

/// Aggregate result of a crash matrix run.
#[derive(Clone, Debug, Default)]
pub struct MatrixReport {
    pub total: usize,
    pub passed: usize,
    pub failed: usize,
    pub by_model: Vec<(String, usize, usize)>, // (name, passed, failed)
    pub failures: Vec<CrashOutcome>,
    pub txns: usize,
    pub ops: usize,
}

impl MatrixReport {
    pub fn ok(&self) -> bool {
        self.failed == 0
    }

    pub fn to_json(&self) -> String {
        let mut s = String::new();
        s.push_str("{\n");
        s.push_str(&format!(
            "  \"total\": {}, \"passed\": {}, \"failed\": {}, \"transactions\": {}, \"ops\": {},\n",
            self.total, self.passed, self.failed, self.txns, self.ops
        ));
        s.push_str("  \"by_model\": [");
        let items: Vec<String> = self
            .by_model
            .iter()
            .map(|(name, p, f)| {
                format!(
                    "{{\"model\": {}, \"passed\": {}, \"failed\": {}}}",
                    crate::stats::json_str(name),
                    p,
                    f
                )
            })
            .collect();
        s.push_str(&items.join(", "));
        s.push_str("],\n");
        s.push_str("  \"sample_failures\": [");
        for (i, f) in self.failures.iter().enumerate() {
            if i > 0 {
                s.push_str(", ");
            }
            s.push_str(&format!(
                "{{\"model\": {}, \"expected_snapshot\": {}, \"failure\": {}}}",
                crate::stats::json_str(&f.model.describe()),
                f.expected_snapshot,
                crate::stats::json_str(f.failure.as_deref().unwrap_or(""))
            ));
        }
        s.push_str("]\n}\n");
        s
    }
}

/// Run every model in `models` against `run` and summarize.
pub fn run_matrix(run: &CleanRun, models: &[CrashModel]) -> MatrixReport {
    let mut rep = MatrixReport {
        total: models.len(),
        txns: run.txns,
        ops: run.ops.len(),
        ..MatrixReport::default()
    };
    let mut counts: Vec<(String, usize, usize)> = Vec::new();
    for m in models {
        let out = verify_crash(run, m);
        let name = m.name().to_string();
        let entry = if let Some(e) = counts.iter_mut().find(|e| e.0 == name) {
            e
        } else {
            counts.push((name, 0, 0));
            counts.last_mut().unwrap()
        };
        if out.passed {
            rep.passed += 1;
            entry.1 += 1;
        } else {
            rep.failed += 1;
            entry.2 += 1;
            if rep.failures.len() < 50 {
                rep.failures.push(out);
            }
        }
    }
    rep.by_model = counts;
    rep
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::{plan_superblock, FormatOptions};

    fn baseline() -> MemDevice {
        baseline_image().unwrap()
    }

    fn smoke_job(fs: &mut Fs<RecordingDevice<MemDevice>>) -> Result<()> {
        fs.mkdir("/dir")?;
        fs.create("/dir/a")?;
        fs.write("/dir/a", 0, b"hello crash world")?;
        fs.create("/b")?;
        fs.write("/b", 0, &vec![0xABu8; 5000])?;
        fs.link("/b", "/dir/b_link")?;
        fs.write("/dir/a", 4, b" updated")?;
        fs.unlink("/dir/b_link")?;
        fs.truncate("/b", 100)?;
        fs.rmdir("/not-empty").ok();
        Ok(())
    }

    #[test]
    fn recording_device_logs_writes_and_flushes_only_successes() {
        let mut dev = RecordingDevice::new(MemDevice::new(4).unwrap());
        let data = [7u8; BLOCK_SIZE];
        dev.write_block(2, &data).unwrap();
        assert!(dev.write_block(4, &data).is_err());
        dev.flush(FlushTag::Commit).unwrap();
        let ops = dev.ops();
        assert_eq!(ops.len(), 2);
        assert_eq!(ops[0].index, 0);
        assert_eq!(ops[0].kind, OpKind::Write { lba: 2, data });
        assert_eq!(ops[1].index, 1);
        assert_eq!(ops[1].kind, OpKind::Flush(FlushTag::Commit));
        let inner = dev.into_inner();
        let mut r = [0u8; BLOCK_SIZE];
        inner.clone().read_block(2, &mut r).unwrap();
        assert_eq!(r, data);
    }

    #[test]
    fn crash_models_select_expected_writes() {
        let base = MemDevice::new(8).unwrap();
        let ops = vec![
            RecordedOp {
                index: 0,
                kind: OpKind::Write {
                    lba: 1,
                    data: [1; BLOCK_SIZE],
                },
            },
            RecordedOp {
                index: 1,
                kind: OpKind::Write {
                    lba: 2,
                    data: [2; BLOCK_SIZE],
                },
            },
            RecordedOp {
                index: 2,
                kind: OpKind::Flush(FlushTag::Data),
            },
            RecordedOp {
                index: 3,
                kind: OpKind::Write {
                    lba: 3,
                    data: [3; BLOCK_SIZE],
                },
            },
            RecordedOp {
                index: 4,
                kind: OpKind::Write {
                    lba: 4,
                    data: [4; BLOCK_SIZE],
                },
            },
            RecordedOp {
                index: 5,
                kind: OpKind::Flush(FlushTag::Commit),
            },
            RecordedOp {
                index: 6,
                kind: OpKind::Write {
                    lba: 5,
                    data: [5; BLOCK_SIZE],
                },
            },
        ];
        let read = |img: &mut MemDevice, lba: u64| -> u8 {
            let mut b = [0u8; BLOCK_SIZE];
            img.read_block(lba, &mut b).unwrap();
            b[0]
        };
        let r = |m: CrashModel| {
            let mut img = simulate_crash(&base, &ops, &m).unwrap();
            (
                read(&mut img, 1),
                read(&mut img, 2),
                read(&mut img, 3),
                read(&mut img, 4),
                read(&mut img, 5),
            )
        };
        assert_eq!(r(CrashModel::Prefix { cut: 0 }), (0, 0, 0, 0, 0));
        assert_eq!(r(CrashModel::Prefix { cut: 2 }), (1, 2, 0, 0, 0));
        assert_eq!(r(CrashModel::Prefix { cut: 5 }), (1, 2, 3, 4, 0));
        assert_eq!(r(CrashModel::Prefix { cut: 7 }), (1, 2, 3, 4, 5));

        // Ordered: last flush before cut=5 is flush at 2 (Data).
        // Flushed writes 0,1 durable; unflushed writes 3,4; keep 1 -> only 3.
        assert_eq!(r(CrashModel::Ordered { cut: 5, keep: 0 }), (1, 2, 0, 0, 0));
        assert_eq!(r(CrashModel::Ordered { cut: 5, keep: 1 }), (1, 2, 3, 0, 0));
        assert_eq!(r(CrashModel::Ordered { cut: 5, keep: 2 }), (1, 2, 3, 4, 0));
        // cut=2 is the flush(Data) op itself: it has not completed.
        assert_eq!(r(CrashModel::Ordered { cut: 2, keep: 0 }), (0, 0, 0, 0, 0));
        assert_eq!(r(CrashModel::Ordered { cut: 2, keep: 2 }), (1, 2, 0, 0, 0));
        // Last flush before cut=7 is Commit at 5: writes 0..=4 durable; write 6 is unflushed.
        assert_eq!(r(CrashModel::Ordered { cut: 7, keep: 0 }), (1, 2, 3, 4, 0));
        assert_eq!(r(CrashModel::Ordered { cut: 7, keep: 1 }), (1, 2, 3, 4, 5));

        // Torn write at op 1: only the first 4 bytes of block 2 are new.
        let mut img = simulate_crash(&base, &ops, &CrashModel::Torn { op: 1, bytes: 4 }).unwrap();
        let mut b = [0u8; BLOCK_SIZE];
        img.read_block(2, &mut b).unwrap();
        assert_eq!(&b[..4], &[2u8; 4]);
        assert_eq!(&b[4..], &[0u8; BLOCK_SIZE - 4][..]);
        assert_eq!(read(&mut img, 1), 1);
        assert_eq!(read(&mut img, 3), 0);
        // Torn flush op is just a crash before it completes.
        let mut img = simulate_crash(&base, &ops, &CrashModel::Torn { op: 5, bytes: 100 }).unwrap();
        assert_eq!(read(&mut img, 4), 4);
        img.read_block(5, &mut b).unwrap();
        assert_eq!(b[0], 0);
        // Errors.
        assert!(simulate_crash(&base, &ops, &CrashModel::Prefix { cut: 99 }).is_err());
        assert!(simulate_crash(&base, &ops, &CrashModel::Ordered { cut: 5, keep: 9 }).is_err());
        assert!(simulate_crash(&base, &ops, &CrashModel::Torn { op: 0, bytes: 5000 }).is_err());
        assert!(simulate_crash(&base, &ops, &CrashModel::Reordered { cut: 99, seed: 1 }).is_err());

        // Reordered never loses writes before the last completed flush.
        for seed in 0..40 {
            let mut img =
                simulate_crash(&base, &ops, &CrashModel::Reordered { cut: 6, seed }).unwrap();
            assert_eq!(read(&mut img, 1), 1);
            assert_eq!(read(&mut img, 2), 2);
            assert_eq!(read(&mut img, 3), 3);
            assert_eq!(read(&mut img, 4), 4);
        }
        // Reordered with cut=7 (after commit flush): write 6 may or may not persist.
        let mut seen = [false; 2];
        for seed in 0..40 {
            let mut img =
                simulate_crash(&base, &ops, &CrashModel::Reordered { cut: 7, seed }).unwrap();
            assert_eq!(read(&mut img, 4), 4);
            seen[(read(&mut img, 5) == 5) as usize] = true;
        }
        assert_eq!(seen, [true, true]);
    }

    #[test]
    fn annotations_track_transactions_and_phases() {
        let ops = vec![
            RecordedOp {
                index: 0,
                kind: OpKind::Write {
                    lba: 1,
                    data: [0; BLOCK_SIZE],
                },
            },
            RecordedOp {
                index: 1,
                kind: OpKind::Flush(FlushTag::Data),
            },
            RecordedOp {
                index: 2,
                kind: OpKind::Write {
                    lba: 2,
                    data: [0; BLOCK_SIZE],
                },
            },
            RecordedOp {
                index: 3,
                kind: OpKind::Flush(FlushTag::Commit),
            },
            RecordedOp {
                index: 4,
                kind: OpKind::Write {
                    lba: 3,
                    data: [0; BLOCK_SIZE],
                },
            },
            RecordedOp {
                index: 5,
                kind: OpKind::Flush(FlushTag::Checkpoint),
            },
            RecordedOp {
                index: 6,
                kind: OpKind::Write {
                    lba: 4,
                    data: [0; BLOCK_SIZE],
                },
            },
            RecordedOp {
                index: 7,
                kind: OpKind::Flush(FlushTag::JournalReset),
            },
            RecordedOp {
                index: 8,
                kind: OpKind::Write {
                    lba: 5,
                    data: [0; BLOCK_SIZE],
                },
            },
            RecordedOp {
                index: 9,
                kind: OpKind::Flush(FlushTag::Data),
            },
        ];
        let a = annotate_ops(&ops);
        assert_eq!(
            a[0],
            OpAnnotation {
                txn: 1,
                phase: Phase::Data
            }
        );
        assert_eq!(
            a[1],
            OpAnnotation {
                txn: 1,
                phase: Phase::Data
            }
        );
        assert_eq!(
            a[2],
            OpAnnotation {
                txn: 1,
                phase: Phase::Journal
            }
        );
        assert_eq!(
            a[4],
            OpAnnotation {
                txn: 1,
                phase: Phase::Checkpoint
            }
        );
        assert_eq!(
            a[6],
            OpAnnotation {
                txn: 1,
                phase: Phase::Reset
            }
        );
        assert_eq!(
            a[8],
            OpAnnotation {
                txn: 2,
                phase: Phase::Data
            }
        );
        assert_eq!(
            a[9],
            OpAnnotation {
                txn: 2,
                phase: Phase::Data
            }
        );
    }

    #[test]
    fn clean_run_snapshots_match_fsck_and_transaction_count() {
        let run = run_clean(baseline(), smoke_job).unwrap();
        assert_eq!(run.base_seq_start, 1);
        assert!(run.txns >= 8, "txns {}", run.txns);
        assert_eq!(run.snapshots.len(), run.txns + 1);
        assert_eq!(run.commit_flushes().len(), run.txns);
        // Baseline snapshot is clean.
        let mut base = run.base.clone();
        assert!(fsck::fsck(&mut base).unwrap().ok());
        // Every completed snapshot is clean and distinct from the previous one.
        for k in 1..=run.txns {
            let mut s = run.snapshots[k].clone();
            let rep = fsck::fsck(&mut s).unwrap();
            assert!(rep.ok(), "snapshot {k}: {}", rep.summary());
            assert!(
                run.snapshots[k] != run.snapshots[k - 1]
                    || run
                        .ops
                        .iter()
                        .any(|o| matches!(o.kind, OpKind::Flush(FlushTag::JournalReset)))
            );
        }
    }

    #[test]
    fn full_crash_matrix_for_smoke_workload() {
        let run = run_clean(baseline(), smoke_job).unwrap();
        // Complete families: every cut for prefix, every cut with exhaustive
        // suffix-loss counts, every cut with 2 reorder seeds, torn prefixes of
        // representative sizes for every write op.
        let models = matrix_models(&run.ops, true, &[0, 1, 512, 2048, 4096], 2);
        assert!(models.len() > 100, "models {}", models.len());
        let rep = run_matrix(&run, &models);
        if !rep.ok() {
            let first = &rep.failures[0];
            panic!(
                "crash matrix failed {}/{}; first: {} -> snap {}, {}",
                rep.failed,
                rep.total,
                first.model.describe(),
                first.expected_snapshot,
                first.failure.as_deref().unwrap_or("")
            );
        }
        assert_eq!(rep.passed, rep.total);
        assert_eq!(rep.failed, 0);
        assert!(rep.to_json().contains("\"failed\": 0"));
    }

    #[test]
    fn torn_primary_superblock_is_restored_from_journal() {
        // Find a checkpoint write of home block 0 (the primary superblock)
        // and tear it: mount must still recover via the backup as a journal
        // bootstrap hint, with the journal restoring block 0.
        let run = run_clean(baseline(), smoke_job).unwrap();
        let ann = run.annotations();
        let mut found = None;
        for (i, op) in run.ops.iter().enumerate() {
            if let OpKind::Write { lba: 0, .. } = op.kind {
                if ann[i].phase == Phase::Checkpoint {
                    found = Some(i);
                    break;
                }
            }
        }
        let op = found.expect("a checkpoint write of block 0");
        for bytes in [0usize, 16, 512, 2048, 4095] {
            let out = verify_crash(&run, &CrashModel::Torn { op, bytes });
            assert!(
                out.passed,
                "torn superblock bytes={bytes}: {}",
                out.failure.as_deref().unwrap_or("")
            );
        }
    }

    #[test]
    fn torn_journal_reset_slot_and_commit_block_are_survivable() {
        let run = run_clean(baseline(), smoke_job).unwrap();
        let ann = run.annotations();
        let mut reset_slot = None;
        let mut commit_block = None;
        for (i, op) in run.ops.iter().enumerate() {
            if let OpKind::Write { lba, .. } = op.kind {
                let layout = read_layout(&mut run.base.clone()).unwrap();
                if ann[i].phase == Phase::Reset && lba == layout.journal_start {
                    reset_slot = Some(i);
                }
                // First journal write of a transaction that is not a reset.
                if ann[i].phase == Phase::Journal && commit_block.is_none() {
                    commit_block = Some(i);
                }
            }
        }
        let reset_slot = reset_slot.expect("a reset slot write");
        for bytes in [0usize, 512, 4095] {
            let out = verify_crash(
                &run,
                &CrashModel::Torn {
                    op: reset_slot,
                    bytes,
                },
            );
            assert!(
                out.passed,
                "bytes={bytes}: {}",
                out.failure.as_deref().unwrap_or("")
            );
            let out2 = verify_crash(
                &run,
                &CrashModel::Torn {
                    op: reset_slot + 1,
                    bytes,
                },
            );
            assert!(
                out2.passed,
                "slot B bytes={bytes}: {}",
                out2.failure.as_deref().unwrap_or("")
            );
        }
        let op = commit_block.unwrap();
        let out = verify_crash(&run, &CrashModel::Torn { op, bytes: 100 });
        assert!(out.passed, "{}", out.failure.as_deref().unwrap_or(""));
    }

    #[test]
    fn matrix_generation_shapes() {
        let ops = vec![
            RecordedOp {
                index: 0,
                kind: OpKind::Write {
                    lba: 1,
                    data: [0; BLOCK_SIZE],
                },
            },
            RecordedOp {
                index: 1,
                kind: OpKind::Flush(FlushTag::Data),
            },
            RecordedOp {
                index: 2,
                kind: OpKind::Write {
                    lba: 2,
                    data: [0; BLOCK_SIZE],
                },
            },
            RecordedOp {
                index: 3,
                kind: OpKind::Flush(FlushTag::Commit),
            },
            RecordedOp {
                index: 4,
                kind: OpKind::Write {
                    lba: 3,
                    data: [0; BLOCK_SIZE],
                },
            },
            RecordedOp {
                index: 5,
                kind: OpKind::Write {
                    lba: 4,
                    data: [0; BLOCK_SIZE],
                },
            },
        ];
        let m = matrix_models(&ops, false, &[0, 4096], 3);
        // Prefix: 7 cuts. Ordered (non-exhaustive: keep=0 and keep=all when
        // there is at least one unflushed write): cut0:1, cut1:2, cut2:1,
        // cut3:2, cut4:1, cut5:2, cut6:2 -> 11 (exhaustive adds one case for
        // cut6 with 2 unflushed writes -> 12).
        // Torn: 4 writes * 2 lengths = 8. Reordered: 7 cuts * 3 seeds = 21.
        assert_eq!(m.len(), 7 + 11 + 8 + 21);
        assert!(m.iter().filter(|x| x.name() == "ordered_prefix").count() == 7);
        assert!(m.iter().filter(|x| x.name() == "torn").count() == 8);
        assert!(m.iter().filter(|x| x.name() == "reordered").count() == 21);
        // Exhaustive ordered has more cases.
        let full = matrix_models(&ops, true, &[0, 4096], 3);
        assert_eq!(full.len(), m.len() + 1);
        // ensure unused import guard
        let _ = plan_superblock(&FormatOptions::new(1).unwrap());
    }

    #[test]
    fn repeated_crashes_recover_and_continue_correctly() {
        use crate::workload::Workload;
        for w in [Workload::Smoke, Workload::Metadata, Workload::Truncate] {
            let run = run_workload(baseline(), w).unwrap();
            let n = run.ops.len();
            for &cut1 in &[0, n / 4, n / 2, (3 * n) / 4, n] {
                let out = run_double_crash(baseline(), w, cut1, 0).unwrap();
                assert!(
                    out.ok(),
                    "{} cut1={cut1}: {:?}",
                    w.name(),
                    out.second.failure
                );
                let run2 = run_clean(
                    {
                        let c1 =
                            simulate_crash(&run.base, &run.ops, &CrashModel::Prefix { cut: cut1 })
                                .unwrap();
                        let fs = Fs::open(c1, MountOptions::default()).unwrap();
                        fs.unmount().unwrap()
                    },
                    continuation,
                )
                .unwrap();
                for &cut2 in &[0, run2.ops.len() / 2, run2.ops.len()] {
                    let out = run_double_crash(baseline(), w, cut1, cut2).unwrap();
                    assert!(
                        out.ok(),
                        "{} cut1={cut1} cut2={cut2}: {:?}",
                        w.name(),
                        out.second.failure
                    );
                }
            }
        }
    }

    #[test]
    fn fault_device_injects_write_and_flush_errors_and_delays_writeback() {
        let mut dev = FaultDevice::new(
            MemDevice::new(8).unwrap(),
            FaultConfig {
                fail_op: Some(1),
                writeback_buffer: 0,
            },
        );
        let a = [0x11u8; BLOCK_SIZE];
        let b = [0x22u8; BLOCK_SIZE];
        dev.write_block(2, &a).unwrap();
        assert!(matches!(dev.write_block(3, &b), Err(Error::Io(_))));
        assert_eq!(dev.faults_injected(), 1);
        let mut inner = dev.into_inner();
        let mut r = [0u8; BLOCK_SIZE];
        inner.read_block(2, &mut r).unwrap();
        assert_eq!(r, a);
        inner.read_block(3, &mut r).unwrap();
        assert_eq!(r, [0u8; BLOCK_SIZE]);

        // Delayed write-back buffer: reads see buffered writes; flush persists.
        let mut d = FaultDevice::new(
            MemDevice::new(8).unwrap(),
            FaultConfig {
                fail_op: None,
                writeback_buffer: 2,
            },
        );
        d.write_block(1, &a).unwrap();
        d.write_block(1, &b).unwrap();
        assert_eq!(d.pending_writes(), 2);
        d.read_block(1, &mut r).unwrap();
        assert_eq!(r, b);
        d.flush(FlushTag::Data).unwrap();
        assert_eq!(d.pending_writes(), 0);
        let mut inner = d.into_inner();
        inner.read_block(1, &mut r).unwrap();
        assert_eq!(r, b);
        let mut r2 = [0u8; BLOCK_SIZE];
        inner.read_block(2, &mut r2).unwrap();
        assert_eq!(r2, [0u8; BLOCK_SIZE]);
    }

    #[test]
    fn full_fault_injection_matrix_for_smoke_workload() {
        use crate::workload::Workload;
        let rep = run_fault_matrix(baseline(), Workload::Smoke).unwrap();
        assert_eq!(rep.cases, rep.ops);
        assert_eq!(rep.passed + rep.failed, rep.cases);
        assert!(rep.pre_commit_aborts > 0);
        assert!(rep.post_commit_recoveries > 0);
        assert!(rep.delayed_writeback_passed);
        if !rep.ok() {
            let first = &rep.failures[0];
            panic!(
                "fault matrix failed {}/{}: op {} ({}) expected {:?} -> {:?}",
                rep.failed,
                rep.cases,
                first.op,
                first.kind,
                first.expected_snapshots,
                first.failure
            );
        }
        assert!(rep.to_json().contains("\"delayed_writeback_passed\": true"));
    }
}
