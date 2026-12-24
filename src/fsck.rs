//! Offline consistency checker (`fsck`).
//!
//! `fsck` is **read-only**: it reads raw blocks through a [`BlockDevice`], never
//! creates a cache, never replays the journal and never repairs anything. It
//! validates every metadata invariant from `docs/architecture.md` and returns a
//! classified report:
//!
//! * [`Severity::Error`] — structural corruption (violates I1–I9);
//! * [`Severity::Warning`] — recoverable interrupted journal work (an
//!   incomplete or invalid tail record that recovery will discard);
//! * [`Severity::Info`] — pending committed journal transactions that a mount
//!   will replay;
//!
//! Recoverable journal state is reported as journal state, never as
//! corruption. A corrupt journal *superblock* is an error, because recovery
//! refuses to guess.
//!
//! Finding codes are stable, short upper-case identifiers intended for scripts,
//! e.g. `I1_DUPLICATE_OWNER`, `I5_BLOCK_COUNT`, `J_PENDING`.

use std::collections::{HashMap, HashSet, VecDeque};

use crate::device::{Block, BlockDevice, BLOCK_SIZE};
use crate::dir::{self, FT_DIR, FT_FILE};
use crate::error::Result;
use crate::format::{Layout, Superblock};
use crate::inode::{self, Inode, INODES_PER_BLOCK, INODE_SIZE, MAX_FILE_SIZE, TYPE_DIR, TYPE_FILE};
use crate::journal::{self, ScanStop};

/// First logical block reachable through the double-indirect pointer.
const DOUBLE_START: u64 = inode::NDIRECT as u64 + inode::INDIRECT_PTRS as u64;

/// Classification of a finding.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Severity {
    /// Pending recoverable journal work or other purely informational state.
    Info,
    /// Recoverable interrupted work (an incomplete journal record tail).
    Warning,
    /// Structural corruption of on-disk metadata.
    Error,
}

impl Severity {
    pub fn name(self) -> &'static str {
        match self {
            Severity::Info => "info",
            Severity::Warning => "warning",
            Severity::Error => "error",
        }
    }
}

/// One consistency finding.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Finding {
    pub severity: Severity,
    /// Stable short code, e.g. `I4_POINTER_RANGE`.
    pub code: &'static str,
    pub message: String,
}

/// Result of a read-only `fsck` run.
#[derive(Clone, Debug, Default)]
pub struct FsckReport {
    pub findings: Vec<Finding>,
    /// In-use inodes examined (excluding reserved inode 0).
    pub inodes_used: u64,
    /// Inodes whose metadata and block map were validated.
    pub inodes_checked: u64,
    /// Distinct data-range blocks owned by inodes (data, directory, indirect).
    pub blocks_owned: u64,
    /// Data-range blocks marked allocated in the block bitmap.
    pub blocks_allocated_data: u64,
    /// Free blocks in the data range derived from the block bitmap.
    pub free_blocks: u64,
    pub free_inodes: u64,
    /// Valid committed transactions waiting for replay.
    pub journal_pending: usize,
    /// Human-readable description of how the journal scan ended.
    pub journal_state: String,
    /// Blocks read while checking (approximately).
    pub blocks_read: u64,
}

impl FsckReport {
    /// True when no `Error` findings were recorded (warnings and pending
    /// recoverable journal work do not make the filesystem corrupt).
    pub fn ok(&self) -> bool {
        !self.findings.iter().any(|f| f.severity == Severity::Error)
    }

    /// True when there are no findings at all.
    pub fn is_pristine(&self) -> bool {
        self.findings.is_empty()
    }

    pub fn errors(&self) -> usize {
        self.findings
            .iter()
            .filter(|f| f.severity == Severity::Error)
            .count()
    }

    pub fn warnings(&self) -> usize {
        self.findings
            .iter()
            .filter(|f| f.severity == Severity::Warning)
            .count()
    }

    pub fn infos(&self) -> usize {
        self.findings
            .iter()
            .filter(|f| f.severity == Severity::Info)
            .count()
    }

    fn add(&mut self, severity: Severity, code: &'static str, message: impl Into<String>) {
        self.findings.push(Finding {
            severity,
            code,
            message: message.into(),
        });
    }

    fn error(&mut self, code: &'static str, message: impl Into<String>) {
        self.add(Severity::Error, code, message);
    }

    fn warn(&mut self, code: &'static str, message: impl Into<String>) {
        self.add(Severity::Warning, code, message);
    }

    fn info(&mut self, code: &'static str, message: impl Into<String>) {
        self.add(Severity::Info, code, message);
    }

    /// Compact multi-line human summary.
    pub fn summary(&self) -> String {
        let mut s = format!(
            "fsck: {} ({} error(s), {} warning(s), {} info; {} inode(s), {} data block(s) owned, {} allocated, {} free; journal: {} pending, {})",
            if self.ok() { "clean" } else { "CORRUPT" },
            self.errors(),
            self.warnings(),
            self.infos(),
            self.inodes_used,
            self.blocks_owned,
            self.blocks_allocated_data,
            self.free_blocks,
            self.journal_pending,
            self.journal_state
        );
        for f in &self.findings {
            s.push_str(&format!(
                "\n  [{}] {}: {}",
                f.severity.name(),
                f.code,
                f.message
            ));
        }
        s
    }

    /// Machine-readable JSON report for scripts and experiment artifacts.
    pub fn to_json(&self) -> String {
        let mut s = String::new();
        s.push_str(&format!(
            "{{\n  \"ok\": {}, \"errors\": {}, \"warnings\": {}, \"infos\": {}, \"pristine\": {},\n",
            self.ok(),
            self.errors(),
            self.warnings(),
            self.infos(),
            self.is_pristine()
        ));
        s.push_str(&format!(
            "  \"inodes_used\": {}, \"inodes_checked\": {}, \"blocks_owned\": {}, \"blocks_allocated_data\": {}, \"free_blocks\": {}, \"free_inodes\": {},\n",
            self.inodes_used,
            self.inodes_checked,
            self.blocks_owned,
            self.blocks_allocated_data,
            self.free_blocks,
            self.free_inodes
        ));
        s.push_str(&format!(
            "  \"journal_pending\": {}, \"journal_state\": {}, \"blocks_read\": {},\n",
            self.journal_pending,
            crate::stats::json_str(&self.journal_state),
            self.blocks_read
        ));
        let findings: Vec<String> = self
            .findings
            .iter()
            .map(|f| {
                format!(
                    "{{\"severity\": {}, \"code\": {}, \"message\": {}}}",
                    crate::stats::json_str(f.severity.name()),
                    crate::stats::json_str(f.code),
                    crate::stats::json_str(&f.message)
                )
            })
            .collect();
        s.push_str(&format!("  \"findings\": [{}]\n}}\n", findings.join(", ")));
        s
    }
}

// ---------------------------------------------------------------------------
// Raw block reading and bitmaps
// ---------------------------------------------------------------------------

fn read_block<D: BlockDevice>(dev: &mut D, lba: u64, rep: &mut FsckReport) -> Result<Block> {
    let mut buf = [0u8; BLOCK_SIZE];
    dev.read_block(lba, &mut buf)?;
    rep.blocks_read += 1;
    Ok(buf)
}

/// A bitmap loaded block-by-block into one contiguous byte buffer (LSB-first
/// bit order, matching the allocator).
struct Bitmap {
    bytes: Vec<u8>,
    /// Number of meaningful bits defined by the structure (total blocks or
    /// inode count); bits at or beyond this index in the last block are
    /// padding and must be zero.
    defined_bits: u64,
}

impl Bitmap {
    fn load<D: BlockDevice>(
        dev: &mut D,
        start_lba: u64,
        nblocks: u64,
        defined_bits: u64,
        rep: &mut FsckReport,
    ) -> Result<Self> {
        let mut bytes = Vec::with_capacity((nblocks as usize).saturating_mul(BLOCK_SIZE));
        for i in 0..nblocks {
            let blk = read_block(dev, start_lba + i, rep)?;
            bytes.extend_from_slice(&blk);
        }
        Ok(Self {
            bytes,
            defined_bits,
        })
    }

    fn capacity_bits(&self) -> u64 {
        (self.bytes.len() as u64) * 8
    }

    fn get(&self, bit: u64) -> bool {
        let byte = (bit / 8) as usize;
        if byte >= self.bytes.len() {
            return false;
        }
        (self.bytes[byte] >> (bit % 8)) & 1 != 0
    }

    /// Count set bits in `[lo, hi)` using whole-byte popcounts for the middle.
    fn count_ones(&self, lo: u64, hi: u64) -> u64 {
        let hi = hi.min(self.capacity_bits());
        if lo >= hi {
            return 0;
        }
        let mut bit = lo;
        let mut n = 0u64;
        while bit < hi && bit % 8 != 0 {
            if self.get(bit) {
                n += 1;
            }
            bit += 1;
        }
        while bit + 8 <= hi {
            n += self.bytes[(bit / 8) as usize].count_ones() as u64;
            bit += 8;
        }
        while bit < hi {
            if self.get(bit) {
                n += 1;
            }
            bit += 1;
        }
        n
    }
}

/// Owner record used to detect duplicate ownership.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Owner {
    ino: u64,
    kind: &'static str,
}

fn check_reserved_bits(bm: &Bitmap, layout: &Layout, rep: &mut FsckReport) {
    // I2: every metadata/reserved block and the backup superblock allocated.
    let mut missing_reserved = 0u64;
    let mut first_missing = None;
    for lba in 0..layout.data_start {
        if !bm.get(lba) {
            missing_reserved += 1;
            if first_missing.is_none() {
                first_missing = Some(lba);
            }
        }
    }
    if missing_reserved > 0 {
        rep.error(
            "I2_RESERVED_NOT_ALLOCATED",
            format!(
                "{missing_reserved} metadata/reserved block(s) not marked allocated (first: block {})",
                first_missing.unwrap_or(0)
            ),
        );
    }
    if !bm.get(layout.backup_sb) {
        rep.error(
            "I2_BACKUP_NOT_ALLOCATED",
            format!(
                "backup superblock block {} is not marked allocated",
                layout.backup_sb
            ),
        );
    }
    // I2: padding bits beyond total_blocks in the last bitmap block are zero.
    let cap = bm.capacity_bits();
    let mut pad_ones = 0u64;
    let mut first_pad = None;
    for bit in layout.total_blocks..cap {
        if bm.get(bit) {
            pad_ones += 1;
            if first_pad.is_none() {
                first_pad = Some(bit);
            }
        }
    }
    if pad_ones > 0 {
        rep.error(
            "I2_PADDING_NOT_ZERO",
            format!(
                "{pad_ones} padding bitmap bit(s) set beyond total_blocks (first: bit {})",
                first_pad.unwrap_or(0)
            ),
        );
    }
    if bm.defined_bits != layout.total_blocks {
        rep.error(
            "I2_BITMAP_SIZE",
            format!(
                "block bitmap covers {} bits but the superblock declares {} blocks",
                bm.defined_bits, layout.total_blocks
            ),
        );
    }
}

// ---------------------------------------------------------------------------
// Inode block-map traversal
// ---------------------------------------------------------------------------

struct Traversal<'a> {
    layout: &'a Layout,
    owned: &'a mut HashMap<u32, Owner>,
    count: u64,
}

impl Traversal<'_> {
    fn own(
        &mut self,
        lba: u32,
        ino: u64,
        kind: &'static str,
        bm: &Bitmap,
        rep: &mut FsckReport,
    ) -> bool {
        let lba64 = u64::from(lba);
        if !self.layout.is_data_block(lba64) {
            rep.error(
                "I4_POINTER_RANGE",
                format!(
                    "inode {ino} {kind} pointer {lba} is outside the data range [{}, {})",
                    self.layout.data_start, self.layout.data_end
                ),
            );
            return false;
        }
        self.count += 1;
        if let Some(prev) = self.owned.get(&lba) {
            rep.error(
                "I1_DUPLICATE_OWNER",
                format!(
                    "data block {lba} is owned by both inode {} ({}) and inode {ino} ({kind})",
                    prev.ino, prev.kind
                ),
            );
            return true; // still a real owned reference
        }
        if !bm.get(lba64) {
            rep.error(
                "I4_POINTER_FREE",
                format!(
                    "inode {ino} {kind} pointer {lba} is not marked allocated in the block bitmap"
                ),
            );
        }
        self.owned.insert(lba, Owner { ino, kind });
        true
    }
}

struct MapInfo {
    /// Logical block -> physical data/directory block.
    data: HashMap<u64, u32>,
    /// Problems already recorded while walking the map.
    any_error: bool,
}

/// Walk every block pointer of `inode`, recording ownership, validating ranges
/// and EOF boundaries, and returning the logical→physical data map.
fn traverse_blocks<D: BlockDevice>(
    dev: &mut D,
    layout: &Layout,
    ino: u64,
    inode: &Inode,
    bm: &Bitmap,
    owned: &mut HashMap<u32, Owner>,
    rep: &mut FsckReport,
) -> Result<MapInfo> {
    let logical = inode.size.div_ceil(BLOCK_SIZE as u64);
    let mut tr = Traversal {
        layout,
        owned,
        count: 0,
    };
    let mut data: HashMap<u64, u32> = HashMap::new();
    let mut any_error = false;
    let before_errors = rep.errors();

    // Direct pointers.
    for (i, &p) in inode.direct.iter().enumerate() {
        if p == 0 {
            continue;
        }
        let lbi = i as u64;
        if lbi >= logical {
            rep.error(
                "I4_POINTER_BEYOND_EOF",
                format!("inode {ino} direct pointer {p} at logical block {lbi} is at or beyond block count {logical}"),
            );
            any_error = true;
        }
        if tr.own(p, ino, "data", bm, rep) {
            data.insert(lbi, p);
        } else {
            any_error = true;
        }
    }

    // Single indirect.
    if inode.indirect != 0 {
        if logical <= inode::NDIRECT as u64 {
            rep.error(
                "I4_POINTER_BEYOND_EOF",
                format!(
                    "inode {ino} has a single-indirect pointer {} but block count is only {logical}",
                    inode.indirect
                ),
            );
            any_error = true;
        }
        if tr.own(inode.indirect, ino, "indirect", bm, rep) {
            let blk = read_block(dev, u64::from(inode.indirect), rep)?;
            for j in 0..inode::INDIRECT_PTRS {
                let p = crate::codec::get_u32(&blk, j * 4).unwrap_or(0);
                if p == 0 {
                    continue;
                }
                let lbi = inode::NDIRECT as u64 + j as u64;
                if lbi >= logical {
                    rep.error(
                        "I4_POINTER_BEYOND_EOF",
                        format!("inode {ino} single-indirect entry {j} points to block {p} at or beyond block count {logical}"),
                    );
                    any_error = true;
                }
                if tr.own(p, ino, "data", bm, rep) {
                    data.insert(lbi, p);
                } else {
                    any_error = true;
                }
            }
        } else {
            any_error = true;
        }
    }

    // Double indirect.
    if inode.double != 0 {
        if logical <= DOUBLE_START {
            rep.error(
                "I4_POINTER_BEYOND_EOF",
                format!(
                    "inode {ino} has a double-indirect pointer {} but block count is only {logical}",
                    inode.double
                ),
            );
            any_error = true;
        }
        if tr.own(inode.double, ino, "double-indirect", bm, rep) {
            let dblk = read_block(dev, u64::from(inode.double), rep)?;
            for k in 0..inode::INDIRECT_PTRS {
                let s = crate::codec::get_u32(&dblk, k * 4).unwrap_or(0);
                if s == 0 {
                    continue;
                }
                let base = DOUBLE_START + (k as u64) * inode::INDIRECT_PTRS as u64;
                if base >= logical {
                    rep.error(
                        "I4_POINTER_BEYOND_EOF",
                        format!(
                            "inode {ino} double-indirect entry {k} points to block {s} covering logical blocks from {base}, at or beyond block count {logical}"
                        ),
                    );
                    any_error = true;
                }
                if tr.own(s, ino, "double-indirect", bm, rep) {
                    let sblk = read_block(dev, u64::from(s), rep)?;
                    for j in 0..inode::INDIRECT_PTRS {
                        let p = crate::codec::get_u32(&sblk, j * 4).unwrap_or(0);
                        if p == 0 {
                            continue;
                        }
                        let lbi = base + j as u64;
                        if lbi >= logical {
                            rep.error(
                                "I4_POINTER_BEYOND_EOF",
                                format!(
                                    "inode {ino} double-indirect block {s} entry {j} points to block {p} at logical block {lbi}, at or beyond block count {logical}"
                                ),
                            );
                            any_error = true;
                        }
                        if tr.own(p, ino, "data", bm, rep) {
                            data.insert(lbi, p);
                        } else {
                            any_error = true;
                        }
                    }
                } else {
                    any_error = true;
                }
            }
        } else {
            any_error = true;
        }
    }

    let referenced = tr.count;
    if inode.blocks != referenced {
        rep.error(
            "I5_BLOCK_COUNT",
            format!(
                "inode {ino} records {} block(s) but references {referenced}",
                inode.blocks
            ),
        );
        any_error = true;
    }
    if rep.errors() != before_errors {
        any_error = true;
    }
    Ok(MapInfo { data, any_error })
}

// ---------------------------------------------------------------------------
// Directory validation
// ---------------------------------------------------------------------------

struct DirStats {
    refs: HashMap<u64, u64>,
    subdirs: HashMap<u64, u64>,
    edges: HashMap<u64, Vec<u64>>,
    children: HashMap<u64, Vec<u64>>,
}

fn check_directories<D: BlockDevice>(
    dev: &mut D,
    dirs: &[(u64, Inode, MapInfo)],
    inodes: &HashMap<u64, Inode>,
    rep: &mut FsckReport,
) -> Result<DirStats> {
    let mut stats = DirStats {
        refs: HashMap::new(),
        subdirs: HashMap::new(),
        edges: HashMap::new(),
        children: HashMap::new(),
    };
    for (ino, inode, map) in dirs {
        let ino = *ino;
        let nblocks = inode.size / BLOCK_SIZE as u64;
        if nblocks == 0 {
            rep.error("I6_DIR_EMPTY", format!("directory inode {ino} has size 0"));
            continue;
        }
        let mut seen_names: HashSet<String> = HashSet::new();
        let mut dot_count = 0u32;
        let mut dotdot_count = 0u32;
        let mut dot_target = 0u64;
        let mut dotdot_target = 0u64;
        let mut children: Vec<u64> = Vec::new();
        let mut edges: Vec<u64> = Vec::new();

        for lbi in 0..nblocks {
            let Some(lba) = map.data.get(&lbi).copied() else {
                rep.error(
                    "I6_DIR_HOLE",
                    format!("directory inode {ino} has no block at logical block {lbi}"),
                );
                continue;
            };
            let blk = read_block(dev, u64::from(lba), rep)?;
            let entries = match dir::parse_dir_block(&blk) {
                Ok(e) => e,
                Err(e) => {
                    rep.error(
                        "I6_DIR_FORMAT",
                        format!("directory inode {ino} block {lba}: {e}"),
                    );
                    continue;
                }
            };
            for e in entries {
                // Free records (ino == 0) are ignored; the parser already
                // checked that their payload and padding are zero.
                if e.ino == 0 {
                    continue;
                }
                if let Err(err) = dir::validate_user_name(e.name.as_bytes()) {
                    // "." and ".." are reserved but valid entries; validate
                    // them separately, anything else must be a user name.
                    if e.name != "." && e.name != ".." {
                        rep.error(
                            "I6_DIR_NAME",
                            format!(
                                "directory inode {ino} block {lba}: invalid name {:?}: {err}",
                                e.name
                            ),
                        );
                        continue;
                    }
                }
                if !seen_names.insert(e.name.clone()) {
                    rep.error(
                        "I6_DIR_DUPLICATE_NAME",
                        format!(
                            "directory inode {ino} lists name {:?} more than once",
                            e.name
                        ),
                    );
                }
                let target = u64::from(e.ino);
                let Some(target_inode) = inodes.get(&target) else {
                    rep.error(
                        "I6_DIR_DANGLING",
                        format!(
                            "directory inode {ino} entry {:?} names inode {target}, which is not in use",
                            e.name
                        ),
                    );
                    // Account references anyway so link-count checks do not
                    // produce a second, misleading finding for the same bug.
                    if e.name != "." && e.name != ".." {
                        *stats.refs.entry(target).or_insert(0) += 1;
                    }
                    continue;
                };
                let is_dir = target_inode.is_dir();
                match e.ftype {
                    FT_FILE => {
                        if is_dir {
                            rep.error(
                                "I6_DIR_TYPE",
                                format!(
                                    "directory inode {ino} entry {:?} says file but inode {target} is a directory",
                                    e.name
                                ),
                            );
                        }
                    }
                    FT_DIR => {
                        if !is_dir {
                            rep.error(
                                "I6_DIR_TYPE",
                                format!(
                                    "directory inode {ino} entry {:?} says directory but inode {target} is a file",
                                    e.name
                                ),
                            );
                        }
                    }
                    other => {
                        rep.error(
                            "I6_DIR_TYPE",
                            format!(
                                "directory inode {ino} entry {:?} has invalid type {other}",
                                e.name
                            ),
                        );
                    }
                }
                match e.name.as_str() {
                    "." => {
                        dot_count += 1;
                        dot_target = target;
                        if !is_dir {
                            rep.error(
                                "I6_DOT_TYPE",
                                format!("directory inode {ino} \".\" names a non-directory inode {target}"),
                            );
                        }
                        if target != ino {
                            rep.error(
                                "I6_DOT_TARGET",
                                format!("directory inode {ino} \".\" names inode {target} instead of itself"),
                            );
                        }
                        if e.ftype != FT_DIR {
                            rep.error(
                                "I6_DOT_TYPE",
                                format!(
                                    "directory inode {ino} \".\" has type {}, expected directory",
                                    e.ftype
                                ),
                            );
                        }
                    }
                    ".." => {
                        dotdot_count += 1;
                        dotdot_target = target;
                        if !is_dir {
                            rep.error(
                                "I6_DOTDOT_TYPE",
                                format!("directory inode {ino} \"..\" names a non-directory inode {target}"),
                            );
                        }
                        if e.ftype != FT_DIR {
                            rep.error(
                                "I6_DOTDOT_TYPE",
                                format!(
                                    "directory inode {ino} \"..\" has type {}, expected directory",
                                    e.ftype
                                ),
                            );
                        }
                        if ino == 1 && target != 1 {
                            rep.error(
                                "I6_ROOT_DOTDOT",
                                format!("root directory \"..\" names inode {target} instead of 1"),
                            );
                        }
                    }
                    _ => {
                        *stats.refs.entry(target).or_insert(0) += 1;
                        if is_dir {
                            *stats.subdirs.entry(ino).or_insert(0) += 1;
                            edges.push(target);
                        }
                        children.push(target);
                    }
                }
            }
        }
        if dot_count != 1 {
            rep.error(
                "I6_DOT_COUNT",
                format!("directory inode {ino} has {dot_count} \".\" entries (expected exactly 1)"),
            );
        }
        if dotdot_count != 1 {
            rep.error(
                "I6_DOTDOT_COUNT",
                format!(
                    "directory inode {ino} has {dotdot_count} \"..\" entries (expected exactly 1)"
                ),
            );
        }
        let _ = (dot_target, dotdot_target);
        stats.edges.insert(ino, edges);
        stats.children.insert(ino, children);
    }
    Ok(stats)
}

fn check_reachability(inodes: &HashMap<u64, Inode>, stats: &DirStats, rep: &mut FsckReport) {
    // I8: root must be inode 1 and a directory.
    let Some(root) = inodes.get(&1) else {
        rep.error("I8_ROOT_MISSING", "root inode 1 is not in use");
        return;
    };
    if root.itype != TYPE_DIR {
        rep.error("I8_ROOT_TYPE", "root inode 1 is not a directory");
        return;
    }
    // BFS from the root over every named entry (files and subdirectories).
    // A directory reached twice is either a cycle or a multiply-linked
    // directory (both I8 violations).
    let mut visited: HashSet<u64> = HashSet::new();
    let mut queue: VecDeque<u64> = VecDeque::new();
    let mut parent_of: HashMap<u64, u64> = HashMap::new();
    visited.insert(1);
    queue.push_back(1);
    while let Some(dir) = queue.pop_front() {
        if let Some(children) = stats.children.get(&dir) {
            for &child in children {
                let is_dir = inodes.get(&child).map(|i| i.is_dir()).unwrap_or(false);
                if !is_dir {
                    visited.insert(child);
                    continue;
                }
                if child == dir {
                    rep.error(
                        "I8_DIRECTORY_CYCLE",
                        format!("directory inode {dir} contains a named entry pointing to itself"),
                    );
                    continue;
                }
                if let Some(&prev_parent) = parent_of.get(&child) {
                    if prev_parent != dir {
                        rep.error(
                            "I8_MULTIPLE_PARENTS",
                            format!(
                                "directory inode {child} is named by both parent {prev_parent} and parent {dir}"
                            ),
                        );
                    }
                    if visited.contains(&child) {
                        rep.error(
                            "I8_DIRECTORY_CYCLE",
                            format!(
                                "directory inode {child} is reachable more than once from the root (cycle or hard-linked directory)"
                            ),
                        );
                        continue;
                    }
                }
                parent_of.insert(child, dir);
                if visited.insert(child) {
                    queue.push_back(child);
                }
            }
        }
    }
    for &ino in inodes.keys() {
        if !visited.contains(&ino) {
            rep.error(
                "I8_INODE_UNREACHABLE",
                format!("in-use inode {ino} is not reachable from the root directory"),
            );
        }
    }
}

fn check_parent_pointers<D: BlockDevice>(
    dev: &mut D,
    dirs: &[(u64, Inode, MapInfo)],
    inodes: &HashMap<u64, Inode>,
    rep: &mut FsckReport,
) -> Result<()> {
    // Build expected parent relationships from named directory entries, then
    // verify each directory's ".." matches its parent (root's ".." is root).
    let mut parent_of: HashMap<u64, u64> = HashMap::new();
    parent_of.insert(1, 1);
    for (ino, _inode, map) in dirs {
        let nblocks = _inode.size / BLOCK_SIZE as u64;
        for lbi in 0..nblocks {
            let Some(lba) = map.data.get(&lbi).copied() else {
                continue;
            };
            let blk = read_block(dev, u64::from(lba), rep)?;
            let Ok(entries) = dir::parse_dir_block(&blk) else {
                continue;
            };
            for e in entries {
                if e.ino == 0 || e.name == "." || e.name == ".." {
                    continue;
                }
                let target = u64::from(e.ino);
                if let Some(ti) = inodes.get(&target) {
                    if ti.is_dir() {
                        parent_of.entry(target).or_insert(*ino);
                    }
                }
            }
        }
    }
    for (ino, inode, map) in dirs {
        let nblocks = inode.size / BLOCK_SIZE as u64;
        let mut dotdot: Option<u64> = None;
        for lbi in 0..nblocks {
            let Some(lba) = map.data.get(&lbi).copied() else {
                continue;
            };
            let blk = read_block(dev, u64::from(lba), rep)?;
            let Ok(entries) = dir::parse_dir_block(&blk) else {
                continue;
            };
            for e in entries {
                if e.name == ".." && e.ino != 0 {
                    if dotdot.is_some() {
                        dotdot = Some(u64::MAX); // duplicate already reported
                    } else {
                        dotdot = Some(u64::from(e.ino));
                    }
                }
            }
        }
        if let (Some(actual), Some(&expected)) = (dotdot, parent_of.get(ino)) {
            if actual != u64::MAX && actual != expected {
                rep.error(
                    "I8_PARENT_MISMATCH",
                    format!(
                        "directory inode {ino} \"..\" names inode {actual}, but its parent is inode {expected}"
                    ),
                );
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Main entry point
// ---------------------------------------------------------------------------

/// Run the offline consistency checker against a raw block device.
///
/// Only device I/O errors are returned as `Err`. Everything else (invalid
/// superblock, corrupt metadata, bad pointers, journal state) is recorded as a
/// classified finding in the returned [`FsckReport`].
pub fn fsck<D: BlockDevice>(dev: &mut D) -> Result<FsckReport> {
    let mut rep = FsckReport::default();
    let total = dev.block_count();

    // ---- Primary superblock -------------------------------------------------
    let sb_buf = read_block(dev, 0, &mut rep)?;
    let sb = match Superblock::decode(&sb_buf) {
        Ok(sb) => sb,
        Err(e) => {
            rep.error("SB_INVALID", format!("primary superblock: {e}"));
            return Ok(rep);
        }
    };
    let layout = match sb.validate(total) {
        Ok(layout) => layout,
        Err(e) => {
            rep.error("SB_LAYOUT_INVALID", format!("primary superblock: {e}"));
            return Ok(rep);
        }
    };

    // ---- Backup superblock --------------------------------------------------
    match read_block(dev, layout.backup_sb, &mut rep) {
        Err(e) => rep.error("SB_BACKUP_READ", format!("backup superblock: {e}")),
        Ok(b_buf) => match Superblock::decode(&b_buf) {
            Ok(backup) => {
                if let Err(e) = backup.validate(total) {
                    rep.error(
                        "SB_BACKUP_INVALID",
                        format!("backup superblock layout: {e}"),
                    );
                } else if backup != sb {
                    rep.error(
                        "SB_BACKUP_MISMATCH",
                        "backup superblock differs from the primary superblock",
                    );
                }
            }
            Err(e) => rep.error("SB_BACKUP_INVALID", format!("backup superblock: {e}")),
        },
    }

    // ---- Journal state ------------------------------------------------------
    match journal::read_journal_superblock(dev, &layout) {
        Err(e) => {
            rep.error("J_SB_INVALID", format!("journal superblock: {e}"));
            rep.journal_state = "corrupt superblock".into();
        }
        Ok(jsb) => {
            // Check the redundant journal superblock slots. A single torn or
            // stale slot is recoverable (the other slot or the conservative
            // lower-sequence choice is used); report it as a warning.
            let mut valid_slots: Vec<journal::JournalSuperblock> = Vec::new();
            let mut invalid_slots = 0usize;
            for slot in 0..journal::JSB_SLOTS {
                let ok = read_block(dev, layout.journal_start + slot, &mut rep).and_then(|b| {
                    let j = journal::JournalSuperblock::decode(&b)?;
                    j.validate(layout.journal_blocks)?;
                    Ok(j)
                });
                match ok {
                    Ok(j) => valid_slots.push(j),
                    Err(_) => invalid_slots += 1,
                }
            }
            if invalid_slots == 1 {
                rep.warn(
                    "J_SB_SLOT",
                    "one journal superblock slot is invalid; the other slot is used and recovery rewrites both",
                );
            } else if valid_slots.len() == 2 && valid_slots[0] != valid_slots[1] {
                rep.warn(
                    "J_SB_SLOT",
                    "journal superblock slots disagree; recovery uses the lower last_committed_seq and rewrites both",
                );
            }
            match journal::scan_log(dev, &layout, &jsb) {
                Err(e) => {
                    rep.error("J_SCAN_ERROR", format!("journal scan: {e}"));
                    rep.journal_state = format!("scan error: {e}");
                }
                Ok(scan) => {
                    rep.journal_pending = scan.txns.len();
                    rep.journal_state = scan.stop.describe();
                    if !scan.txns.is_empty() {
                        let seqs: Vec<String> =
                            scan.txns.iter().map(|t| t.seq.to_string()).collect();
                        rep.info(
                            "J_PENDING",
                            format!(
                                "{} committed transaction(s) await replay (sequence {})",
                                scan.txns.len(),
                                seqs.join(", ")
                            ),
                        );
                    }
                    match &scan.stop {
                    ScanStop::Empty | ScanStop::EndOfLog => {}
                    ScanStop::Incomplete(reason) => rep.warn(
                        "J_INCOMPLETE_TAIL",
                        format!("uncommitted journal tail will be discarded on recovery: {reason}"),
                    ),
                    ScanStop::Invalid(reason) => rep.warn(
                        "J_INVALID_TAIL",
                        format!("invalid journal tail record will be discarded on recovery: {reason}"),
                    ),
                }
                }
            }
        }
    }

    // ---- Bitmaps ------------------------------------------------------------
    let bm = Bitmap::load(
        dev,
        layout.block_bitmap_start,
        layout.block_bitmap_blocks,
        layout.total_blocks,
        &mut rep,
    )?;
    let ibm = Bitmap::load(
        dev,
        layout.inode_bitmap_start,
        layout.inode_bitmap_blocks,
        layout.inode_count,
        &mut rep,
    )?;
    check_reserved_bits(&bm, &layout, &mut rep);

    // I2: inode 0 is reserved and must be marked allocated.
    if !ibm.get(0) {
        rep.error(
            "I3_INODE0_UNALLOCATED",
            "reserved inode 0 is not marked allocated",
        );
    }
    // Inode bitmap padding beyond inode_count must be zero.
    let inode_bm_cap = ibm.capacity_bits();
    let mut inode_pad = 0u64;
    for bit in layout.inode_count..inode_bm_cap {
        if ibm.get(bit) {
            inode_pad += 1;
        }
    }
    if inode_pad > 0 {
        rep.error(
            "I2_INODE_PADDING_NOT_ZERO",
            format!("{inode_pad} inode-bitmap padding bit(s) set beyond inode_count"),
        );
    }

    // ---- Inode table: I3 validity ------------------------------------------
    let mut inodes: HashMap<u64, Inode> = HashMap::new();
    let mut used_slots: Vec<u64> = Vec::new();
    let mut cached_tbl_idx: Option<u64> = None;
    let mut cached_tbl = [0u8; BLOCK_SIZE];
    for ino in 1..layout.inode_count {
        let tbl_idx = (ino - 1) / INODES_PER_BLOCK as u64;
        if cached_tbl_idx != Some(tbl_idx) {
            cached_tbl = read_block(dev, layout.inode_table_start + tbl_idx, &mut rep)?;
            cached_tbl_idx = Some(tbl_idx);
        }
        let slot = ((ino - 1) as usize) % INODES_PER_BLOCK;
        let raw = &cached_tbl[slot * INODE_SIZE..(slot + 1) * INODE_SIZE];
        let used = ibm.get(ino);
        if used {
            rep.inodes_used += 1;
            used_slots.push(ino);
            match Inode::decode(raw) {
                Ok(Some(inode)) => {
                    if inode.itype != TYPE_FILE && inode.itype != TYPE_DIR {
                        rep.error(
                            "I3_INODE_TYPE",
                            format!("inode {ino} has invalid type {}", inode.itype),
                        );
                    }
                    if inode.nlink == 0 {
                        rep.error(
                            "I3_INODE_NLINK",
                            format!("inode {ino} is allocated but has nlink 0"),
                        );
                    }
                    if inode.size > MAX_FILE_SIZE {
                        rep.error(
                            "I5_SIZE_LIMIT",
                            format!(
                                "inode {ino} size {} exceeds MAX_FILE_SIZE {MAX_FILE_SIZE}",
                                inode.size
                            ),
                        );
                    }
                    inodes.insert(ino, inode);
                }
                Ok(None) => rep.error(
                    "I3_INODE_UNINITIALISED",
                    format!("inode {ino} is marked allocated but its slot is empty"),
                ),
                Err(e) => rep.error(
                    "I3_INODE_CORRUPT",
                    format!("inode {ino} fails validation: {e}"),
                ),
            }
        } else if raw.iter().any(|&b| b != 0) {
            rep.error(
                "I3_FREE_INODE_NOT_ZERO",
                format!("inode {ino} is free but its slot contains non-zero bytes"),
            );
        }
    }
    let inode_ones = ibm.count_ones(0, layout.inode_count);
    rep.free_inodes = layout.inode_count.saturating_sub(inode_ones);
    // Consistency with the loop above: bit 0 (reserved) + inodes_used.
    if inode_ones != rep.inodes_used + if ibm.get(0) { 1 } else { 0 } {
        rep.error(
            "I3_INODE_BITMAP_MISMATCH",
            format!(
                "inode bitmap has {inode_ones} allocated bits but {} in-use inodes were counted (+ reserved inode 0)",
                rep.inodes_used
            ),
        );
    }

    // ---- Traverse every in-use inode's block map ---------------------------
    let mut owned: HashMap<u32, Owner> = HashMap::new();
    let mut dirs: Vec<(u64, Inode, MapInfo)> = Vec::new();
    for &ino in &used_slots {
        let Some(inode) = inodes.get(&ino).cloned() else {
            continue;
        };
        rep.inodes_checked += 1;
        let info = traverse_blocks(dev, &layout, ino, &inode, &bm, &mut owned, &mut rep)?;
        if inode.is_dir() {
            if inode.size % BLOCK_SIZE as u64 != 0 {
                rep.error(
                    "I6_DIR_SIZE",
                    format!(
                        "directory inode {ino} size {} is not a multiple of the block size",
                        inode.size
                    ),
                );
            }
            dirs.push((ino, inode, info));
        } else {
            let _ = info.any_error; // individual problems were already recorded
        }
    }
    rep.blocks_owned = owned.len() as u64;

    // ---- I7: link counts and I6: directory structure -----------------------
    let stats = check_directories(dev, &dirs, &inodes, &mut rep)?;
    for (&ino, inode) in &inodes {
        if inode.is_dir() {
            let subdirs = stats.subdirs.get(&ino).copied().unwrap_or(0);
            let expected = 2 + subdirs;
            if u64::from(inode.nlink) != expected {
                rep.error(
                    "I7_DIR_NLINK",
                    format!(
                        "directory inode {ino} has nlink {} but 2 + {subdirs} subdirectories = {expected}",
                        inode.nlink
                    ),
                );
            }
        } else {
            let refs = stats.refs.get(&ino).copied().unwrap_or(0);
            if u64::from(inode.nlink) != refs {
                rep.error(
                    "I7_FILE_NLINK",
                    format!(
                        "file inode {ino} has nlink {} but is named by {refs} directory entries",
                        inode.nlink
                    ),
                );
            }
        }
    }

    // ---- I8: reachability and parent consistency ---------------------------
    check_reachability(&inodes, &stats, &mut rep);
    check_parent_pointers(dev, &dirs, &inodes, &mut rep)?;

    // ---- I1/I9: ownership vs. block bitmap ---------------------------------
    let data_lo = layout.data_start;
    let data_hi = layout.backup_sb;
    rep.blocks_allocated_data = bm.count_ones(data_lo, data_hi);
    let data_capacity = data_hi.saturating_sub(data_lo);
    rep.free_blocks = data_capacity.saturating_sub(rep.blocks_allocated_data);

    let mut leaked = 0u64;
    let mut first_leaks: Vec<u32> = Vec::new();
    for lba in data_lo..data_hi {
        if !bm.get(lba) {
            continue;
        }
        let lba32 = match u32::try_from(lba) {
            Ok(v) => v,
            Err(_) => break,
        };
        if !owned.contains_key(&lba32) {
            leaked += 1;
            if first_leaks.len() < 8 {
                first_leaks.push(lba32);
            }
        }
    }
    if leaked > 0 {
        rep.error(
            "I9_LEAKED_BLOCK",
            format!(
                "{leaked} allocated data-range block(s) are not owned by any inode (examples: {:?})",
                first_leaks
            ),
        );
    }
    // Any owned data block outside the allocatable range was already
    // reported as I4_POINTER_RANGE; owned.len() still counts unique owned
    // range blocks for reporting.

    Ok(rep)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::CachePolicy;
    use crate::device::{FlushTag, MemDevice};
    use crate::format::FormatOptions;
    use crate::fs::{mkfs, Fs, MountOptions};
    use crate::inode::NDIRECT;

    /// Number of bits in one bitmap block.
    const BITS_PER_BLOCK: u64 = (BLOCK_SIZE * 8) as u64;

    const TOTAL: u64 = 1024;

    fn opts() -> FormatOptions {
        FormatOptions {
            total_blocks: TOTAL,
            journal_blocks: Some(64),
            inode_count: Some(128),
            label: "fsck".into(),
            uuid: [7; 16],
            created_secs: 42,
        }
    }

    fn formatted() -> MemDevice {
        let mut dev = MemDevice::new(TOTAL).unwrap();
        mkfs(&mut dev, &opts()).unwrap();
        dev
    }

    fn with_populated_fs() -> MemDevice {
        let dev = formatted();
        let mut fs = Fs::open(
            dev,
            MountOptions {
                cache_blocks: 16,
                cache_policy: CachePolicy::Lru,
                replay: true,
                clock: crate::fs::Clock::Fixed(1000),
            },
        )
        .unwrap();
        fs.mkdir("/dir").unwrap();
        fs.create("/dir/a").unwrap();
        fs.write("/dir/a", 0, b"hello world").unwrap();
        fs.create("/b").unwrap();
        fs.link("/b", "/dir/b_link").unwrap();
        fs.write("/b", 5000, &[1u8; 5000]).unwrap();
        let mut big = vec![0u8; 14 * 4096];
        big[0] = 9;
        fs.create("/big").unwrap();
        fs.write("/big", 0, &big).unwrap();
        fs.unmount().unwrap()
    }

    fn set_block_bit(dev: &mut MemDevice, layout: &Layout, lba: u64, value: bool) {
        let bm_lba = layout.block_bitmap_start + lba / BITS_PER_BLOCK;
        let bit = (lba % BITS_PER_BLOCK) as usize;
        let mut blk = [0u8; BLOCK_SIZE];
        dev.read_block(bm_lba, &mut blk).unwrap();
        if value {
            blk[bit / 8] |= 1 << (bit % 8);
        } else {
            blk[bit / 8] &= !(1 << (bit % 8));
        }
        dev.write_block(bm_lba, &blk).unwrap();
    }

    fn set_inode_bit(dev: &mut MemDevice, layout: &Layout, ino: u64, value: bool) {
        let bm_lba = layout.inode_bitmap_start + ino / BITS_PER_BLOCK;
        let bit = (ino % BITS_PER_BLOCK) as usize;
        let mut blk = [0u8; BLOCK_SIZE];
        dev.read_block(bm_lba, &mut blk).unwrap();
        if value {
            blk[bit / 8] |= 1 << (bit % 8);
        } else {
            blk[bit / 8] &= !(1 << (bit % 8));
        }
        dev.write_block(bm_lba, &blk).unwrap();
    }

    fn layout_of(dev: &mut MemDevice) -> Layout {
        let mut buf = [0u8; BLOCK_SIZE];
        dev.read_block(0, &mut buf).unwrap();
        Superblock::decode(&buf)
            .unwrap()
            .validate(dev.block_count())
            .unwrap()
    }

    fn inode_table_edit<F: FnOnce(&mut [u8])>(
        dev: &mut MemDevice,
        layout: &Layout,
        ino: u64,
        f: F,
    ) {
        let lba = layout.inode_table_start + (ino - 1) / INODES_PER_BLOCK as u64;
        let slot = ((ino - 1) as usize) % INODES_PER_BLOCK;
        let mut blk = [0u8; BLOCK_SIZE];
        dev.read_block(lba, &mut blk).unwrap();
        f(&mut blk[slot * INODE_SIZE..(slot + 1) * INODE_SIZE]);
        dev.write_block(lba, &blk).unwrap();
    }

    fn read_inode_raw(dev: &mut MemDevice, layout: &Layout, ino: u64) -> Inode {
        let lba = layout.inode_table_start + (ino - 1) / INODES_PER_BLOCK as u64;
        let mut blk = [0u8; BLOCK_SIZE];
        dev.read_block(lba, &mut blk).unwrap();
        Inode::decode(&blk[((ino - 1) as usize % INODES_PER_BLOCK) * INODE_SIZE..][..INODE_SIZE])
            .unwrap()
            .unwrap()
    }

    fn write_inode_raw(dev: &mut MemDevice, layout: &Layout, ino: u64, inode: &Inode) {
        let enc = inode::encode_inode(inode);
        inode_table_edit(dev, layout, ino, |slot| slot.copy_from_slice(&enc));
    }

    /// Byte offset of the directory record whose name is `name`.
    fn entry_offset(blk: &Block, name: &str) -> usize {
        let mut pos = 0usize;
        while pos + 8 <= BLOCK_SIZE {
            let ino = crate::codec::get_u32(blk, pos).unwrap();
            let rec_len = u16::from_le_bytes([blk[pos + 4], blk[pos + 5]]) as usize;
            let name_len = blk[pos + 6] as usize;
            if ino != 0 && &blk[pos + 8..pos + 8 + name_len] == name.as_bytes() {
                return pos;
            }
            if rec_len < 8 || pos + rec_len > BLOCK_SIZE {
                break;
            }
            pos += rec_len;
        }
        panic!("entry {name:?} not found in directory block");
    }

    fn has_code(rep: &FsckReport, code: &str) -> bool {
        rep.findings.iter().any(|f| f.code == code)
    }

    #[test]
    fn freshly_formatted_and_populated_filesystems_are_clean() {
        let mut dev = formatted();
        let rep = fsck(&mut dev).unwrap();
        assert!(rep.ok(), "{}", rep.summary());
        assert!(rep.is_pristine(), "{}", rep.summary());
        assert_eq!(rep.inodes_used, 1);
        assert_eq!(rep.blocks_owned, 1);
        assert_eq!(rep.journal_pending, 0);
        assert_eq!(rep.free_inodes, 126);
        assert_eq!(rep.errors(), 0);
        assert!(rep.summary().contains("clean"));

        let mut dev = with_populated_fs();
        let rep = fsck(&mut dev).unwrap();
        assert!(rep.ok(), "{}", rep.summary());
        assert!(rep.is_pristine(), "{}", rep.summary());
        assert_eq!(rep.inodes_used, 5); // root, /dir, /dir/a, /b, /big
                                        // fsck must not modify the device.
        let before = dev.counters();
        let rep2 = fsck(&mut dev).unwrap();
        assert!(rep2.is_pristine());
        assert_eq!(dev.counters().writes, before.writes);
        assert_eq!(dev.counters().flushes, before.flushes);
    }

    #[test]
    fn fsck_reports_pending_and_incomplete_journal_without_corruption() {
        let mut dev = with_populated_fs();
        let layout = layout_of(&mut dev);
        // Copy the image, then append a fake committed transaction by hand
        // using the journal writer (as if the checkpoint never happened).
        // Start from the clean image: write_transaction with seq_start.
        let jsb = journal::read_journal_superblock(&mut dev, &layout).unwrap();
        let data = [0xABu8; BLOCK_SIZE];
        let home = layout.data_start as u32 + 1;
        let n =
            journal::write_transaction(&mut dev, &layout, &jsb, jsb.seq_start, &[(home, &data)])
                .unwrap();
        assert!(n > 0);
        dev.flush(FlushTag::Commit).unwrap();
        let rep = fsck(&mut dev).unwrap();
        // Pending replay is recoverable journal state: info, not an error.
        assert!(rep.ok(), "{}", rep.summary());
        assert!(!rep.is_pristine());
        assert_eq!(rep.journal_pending, 1);
        assert!(has_code(&rep, "J_PENDING"));
        assert_eq!(rep.errors(), 0);
        assert_eq!(rep.warnings(), 0);

        // Truncate the commit block: the transaction is now an incomplete tail.
        let jsb_lba = layout.journal_start;
        let _ = jsb_lba;
        // Overwrite the commit block (last written relative block) with zeros.
        let commit_rel = jsb.log_start + n as u64 - 1;
        dev.write_block(layout.journal_start + commit_rel, &[0u8; BLOCK_SIZE])
            .unwrap();
        dev.flush(FlushTag::Manual).unwrap();
        let rep = fsck(&mut dev).unwrap();
        assert!(
            rep.ok(),
            "incomplete tail must not be corruption: {}",
            rep.summary()
        );
        assert_eq!(rep.warnings(), 1);
        assert!(has_code(&rep, "J_INCOMPLETE_TAIL"));
        assert_eq!(rep.journal_pending, 0);
        // The metadata in the home locations is still the old, consistent
        // state because the checkpoint never ran.
        // (The block bitmap bit for `home` is checked; choose a block that is
        // already allocated in this image so no leak/ownership error results.)
    }

    #[test]
    fn corrupt_journal_superblock_is_an_error() {
        let mut dev = formatted();
        let layout = layout_of(&mut dev);
        let mut blk = [0u8; BLOCK_SIZE];
        dev.read_block(layout.journal_start, &mut blk).unwrap();
        blk[100] ^= 1;
        dev.write_block(layout.journal_start, &blk).unwrap();
        // One torn slot is still recoverable via the other slot.
        let rep_warn = fsck(&mut dev).unwrap();
        assert!(rep_warn.ok(), "{}", rep_warn.summary());
        assert!(has_code(&rep_warn, "J_SB_SLOT"), "{}", rep_warn.summary());
        // Both slots invalid: hard journal superblock error.
        dev.write_block(layout.journal_start + 1, &blk).unwrap();
        let rep = fsck(&mut dev).unwrap();
        assert!(!rep.ok());
        assert!(has_code(&rep, "J_SB_INVALID"));
    }

    #[test]
    fn superblock_and_backup_superblock_checks() {
        let mut dev = formatted();
        // Corrupt the primary magic: hard stop with SB_INVALID.
        let mut blk = [0u8; BLOCK_SIZE];
        dev.read_block(0, &mut blk).unwrap();
        blk[0] ^= 1;
        dev.write_block(0, &blk).unwrap();
        let rep = fsck(&mut dev).unwrap();
        assert!(!rep.ok());
        assert!(has_code(&rep, "SB_INVALID"));
        assert_eq!(rep.journal_pending, 0); // never reached the journal

        // Tamper with the backup superblock: either decode fails or the
        // decoded copy differs from the primary; both are errors.
        let mut dev = formatted();
        let layout = layout_of(&mut dev);
        let mut orig = [0u8; BLOCK_SIZE];
        dev.read_block(layout.backup_sb, &mut orig).unwrap();
        orig[100] ^= 1;
        dev.write_block(layout.backup_sb, &orig).unwrap();
        let rep = fsck(&mut dev).unwrap();
        assert!(!rep.ok());
        assert!(
            has_code(&rep, "SB_BACKUP_INVALID") || has_code(&rep, "SB_BACKUP_MISMATCH"),
            "{}",
            rep.summary()
        );
    }

    #[test]
    fn reserved_and_padding_bitmap_checks() {
        let mut dev = formatted();
        let layout = layout_of(&mut dev);
        // Clear a reserved metadata bit (block 1).
        set_block_bit(&mut dev, &layout, 1, false);
        let rep = fsck(&mut dev).unwrap();
        assert!(!rep.ok());
        assert!(
            has_code(&rep, "I2_RESERVED_NOT_ALLOCATED"),
            "{}",
            rep.summary()
        );

        // Clear the backup superblock bit.
        let mut dev = formatted();
        set_block_bit(&mut dev, &layout, layout.backup_sb, false);
        let rep = fsck(&mut dev).unwrap();
        assert!(!rep.ok());
        assert!(has_code(&rep, "I2_BACKUP_NOT_ALLOCATED"));

        // Set a padding bit beyond total_blocks in the last bitmap block.
        let mut dev = formatted();
        let pad_bit = TOTAL + 5;
        set_block_bit(&mut dev, &layout, pad_bit, true);
        let rep = fsck(&mut dev).unwrap();
        assert!(!rep.ok());
        assert!(has_code(&rep, "I2_PADDING_NOT_ZERO"), "{}", rep.summary());
    }

    #[test]
    fn leaked_and_double_owned_blocks_are_detected() {
        let mut dev = with_populated_fs();
        let layout = layout_of(&mut dev);
        let rep0 = fsck(&mut dev).unwrap();
        assert!(rep0.ok(), "{}", rep0.summary());
        let free_start = layout.data_start;

        // Leak: mark a free data block allocated.
        let mut dev_leak = dev.clone();
        let mut leaked = None;
        for lba in free_start..layout.backup_sb {
            let bm_lba = layout.block_bitmap_start + lba / BITS_PER_BLOCK;
            let bit = (lba % BITS_PER_BLOCK) as usize;
            let mut blk = [0u8; BLOCK_SIZE];
            dev_leak.read_block(bm_lba, &mut blk).unwrap();
            if blk[bit / 8] & (1 << (bit % 8)) == 0 {
                leaked = Some(lba);
                break;
            }
        }
        let leaked = leaked.unwrap();
        set_block_bit(&mut dev_leak, &layout, leaked, true);
        let rep = fsck(&mut dev_leak).unwrap();
        assert!(!rep.ok());
        assert!(has_code(&rep, "I9_LEAKED_BLOCK"), "{}", rep.summary());
        assert!(rep.summary().contains(&leaked.to_string()));

        // Double ownership: point two direct entries of file inode at the
        // same data block (the file /dir/a has only one block).
        let ino_a = {
            // find inode of /dir/a by reading root -> dir -> entry
            // Instead, /big has direct[0]; use inode 5? Let's locate via a
            // fresh Fs mount to avoid hard-coding inode numbers.
            let mut fs = Fs::open(
                dev.clone(),
                MountOptions {
                    cache_blocks: 8,
                    cache_policy: CachePolicy::Lru,
                    replay: true,
                    clock: crate::fs::Clock::Fixed(1000),
                },
            )
            .unwrap();
            fs.lookup("/dir/a").unwrap()
        };
        let mut dev_dup = dev.clone();
        let mut inode = read_inode_raw(&mut dev_dup, &layout, ino_a);
        let p = inode.direct[0];
        assert_ne!(p, 0);
        inode.direct[1] = p;
        inode.blocks += 1;
        inode.size += BLOCK_SIZE as u64;
        write_inode_raw(&mut dev_dup, &layout, ino_a, &inode);
        let rep = fsck(&mut dev_dup).unwrap();
        assert!(!rep.ok());
        assert!(has_code(&rep, "I1_DUPLICATE_OWNER"), "{}", rep.summary());
    }

    #[test]
    fn pointer_range_and_eof_checks() {
        let mut dev = with_populated_fs();
        let layout = layout_of(&mut dev);
        let (ino, inode) = {
            let mut fs = Fs::open(
                dev.clone(),
                MountOptions {
                    cache_blocks: 8,
                    cache_policy: CachePolicy::Lru,
                    replay: true,
                    clock: crate::fs::Clock::Fixed(1000),
                },
            )
            .unwrap();
            let ino = fs.lookup("/dir/a").unwrap();
            (ino, fs.stat_ino(ino).unwrap())
        };
        assert_eq!(inode.nlink, 1);

        // Out-of-range pointer: point direct[2] into metadata (block 1).
        let mut dev1 = dev.clone();
        let mut i = read_inode_raw(&mut dev1, &layout, ino);
        let old_blocks = i.blocks;
        i.direct[2] = 1;
        i.size = 3 * BLOCK_SIZE as u64;
        i.blocks = old_blocks + 1;
        write_inode_raw(&mut dev1, &layout, ino, &i);
        let rep = fsck(&mut dev1).unwrap();
        assert!(!rep.ok());
        assert!(has_code(&rep, "I4_POINTER_RANGE"), "{}", rep.summary());

        // Pointer beyond EOF: file has one block, add direct[5] pointing to
        // an allocated free block.
        let mut dev2 = dev.clone();
        let mut allocated_free = None;
        for lba in layout.data_start..layout.backup_sb {
            let bm_lba = layout.block_bitmap_start + lba / BITS_PER_BLOCK;
            let bit = (lba % BITS_PER_BLOCK) as usize;
            let mut blk = [0u8; BLOCK_SIZE];
            dev2.read_block(bm_lba, &mut blk).unwrap();
            if blk[bit / 8] & (1 << (bit % 8)) == 0 {
                allocated_free = Some(lba as u32);
                break;
            }
        }
        let free_lba = allocated_free.unwrap();
        set_block_bit(&mut dev2, &layout, u64::from(free_lba), true);
        let mut i = read_inode_raw(&mut dev2, &layout, ino);
        i.direct[5] = free_lba;
        i.blocks = old_blocks + 1;
        write_inode_raw(&mut dev2, &layout, ino, &i);
        let rep = fsck(&mut dev2).unwrap();
        assert!(!rep.ok());
        assert!(has_code(&rep, "I4_POINTER_BEYOND_EOF"), "{}", rep.summary());

        // Wrong block count in the inode.
        let mut dev3 = dev.clone();
        let mut i = read_inode_raw(&mut dev3, &layout, ino);
        i.blocks = 99;
        write_inode_raw(&mut dev3, &layout, ino, &i);
        let rep = fsck(&mut dev3).unwrap();
        assert!(!rep.ok());
        assert!(has_code(&rep, "I5_BLOCK_COUNT"), "{}", rep.summary());

        // Oversized size: forge a valid-CRC inode slot whose size exceeds
        // MAX_FILE_SIZE. The inode decoder rejects it as corrupt (the size
        // limit is enforced both at decode time and by fsck's I5 check).
        let mut dev4 = dev.clone();
        let i = read_inode_raw(&mut dev4, &layout, ino);
        let mut slot = inode::encode_inode(&i);
        crate::codec::put_u64(&mut slot, 24, MAX_FILE_SIZE + 1);
        let crc = crate::crc32c::crc32c(&slot[..252]);
        crate::codec::put_u32(&mut slot, 252, crc);
        inode_table_edit(&mut dev4, &layout, ino, |s| s.copy_from_slice(&slot));
        let rep = fsck(&mut dev4).unwrap();
        assert!(!rep.ok());
        assert!(
            has_code(&rep, "I3_INODE_CORRUPT") || has_code(&rep, "I5_SIZE_LIMIT"),
            "{}",
            rep.summary()
        );

        // Indirect pointer present for a tiny file.
        let mut dev5 = dev.clone();
        let multi = {
            let mut fs = Fs::open(
                dev.clone(),
                MountOptions {
                    cache_blocks: 8,
                    cache_policy: CachePolicy::Lru,
                    replay: true,
                    clock: crate::fs::Clock::Fixed(1000),
                },
            )
            .unwrap();
            fs.lookup("/big").unwrap()
        };
        let big = read_inode_raw(&mut dev5, &layout, multi);
        assert_ne!(big.indirect, 0);
        let tiny = read_inode_raw(&mut dev5, &layout, ino);
        assert_eq!(tiny.indirect, 0);
        let mut i = tiny.clone();
        i.indirect = big.indirect;
        i.blocks += 1;
        write_inode_raw(&mut dev5, &layout, ino, &i);
        let rep = fsck(&mut dev5).unwrap();
        assert!(!rep.ok());
        assert!(has_code(&rep, "I4_POINTER_BEYOND_EOF"), "{}", rep.summary());
        let _ = NDIRECT;
    }

    #[test]
    fn inode_bitmap_and_free_slot_checks() {
        let mut dev = with_populated_fs();
        let layout = layout_of(&mut dev);
        // Mark a free inode as allocated without initialising its slot.
        let free_ino = (1..layout.inode_count).find(|&i| {
            let bm_lba = layout.inode_bitmap_start + i / BITS_PER_BLOCK;
            let bit = (i % BITS_PER_BLOCK) as usize;
            let mut blk = [0u8; BLOCK_SIZE];
            dev.read_block(bm_lba, &mut blk).unwrap();
            blk[bit / 8] & (1 << (bit % 8)) == 0
        });
        let free_ino = free_ino.unwrap();
        let mut dev1 = dev.clone();
        set_inode_bit(&mut dev1, &layout, free_ino, true);
        let rep = fsck(&mut dev1).unwrap();
        assert!(!rep.ok());
        assert!(
            has_code(&rep, "I3_INODE_UNINITIALISED"),
            "{}",
            rep.summary()
        );

        // Write garbage into a free inode slot (bit clear).
        let mut dev2 = dev.clone();
        inode_table_edit(&mut dev2, &layout, free_ino, |slot| slot[0] = 0x5A);
        let rep = fsck(&mut dev2).unwrap();
        assert!(!rep.ok());
        assert!(
            has_code(&rep, "I3_FREE_INODE_NOT_ZERO"),
            "{}",
            rep.summary()
        );

        // Clear the root inode's bitmap bit: many checks should notice, at
        // minimum the inode-0/root consistency or reachability.
        let mut dev3 = dev.clone();
        set_inode_bit(&mut dev3, &layout, 1, false);
        let rep = fsck(&mut dev3).unwrap();
        assert!(!rep.ok(), "{}", rep.summary());
        assert!(
            has_code(&rep, "I3_INODE_BITMAP_MISMATCH")
                || has_code(&rep, "I3_FREE_INODE_NOT_ZERO")
                || has_code(&rep, "I8_ROOT_MISSING")
                || has_code(&rep, "I8_ROOT_TYPE"),
            "{}",
            rep.summary()
        );

        // Clear reserved inode 0 bit.
        let mut dev4 = formatted();
        set_inode_bit(&mut dev4, &layout, 0, false);
        let rep = fsck(&mut dev4).unwrap();
        assert!(!rep.ok());
        assert!(has_code(&rep, "I3_INODE0_UNALLOCATED"));
    }

    #[test]
    fn directory_and_link_invariant_checks() {
        let mut dev = with_populated_fs();
        let layout = layout_of(&mut dev);
        let (a_ino, d_ino) = {
            let mut fs = Fs::open(
                dev.clone(),
                MountOptions {
                    cache_blocks: 8,
                    cache_policy: CachePolicy::Lru,
                    replay: true,
                    clock: crate::fs::Clock::Fixed(1000),
                },
            )
            .unwrap();
            (fs.lookup("/dir/a").unwrap(), fs.lookup("/dir").unwrap())
        };

        // Wrong file nlink.
        let mut dev1 = dev.clone();
        let mut i = read_inode_raw(&mut dev1, &layout, a_ino);
        i.nlink += 1;
        write_inode_raw(&mut dev1, &layout, a_ino, &i);
        let rep = fsck(&mut dev1).unwrap();
        assert!(!rep.ok());
        assert!(has_code(&rep, "I7_FILE_NLINK"), "{}", rep.summary());

        // Wrong directory nlink (root).
        let mut dev2 = dev.clone();
        let mut root = read_inode_raw(&mut dev2, &layout, 1);
        root.nlink = 9;
        write_inode_raw(&mut dev2, &layout, 1, &root);
        let rep = fsck(&mut dev2).unwrap();
        assert!(!rep.ok());
        assert!(has_code(&rep, "I7_DIR_NLINK"), "{}", rep.summary());

        // Corrupt a directory block (bad rec_len): modify /dir's data block.
        let d_inode = read_inode_raw(&mut dev, &layout, d_ino);
        let dir_lba = u64::from(d_inode.direct[0]);
        let mut dev3 = dev.clone();
        let mut blk = [0u8; BLOCK_SIZE];
        dev3.read_block(dir_lba, &mut blk).unwrap();
        // Set first record's rec_len to 3 (misaligned and below minimum).
        blk[4] = 3;
        blk[5] = 0;
        dev3.write_block(dir_lba, &blk).unwrap();
        let rep = fsck(&mut dev3).unwrap();
        assert!(!rep.ok());
        assert!(has_code(&rep, "I6_DIR_FORMAT"), "{}", rep.summary());

        // Dangling directory entry: rewrite a name's inode number to a huge
        // free inode.
        let mut dev4 = dev.clone();
        let mut blk = [0u8; BLOCK_SIZE];
        dev4.read_block(dir_lba, &mut blk).unwrap();
        let off = entry_offset(&blk, "a");
        blk[off..off + 4].copy_from_slice(&500u32.to_le_bytes());
        dev4.write_block(dir_lba, &blk).unwrap();
        let rep = fsck(&mut dev4).unwrap();
        assert!(!rep.ok());
        assert!(has_code(&rep, "I6_DIR_DANGLING"), "{}", rep.summary());

        // Remove the "." entry by renaming it: then dot_count != 1 and
        // the name becomes invalid user name (contains a dot is valid, so
        // rename "." to "x").
        let mut dev5 = dev.clone();
        let mut blk = [0u8; BLOCK_SIZE];
        dev5.read_block(dir_lba, &mut blk).unwrap();
        let pos = entry_offset(&blk, ".");
        // Entry name starts 8 bytes after the record header.
        assert_eq!(blk[pos + 8], b'.');
        blk[pos + 8] = b'x';
        dev5.write_block(dir_lba, &blk).unwrap();
        let rep = fsck(&mut dev5).unwrap();
        assert!(!rep.ok());
        assert!(has_code(&rep, "I6_DOT_COUNT"), "{}", rep.summary());
    }

    #[test]
    fn unreachable_inode_is_detected() {
        let mut dev = with_populated_fs();
        let layout = layout_of(&mut dev);
        // Allocate a new inode directly in bitmap + table, unreferenced.
        let mut fs = Fs::open(
            dev.clone(),
            MountOptions {
                cache_blocks: 8,
                cache_policy: CachePolicy::Lru,
                replay: true,
                clock: crate::fs::Clock::Fixed(1000),
            },
        )
        .unwrap();
        let before = fs.statfs().unwrap();
        drop(fs);
        let free_ino = (2..layout.inode_count)
            .find(|&i| {
                let bm_lba = layout.inode_bitmap_start + i / BITS_PER_BLOCK;
                let bit = (i % BITS_PER_BLOCK) as usize;
                let mut blk = [0u8; BLOCK_SIZE];
                dev.read_block(bm_lba, &mut blk).unwrap();
                blk[bit / 8] & (1 << (bit % 8)) == 0
            })
            .unwrap();
        set_inode_bit(&mut dev, &layout, free_ino, true);
        let mut orphan = Inode::new_file(1, 99);
        orphan.nlink = 1;
        write_inode_raw(&mut dev, &layout, free_ino, &orphan);
        let rep = fsck(&mut dev).unwrap();
        assert!(!rep.ok(), "{}", rep.summary());
        assert!(has_code(&rep, "I8_INODE_UNREACHABLE"), "{}", rep.summary());
        assert_eq!(rep.inodes_used, before.inode_count - before.free_inodes); // reserved inode 0 is not counted
    }

    // Guard against accidental unused-import warnings in test builds when
    // helper functions change.
    #[allow(dead_code)]
    fn _unused(_: &Block) {}
}
