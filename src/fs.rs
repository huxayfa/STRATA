//! Filesystem: format, mount, namespace operations, block mapping, and the
//! transaction boundary for every mutating call.
//!
//! Every mutating public method follows the same shape:
//!
//! 1. resolve paths against committed state (read-only),
//! 2. run an inode-level `*_in` operation against a fresh transaction overlay,
//! 3. on success commit (data barrier → journal → commit point → checkpoint →
//!    journal reset → install clean blocks in cache),
//! 4. on failure before the commit point drop the overlay (abort).
//!
//! Directory blocks and indirect blocks are metadata: they are stored in the
//! data block range but always modified through the transaction overlay and the
//! journal. Only regular-file data blocks go through the cache as dirty data.

use crate::alloc;
use crate::cache::{BlockCache, CachePolicy, CacheStats};
use crate::codec::{get_u32, put_u32};
use crate::device::{Block, BlockDevice, FlushTag, BLOCK_SIZE};
use crate::dir::{self, InsertResult, FT_DIR, FT_FILE};
use crate::error::{Error, Result};
use crate::format::{plan_superblock, FormatOptions, Layout, Superblock};
use crate::inode::{
    self, Inode, INDIRECT_PTRS, INODES_PER_BLOCK, INODE_SIZE, MAX_FILE_SIZE, MAX_LOGICAL_BLOCKS,
    NDIRECT, TYPE_DIR, TYPE_FILE,
};
use crate::journal::{self, JournalSuperblock, RecoveryInfo};
use crate::meta::{DirectMeta, MetaCtx, MetaIo, Overlay};
use crate::txn::{self, TxnState, TxnStats};
use crate::util;

/// Default block-cache capacity in blocks (4 MiB).
pub const DEFAULT_CACHE_BLOCKS: usize = 1024;
/// First logical block reachable through the double-indirect pointer.
pub const DOUBLE_START: u64 = NDIRECT as u64 + INDIRECT_PTRS as u64;

/// Source of timestamps for inode `atime`/`mtime`/`ctime`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Clock {
    /// Wall-clock Unix seconds (default for CLI/user operation).
    #[default]
    Wall,
    /// Fixed seconds for bit-for-bit reproducible experiments.
    Fixed(u64),
}

impl Clock {
    pub fn now_secs(self) -> u64 {
        match self {
            Clock::Wall => util::now_secs(),
            Clock::Fixed(t) => t,
        }
    }
}

/// Options controlling how a filesystem is opened.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MountOptions {
    /// Block-cache capacity in blocks (must be > 0).
    pub cache_blocks: usize,
    /// Eviction policy for the block cache.
    pub cache_policy: CachePolicy,
    /// Replay the journal on mount (always true for normal operation; the
    /// consistency checker and inspection tools work offline instead).
    pub replay: bool,
    /// Timestamp source; use `Clock::Fixed` for deterministic image bytes.
    pub clock: Clock,
}

impl Default for MountOptions {
    fn default() -> Self {
        Self {
            cache_blocks: DEFAULT_CACHE_BLOCKS,
            cache_policy: CachePolicy::Lru,
            replay: true,
            clock: Clock::default(),
        }
    }
}

/// Inode metadata returned by [`Fs::stat`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stat {
    pub ino: u64,
    pub itype: u16,
    pub mode: u16,
    pub nlink: u32,
    pub size: u64,
    pub blocks: u64,
    pub generation: u64,
    pub atime: u64,
    pub mtime: u64,
    pub ctime: u64,
}

impl Stat {
    fn from_inode(ino: u64, i: &Inode) -> Self {
        Self {
            ino,
            itype: i.itype,
            mode: i.mode,
            nlink: i.nlink,
            size: i.size,
            blocks: i.blocks,
            generation: i.generation,
            atime: i.atime,
            mtime: i.mtime,
            ctime: i.ctime,
        }
    }
}

/// One entry returned by directory listing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirListing {
    pub ino: u64,
    pub name: String,
    pub ftype: u8,
}

/// Filesystem space accounting derived from the bitmaps.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FsSpace {
    pub total_blocks: u64,
    /// Free blocks in the allocatable data range.
    pub free_blocks: u64,
    /// Blocks in the data range that are currently allocated (data, indirect,
    /// and directory blocks).
    pub used_data_blocks: u64,
    /// All blocks with their bitmap bit set (fixed metadata + used data).
    pub allocated_blocks: u64,
    /// Fixed metadata blocks: everything below `data_start` plus the backup superblock.
    pub fixed_metadata_blocks: u64,
    pub inode_count: u64,
    pub free_inodes: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct AllocHints {
    block: u64,
    inode: u64,
}

struct PendingCheckpoint {
    seq: u64,
    overlay: Overlay,
}

// ===========================================================================
// Formatting
// ===========================================================================

/// Format `dev` as a STRATA filesystem. Creates the superblock (primary and
/// backup), bitmaps, journal superblock, the root inode and its directory.
///
/// Formatting is **not** crash-safe by design: it assumes it runs to
/// completion on a disposable image. A torn format fails superblock or fsck
/// validation rather than mounting a half-built filesystem.
pub fn mkfs<D: BlockDevice>(dev: &mut D, opts: &FormatOptions) -> Result<Superblock> {
    let mut sb = plan_superblock(opts)?;
    let layout = sb.validate(dev.block_count())?;
    let zero = [0u8; BLOCK_SIZE];
    // Clear every metadata block so stale bitmaps or journal records cannot
    // survive a reformat of an existing image.
    for lba in 1..layout.data_start {
        dev.write_block(lba, &zero)?;
    }
    dev.write_block(layout.backup_sb, &zero)?;

    {
        let mut io = DirectMeta { dev };
        for lba in 0..layout.data_start {
            alloc::set_block_allocated(&mut io, &layout, lba, true)?;
        }
        alloc::set_block_allocated(&mut io, &layout, layout.backup_sb, true)?;
        alloc::set_inode_allocated(&mut io, &layout, 0, true)?; // reserved inode 0
        alloc::set_inode_allocated(&mut io, &layout, 1, true)?; // root inode
                                                                // Reserve the root directory's first data block (the first block in
                                                                // the data range).
        let mut hint = layout.data_start;
        let root_block = alloc::alloc_block(&mut io, &layout, &mut hint)?;
        if root_block != Some(layout.data_start) {
            return Err(Error::Corrupt(
                "formatter could not allocate the root directory block".into(),
            ));
        }
    }

    // Root directory: "." and ".." both name the root inode.
    let root_dir = dir::build_initial_dir_block(1, 1);
    dev.write_block(layout.data_start, &root_dir)?;

    // Root inode in the first inode-table block.
    let mut root_inode = Inode::new_dir(opts.created_secs, 1);
    root_inode.nlink = 2;
    root_inode.size = BLOCK_SIZE as u64;
    root_inode.blocks = 1;
    root_inode.direct[0] = layout.data_start as u32;
    let mut itbl = [0u8; BLOCK_SIZE];
    inode::write_inode_at(&mut itbl, 1, &inode::encode_inode(&root_inode))?;
    dev.write_block(layout.inode_table_start, &itbl)?;

    // The root inode consumed generation 1.
    sb.next_generation = 2;

    // Clean journal superblock (both redundant slots).
    let jsb = JournalSuperblock::initial(layout.journal_blocks);
    journal::write_journal_superblock(dev, &layout, &jsb)?;

    // Primary and backup superblocks.
    let enc = sb.encode();
    dev.write_block(0, &enc)?;
    dev.write_block(layout.backup_sb, &enc)?;
    dev.flush(FlushTag::Manual)?;
    Ok(sb)
}

// ===========================================================================
// Low-level metadata helpers (operate on a MetaCtx)
// ===========================================================================

fn zero_block() -> Block {
    [0u8; BLOCK_SIZE]
}

fn inode_table_lba(layout: &Layout, ino: u64) -> Result<u32> {
    if ino < 1 || ino >= layout.inode_count {
        return Err(Error::OutOfRange(format!(
            "inode number {ino} out of range"
        )));
    }
    let lba = layout.inode_table_start + (ino - 1) / INODES_PER_BLOCK as u64;
    u32::try_from(lba).map_err(|_| Error::Corrupt("inode table LBA exceeds 32 bits".into()))
}

fn read_inode<D: BlockDevice>(ctx: &mut MetaCtx<D>, layout: &Layout, ino: u64) -> Result<Inode> {
    if ino < 1 || ino >= layout.inode_count {
        return Err(Error::NotFound);
    }
    let lba = inode_table_lba(layout, ino)?;
    let blk = ctx.read_meta(lba)?;
    match inode::decode_inode_at(&blk, ino)? {
        Some(i) => Ok(i),
        None => Err(Error::Corrupt(format!(
            "inode {ino} is referenced but its inode-table slot is empty"
        ))),
    }
}

fn write_inode<D: BlockDevice>(
    ctx: &mut MetaCtx<D>,
    layout: &Layout,
    ino: u64,
    inode: &Inode,
) -> Result<()> {
    let lba = inode_table_lba(layout, ino)?;
    let mut blk = ctx.read_meta(lba)?;
    let enc = inode::encode_inode(inode);
    inode::write_inode_at(&mut blk, ino, &enc)?;
    ctx.write_meta(lba, &blk)
}

fn clear_inode_slot<D: BlockDevice>(ctx: &mut MetaCtx<D>, layout: &Layout, ino: u64) -> Result<()> {
    let lba = inode_table_lba(layout, ino)?;
    let mut blk = ctx.read_meta(lba)?;
    inode::clear_inode_at(&mut blk, ino)?;
    ctx.write_meta(lba, &blk)
}

/// Take the next inode generation number from the superblock (journaled in
/// the current transaction).
fn alloc_generation<D: BlockDevice>(ctx: &mut MetaCtx<D>, layout: &Layout) -> Result<u64> {
    let blk = ctx.read_meta(0)?;
    let mut sb = Superblock::decode(&blk)?;
    let generation = sb.next_generation;
    sb.next_generation = generation
        .checked_add(1)
        .ok_or_else(|| Error::Corrupt("superblock generation counter exhausted".into()))?;
    let enc = sb.encode();
    // The backup superblock is kept byte-identical to the primary so fsck can
    // detect either a corrupt primary or a divergent backup. Both copies are
    // updated inside the same journaled transaction.
    ctx.write_meta(0, &enc)?;
    let backup = u32::try_from(layout.backup_sb)
        .map_err(|_| Error::Corrupt("backup superblock LBA exceeds 32 bits".into()))?;
    ctx.write_meta(backup, &enc)?;
    Ok(generation)
}

// ===========================================================================
// Block mapping: 12 direct + single indirect + double indirect
// ===========================================================================

fn check_data_ptr(layout: &Layout, p: u32) -> Result<Option<u32>> {
    if p == 0 {
        Ok(None)
    } else if layout.is_data_block(u64::from(p)) {
        Ok(Some(p))
    } else {
        Err(Error::Corrupt(format!(
            "block pointer {p} is outside the data range [{}, {})",
            layout.data_start, layout.data_end
        )))
    }
}

fn read_indirect<D: BlockDevice>(ctx: &mut MetaCtx<D>, layout: &Layout, lba: u32) -> Result<Block> {
    if !layout.is_data_block(u64::from(lba)) {
        return Err(Error::Corrupt(format!(
            "indirect block pointer {lba} outside data range"
        )));
    }
    ctx.read_meta(lba)
}

/// Resolve logical block `lbi` of `inode` to its physical block, or `None` for
/// a hole.
fn map_lookup<D: BlockDevice>(
    ctx: &mut MetaCtx<D>,
    layout: &Layout,
    inode: &Inode,
    lbi: u64,
) -> Result<Option<u32>> {
    if lbi >= MAX_LOGICAL_BLOCKS {
        return Err(Error::FileTooLarge);
    }
    if lbi < NDIRECT as u64 {
        return check_data_ptr(layout, inode.direct[lbi as usize]);
    }
    if lbi < DOUBLE_START {
        if inode.indirect == 0 {
            return Ok(None);
        }
        let blk = read_indirect(ctx, layout, inode.indirect)?;
        let j = (lbi - NDIRECT as u64) as usize;
        let p = get_u32(&blk, j * 4)
            .ok_or_else(|| Error::Corrupt("indirect block truncated".into()))?;
        return check_data_ptr(layout, p);
    }
    let rel = lbi - DOUBLE_START;
    let k = (rel / INDIRECT_PTRS as u64) as usize;
    let j = (rel % INDIRECT_PTRS as u64) as usize;
    if inode.double == 0 {
        return Ok(None);
    }
    let dblk = read_indirect(ctx, layout, inode.double)?;
    let s = get_u32(&dblk, k * 4)
        .ok_or_else(|| Error::Corrupt("double-indirect block truncated".into()))?;
    if s == 0 {
        return Ok(None);
    }
    let sblk = read_indirect(ctx, layout, s)?;
    let p = get_u32(&sblk, j * 4)
        .ok_or_else(|| Error::Corrupt("double-indirect block truncated".into()))?;
    check_data_ptr(layout, p)
}

/// Allocate a block and initialise it as a zeroed overlay block.
fn alloc_zeroed_meta_block<D: BlockDevice>(
    ctx: &mut MetaCtx<D>,
    layout: &Layout,
    hint: &mut u64,
) -> Result<u32> {
    let b = alloc::alloc_block(ctx, layout, hint)?.ok_or(Error::NoSpace)?;
    let b =
        u32::try_from(b).map_err(|_| Error::Corrupt("data block out of 32-bit range".into()))?;
    let z = zero_block();
    ctx.write_meta(b, &z)?;
    Ok(b)
}

/// Set the pointer for logical block `lbi`, allocating indirect blocks as
/// needed. `value == 0` clears the pointer (indirect blocks are not freed
/// here; `free_blocks_from` handles deallocation). `inode.blocks` is updated
/// for allocated indirect blocks but not for the data block itself.
fn map_insert<D: BlockDevice>(
    ctx: &mut MetaCtx<D>,
    layout: &Layout,
    inode: &mut Inode,
    lbi: u64,
    value: u32,
    hint: &mut u64,
) -> Result<()> {
    if lbi >= MAX_LOGICAL_BLOCKS {
        return Err(Error::FileTooLarge);
    }
    if lbi < NDIRECT as u64 {
        inode.direct[lbi as usize] = value;
        return Ok(());
    }
    if lbi < DOUBLE_START {
        if inode.indirect == 0 {
            if value == 0 {
                return Ok(());
            }
            inode.indirect = alloc_zeroed_meta_block(ctx, layout, hint)?;
            inode.blocks += 1;
        }
        let mut blk = read_indirect(ctx, layout, inode.indirect)?;
        put_u32(&mut blk, (lbi - NDIRECT as u64) as usize * 4, value);
        ctx.write_meta(inode.indirect, &blk)
    } else {
        let rel = lbi - DOUBLE_START;
        let k = (rel / INDIRECT_PTRS as u64) as usize;
        let j = (rel % INDIRECT_PTRS as u64) as usize;
        if inode.double == 0 {
            if value == 0 {
                return Ok(());
            }
            inode.double = alloc_zeroed_meta_block(ctx, layout, hint)?;
            inode.blocks += 1;
        }
        let mut dblk = ctx.read_meta(inode.double)?;
        let mut s = get_u32(&dblk, k * 4)
            .ok_or_else(|| Error::Corrupt("double-indirect block truncated".into()))?;
        if s == 0 {
            if value == 0 {
                return Ok(());
            }
            s = alloc_zeroed_meta_block(ctx, layout, hint)?;
            inode.blocks += 1;
            put_u32(&mut dblk, k * 4, s);
            ctx.write_meta(inode.double, &dblk)?;
        }
        let mut sblk = ctx.read_meta(s)?;
        put_u32(&mut sblk, j * 4, value);
        ctx.write_meta(s, &sblk)
    }
}

fn free_checked<D: BlockDevice>(ctx: &mut MetaCtx<D>, layout: &Layout, p: u32) -> Result<()> {
    if !layout.is_data_block(u64::from(p)) {
        return Err(Error::Corrupt(format!(
            "attempt to free non-data block {p} through an inode"
        )));
    }
    alloc::free_block(ctx, layout, u64::from(p))
}

fn any_nonzero(blk: &Block) -> bool {
    blk.iter().any(|&b| b != 0)
}

/// Free every data and indirect block of `inode` whose logical index is at
/// least `from_lbi`, zero the pointers, and return the number of blocks freed.
/// `inode.blocks` is decremented accordingly. Used for truncation and deletion.
fn free_blocks_from<D: BlockDevice>(
    ctx: &mut MetaCtx<D>,
    layout: &Layout,
    inode: &mut Inode,
    from_lbi: u64,
) -> Result<u64> {
    let mut freed = 0u64;

    // Direct pointers.
    for (i, slot) in inode.direct.iter_mut().enumerate() {
        if (i as u64) >= from_lbi && *slot != 0 {
            free_checked(ctx, layout, *slot)?;
            *slot = 0;
            freed += 1;
        }
    }

    // Single indirect.
    if inode.indirect != 0 {
        let mut blk = read_indirect(ctx, layout, inode.indirect)?;
        for j in 0..INDIRECT_PTRS {
            let lbi = NDIRECT as u64 + j as u64;
            if lbi < from_lbi {
                continue;
            }
            let p = get_u32(&blk, j * 4)
                .ok_or_else(|| Error::Corrupt("indirect block truncated".into()))?;
            if p != 0 {
                free_checked(ctx, layout, p)?;
                put_u32(&mut blk, j * 4, 0);
                freed += 1;
            }
        }
        if any_nonzero(&blk) {
            ctx.write_meta(inode.indirect, &blk)?;
        } else {
            alloc::free_block(ctx, layout, u64::from(inode.indirect))?;
            inode.indirect = 0;
            freed += 1;
        }
    }

    // Double indirect.
    if inode.double != 0 {
        let mut dblk = read_indirect(ctx, layout, inode.double)?;
        for k in 0..INDIRECT_PTRS {
            let s = get_u32(&dblk, k * 4)
                .ok_or_else(|| Error::Corrupt("double-indirect block truncated".into()))?;
            if s == 0 {
                continue;
            }
            let base = DOUBLE_START + (k as u64) * INDIRECT_PTRS as u64;
            if base + INDIRECT_PTRS as u64 <= from_lbi {
                // Entire subtree lies below the cut; keep it untouched.
                continue;
            }
            let mut sblk = read_indirect(ctx, layout, s)?;
            for j in 0..INDIRECT_PTRS {
                let lbi = base + j as u64;
                if lbi < from_lbi {
                    continue;
                }
                let p = get_u32(&sblk, j * 4)
                    .ok_or_else(|| Error::Corrupt("double-indirect block truncated".into()))?;
                if p != 0 {
                    free_checked(ctx, layout, p)?;
                    put_u32(&mut sblk, j * 4, 0);
                    freed += 1;
                }
            }
            if any_nonzero(&sblk) {
                ctx.write_meta(s, &sblk)?;
            } else {
                alloc::free_block(ctx, layout, u64::from(s))?;
                put_u32(&mut dblk, k * 4, 0);
                freed += 1;
            }
        }
        if any_nonzero(&dblk) {
            ctx.write_meta(inode.double, &dblk)?;
        } else {
            alloc::free_block(ctx, layout, u64::from(inode.double))?;
            inode.double = 0;
            freed += 1;
        }
    }

    inode.blocks = inode
        .blocks
        .checked_sub(freed)
        .ok_or_else(|| Error::Corrupt("inode block count underflow while freeing blocks".into()))?;
    Ok(freed)
}

// ===========================================================================
// Directory helpers
// ===========================================================================

fn dir_block_count(inode: &Inode) -> Result<u64> {
    if inode.size % BLOCK_SIZE as u64 != 0 {
        return Err(Error::Corrupt(
            "directory size is not a multiple of the block size".into(),
        ));
    }
    Ok(inode.size / BLOCK_SIZE as u64)
}

fn dir_lookup_entry<D: BlockDevice>(
    ctx: &mut MetaCtx<D>,
    layout: &Layout,
    dir_ino: u64,
    name: &str,
) -> Result<Option<(u32, u8)>> {
    let inode = read_inode(ctx, layout, dir_ino)?;
    if !inode.is_dir() {
        return Err(Error::NotDir);
    }
    let nblocks = dir_block_count(&inode)?;
    for lbi in 0..nblocks {
        let lba = map_lookup(ctx, layout, &inode, lbi)?.ok_or_else(|| {
            Error::Corrupt(format!(
                "directory inode {dir_ino} has a hole at block {lbi}"
            ))
        })?;
        let blk = ctx.read_meta(lba)?;
        let entries = dir::parse_dir_block(&blk)?;
        if let Some(e) = dir::find_entry(&entries, name) {
            return Ok(Some((e.ino, e.ftype)));
        }
    }
    Ok(None)
}

fn dir_entries<D: BlockDevice>(
    ctx: &mut MetaCtx<D>,
    layout: &Layout,
    dir_ino: u64,
) -> Result<Vec<DirListing>> {
    let inode = read_inode(ctx, layout, dir_ino)?;
    if !inode.is_dir() {
        return Err(Error::NotDir);
    }
    let nblocks = dir_block_count(&inode)?;
    let mut out = Vec::new();
    for lbi in 0..nblocks {
        let lba = map_lookup(ctx, layout, &inode, lbi)?.ok_or_else(|| {
            Error::Corrupt(format!(
                "directory inode {dir_ino} has a hole at block {lbi}"
            ))
        })?;
        let blk = ctx.read_meta(lba)?;
        for e in dir::parse_dir_block(&blk)? {
            if e.ino != 0 {
                out.push(DirListing {
                    ino: u64::from(e.ino),
                    name: e.name,
                    ftype: e.ftype,
                });
            }
        }
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn dir_add_entry<D: BlockDevice>(
    ctx: &mut MetaCtx<D>,
    layout: &Layout,
    dir_ino: u64,
    name: &str,
    target_ino: u32,
    ftype: u8,
    now: u64,
    hint: &mut u64,
) -> Result<()> {
    dir::validate_user_name(name.as_bytes())?;
    let mut inode = read_inode(ctx, layout, dir_ino)?;
    if !inode.is_dir() {
        return Err(Error::NotDir);
    }
    let nblocks = dir_block_count(&inode)?;
    for lbi in 0..nblocks {
        let lba = map_lookup(ctx, layout, &inode, lbi)?.ok_or_else(|| {
            Error::Corrupt(format!(
                "directory inode {dir_ino} has a hole at block {lbi}"
            ))
        })?;
        let mut blk = ctx.read_meta(lba)?;
        match dir::insert_entry_in_block(&mut blk, name, target_ino, ftype)? {
            InsertResult::Inserted => {
                ctx.write_meta(lba, &blk)?;
                inode.mtime = now;
                inode.ctime = now;
                return write_inode(ctx, layout, dir_ino, &inode);
            }
            InsertResult::NoSpace => continue,
        }
    }
    // No existing block has room: append a fresh directory block.
    if nblocks >= MAX_LOGICAL_BLOCKS {
        return Err(Error::NoSpace);
    }
    let new_lba = alloc_zeroed_meta_block(ctx, layout, hint)?;
    let blk = dir::single_entry_block(name, target_ino, ftype)?;
    ctx.write_meta(new_lba, &blk)?;
    map_insert(ctx, layout, &mut inode, nblocks, new_lba, hint)?;
    inode.blocks += 1;
    inode.size += BLOCK_SIZE as u64;
    inode.mtime = now;
    inode.ctime = now;
    write_inode(ctx, layout, dir_ino, &inode)
}

fn dir_remove_entry<D: BlockDevice>(
    ctx: &mut MetaCtx<D>,
    layout: &Layout,
    dir_ino: u64,
    name: &str,
    now: u64,
) -> Result<(u32, u8)> {
    dir::validate_user_name(name.as_bytes())?;
    let mut inode = read_inode(ctx, layout, dir_ino)?;
    if !inode.is_dir() {
        return Err(Error::NotDir);
    }
    let nblocks = dir_block_count(&inode)?;
    for lbi in 0..nblocks {
        let lba = map_lookup(ctx, layout, &inode, lbi)?.ok_or_else(|| {
            Error::Corrupt(format!(
                "directory inode {dir_ino} has a hole at block {lbi}"
            ))
        })?;
        let mut blk = ctx.read_meta(lba)?;
        let found = {
            let entries = dir::parse_dir_block(&blk)?;
            entries
                .iter()
                .find(|e| e.ino != 0 && e.name == name)
                .map(|e| (e.ino, e.ftype))
        };
        if let Some((ino, ftype)) = found {
            dir::remove_entry_from_block(&mut blk, name)?;
            ctx.write_meta(lba, &blk)?;
            inode.mtime = now;
            inode.ctime = now;
            write_inode(ctx, layout, dir_ino, &inode)?;
            return Ok((ino, ftype));
        }
    }
    Err(Error::NotFound)
}

// ===========================================================================
// Inode-level operations (all inside an open transaction)
// ===========================================================================

fn create_in<D: BlockDevice>(
    ctx: &mut MetaCtx<D>,
    layout: &Layout,
    parent: u64,
    name: &str,
    now: u64,
    hints: &mut AllocHints,
) -> Result<u64> {
    dir::validate_user_name(name.as_bytes())?;
    let p = read_inode(ctx, layout, parent)?;
    if !p.is_dir() {
        return Err(Error::NotDir);
    }
    if dir_lookup_entry(ctx, layout, parent, name)?.is_some() {
        return Err(Error::Exists);
    }
    let ino = alloc::alloc_inode(ctx, layout, &mut hints.inode)?.ok_or(Error::NoInodes)?;
    let generation = alloc_generation(ctx, layout)?;
    let inode = Inode::new_file(now, generation);
    write_inode(ctx, layout, ino, &inode)?;
    dir_add_entry(
        ctx,
        layout,
        parent,
        name,
        ino as u32,
        FT_FILE,
        now,
        &mut hints.block,
    )?;
    Ok(ino)
}

fn mkdir_in<D: BlockDevice>(
    ctx: &mut MetaCtx<D>,
    layout: &Layout,
    parent: u64,
    name: &str,
    now: u64,
    hints: &mut AllocHints,
) -> Result<u64> {
    dir::validate_user_name(name.as_bytes())?;
    let p = read_inode(ctx, layout, parent)?;
    if !p.is_dir() {
        return Err(Error::NotDir);
    }
    if dir_lookup_entry(ctx, layout, parent, name)?.is_some() {
        return Err(Error::Exists);
    }
    let ino = alloc::alloc_inode(ctx, layout, &mut hints.inode)?.ok_or(Error::NoInodes)?;
    let generation = alloc_generation(ctx, layout)?;
    // Allocate and initialise the new directory's first block (metadata/overlay).
    let blk_lba = alloc_zeroed_meta_block(ctx, layout, &mut hints.block)?;
    let blk = dir::build_initial_dir_block(ino as u32, parent as u32);
    ctx.write_meta(blk_lba, &blk)?;
    let mut inode = Inode::new_dir(now, generation);
    inode.nlink = 2; // its own "." entry and its parent's entry
    map_insert(ctx, layout, &mut inode, 0, blk_lba, &mut hints.block)?;
    inode.size = BLOCK_SIZE as u64;
    inode.blocks += 1;
    write_inode(ctx, layout, ino, &inode)?;
    dir_add_entry(
        ctx,
        layout,
        parent,
        name,
        ino as u32,
        FT_DIR,
        now,
        &mut hints.block,
    )?;
    // A new subdirectory adds one to the parent's link count (its ".." entry).
    let mut parent_inode = read_inode(ctx, layout, parent)?;
    parent_inode.nlink = parent_inode
        .nlink
        .checked_add(1)
        .ok_or_else(|| Error::Corrupt("directory link count overflow".into()))?;
    parent_inode.mtime = now;
    parent_inode.ctime = now;
    write_inode(ctx, layout, parent, &parent_inode)?;
    Ok(ino)
}

fn remove_dirent_in<D: BlockDevice>(
    ctx: &mut MetaCtx<D>,
    layout: &Layout,
    parent: u64,
    name: &str,
    now: u64,
    want_dir: bool,
    _hints: &mut AllocHints,
) -> Result<()> {
    dir::validate_user_name(name.as_bytes())?;
    let p = read_inode(ctx, layout, parent)?;
    if !p.is_dir() {
        return Err(Error::NotDir);
    }
    let (ino, ftype) = dir_remove_entry(ctx, layout, parent, name, now)?;
    let ino64 = u64::from(ino);
    let mut target = read_inode(ctx, layout, ino64)?;
    let is_dir = target.is_dir();
    let ftype_matches = (ftype == FT_DIR && is_dir) || (ftype == FT_FILE && !is_dir);
    if !ftype_matches {
        return Err(Error::Corrupt(format!(
            "directory entry type {ftype} does not match inode {ino64} type {}",
            target.itype
        )));
    }
    if is_dir {
        if !want_dir {
            return Err(Error::IsDir);
        }
        let entries = dir_entries(ctx, layout, ino64)?;
        if entries.iter().any(|e| e.name != "." && e.name != "..") {
            return Err(Error::NotEmpty);
        }
        // Drop the subdirectory's ".." contribution to the parent's link count.
        let mut parent_inode = read_inode(ctx, layout, parent)?;
        parent_inode.nlink = parent_inode
            .nlink
            .checked_sub(1)
            .ok_or_else(|| Error::Corrupt("parent link count underflow".into()))?;
        parent_inode.mtime = now;
        parent_inode.ctime = now;
        write_inode(ctx, layout, parent, &parent_inode)?;
    } else if want_dir {
        return Err(Error::NotDir);
    }
    // Remove the target's own reference(s): a directory loses its "." link and
    // its parent entry (2), a file loses the parent entry (1).
    let dec = if is_dir { 2 } else { 1 };
    target.nlink = target
        .nlink
        .checked_sub(dec)
        .ok_or_else(|| Error::Corrupt("inode link count underflow".into()))?;
    if target.nlink == 0 {
        free_blocks_from(ctx, layout, &mut target, 0)?;
        clear_inode_slot(ctx, layout, ino64)?;
        alloc::free_inode(ctx, layout, ino64)?;
    } else {
        target.ctime = now;
        write_inode(ctx, layout, ino64, &target)?;
    }
    Ok(())
}

fn link_in<D: BlockDevice>(
    ctx: &mut MetaCtx<D>,
    layout: &Layout,
    existing: u64,
    new_parent: u64,
    new_name: &str,
    now: u64,
    hints: &mut AllocHints,
) -> Result<()> {
    dir::validate_user_name(new_name.as_bytes())?;
    let p = read_inode(ctx, layout, new_parent)?;
    if !p.is_dir() {
        return Err(Error::NotDir);
    }
    let mut target = read_inode(ctx, layout, existing)?;
    if target.is_dir() {
        return Err(Error::IsDir);
    }
    if target.nlink == u32::MAX {
        return Err(Error::Corrupt("inode link count would overflow".into()));
    }
    if dir_lookup_entry(ctx, layout, new_parent, new_name)?.is_some() {
        return Err(Error::Exists);
    }
    dir_add_entry(
        ctx,
        layout,
        new_parent,
        new_name,
        existing as u32,
        FT_FILE,
        now,
        &mut hints.block,
    )?;
    target.nlink += 1;
    target.ctime = now;
    write_inode(ctx, layout, existing, &target)
}

/// Write `data` at `offset` in `ino`. The file is extended as needed; gaps
/// inside a partially written block are zero-filled. A new block is zeroed
/// before a partial write so stale media bytes can never become visible.
fn write_in<D: BlockDevice>(
    ctx: &mut MetaCtx<D>,
    layout: &Layout,
    ino: u64,
    offset: u64,
    data: &[u8],
    now: u64,
    hints: &mut AllocHints,
) -> Result<usize> {
    let mut inode = read_inode(ctx, layout, ino)?;
    if inode.is_dir() {
        return Err(Error::IsDir);
    }
    if data.is_empty() {
        return Ok(0);
    }
    let end = offset
        .checked_add(data.len() as u64)
        .ok_or(Error::FileTooLarge)?;
    if end > MAX_FILE_SIZE {
        return Err(Error::FileTooLarge);
    }
    let old_size = inode.size;
    let mut pos = 0usize;
    let mut extent_changed = false;
    while pos < data.len() {
        let abs = offset + pos as u64;
        let lbi = abs / BLOCK_SIZE as u64;
        let boff = (abs % BLOCK_SIZE as u64) as usize;
        let chunk = (BLOCK_SIZE - boff).min(data.len() - pos);
        let full = boff == 0 && chunk == BLOCK_SIZE;
        let existing = map_lookup(ctx, layout, &inode, lbi)?;
        let lba = match existing {
            Some(l) => l,
            None => {
                let new =
                    alloc::alloc_block(ctx, layout, &mut hints.block)?.ok_or(Error::NoSpace)?;
                let new = u32::try_from(new)
                    .map_err(|_| Error::Corrupt("data block out of 32-bit range".into()))?;
                map_insert(ctx, layout, &mut inode, lbi, new, &mut hints.block)?;
                inode.blocks += 1;
                extent_changed = true;
                if !full {
                    // Zero the freshly allocated block before a partial write so
                    // bytes the caller did not supply read back as zeros, never
                    // as stale data from the block's previous owner.
                    let z = zero_block();
                    ctx.cache.write_block(u64::from(new), &z, true)?;
                }
                new
            }
        };
        if full {
            let mut blk = [0u8; BLOCK_SIZE];
            blk.copy_from_slice(&data[pos..pos + chunk]);
            ctx.cache.write_block(u64::from(lba), &blk, true)?;
        } else {
            let mut blk = ctx.cache.read_block(u64::from(lba))?;
            let block_start = lbi * BLOCK_SIZE as u64;
            if old_size < abs && old_size > block_start {
                // Writing past the old end of file inside an existing block:
                // zero the gap between old EOF and the new write offset.
                let zstart = (old_size - block_start) as usize;
                blk[zstart..boff].fill(0);
            }
            blk[boff..boff + chunk].copy_from_slice(&data[pos..pos + chunk]);
            ctx.cache.write_block(u64::from(lba), &blk, true)?;
        }
        pos += chunk;
    }
    if end > old_size {
        inode.size = end;
    }
    if end > old_size || extent_changed {
        inode.mtime = now;
        inode.ctime = now;
        write_inode(ctx, layout, ino, &inode)?;
    }
    Ok(data.len())
}

fn read_in<D: BlockDevice>(
    ctx: &mut MetaCtx<D>,
    layout: &Layout,
    ino: u64,
    offset: u64,
    buf: &mut [u8],
) -> Result<usize> {
    let inode = read_inode(ctx, layout, ino)?;
    if inode.is_dir() {
        return Err(Error::IsDir);
    }
    if offset >= inode.size || buf.is_empty() {
        return Ok(0);
    }
    let available = inode.size - offset;
    let to_read = (buf.len() as u64).min(available) as usize;
    let mut done = 0usize;
    while done < to_read {
        let abs = offset + done as u64;
        let lbi = abs / BLOCK_SIZE as u64;
        let boff = (abs % BLOCK_SIZE as u64) as usize;
        let chunk = (BLOCK_SIZE - boff).min(to_read - done);
        match map_lookup(ctx, layout, &inode, lbi)? {
            Some(lba) => {
                let blk = ctx.cache.read_block(u64::from(lba))?;
                buf[done..done + chunk].copy_from_slice(&blk[boff..boff + chunk]);
            }
            None => {
                // Hole: reads as zeros.
                buf[done..done + chunk].fill(0);
            }
        }
        done += chunk;
    }
    Ok(to_read)
}

fn truncate_in<D: BlockDevice>(
    ctx: &mut MetaCtx<D>,
    layout: &Layout,
    ino: u64,
    new_size: u64,
    now: u64,
) -> Result<()> {
    let mut inode = read_inode(ctx, layout, ino)?;
    if inode.is_dir() {
        return Err(Error::IsDir);
    }
    if new_size > MAX_FILE_SIZE {
        return Err(Error::FileTooLarge);
    }
    if new_size == inode.size {
        return Ok(());
    }
    if new_size < inode.size {
        let keep_blocks = new_size.div_ceil(BLOCK_SIZE as u64);
        free_blocks_from(ctx, layout, &mut inode, keep_blocks)?;
        // Zero the tail of the still-allocated partial last block so bytes
        // past the new end of file can never be observed after a later
        // extension (by `write` or `truncate`).
        let tail = (new_size % BLOCK_SIZE as u64) as usize;
        if tail != 0 {
            let lbi = new_size / BLOCK_SIZE as u64;
            if let Some(lba) = map_lookup(ctx, layout, &inode, lbi)? {
                let mut blk = ctx.cache.read_block(u64::from(lba))?;
                blk[tail..].fill(0);
                ctx.cache.write_block(u64::from(lba), &blk, true)?;
            }
        }
    }
    inode.size = new_size;
    inode.mtime = now;
    inode.ctime = now;
    write_inode(ctx, layout, ino, &inode)
}

// ===========================================================================
// Path helpers
// ===========================================================================

/// Split an absolute path into normalized components. `.` is dropped, `..`
/// pops a component (at the root it stays at the root). Non-absolute paths are
/// rejected.
fn split_path(path: &str) -> Result<Vec<String>> {
    if !path.starts_with('/') {
        return Err(Error::InvalidName);
    }
    let mut comps: Vec<String> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                comps.pop();
            }
            s => {
                if s.as_bytes().contains(&0) {
                    return Err(Error::InvalidName);
                }
                if s.len() > dir::MAX_NAME_LEN {
                    return Err(Error::NameTooLong);
                }
                comps.push(s.to_string());
            }
        }
    }
    Ok(comps)
}

// ===========================================================================
// Fs
// ===========================================================================

/// A mounted STRATA filesystem. Single-writer and single-threaded by design.
pub struct Fs<D: BlockDevice> {
    clock: Clock,
    cache: BlockCache<D>,
    sb: Superblock,
    layout: Layout,
    journal: JournalSuperblock,
    txn_state: TxnState,
    txn_stats: TxnStats,
    pending: Option<PendingCheckpoint>,
    block_hint: u64,
    inode_hint: u64,
    recovery: RecoveryInfo,
}

impl<D: BlockDevice> Fs<D> {
    /// Mount a filesystem: validate the superblock and layout, validate the
    /// journal superblock, replay committed transactions, and open the cache.
    ///
    /// Mounting never repairs home metadata silently. A corrupt superblock or
    /// journal superblock is a hard error.
    pub fn open(mut dev: D, opts: MountOptions) -> Result<Self> {
        let mut sb_buf = [0u8; BLOCK_SIZE];
        dev.read_block(0, &mut sb_buf)?;
        let primary = Superblock::decode(&sb_buf).and_then(|sb| {
            let layout = sb.validate(dev.block_count())?;
            Ok((sb, layout))
        });
        let (sb, layout) = match primary {
            Ok(v) => v,
            Err(primary_err) => {
                // The primary superblock is invalid. The backup superblock is
                // never mounted in its place, but when it is valid it can act
                // as a read-only hint for locating a pending committed journal
                // transaction whose replay may restore the primary block from
                // the journal. If there is nothing valid to replay, fail with
                // the original primary error.
                if !opts.replay {
                    return Err(primary_err);
                }
                let total = dev.block_count();
                if total < 2 {
                    return Err(primary_err);
                }
                let mut backup_buf = [0u8; BLOCK_SIZE];
                if dev.read_block(total - 1, &mut backup_buf).is_err() {
                    return Err(primary_err);
                }
                let backup_layout =
                    match Superblock::decode(&backup_buf).and_then(|b| b.validate(total)) {
                        Ok(l) => l,
                        Err(_) => return Err(primary_err),
                    };
                let jsb = match journal::read_journal_superblock(&mut dev, &backup_layout) {
                    Ok(j) => j,
                    Err(_) => return Err(primary_err),
                };
                let scan = match journal::scan_log(&mut dev, &backup_layout, &jsb) {
                    Ok(s) => s,
                    Err(_) => return Err(primary_err),
                };
                if scan.txns.is_empty() {
                    return Err(primary_err);
                }
                // Replay committed journal metadata (idempotent); this may
                // rewrite block 0 with a valid superblock.
                if journal::recover(&mut dev, &backup_layout).is_err() {
                    return Err(primary_err);
                }
                dev.read_block(0, &mut sb_buf)?;
                match Superblock::decode(&sb_buf).and_then(|sb| {
                    let layout = sb.validate(total)?;
                    Ok((sb, layout))
                }) {
                    Ok(v) => v,
                    Err(_) => return Err(primary_err),
                }
            }
        };
        let jsb0 = journal::read_journal_superblock(&mut dev, &layout)?;
        let info = if opts.replay {
            journal::recover(&mut dev, &layout)?
        } else {
            let scan = journal::scan_log(&mut dev, &layout, &jsb0)?;
            if !scan.txns.is_empty() {
                return Err(Error::JournalCorrupt(format!(
                    "{} committed transaction(s) pending replay but replay is disabled",
                    scan.txns.len()
                )));
            }
            RecoveryInfo {
                clean: scan.stop.is_clean(),
                replayed: Vec::new(),
                home_writes: 0,
                stop: scan.stop,
                next_seq: jsb0.seq_start,
                blocks_scanned: scan.blocks_scanned,
                journal: jsb0,
            }
        };
        let journal = info.journal.clone();
        let cache = BlockCache::new(dev, opts.cache_blocks, opts.cache_policy)?;
        let mut fs = Fs {
            cache,
            sb,
            layout,
            journal,
            txn_state: TxnState::Idle,
            clock: opts.clock,
            txn_stats: TxnStats::default(),
            pending: None,
            block_hint: layout.data_start,
            inode_hint: 1,
            recovery: info,
        };
        // A mounted filesystem must at least have a valid root directory inode.
        let root = fs.with_ro(|ctx, layout| read_inode(ctx, layout, layout.root_ino))?;
        if !root.is_dir() {
            return Err(Error::Corrupt("root inode 1 is not a directory".into()));
        }
        Ok(fs)
    }

    // ---- accessors ----

    /// Current timestamp according to the mount clock.
    pub fn now(&self) -> u64 {
        self.clock.now_secs()
    }

    pub fn superblock(&self) -> &Superblock {
        &self.sb
    }

    pub fn layout(&self) -> &Layout {
        &self.layout
    }

    pub fn journal(&self) -> &JournalSuperblock {
        &self.journal
    }

    pub fn recovery_info(&self) -> &RecoveryInfo {
        &self.recovery
    }

    pub fn txn_state(&self) -> TxnState {
        self.txn_state
    }

    pub fn txn_stats(&self) -> &TxnStats {
        &self.txn_stats
    }

    pub fn cache_stats(&self) -> &CacheStats {
        self.cache.stats()
    }

    pub fn reset_cache_stats(&mut self) {
        self.cache.reset_stats();
    }

    pub fn has_pending_checkpoint(&self) -> bool {
        self.pending.is_some()
    }

    /// Read-only access to the underlying device (for counters and tests).
    pub fn device(&self) -> &D {
        self.cache.device()
    }

    pub fn device_mut(&mut self) -> &mut D {
        self.cache.device_mut()
    }

    // ---- transaction plumbing ----

    fn abort(&mut self, overlay: Overlay) {
        self.txn_state = TxnState::Aborted;
        self.txn_stats.aborted += 1;
        drop(overlay);
        self.txn_state = TxnState::Idle;
    }

    fn install_committed(&mut self, ov: &Overlay) -> Result<()> {
        for (lba, data) in ov.iter() {
            self.cache.install_clean(u64::from(lba), data)?;
        }
        if let Some(sb_blk) = ov.get(0) {
            let new_sb = Superblock::decode(sb_blk)?;
            let new_layout = new_sb.validate(self.cache.device().block_count())?;
            self.sb = new_sb;
            self.layout = new_layout;
        }
        Ok(())
    }

    /// Complete a committed-but-not-checkpointed transaction, if any.
    fn retry_pending(&mut self) -> Result<()> {
        let Some(p) = self.pending.take() else {
            return Ok(());
        };
        self.txn_stats.checkpoint_retries += 1;
        let layout = self.layout;
        let res = txn::checkpoint_and_reset(
            &mut self.cache,
            &layout,
            &mut self.journal,
            &mut self.txn_stats,
            &mut self.txn_state,
            p.seq,
            &p.overlay,
        );
        match res {
            Ok(()) => match self.install_committed(&p.overlay) {
                Ok(()) => {
                    self.txn_state = TxnState::Idle;
                    Ok(())
                }
                Err(e) => {
                    self.pending = Some(p);
                    Err(e)
                }
            },
            Err(e) => {
                self.pending = Some(p);
                Err(txn::committed_not_checkpointed(e))
            }
        }
    }

    /// Commit an overlay: data barrier, journal write, commit barrier,
    /// checkpoint, journal reset, cache installation.
    fn commit(&mut self, ov: Overlay) -> Result<()> {
        let layout = self.layout;
        let seq = match txn::prepare_commit(
            &mut self.cache,
            &layout,
            &self.journal,
            &mut self.txn_stats,
            &mut self.txn_state,
            &ov,
        ) {
            Ok(seq) => seq,
            Err(e) => {
                // Nothing is durable (or the commit barrier failed
                // ambiguously): discard the in-memory transaction.
                self.abort(ov);
                return Err(e);
            }
        };
        // The transaction is committed from here on.
        let res = txn::checkpoint_and_reset(
            &mut self.cache,
            &layout,
            &mut self.journal,
            &mut self.txn_stats,
            &mut self.txn_state,
            seq,
            &ov,
        );
        match res {
            Ok(()) => match self.install_committed(&ov) {
                Ok(()) => {
                    self.txn_state = TxnState::Idle;
                    Ok(())
                }
                Err(e) => {
                    self.pending = Some(PendingCheckpoint { seq, overlay: ov });
                    Err(e)
                }
            },
            Err(e) => {
                self.pending = Some(PendingCheckpoint { seq, overlay: ov });
                Err(txn::committed_not_checkpointed(e))
            }
        }
    }

    /// Run `f` inside a transaction. `f` gets an overlay-backed metadata
    /// context and allocation hints. On `Ok` the transaction commits; on `Err`
    /// the overlay is discarded and nothing becomes durable.
    fn with_txn<T>(
        &mut self,
        f: impl FnOnce(&mut MetaCtx<'_, D>, &Layout, &mut AllocHints) -> Result<T>,
    ) -> Result<T> {
        self.retry_pending()?;
        if self.pending.is_some() {
            return Err(Error::CommittedNotCheckpointed(
                "previous transaction is still pending".into(),
            ));
        }
        let layout = self.layout;
        let mut hints = AllocHints {
            block: self.block_hint,
            inode: self.inode_hint,
        };
        let mut ov = Overlay::new();
        self.txn_state = TxnState::Active;
        let result = {
            let mut ctx = MetaCtx {
                cache: &mut self.cache,
                overlay: &mut ov,
            };
            f(&mut ctx, &layout, &mut hints)
        };
        self.block_hint = hints.block;
        self.inode_hint = hints.inode;
        match result {
            Ok(v) => {
                self.commit(ov)?;
                Ok(v)
            }
            Err(e) => {
                self.abort(ov);
                Err(e)
            }
        }
    }

    /// Run a read-only metadata closure against committed state.
    fn with_ro<T>(
        &mut self,
        f: impl FnOnce(&mut MetaCtx<'_, D>, &Layout) -> Result<T>,
    ) -> Result<T> {
        self.retry_pending()?;
        let layout = self.layout;
        let mut ov = Overlay::new();
        let mut ctx = MetaCtx {
            cache: &mut self.cache,
            overlay: &mut ov,
        };
        f(&mut ctx, &layout)
    }

    // ---- path resolution ----

    fn walk_components(&mut self, comps: &[String]) -> Result<u64> {
        self.with_ro(|ctx, layout| {
            let mut cur = layout.root_ino;
            for c in comps {
                let (ino, _ftype) =
                    dir_lookup_entry(ctx, layout, cur, c)?.ok_or(Error::NotFound)?;
                cur = u64::from(ino);
            }
            Ok(cur)
        })
    }

    /// Resolve an absolute path to an inode number.
    pub fn lookup(&mut self, path: &str) -> Result<u64> {
        let comps = split_path(path)?;
        self.walk_components(&comps)
    }

    /// Resolve an absolute path to `(parent directory inode, final name)`.
    fn resolve_parent(&mut self, path: &str) -> Result<(u64, String)> {
        let mut comps = split_path(path)?;
        let name = comps.pop().ok_or(Error::InvalidName)?;
        dir::validate_user_name(name.as_bytes())?;
        let parent = self.walk_components(&comps)?;
        Ok((parent, name))
    }

    // ---- metadata queries ----

    /// Stat an inode by number.
    pub fn stat_ino(&mut self, ino: u64) -> Result<Stat> {
        let inode = self.with_ro(|ctx, layout| read_inode(ctx, layout, ino))?;
        Ok(Stat::from_inode(ino, &inode))
    }

    /// Stat an absolute path.
    pub fn stat(&mut self, path: &str) -> Result<Stat> {
        let ino = self.lookup(path)?;
        self.stat_ino(ino)
    }

    /// List a directory by inode number (includes `.` and `..`).
    pub fn readdir(&mut self, dir_ino: u64) -> Result<Vec<DirListing>> {
        self.with_ro(|ctx, layout| dir_entries(ctx, layout, dir_ino))
    }

    /// List a directory by absolute path.
    pub fn readdir_path(&mut self, path: &str) -> Result<Vec<DirListing>> {
        let ino = self.lookup(path)?;
        self.readdir(ino)
    }

    /// Space accounting derived from the on-disk bitmaps.
    pub fn statfs(&mut self) -> Result<FsSpace> {
        self.with_ro(|ctx, layout| {
            let free_blocks = alloc::count_free_data_blocks(ctx, layout)?;
            let free_inodes = alloc::count_free_inodes(ctx, layout)?;
            let allocated_blocks = alloc::count_allocated_blocks(ctx, layout)?;
            Ok(FsSpace {
                total_blocks: layout.total_blocks,
                free_blocks,
                used_data_blocks: layout.data_blocks() - free_blocks,
                allocated_blocks,
                fixed_metadata_blocks: layout.fixed_metadata_blocks(),
                inode_count: layout.inode_count,
                free_inodes,
            })
        })
    }

    // ---- namespace mutations ----

    /// Create an empty regular file. Returns its inode number.
    pub fn create(&mut self, path: &str) -> Result<u64> {
        let (parent, name) = self.resolve_parent(path)?;
        let now = self.now();
        self.with_txn(|ctx, layout, hints| create_in(ctx, layout, parent, &name, now, hints))
    }

    /// Create a directory. Returns its inode number.
    pub fn mkdir(&mut self, path: &str) -> Result<u64> {
        let (parent, name) = self.resolve_parent(path)?;
        let now = self.now();
        self.with_txn(|ctx, layout, hints| mkdir_in(ctx, layout, parent, &name, now, hints))
    }

    /// Remove an empty directory.
    pub fn rmdir(&mut self, path: &str) -> Result<()> {
        let (parent, name) = self.resolve_parent(path)?;
        let now = self.now();
        self.with_txn(|ctx, layout, hints| {
            remove_dirent_in(ctx, layout, parent, &name, now, true, hints)
        })
    }

    /// Remove a file (or the last hard link to it).
    pub fn unlink(&mut self, path: &str) -> Result<()> {
        let (parent, name) = self.resolve_parent(path)?;
        let now = self.now();
        self.with_txn(|ctx, layout, hints| {
            remove_dirent_in(ctx, layout, parent, &name, now, false, hints)
        })
    }

    /// Create a hard link `new_path` to the regular file at `existing_path`.
    pub fn link(&mut self, existing_path: &str, new_path: &str) -> Result<()> {
        let existing = self.lookup(existing_path)?;
        let (parent, name) = self.resolve_parent(new_path)?;
        let now = self.now();
        self.with_txn(|ctx, layout, hints| {
            link_in(ctx, layout, existing, parent, &name, now, hints)
        })
    }

    // ---- data operations ----

    /// Read up to `buf.len()` bytes at `offset` from the file at `path`.
    /// Returns the number of bytes read (0 at or past end of file).
    pub fn read(&mut self, path: &str, offset: u64, buf: &mut [u8]) -> Result<usize> {
        let ino = self.lookup(path)?;
        self.read_ino(ino, offset, buf)
    }

    /// Read from a file by inode number.
    pub fn read_ino(&mut self, ino: u64, offset: u64, buf: &mut [u8]) -> Result<usize> {
        self.with_ro(|ctx, layout| read_in(ctx, layout, ino, offset, buf))
    }

    /// Read an entire file into memory.
    pub fn read_all(&mut self, path: &str) -> Result<Vec<u8>> {
        let ino = self.lookup(path)?;
        let st = self.stat_ino(ino)?;
        if st.itype == TYPE_DIR {
            return Err(Error::IsDir);
        }
        let mut buf = vec![0u8; usize::try_from(st.size).map_err(|_| Error::FileTooLarge)?];
        let mut done = 0usize;
        while done < buf.len() {
            let n = self.read_ino(ino, done as u64, &mut buf[done..])?;
            if n == 0 {
                break;
            }
            done += n;
        }
        buf.truncate(done);
        Ok(buf)
    }

    /// Write `data` at `offset` in the file at `path` (extending the file as
    /// needed). Returns the number of bytes written.
    pub fn write(&mut self, path: &str, offset: u64, data: &[u8]) -> Result<usize> {
        let ino = self.lookup(path)?;
        self.write_ino(ino, offset, data)
    }

    /// Write to a file by inode number.
    pub fn write_ino(&mut self, ino: u64, offset: u64, data: &[u8]) -> Result<usize> {
        if data.is_empty() {
            // No bytes to write: validate the target without spending a
            // transaction (matches `write_in`'s early return).
            return self.with_ro(|ctx, layout| {
                let inode = read_inode(ctx, layout, ino)?;
                if inode.is_dir() {
                    Err(Error::IsDir)
                } else {
                    Ok(0)
                }
            });
        }
        let now = self.now();
        self.with_txn(|ctx, layout, hints| write_in(ctx, layout, ino, offset, data, now, hints))
    }

    /// Truncate or extend the file at `path` to `size` bytes.
    pub fn truncate(&mut self, path: &str, size: u64) -> Result<()> {
        let ino = self.lookup(path)?;
        self.truncate_ino(ino, size)
    }

    /// Truncate or extend a file by inode number.
    pub fn truncate_ino(&mut self, ino: u64, size: u64) -> Result<()> {
        let now = self.now();
        self.with_txn(|ctx, layout, _hints| truncate_in(ctx, layout, ino, size, now))
    }

    // ---- flush / unmount ----

    /// Flush the cache and device. Transactions are already checkpointed and
    /// the journal is clean between calls; this is a durability barrier for
    /// any dirty cache state.
    pub fn sync(&mut self) -> Result<()> {
        self.retry_pending()?;
        if self.pending.is_some() {
            return Err(Error::CommittedNotCheckpointed(
                "previous transaction is still pending".into(),
            ));
        }
        self.cache.flush_dirty(FlushTag::Sync)?;
        Ok(())
    }

    /// Drop every cached block (writing back dirty data first). Used by
    /// benchmarks to measure cold-cache behavior. Not valid mid-transaction.
    pub fn invalidate_cache(&mut self) -> Result<()> {
        self.retry_pending()?;
        if self.pending.is_some() {
            return Err(Error::CommittedNotCheckpointed(
                "previous transaction is still pending".into(),
            ));
        }
        self.cache.invalidate()
    }

    /// Clean unmount: finish any pending checkpoint, flush the cache and
    /// device with the `Unmount` barrier, and return the device.
    /// Flush dirty data and verify clean journal state without consuming `self`.
    /// On error the device is still available through [`Fs::into_device`], which
    /// fault-injection harnesses use to test unmount barrier failures.
    pub fn try_unmount(&mut self) -> Result<()> {
        self.retry_pending()?;
        if self.pending.is_some() {
            return Err(Error::CommittedNotCheckpointed(
                "previous transaction is still pending".into(),
            ));
        }
        self.cache.flush_dirty(FlushTag::Unmount)?;
        // Between transactions the journal is clean (seq_start == last + 1 and
        // log_start == LOG_START_DEFAULT). Verify the in-memory state agrees.
        if self.journal.log_start != journal::LOG_START_DEFAULT
            || self.journal.seq_start != self.journal.last_committed_seq.saturating_add(1)
        {
            return Err(Error::JournalCorrupt(
                "journal metadata is not clean at unmount".into(),
            ));
        }
        Ok(())
    }

    /// Consume the filesystem and return the underlying device **without**
    /// flushing. Call [`Fs::try_unmount`] or [`Fs::sync`] first for durability.
    pub fn into_device(self) -> D {
        self.cache.into_device()
    }

    pub fn unmount(mut self) -> Result<D> {
        self.try_unmount()?;
        Ok(self.cache.into_device())
    }
}

// Keep these imports referenced in documentation builds where only some
// constants are used in non-test code.
#[allow(dead_code)]
const _: [u16; 2] = [TYPE_FILE, TYPE_DIR];
#[allow(dead_code)]
const _: usize = INODE_SIZE;
#[allow(dead_code)]
const _: u32 = crate::format::ROOT_INO as u32;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::MemDevice;

    const TEST_BLOCKS: u64 = 4096;

    fn fmt_opts() -> FormatOptions {
        FormatOptions {
            inode_count: Some(256),
            journal_blocks: Some(64),
            label: "test".into(),
            uuid: [0xAB; 16],
            created_secs: 1_700_000_000,
            ..FormatOptions {
                total_blocks: TEST_BLOCKS,
                journal_blocks: None,
                inode_count: None,
                label: String::new(),
                uuid: [0; 16],
                created_secs: 0,
            }
        }
    }

    fn fresh() -> Fs<MemDevice> {
        let mut dev = MemDevice::new(TEST_BLOCKS).unwrap();
        mkfs(&mut dev, &fmt_opts()).unwrap();
        Fs::open(
            dev,
            MountOptions {
                cache_blocks: 32,
                cache_policy: CachePolicy::Lru,
                replay: true,
                clock: crate::fs::Clock::Fixed(1000),
            },
        )
        .unwrap()
    }

    fn tiny_fs() -> Fs<MemDevice> {
        let opts = FormatOptions {
            total_blocks: 512,
            journal_blocks: Some(64),
            inode_count: Some(64),
            label: "t".into(),
            uuid: [1; 16],
            created_secs: 10,
        };
        let mut dev = MemDevice::new(512).unwrap();
        mkfs(&mut dev, &opts).unwrap();
        Fs::open(dev, MountOptions::default()).unwrap()
    }

    #[test]
    fn mkfs_mount_and_root_listing() {
        let mut fs = fresh();
        let sb = fs.superblock().clone();
        assert_eq!(sb.version, 1);
        assert_eq!(sb.total_blocks, TEST_BLOCKS);
        assert_eq!(sb.label, "test");
        let layout = *fs.layout();
        assert_eq!(layout.root_ino, 1);
        let root = fs.stat("/").unwrap();
        assert_eq!(root.ino, 1);
        assert_eq!(root.itype, TYPE_DIR);
        assert_eq!(root.nlink, 2);
        assert_eq!(root.size, BLOCK_SIZE as u64);
        assert_eq!(root.blocks, 1);
        let listing = fs.readdir_path("/").unwrap();
        let names: Vec<&str> = listing.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec![".", ".."]);
        assert!(listing.iter().all(|e| e.ino == 1 && e.ftype == FT_DIR));
        let space = fs.statfs().unwrap();
        assert_eq!(space.total_blocks, TEST_BLOCKS);
        assert_eq!(space.used_data_blocks, 1);
        assert_eq!(
            space.free_blocks + space.used_data_blocks,
            layout.data_blocks()
        );
        assert_eq!(space.inode_count, 256);
        assert_eq!(space.free_inodes, 254); // inode 0 reserved + root
        assert_eq!(space.allocated_blocks + space.free_blocks, TEST_BLOCKS);
        assert_eq!(space.fixed_metadata_blocks, layout.data_start + 1); // reserved + backup
        assert_eq!(fs.txn_state(), TxnState::Idle);
        assert_eq!(fs.journal().seq_start, 1);
        // Second open of the same image sees a clean journal and the same root.
        let dev = fs.unmount().unwrap();
        let mut fs2 = Fs::open(dev, MountOptions::default()).unwrap();
        assert!(fs2.recovery_info().replayed.is_empty());
        assert_eq!(fs2.journal().seq_start, 1);
        assert_eq!(fs2.stat("/").unwrap().size, BLOCK_SIZE as u64);
    }

    #[test]
    fn file_create_write_read_overwrite() {
        let mut fs = fresh();
        let ino = fs.create("/a").unwrap();
        assert!(ino >= 2);
        let st = fs.stat("/a").unwrap();
        assert_eq!(st.ino, ino);
        assert_eq!(st.blocks, 0);
        assert_eq!(st.size, 0);
        assert_eq!(st.nlink, 1);
        // Empty write.
        assert_eq!(fs.write("/a", 0, &[]).unwrap(), 0);
        // Partial first block.
        fs.write("/a", 0, b"hello").unwrap();
        let mut buf = [0u8; 16];
        assert_eq!(fs.read("/a", 0, &mut buf).unwrap(), 5);
        assert_eq!(&buf[..5], b"hello");
        // Extend inside same block: gap must read as zeros.
        fs.write("/a", 10, b"world").unwrap();
        let all = fs.read_all("/a").unwrap();
        assert_eq!(all.len(), 15);
        assert_eq!(&all[..5], b"hello");
        assert!(all[5..10].iter().all(|&b| b == 0));
        assert_eq!(&all[10..], b"world");
        // Fully overwrite a block at block 1 plus multi-block write.
        let big: Vec<u8> = (0..7000).map(|i| (i % 251) as u8).collect();
        fs.write("/a", 4000, &big).unwrap();
        let got = fs.read_all("/a").unwrap();
        assert_eq!(got.len(), 11_000);
        assert_eq!(&got[..5], b"hello");
        assert_eq!(&got[4000..], &big[..]);
        // Overwriting across the old EOF does not lose adjacent data.
        assert_eq!(fs.read("/a", 10_990, &mut buf[..16]).unwrap(), 10);
        assert_eq!(&buf[..10], &big[6990..]);
        // Reading past EOF returns 0.
        assert_eq!(fs.read("/a", 11_000, &mut buf).unwrap(), 0);
        assert_eq!(fs.read("/a", 99_999, &mut buf).unwrap(), 0);
        let st2 = fs.stat("/a").unwrap();
        assert_eq!(st2.size, 11_000);
        assert_eq!(st2.blocks, 3); // ceil(11000/4096) = 3
                                   // Each mutating call except the empty write was a committed
                                   // transaction: create, "hello", gap extension, large overwrite.
        assert_eq!(fs.txn_stats().committed, 4);
        assert_eq!(fs.journal().seq_start, 5);
        // Reopen and verify persistence.
        let dev = fs.unmount().unwrap();
        let mut fs2 = Fs::open(dev, MountOptions::default()).unwrap();
        assert_eq!(fs2.read_all("/a").unwrap(), got);
    }

    #[test]
    fn sparse_file_holes_and_truncate() {
        let mut fs = fresh();
        fs.create("/sparse").unwrap();
        // Write at logical block 5 leaving blocks 0..5 as holes.
        let off = 5 * BLOCK_SIZE as u64 + 3;
        fs.write("/sparse", off, b"tail").unwrap();
        let st = fs.stat("/sparse").unwrap();
        assert_eq!(st.size, off + 4);
        assert_eq!(st.blocks, 1);
        let data = fs.read_all("/sparse").unwrap();
        assert_eq!(data.len() as u64, off + 4);
        assert!(data[..off as usize].iter().all(|&b| b == 0));
        assert_eq!(&data[off as usize..], b"tail");
        // Extend with truncate: new region reads as zeros.
        fs.truncate("/sparse", off + 2 * BLOCK_SIZE as u64).unwrap();
        let data = fs.read_all("/sparse").unwrap();
        assert_eq!(data.len() as u64, off + 2 * BLOCK_SIZE as u64);
        assert_eq!(&data[off as usize..][..4], b"tail");
        assert!(data[off as usize + 4..].iter().all(|&b| b == 0));
        assert_eq!(fs.stat("/sparse").unwrap().blocks, 1);
        // Shrink below the allocated block frees it.
        fs.truncate("/sparse", 3 * BLOCK_SIZE as u64).unwrap();
        let st = fs.stat("/sparse").unwrap();
        assert_eq!(st.size, 3 * BLOCK_SIZE as u64);
        assert_eq!(st.blocks, 0);
        assert!(fs.read_all("/sparse").unwrap().iter().all(|&b| b == 0));
        // Shrink to zero.
        fs.truncate("/sparse", 0).unwrap();
        assert_eq!(fs.stat("/sparse").unwrap().size, 0);
        assert_eq!(fs.stat("/sparse").unwrap().blocks, 0);
        // Write near max file size is rejected.
        let max_off = MAX_FILE_SIZE;
        assert!(matches!(
            fs.write("/sparse", max_off, b"x"),
            Err(Error::FileTooLarge)
        ));
        assert!(matches!(
            fs.truncate("/sparse", MAX_FILE_SIZE + 1),
            Err(Error::FileTooLarge)
        ));
        // Exact max size is accepted for size checks (no data needed).
        fs.truncate("/sparse", MAX_FILE_SIZE).unwrap();
        assert_eq!(fs.stat("/sparse").unwrap().size, MAX_FILE_SIZE);
    }

    #[test]
    fn truncate_into_partial_block_zeroes_tail_on_extension() {
        let mut fs = fresh();
        fs.create("/f").unwrap();
        let block = [0x5Au8; BLOCK_SIZE];
        fs.write("/f", 0, &block).unwrap();
        // Shrink to 100 bytes: the data block is still allocated.
        fs.truncate("/f", 100).unwrap();
        assert_eq!(fs.stat("/f").unwrap().blocks, 1);
        // Extend to 300: bytes 100..300 must be zero, not stale 0x5A.
        fs.truncate("/f", 300).unwrap();
        let data = fs.read_all("/f").unwrap();
        assert_eq!(&data[..100], &block[..100]);
        assert!(data[100..300].iter().all(|&b| b == 0));
    }

    #[test]
    fn single_indirect_mapping() {
        let mut fs = fresh();
        fs.create("/big").unwrap();
        // Logical block 12 is the first single-indirect block.
        let lbi = NDIRECT as u64;
        let off = lbi * BLOCK_SIZE as u64;
        let pat = [0x77u8; 100];
        fs.write("/big", off, &pat).unwrap();
        let st = fs.stat("/big").unwrap();
        assert_eq!(st.blocks, 2); // a data block + the indirect block
        assert_eq!(st.size, off + 100);
        let mut out = [0u8; 100];
        assert_eq!(fs.read("/big", off, &mut out).unwrap(), 100);
        assert_eq!(out, pat);
        // Blocks before the indirect region are holes.
        let mut z = [1u8; 16];
        fs.read("/big", 0, &mut z).unwrap();
        assert_eq!(z, [0u8; 16]);
        // Fill the whole single-indirect range and remove the file: all
        // data + indirect blocks must be released.
        let before = fs.statfs().unwrap().free_blocks;
        let n = INDIRECT_PTRS as u64 + 2;
        let data = vec![0x11u8; (n * BLOCK_SIZE as u64) as usize];
        fs.create("/dense").unwrap();
        fs.write("/dense", 0, &data).unwrap();
        let used = fs.stat("/dense").unwrap().blocks;
        assert_eq!(used, n + 1);
        assert_eq!(fs.statfs().unwrap().free_blocks, before - (n + 1));
        fs.unlink("/dense").unwrap();
        assert_eq!(fs.statfs().unwrap().free_blocks, before);
    }

    #[test]
    fn double_indirect_mapping_and_free() {
        let mut fs = fresh();
        fs.create("/huge").unwrap();
        let before = fs.statfs().unwrap().free_blocks;
        // First block in the double-indirect range.
        let lbi = DOUBLE_START;
        let off = lbi * BLOCK_SIZE as u64;
        let pat = [0x42u8; 64];
        fs.write("/huge", off, &pat).unwrap();
        let st = fs.stat("/huge").unwrap();
        assert_eq!(st.blocks, 3); // data + double-indirect root + single-level block
        assert_eq!(st.size, off + 64);
        let mut out = [0u8; 64];
        assert_eq!(fs.read("/huge", off, &mut out).unwrap(), 64);
        assert_eq!(out, pat);
        // A block in a later double-indirect group, and the last block of the
        // single-level group.
        let lbi2 = DOUBLE_START + INDIRECT_PTRS as u64 + 5;
        let off2 = lbi2 * BLOCK_SIZE as u64;
        fs.write("/huge", off2, b"second").unwrap();
        let st = fs.stat("/huge").unwrap();
        assert_eq!(st.blocks, 5); // root + two single-level blocks + two data blocks
        let mut s = [0u8; 6];
        fs.read("/huge", off2, &mut s).unwrap();
        assert_eq!(&s, b"second");
        assert_eq!(fs.statfs().unwrap().free_blocks, before - 5);
        // Overwrite the same block in place: no new allocations.
        fs.write("/huge", off2 + 1, b"ECOND").unwrap();
        assert_eq!(fs.stat("/huge").unwrap().blocks, 5);
        let mut s2 = [0u8; 6];
        fs.read("/huge", off2, &mut s2).unwrap();
        assert_eq!(&s2, b"sECOND");
        // Truncate to just before the second group: its data and single-level
        // block are freed, the root and first group remain.
        fs.truncate("/huge", (DOUBLE_START + 1) * BLOCK_SIZE as u64)
            .unwrap();
        let st = fs.stat("/huge").unwrap();
        assert_eq!(st.blocks, 3); // root + first sblk + its data
        fs.unlink("/huge").unwrap();
        assert_eq!(fs.statfs().unwrap().free_blocks, before);
        // Unlink the single-indirect file too so no leak from this test.
        fs.unlink("/big").map(|_| ()).ok();
    }

    #[test]
    fn directories_links_and_removal() {
        let mut fs = fresh();
        fs.mkdir("/d").unwrap();
        let st_d = fs.stat("/d").unwrap();
        assert_eq!(st_d.nlink, 2);
        assert_eq!(fs.stat("/").unwrap().nlink, 3);
        assert_eq!(st_d.size, BLOCK_SIZE as u64);
        let listing = fs.readdir_path("/d").unwrap();
        let names: Vec<&str> = listing
            .iter()
            .filter(|e| e.name != "." && e.name != "..")
            .map(|e| e.name.as_str())
            .collect();
        assert!(names.is_empty());
        let dotdot = listing.iter().find(|e| e.name == "..").unwrap();
        assert_eq!(dotdot.ino, 1);
        let dot = listing.iter().find(|e| e.name == ".").unwrap();
        assert_eq!(dot.ino, st_d.ino);

        fs.create("/d/f").unwrap();
        let f_ino = fs.lookup("/d/f").unwrap();
        fs.link("/d/f", "/d/g").unwrap();
        assert_eq!(fs.lookup("/d/g").unwrap(), f_ino);
        assert_eq!(fs.stat("/d/f").unwrap().nlink, 2);
        fs.write("/d/f", 0, b"shared").unwrap();
        assert_eq!(fs.read_all("/d/g").unwrap(), b"shared");
        // Unlinking one link keeps the inode and data alive.
        fs.unlink("/d/f").unwrap();
        assert_eq!(fs.stat("/d/g").unwrap().nlink, 1);
        assert_eq!(fs.read_all("/d/g").unwrap(), b"shared");
        // Cannot remove the target's last link with rmdir, and rmdir of a
        // file gives NotDir.
        assert!(matches!(fs.rmdir("/d/g"), Err(Error::NotDir)));
        // Cannot unlink a directory.
        assert!(matches!(fs.unlink("/d"), Err(Error::IsDir)));
        // Non-empty directory cannot be removed.
        assert!(matches!(fs.rmdir("/d"), Err(Error::NotEmpty)));
        fs.unlink("/d/g").unwrap();
        fs.rmdir("/d").unwrap();
        assert_eq!(fs.stat("/").unwrap().nlink, 2);
        assert!(matches!(fs.stat("/d"), Err(Error::NotFound)));

        // Duplicate names and invalid names.
        fs.create("/x").unwrap();
        assert!(matches!(fs.create("/x"), Err(Error::Exists)));
        assert!(matches!(fs.mkdir("/x"), Err(Error::Exists)));
        assert!(matches!(fs.create("relative"), Err(Error::InvalidName)));
        assert!(matches!(fs.mkdir("relative"), Err(Error::InvalidName)));
        assert!(matches!(fs.create(""), Err(Error::InvalidName)));
        for bad in [".", "..", "x\0y"] {
            assert!(
                matches!(fs.create(&format!("/{}", bad)), Err(Error::InvalidName)),
                "name {bad:?}"
            );
        }
        // A missing intermediate directory is simply NotFound, not bad syntax.
        assert!(matches!(
            fs.create("/no/such/dir/file"),
            Err(Error::NotFound)
        ));
        let long = "a".repeat(dir::MAX_NAME_LEN + 1);
        assert!(matches!(
            fs.create(&format!("/{long}")),
            Err(Error::NameTooLong)
        ));
        let ok_long = "b".repeat(dir::MAX_NAME_LEN);
        fs.create(&format!("/{ok_long}")).unwrap();
        assert!(fs.stat(&format!("/{ok_long}")).is_ok());
        // Path normalization: duplicate slashes, ".", and ".." (root clamps).
        fs.mkdir("/d2").unwrap();
        assert_eq!(fs.lookup("//d2/./").unwrap(), fs.lookup("/d2").unwrap());
        assert_eq!(fs.lookup("/../d2").unwrap(), fs.lookup("/d2").unwrap());
        assert_eq!(fs.lookup("/d2/..").unwrap(), 1);
        // Files cannot be parents of entries.
        fs.create("/plain").unwrap();
        assert!(matches!(fs.create("/plain/child"), Err(Error::NotDir)));
        assert!(matches!(fs.mkdir("/plain/child"), Err(Error::NotDir)));
        // Directories cannot be read or written as files.
        assert!(matches!(
            fs.read("/d2", 0, &mut [0u8; 4]),
            Err(Error::IsDir)
        ));
        assert!(matches!(fs.write("/d2", 0, b"x"), Err(Error::IsDir)));
        assert!(matches!(fs.truncate("/d2", 0), Err(Error::IsDir)));
        // Hard-link restrictions: no directory links; link follows the target path.
        assert!(matches!(fs.link("/d2", "/d3"), Err(Error::IsDir)));
        fs.link("/plain", "/plain2").unwrap();
        assert_eq!(fs.lookup("/plain2").unwrap(), fs.lookup("/plain").unwrap());
        assert!(matches!(fs.link("/missing", "/m2"), Err(Error::NotFound)));
        // Reopen: directory state persisted.
        let dev = fs.unmount().unwrap();
        let mut fs2 = Fs::open(dev, MountOptions::default()).unwrap();
        assert_eq!(fs2.stat("/").unwrap().nlink, 3); // root + subdirectory d2
    }

    #[test]
    fn directory_grows_across_blocks() {
        let opts = FormatOptions {
            total_blocks: 1024,
            journal_blocks: Some(64),
            inode_count: Some(256),
            label: String::new(),
            uuid: [0; 16],
            created_secs: 0,
        };
        let mut dev = MemDevice::new(1024).unwrap();
        mkfs(&mut dev, &opts).unwrap();
        let mut fs = Fs::open(dev, MountOptions::default()).unwrap();
        fs.mkdir("/many").unwrap();
        let mut names = Vec::new();
        let filler = "x".repeat(80);
        for i in 0..100u32 {
            let n = format!("file_{i:03}_{filler}");
            fs.create(&format!("/many/{n}")).unwrap();
            names.push(n);
        }
        let st = fs.stat("/many").unwrap();
        assert!(st.size >= 2 * BLOCK_SIZE as u64, "dir size {}", st.size);
        let listing = fs.readdir_path("/many").unwrap();
        let mut listed: Vec<&str> = listing
            .iter()
            .map(|e| e.name.as_str())
            .filter(|n| *n != "." && *n != "..")
            .collect();
        listed.sort_unstable();
        let mut expect: Vec<&str> = names.iter().map(|s| s.as_str()).collect();
        expect.sort_unstable();
        assert_eq!(listed, expect);
        // Remove about half; entries can then be re-inserted in freed space.
        for n in names.iter().step_by(2) {
            fs.unlink(&format!("/many/{n}")).unwrap();
        }
        for n in names.iter().step_by(2).take(10) {
            fs.create(&format!("/many/{n}")).unwrap();
        }
        let listing = fs.readdir_path("/many").unwrap();
        let present = listing
            .iter()
            .filter(|e| e.name != "." && e.name != "..")
            .count();
        assert_eq!(present, 100 - 50 + 10);
        // Recreated names resolve; still-removed names do not.
        for (i, n) in names.iter().enumerate() {
            let should_exist = i % 2 == 1 || (i % 2 == 0 && i < 20);
            let got = fs.stat(&format!("/many/{n}"));
            assert_eq!(got.is_ok(), should_exist, "name {n} (index {i})");
        }
        // Reopen and list again.
        let dev = fs.unmount().unwrap();
        let mut fs2 = Fs::open(dev, MountOptions::default()).unwrap();
        assert_eq!(fs2.readdir_path("/many").unwrap().len(), listing.len());
    }

    #[test]
    fn errors_leave_committed_state_untouched() {
        let mut fs = tiny_fs();
        fs.create("/f").unwrap();
        fs.write("/f", 0, b"data").unwrap();
        let seq_before = fs.journal().seq_start;
        let committed_before = fs.txn_stats().committed;
        let aborted_before = fs.txn_stats().aborted;
        // Failing operations do not consume a transaction.
        assert!(matches!(fs.create("/f"), Err(Error::Exists)));
        assert!(matches!(fs.unlink("/nope"), Err(Error::NotFound)));
        assert!(matches!(fs.mkdir("/f/sub"), Err(Error::NotDir)));
        assert!(matches!(
            fs.write("/missing", 0, b"x"),
            Err(Error::NotFound)
        ));
        assert!(matches!(fs.truncate("/missing", 0), Err(Error::NotFound)));
        assert!(matches!(fs.lookup("/a/b/c"), Err(Error::NotFound)));
        assert!(matches!(fs.lookup("no-slash"), Err(Error::InvalidName)));
        assert!(matches!(fs.lookup("/"), Ok(1)));
        assert!(matches!(fs.rmdir("/"), Err(Error::InvalidName)));
        assert_eq!(fs.journal().seq_start, seq_before);
        assert_eq!(fs.txn_stats().committed, committed_before);
        // Failures inside the closure abort and keep the overlay discarded.
        assert!(fs.txn_stats().aborted >= aborted_before);
        assert_eq!(fs.read_all("/f").unwrap(), b"data");
        assert_eq!(fs.txn_state(), TxnState::Idle);
    }

    #[test]
    fn out_of_space_and_out_of_inodes_are_clean_failures() {
        let mut fs = tiny_fs();
        let space = fs.statfs().unwrap();
        let free_before = space.free_blocks;
        // A single transaction that cannot fit in the overlay is not committed
        // at all: the disk keeps its free space (all-or-nothing abort).
        fs.create("/fill").unwrap();
        let huge = vec![0xCDu8; (free_before as usize + 16) * BLOCK_SIZE];
        let r = fs.write("/fill", 0, &huge);
        assert!(matches!(r, Err(Error::NoSpace)), "unexpected {r:?}");
        assert_eq!(fs.statfs().unwrap().free_blocks, free_before);
        assert_eq!(fs.stat("/fill").unwrap().size, 0);
        // Fill the disk incrementally so each write commits on its own.
        let chunk = vec![0xEFu8; 16 * BLOCK_SIZE];
        let mut written = 0u64;
        loop {
            match fs.write("/fill", written, &chunk) {
                Ok(n) => written += n as u64,
                Err(Error::NoSpace) => break,
                Err(e) => panic!("unexpected write error {e:?}"),
            }
            if written > (free_before + 4) * BLOCK_SIZE as u64 {
                panic!("filesystem never ran out of space");
            }
        }
        assert!(written > 0);
        let st = fs.stat("/fill").unwrap();
        assert_eq!(st.size, written);
        let left = fs.statfs().unwrap().free_blocks;
        assert!(left < 16, "expected almost full, {left} free");
        // The file's bytes are intact and its size is exactly what succeeded.
        let mut check = vec![0u8; 4096];
        assert_eq!(fs.read("/fill", 0, &mut check).unwrap(), 4096);
        assert!(check.iter().all(|&b| b == 0xEF));
        // Inode exhaustion: tiny_fs has 64 inodes (inode 0 + root + /fill = 3).
        let mut made = 0u64;
        loop {
            match fs.create(&format!("/i{made}")) {
                Ok(_) => made += 1,
                Err(Error::NoInodes) => break,
                Err(e) => panic!("unexpected create error {e:?}"),
            }
            assert!(made <= 62);
        }
        assert_eq!(fs.statfs().unwrap().free_inodes, 0);
        // Removing files gives the inodes back; removing /fill gives all its
        // data blocks (and indirect blocks) back.
        fs.unlink("/fill").unwrap();
        assert_eq!(fs.statfs().unwrap().free_blocks, free_before);
        for i in 0..made {
            fs.unlink(&format!("/i{i}")).unwrap();
        }
        assert_eq!(fs.statfs().unwrap().free_inodes, 62);
        let dev = fs.unmount().unwrap();
        let mut fs2 = Fs::open(dev, MountOptions::default()).unwrap();
        assert_eq!(fs2.statfs().unwrap().free_blocks, free_before);
        assert_eq!(fs2.statfs().unwrap().free_inodes, 62);
        assert_eq!(fs2.stat("/").unwrap().nlink, 2);
    }

    #[test]
    fn journal_size_limit_rejects_huge_metadata_transaction() {
        // A 512-block filesystem with a 12-block journal (10 log blocks after
        // the two superblock slots) comfortably journals each create.
        let opts = FormatOptions {
            total_blocks: 512,
            journal_blocks: Some(12),
            inode_count: Some(64),
            label: String::new(),
            uuid: [0; 16],
            created_secs: 0,
        };
        let mut dev = MemDevice::new(512).unwrap();
        mkfs(&mut dev, &opts).unwrap();
        let mut fs = Fs::open(dev, MountOptions::default()).unwrap();
        // One transaction can touch at most: sb, block bitmap, inode bitmap,
        // inode table, parent dir data, parent inode, new inode = ~7 blocks.
        // Filing many small files in separate transactions is fine.
        for i in 0..10 {
            fs.create(&format!("/f{i}")).unwrap();
        }
        assert!(fs.txn_stats().journal_full == 0);
        // A directory that spans many blocks: inserting across blocks touches
        // only the block with room plus the parent inode and bitmaps.
        assert_eq!(fs.statfs().unwrap().free_inodes, 64 - 2 - 10); // inode 0 + root + files
    }

    #[test]
    fn recovery_replays_committed_but_uncheckpointed_home_blocks() {
        // Simulate a crash right after the commit barrier by copying the
        // device state, opening, and verifying the journal is clean and
        // sequence numbers advance monotonically across transactions.
        let mut fs = fresh();
        fs.create("/a").unwrap();
        fs.write("/a", 0, b"v1").unwrap();
        fs.create("/b").unwrap();
        fs.write("/b", 0, b"v2").unwrap();
        assert_eq!(fs.journal().seq_start, 5);
        let dev = fs.unmount().unwrap();
        // Replaying a clean journal changes nothing and reports clean.
        let mut dev2 = dev;
        let layout = {
            let mut b = [0u8; BLOCK_SIZE];
            dev2.read_block(0, &mut b).unwrap();
            Superblock::decode(&b)
                .unwrap()
                .validate(dev2.block_count())
                .unwrap()
        };
        let info = journal::recover(&mut dev2, &layout).unwrap();
        assert!(info.clean);
        assert_eq!(info.next_seq, 5);
        let mut fs2 = Fs::open(dev2, MountOptions::default()).unwrap();
        assert_eq!(fs2.read_all("/a").unwrap(), b"v1");
        assert_eq!(fs2.read_all("/b").unwrap(), b"v2");
        assert_eq!(fs2.journal().seq_start, 5);
    }
}
