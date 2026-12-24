//! Read-only inspection of a STRATA image: superblock, layout, backup
//! superblock, journal state, bitmap accounting and in-use inode summaries.
//!
//! Inspection reads raw blocks through a [`BlockDevice`], never replays the
//! journal and never writes. For full invariant checking use
//! [`crate::fsck::fsck`].

use crate::device::{Block, BlockDevice, BLOCK_SIZE};
use crate::error::Result;
use crate::format::{Layout, Superblock};
use crate::inode::{Inode, INODES_PER_BLOCK, INODE_SIZE, TYPE_DIR, TYPE_FILE};
use crate::journal::{self, JournalScan, JournalSuperblock};
use crate::stats::json_str;
use crate::util;

/// Compact description of one in-use inode.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InodeSummary {
    pub ino: u64,
    pub itype: u16,
    pub mode: u16,
    pub nlink: u32,
    pub size: u64,
    pub blocks: u64,
    pub generation: u64,
}

impl InodeSummary {
    pub fn type_name(&self) -> &'static str {
        match self.itype {
            TYPE_FILE => "file",
            TYPE_DIR => "dir",
            _ => "unknown",
        }
    }
}

/// Result of inspecting an image without mounting it.
#[derive(Clone, Debug)]
pub struct InspectReport {
    pub superblock: Superblock,
    pub layout: Layout,
    pub backup_valid: bool,
    pub backup_matches: bool,
    pub backup_error: Option<String>,
    /// Decoded journal superblock, or `None` if it failed validation.
    pub journal: Option<JournalSuperblock>,
    pub journal_error: Option<String>,
    /// Pending committed transactions visible in the log.
    pub journal_pending: Vec<u64>,
    pub journal_stop: Option<String>,
    pub journal_blocks_scanned: u64,
    /// Total blocks with their block-bitmap bit set (including metadata).
    pub allocated_blocks: u64,
    /// Free blocks in the allocatable data range.
    pub free_blocks: u64,
    /// Allocated blocks in the allocatable data range.
    pub used_data_blocks: u64,
    /// Free inodes (inode bitmap zero bits over `[0, inode_count)`).
    pub free_inodes: u64,
    /// In-use inodes (inode 1..inode_count).
    pub inodes: Vec<InodeSummary>,
    /// In-use inodes whose slot failed to decode.
    pub broken_inodes: Vec<u64>,
}

impl InspectReport {
    /// Human-readable report.
    pub fn to_text(&self) -> String {
        let sb = &self.superblock;
        let l = &self.layout;
        let mut out = String::new();
        out.push_str("STRATA filesystem inspection\n");
        out.push_str(&format!(
            "  superblock: version {} block_size {} total_blocks {}\n",
            sb.version, sb.block_size, sb.total_blocks
        ));
        out.push_str(&format!(
            "  uuid: {}\n  label: {:?}\n  created_secs: {}\n  next_generation: {}\n",
            util::format_uuid(&sb.uuid),
            sb.label,
            sb.created_secs,
            sb.next_generation
        ));
        out.push_str(&format!(
            "  backup superblock at block {}: {}\n",
            l.backup_sb,
            match (&self.backup_error, self.backup_valid, self.backup_matches) {
                (Some(e), _, _) => format!("INVALID ({e})"),
                (None, true, true) => "valid, matches primary".to_string(),
                (None, true, false) => "valid, DIFFERS from primary".to_string(),
                _ => "invalid".to_string(),
            }
        ));
        out.push_str("  layout:\n");
        out.push_str(&format!(
            "    reserved: block 1\n    block_bitmap: {}..+{}\n    inode_bitmap: {}..+{}\n    inode_table: {}..+{} ({} inodes)\n    journal: {}..+{}\n    data: {}..{}\n",
            l.block_bitmap_start,
            l.block_bitmap_blocks,
            l.inode_bitmap_start,
            l.inode_bitmap_blocks,
            l.inode_table_start,
            l.inode_table_blocks,
            l.inode_count,
            l.journal_start,
            l.journal_blocks,
            l.data_start,
            l.data_end
        ));
        out.push_str(&format!(
            "  space: {} allocated block(s); data range {} used, {} free\n",
            self.allocated_blocks, self.used_data_blocks, self.free_blocks
        ));
        out.push_str(&format!(
            "  inodes: {} in use, {} free ({} broken)\n",
            self.inodes.len(),
            self.free_inodes,
            self.broken_inodes.len()
        ));
        match &self.journal {
            None => out.push_str(&format!(
                "  journal: CORRUPT ({})\n",
                self.journal_error.as_deref().unwrap_or("unknown error")
            )),
            Some(jsb) => {
                out.push_str(&format!(
                    "  journal: journal_blocks {} log_start {} seq_start {} last_committed_seq {}\n",
                    jsb.journal_blocks, jsb.log_start, jsb.seq_start, jsb.last_committed_seq
                ));
                out.push_str(&format!(
                    "    pending transactions: {} (state: {}; {} log block(s) scanned)\n",
                    self.journal_pending.len(),
                    self.journal_stop.as_deref().unwrap_or("unknown"),
                    self.journal_blocks_scanned
                ));
                if !self.journal_pending.is_empty() {
                    let seqs: Vec<String> =
                        self.journal_pending.iter().map(|s| s.to_string()).collect();
                    out.push_str(&format!("    pending seq: {}\n", seqs.join(", ")));
                }
            }
        }
        if !self.inodes.is_empty() {
            out.push_str("  in-use inodes:\n");
            for i in &self.inodes {
                out.push_str(&format!(
                    "    ino {:>6} {:<5} mode {:04o} nlink {:>3} size {:>12} blocks {:>8} gen {}\n",
                    i.ino,
                    i.type_name(),
                    i.mode,
                    i.nlink,
                    i.size,
                    i.blocks,
                    i.generation
                ));
            }
        }
        for ino in &self.broken_inodes {
            out.push_str(&format!("    ino {ino:>6} BROKEN (slot does not decode)\n"));
        }
        out
    }

    /// Machine-readable JSON.
    pub fn to_json(&self) -> String {
        let sb = &self.superblock;
        let l = &self.layout;
        let mut s = String::new();
        s.push_str("{\n");
        s.push_str("  \"superblock\": {");
        s.push_str(&format!(
            "\"version\": {}, \"block_size\": {}, \"total_blocks\": {}, \"uuid\": {}, \"label\": {}, \"created_secs\": {}, \"next_generation\": {}, \"journal_start\": {}, \"journal_blocks\": {}, \"inode_count\": {}, \"data_start\": {}",
            sb.version,
            sb.block_size,
            sb.total_blocks,
            json_str(&util::format_uuid(&sb.uuid)),
            json_str(&sb.label),
            sb.created_secs,
            sb.next_generation,
            l.journal_start,
            l.journal_blocks,
            l.inode_count,
            l.data_start
        ));
        s.push_str("},\n");
        s.push_str(&format!(
            "  \"backup\": {{\"block\": {}, \"valid\": {}, \"matches_primary\": {}, \"error\": {}}},\n",
            l.backup_sb,
            self.backup_valid,
            self.backup_matches,
            match &self.backup_error {
                Some(e) => json_str(e),
                None => "null".into(),
            }
        ));
        s.push_str(&format!(
            "  \"space\": {{\"allocated_blocks\": {}, \"used_data_blocks\": {}, \"free_blocks\": {}, \"inode_count\": {}, \"free_inodes\": {}, \"inodes_used\": {}}},\n",
            self.allocated_blocks,
            self.used_data_blocks,
            self.free_blocks,
            l.inode_count,
            self.free_inodes,
            self.inodes.len()
        ));
        match &self.journal {
            Some(jsb) => {
                s.push_str(&format!(
                    "  \"journal\": {{\"valid\": true, \"journal_blocks\": {}, \"log_start\": {}, \"seq_start\": {}, \"last_committed_seq\": {}, \"pending\": [{}], \"stop\": {}, \"blocks_scanned\": {}}},\n",
                    jsb.journal_blocks,
                    jsb.log_start,
                    jsb.seq_start,
                    jsb.last_committed_seq,
                    self.journal_pending
                        .iter()
                        .map(|q| q.to_string())
                        .collect::<Vec<_>>()
                        .join(", "),
                    match &self.journal_stop {
                        Some(st) => json_str(st),
                        None => "null".into(),
                    },
                    self.journal_blocks_scanned
                ));
            }
            None => {
                s.push_str(&format!(
                    "  \"journal\": {{\"valid\": false, \"error\": {}}},\n",
                    match &self.journal_error {
                        Some(e) => json_str(e),
                        None => "null".into(),
                    }
                ));
            }
        }
        let mut items: Vec<String> = Vec::new();
        for i in &self.inodes {
            items.push(format!(
                "{{\"ino\": {}, \"type\": {}, \"mode\": {}, \"nlink\": {}, \"size\": {}, \"blocks\": {}, \"generation\": {}}}",
                i.ino,
                json_str(i.type_name()),
                i.mode,
                i.nlink,
                i.size,
                i.blocks,
                i.generation
            ));
        }
        s.push_str(&format!("  \"inodes\": [{}]\n", items.join(", ")));
        s.push_str("}\n");
        s
    }
}

fn read_blk<D: BlockDevice>(dev: &mut D, lba: u64) -> Result<Block> {
    let mut buf = [0u8; BLOCK_SIZE];
    dev.read_block(lba, &mut buf)?;
    Ok(buf)
}

fn bitmap_bits(bytes: &[u8], lo: u64, hi: u64) -> u64 {
    let mut n = 0u64;
    let hi = hi.min((bytes.len() as u64) * 8);
    let mut bit = lo;
    while bit < hi && bit % 8 != 0 {
        if (bytes[(bit / 8) as usize] >> (bit % 8)) & 1 != 0 {
            n += 1;
        }
        bit += 1;
    }
    while bit + 8 <= hi {
        n += bytes[(bit / 8) as usize].count_ones() as u64;
        bit += 8;
    }
    while bit < hi {
        if (bytes[(bit / 8) as usize] >> (bit % 8)) & 1 != 0 {
            n += 1;
        }
        bit += 1;
    }
    n
}

fn load_bitmap<D: BlockDevice>(dev: &mut D, start: u64, n: u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::with_capacity((n as usize).saturating_mul(BLOCK_SIZE));
    for i in 0..n {
        let blk = read_blk(dev, start + i)?;
        bytes.extend_from_slice(&blk);
    }
    Ok(bytes)
}

/// Inspect `dev` without mounting or modifying it.
///
/// Returns `Err` only for device I/O errors or an invalid primary superblock
/// (without a valid superblock the layout is unknown). Backup and journal
/// problems are recorded in the report instead.
pub fn inspect<D: BlockDevice>(dev: &mut D) -> Result<InspectReport> {
    let total = dev.block_count();
    let sb_buf = read_blk(dev, 0)?;
    let superblock = Superblock::decode(&sb_buf)?;
    let layout = superblock.validate(total)?;

    // Backup superblock.
    let (backup_valid, backup_matches, backup_error) = match read_blk(dev, layout.backup_sb) {
        Err(e) => (false, false, Some(e.to_string())),
        Ok(buf) => match Superblock::decode(&buf) {
            Err(e) => (false, false, Some(e.to_string())),
            Ok(b) => match b.validate(total) {
                Err(e) => (false, false, Some(e.to_string())),
                Ok(_) => (true, b == superblock, None),
            },
        },
    };

    // Journal.
    let mut journal = None;
    let mut journal_error = None;
    let mut journal_pending = Vec::new();
    let mut journal_stop = None;
    let mut journal_blocks_scanned = 0;
    match journal::read_journal_superblock(dev, &layout) {
        Err(e) => journal_error = Some(e.to_string()),
        Ok(jsb) => {
            journal_stop = Some("scan failed".into());
            match journal::scan_log(dev, &layout, &jsb) {
                Err(e) => journal_error = Some(e.to_string()),
                Ok(scan) => {
                    let scan: JournalScan = scan;
                    journal_pending = scan.txns.iter().map(|t| t.seq).collect();
                    journal_stop = Some(scan.stop.describe());
                    journal_blocks_scanned = scan.blocks_scanned;
                    journal = Some(jsb);
                }
            }
            if journal.is_none() && journal_error.is_none() {
                journal_error = Some("journal scan failed".into());
            }
        }
    }

    // Bitmaps.
    let bbm = load_bitmap(dev, layout.block_bitmap_start, layout.block_bitmap_blocks)?;
    let ibm = load_bitmap(dev, layout.inode_bitmap_start, layout.inode_bitmap_blocks)?;
    let allocated_blocks = bitmap_bits(&bbm, 0, layout.total_blocks);
    let allocated_data = bitmap_bits(&bbm, layout.data_start, layout.backup_sb);
    let data_capacity = layout.backup_sb.saturating_sub(layout.data_start);
    let used_data_blocks = allocated_data;
    let free_blocks = data_capacity.saturating_sub(allocated_data);
    let inode_ones = bitmap_bits(&ibm, 0, layout.inode_count);
    let free_inodes = layout.inode_count.saturating_sub(inode_ones);

    // In-use inode summaries.
    let mut inodes = Vec::new();
    let mut broken_inodes = Vec::new();
    let mut cached_idx: Option<u64> = None;
    let mut cached = [0u8; BLOCK_SIZE];
    for ino in 1..layout.inode_count {
        let idx = (ino - 1) / INODES_PER_BLOCK as u64;
        if cached_idx != Some(idx) {
            cached = read_blk(dev, layout.inode_table_start + idx)?;
            cached_idx = Some(idx);
        }
        let slot = ((ino - 1) as usize) % INODES_PER_BLOCK;
        let raw = &cached[slot * INODE_SIZE..(slot + 1) * INODE_SIZE];
        let used = {
            let byte = (ino / 8) as usize;
            let b = ino % 8;
            byte < ibm.len() && (ibm[byte] >> b) & 1 != 0
        };
        if !used {
            continue;
        }
        match Inode::decode(raw) {
            Ok(Some(i)) => inodes.push(InodeSummary {
                ino,
                itype: i.itype,
                mode: i.mode,
                nlink: i.nlink,
                size: i.size,
                blocks: i.blocks,
                generation: i.generation,
            }),
            _ => broken_inodes.push(ino),
        }
    }

    Ok(InspectReport {
        superblock,
        layout,
        backup_valid,
        backup_matches,
        backup_error,
        journal,
        journal_error,
        journal_pending,
        journal_stop,
        journal_blocks_scanned,
        allocated_blocks,
        free_blocks,
        used_data_blocks,
        free_inodes,
        inodes,
        broken_inodes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::CachePolicy;
    use crate::device::{FlushTag, MemDevice};
    use crate::format::FormatOptions;
    use crate::fs::{mkfs, Fs, MountOptions};

    const TOTAL: u64 = 1024;

    fn opts() -> FormatOptions {
        FormatOptions {
            total_blocks: TOTAL,
            journal_blocks: Some(64),
            inode_count: Some(128),
            label: "inspect-test".into(),
            uuid: [0x11; 16],
            created_secs: 1234,
        }
    }

    fn formatted() -> MemDevice {
        let mut dev = MemDevice::new(TOTAL).unwrap();
        mkfs(&mut dev, &opts()).unwrap();
        dev
    }

    #[test]
    fn fresh_image_inspection_text_and_json() {
        let mut dev = formatted();
        let rep = inspect(&mut dev).unwrap();
        assert_eq!(rep.superblock.label, "inspect-test");
        assert!(rep.backup_valid);
        assert!(rep.backup_matches);
        assert!(rep.backup_error.is_none());
        assert!(rep.journal.is_some());
        assert!(rep.journal_pending.is_empty());
        assert_eq!(rep.inodes.len(), 1);
        assert_eq!(rep.inodes[0].ino, 1);
        assert_eq!(rep.inodes[0].type_name(), "dir");
        assert_eq!(rep.inodes[0].nlink, 2);
        assert_eq!(rep.free_inodes, 126);
        assert_eq!(rep.used_data_blocks, 1);
        assert_eq!(rep.allocated_blocks, rep.layout.data_start + 1 + 1);
        assert_eq!(
            rep.free_blocks + rep.used_data_blocks,
            rep.layout.data_blocks()
        );
        let text = rep.to_text();
        assert!(text.contains("STRATA filesystem inspection"));
        assert!(text.contains("inspect-test"));
        assert!(text.contains("matches primary"));
        assert!(text.contains("ino      1"));
        let json = rep.to_json();
        assert!(json.starts_with('{') && json.trim_end().ends_with('}'));
        assert!(json.contains("\"label\": \"inspect-test\""));
        assert!(json.contains("\"valid\": true"));
        assert!(json.contains("\"ino\": 1"));
        // Inspection must never write.
        let before = dev.counters();
        let _ = inspect(&mut dev).unwrap();
        assert_eq!(dev.counters().writes, before.writes);
    }

    #[test]
    fn inspection_reports_populated_state_and_journal_pending() {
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
        fs.mkdir("/d").unwrap();
        fs.create("/d/f").unwrap();
        fs.write("/d/f", 0, b"abc").unwrap();
        let mut dev = fs.unmount().unwrap();
        let rep = inspect(&mut dev).unwrap();
        assert_eq!(rep.inodes.len(), 3);
        let names: Vec<u64> = rep.inodes.iter().map(|i| i.ino).collect();
        assert!(names.contains(&3));
        assert_eq!(rep.free_inodes, 124); // inode 0 + root + 2 created
        assert!(rep.journal.as_ref().unwrap().seq_start >= 4);
        assert_eq!(rep.journal.as_ref().unwrap().log_start, 2);

        // Append a valid committed transaction without checkpointing it.
        let layout = rep.layout;
        let jsb = rep.journal.clone().unwrap();
        let data = [0x5Au8; BLOCK_SIZE];
        let home = layout.data_start as u32; // root directory block (allocated)
        journal::write_transaction(&mut dev, &layout, &jsb, jsb.seq_start, &[(home, &data)])
            .unwrap();
        dev.flush(FlushTag::Commit).unwrap();
        let rep2 = inspect(&mut dev).unwrap();
        assert_eq!(rep2.journal_pending, vec![jsb.seq_start]);
        assert!(rep2.to_text().contains("pending seq"));
        assert!(rep2.to_json().contains("\"pending\": ["));
    }

    #[test]
    fn inspection_reports_corrupt_backup_and_journal_without_failing() {
        let mut dev = formatted();
        let layout = {
            let rep = inspect(&mut dev).unwrap();
            rep.layout
        };
        // Corrupt the backup superblock.
        let mut blk = [0u8; BLOCK_SIZE];
        dev.read_block(layout.backup_sb, &mut blk).unwrap();
        blk[20] ^= 0xFF;
        dev.write_block(layout.backup_sb, &blk).unwrap();
        // Corrupt both journal-superblock slots.
        dev.read_block(layout.journal_start, &mut blk).unwrap();
        blk[0] ^= 0xFF;
        dev.write_block(layout.journal_start, &blk).unwrap();
        dev.write_block(layout.journal_start + 1, &blk).unwrap();
        let rep = inspect(&mut dev).unwrap();
        assert!(!rep.backup_valid);
        assert!(rep.backup_error.is_some());
        assert!(rep.journal.is_none());
        assert!(rep.journal_error.is_some());
        assert!(rep.to_text().contains("INVALID"));
        assert!(rep.to_text().contains("journal: CORRUPT"));
        assert!(rep.to_json().contains("\"valid\": false"));
    }

    #[test]
    fn inspection_requires_a_valid_primary_superblock() {
        let mut dev = MemDevice::new(TOTAL).unwrap();
        assert!(inspect(&mut dev).is_err());
        let mut dev = formatted();
        let mut blk = [0u8; BLOCK_SIZE];
        dev.read_block(0, &mut blk).unwrap();
        blk[0] ^= 1;
        dev.write_block(0, &blk).unwrap();
        assert!(inspect(&mut dev).is_err());
    }

    #[test]
    fn backup_mismatch_is_reported_but_valid_backup_is_shown() {
        let mut dev = formatted();
        let layout = inspect(&mut dev).unwrap().layout;
        // Rewrite the backup with a valid superblock carrying another label.
        let mut base = [0u8; BLOCK_SIZE];
        dev.read_block(0, &mut base).unwrap();
        let mut sb = Superblock::decode(&base).unwrap();
        sb.label = "different".into();
        let enc = sb.encode();
        dev.write_block(layout.backup_sb, &enc).unwrap();
        let rep = inspect(&mut dev).unwrap();
        assert!(rep.backup_valid);
        assert!(!rep.backup_matches);
        assert!(rep.to_text().contains("DIFFERS"));
    }
}
