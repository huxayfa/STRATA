//! Integration tests against STRATA's public library API.
//!
//! Covers full vertical filesystem flows, malformed-image handling, cache
//! policy equivalence, deterministic crash injection and repeated crashes.
//! All images are in-memory `MemDevice` instances.

use strata::cache::{CachePolicy, CacheStats};
use strata::codec::{get_u32, put_u32};
use strata::crash::{self, CrashModel};
use strata::device::{BlockDevice, FlushTag, MemDevice, BLOCK_SIZE};
use strata::error::Error;
use strata::format::{FormatOptions, KNOWN_FEATURES};
use strata::fs::{mkfs, Fs, MountOptions};
use strata::fsck::{self, Severity};
use strata::inspect;
use strata::workload::{self, Workload};

const TOTAL: u64 = 1024;

fn opts() -> FormatOptions {
    FormatOptions {
        total_blocks: TOTAL,
        journal_blocks: Some(64),
        inode_count: Some(128),
        label: "integration".into(),
        uuid: [0x42; 16],
        created_secs: 123,
    }
}

fn fresh() -> MemDevice {
    let mut dev = MemDevice::new(TOTAL).unwrap();
    mkfs(&mut dev, &opts()).unwrap();
    dev
}

fn mount(dev: MemDevice, cache_blocks: usize, policy: CachePolicy) -> Fs<MemDevice> {
    Fs::open(
        dev,
        MountOptions {
            cache_blocks,
            cache_policy: policy,
            replay: true,
            clock: strata::fs::Clock::Fixed(1000),
        },
    )
    .unwrap()
}

fn codes(rep: &fsck::FsckReport) -> Vec<&'static str> {
    rep.findings
        .iter()
        .filter(|f| f.severity == Severity::Error)
        .map(|f| f.code)
        .collect()
}

#[test]
fn end_to_end_namespace_and_data_flow() {
    let mut fs = mount(fresh(), 16, CachePolicy::Lru);
    fs.mkdir("/docs").unwrap();
    let f = fs.create("/docs/note").unwrap();
    let body = workload::pattern(0x99, 12 * BLOCK_SIZE + 333);
    fs.write_ino(f, 0, &body).unwrap();
    workload::verify(&mut fs, f, 0, &body).unwrap();

    // Sparse hole after EOF; gap must read as zeros.
    let hole_at = 20 * BLOCK_SIZE;
    let tail = workload::pattern(0x9A, 5000);
    fs.write_ino(f, hole_at as u64, &tail).unwrap();
    let mut expected = vec![0u8; hole_at + tail.len()];
    expected[..body.len()].copy_from_slice(&body);
    expected[hole_at..].copy_from_slice(&tail);
    workload::verify(&mut fs, f, 0, &expected).unwrap();

    // Hard link preserves data after unlinking the original name.
    fs.link("/docs/note", "/docs/alias").unwrap();
    fs.unlink("/docs/note").unwrap();
    workload::verify(&mut fs, f, 0, &expected).unwrap();
    let st = fs.stat("/docs/alias").unwrap();
    assert_eq!(st.nlink, 1);
    assert_eq!(st.size, expected.len() as u64);

    // Shrink and grow via truncate.
    fs.truncate("/docs/alias", (8 * BLOCK_SIZE) as u64).unwrap();
    workload::verify(&mut fs, f, 0, &expected[..8 * BLOCK_SIZE]).unwrap();
    fs.truncate("/docs/alias", (9 * BLOCK_SIZE + 7) as u64)
        .unwrap();
    let mut grown = expected[..8 * BLOCK_SIZE].to_vec();
    grown.resize(9 * BLOCK_SIZE + 7, 0);
    workload::verify(&mut fs, f, 0, &grown).unwrap();

    let space = fs.statfs().unwrap();
    assert!(space.free_inodes > 0 && space.used_data_blocks > 0);
    assert!(space.allocated_blocks < space.total_blocks);
    let mut dev = fs.unmount().unwrap();
    let rep = fsck::fsck(&mut dev).unwrap();
    assert!(rep.ok(), "{}", rep.summary());
    assert!(rep.is_pristine(), "{}", rep.summary());
    let info = inspect::inspect(&mut dev).unwrap();
    assert!(info.backup_matches);
    assert!(info.journal_pending.is_empty());
    assert_eq!(
        info.free_blocks + info.used_data_blocks,
        info.layout.data_blocks()
    );
}

#[test]
fn malformed_superblocks_are_rejected_safely() {
    // Unknown version.
    let mut dev = fresh();
    let mut blk = [0u8; BLOCK_SIZE];
    dev.read_block(0, &mut blk).unwrap();
    put_u32(&mut blk, 8, 99);
    dev.write_block(0, &blk).unwrap();
    dev.flush(FlushTag::Manual).unwrap();
    assert!(matches!(
        Fs::open(dev, MountOptions::default()),
        Err(Error::UnsupportedVersion(99))
    ));

    // Unknown feature flags.
    let mut dev = fresh();
    let mut blk = [0u8; BLOCK_SIZE];
    dev.read_block(0, &mut blk).unwrap();
    let mut sb = strata::format::Superblock::decode(&blk).unwrap();
    sb.feature_flags = 1u64 << KNOWN_FEATURES;
    dev.write_block(0, &sb.encode()).unwrap();
    assert!(Fs::open(dev.clone(), MountOptions::default()).is_err());
    let rep = fsck::fsck(&mut dev).unwrap();
    assert!(!rep.ok());
    assert!(codes(&rep).iter().any(|c| c.starts_with("SB_")));

    // Bad CRC on primary and backup; no pending journal can restore it.
    let mut dev = fresh();
    let mut blk = [0u8; BLOCK_SIZE];
    dev.read_block(0, &mut blk).unwrap();
    blk[100] ^= 1;
    dev.write_block(0, &blk).unwrap();
    assert!(matches!(
        Fs::open(dev.clone(), MountOptions::default()),
        Err(Error::InvalidSuperblock(_))
    ));
    let rep = fsck::fsck(&mut dev).unwrap();
    assert!(!rep.ok());
    assert!(codes(&rep).contains(&"SB_INVALID"));

    // Corrupt backup only: mount still works, fsck and inspect report it.
    let mut dev = fresh();
    let layout = inspect::inspect(&mut dev).unwrap().layout;
    dev.read_block(layout.backup_sb, &mut blk).unwrap();
    blk[200] ^= 0x80;
    dev.write_block(layout.backup_sb, &blk).unwrap();
    let mut fs = mount(dev.clone(), 8, CachePolicy::Lru);
    assert_eq!(fs.readdir_path("/").unwrap().len(), 2);
    let mut dev = fs.unmount().unwrap();
    let rep = fsck::fsck(&mut dev).unwrap();
    assert!(!rep.ok());
    assert!(codes(&rep).contains(&"SB_BACKUP_INVALID"));
    let info = inspect::inspect(&mut dev).unwrap();
    assert!(!info.backup_valid);
    assert!(info.to_text().contains("INVALID"));
}

#[test]
fn malformed_inode_and_directory_images_are_detected() {
    // Corrupt an in-use inode's CRC.
    let mut dev = fresh();
    let layout = inspect::inspect(&mut dev).unwrap().layout;
    let mut blk = [0u8; BLOCK_SIZE];
    dev.read_block(layout.inode_table_start, &mut blk).unwrap();
    blk[10] ^= 0x10; // root inode slot, not the CRC field
    dev.write_block(layout.inode_table_start, &blk).unwrap();
    let rep = fsck::fsck(&mut dev).unwrap();
    assert!(!rep.ok());
    assert!(codes(&rep).contains(&"I3_INODE_CORRUPT"));
    assert!(inspect::inspect(&mut dev)
        .unwrap()
        .broken_inodes
        .contains(&1));

    // Invalid directory record length in the root directory block.
    let mut dev = fresh();
    let layout = inspect::inspect(&mut dev).unwrap().layout;
    let mut blk = [0u8; BLOCK_SIZE];
    dev.read_block(layout.data_start, &mut blk).unwrap();
    assert_eq!(get_u32(&blk, 0), Some(1));
    blk[4] = 3; // rec_len not a multiple of 4 and < 8
    dev.write_block(layout.data_start, &blk).unwrap();
    let rep = fsck::fsck(&mut dev).unwrap();
    assert!(!rep.ok());
    assert!(codes(&rep).contains(&"I6_DIR_FORMAT"));
}

#[test]
fn all_cache_policies_and_capacities_preserve_correctness() {
    for policy in [CachePolicy::Lru, CachePolicy::Fifo, CachePolicy::Clock] {
        for cap in [1usize, 4, 64] {
            let mut fs = mount(fresh(), cap, policy);
            let mut rng = strata::util::SplitMix64::new(0xCACE);
            let mut image = vec![0u8; 20 * BLOCK_SIZE];
            fs.create("/data").unwrap();
            for _ in 0..24 {
                let blk = rng.below(20) as usize;
                let part = workload::pattern(rng.next_u64(), BLOCK_SIZE);
                assert_eq!(
                    fs.write("/data", (blk * BLOCK_SIZE) as u64, &part).unwrap(),
                    part.len()
                );
                image[blk * BLOCK_SIZE..(blk + 1) * BLOCK_SIZE].copy_from_slice(&part);
            }
            let mut dev = fs.unmount().unwrap();
            let rep = fsck::fsck(&mut dev).unwrap();
            assert!(rep.ok(), "{policy:?} cap={cap}: {}", rep.summary());
        }
    }
    // With a tiny cache, dirty data writebacks happen during eviction.
    let mut fs = mount(fresh(), 2, CachePolicy::Lru);
    let big = workload::pattern(0xEE, 40 * BLOCK_SIZE);
    fs.create("/big").unwrap();
    fs.write("/big", 0, &big).unwrap();
    let stats: CacheStats = *fs.cache_stats();
    assert!(stats.dirty_evictions > 0, "{}", stats.summary());
    let mut dev = fs.unmount().unwrap();
    assert!(fsck::fsck(&mut dev).unwrap().ok());
}

#[test]
fn crash_oracle_rejects_fabricated_commit_record() {
    let run = crash::run_workload(fresh(), Workload::Smoke).unwrap();
    // Complete prefix matrix passes.
    for cut in 0..=run.ops.len() {
        let out = crash::verify_crash(&run, &CrashModel::Prefix { cut });
        assert!(out.passed, "cut={cut}: {:?}", out.failure);
    }
    // A crash right after a data barrier (before any journal write of that
    // transaction) may leave garbage at the head of the log. Recovery must
    // discard the invalid tail and keep all earlier committed transactions.
    let cut = run
        .ops
        .iter()
        .position(|op| matches!(op.kind, crash::OpKind::Flush(FlushTag::Data)))
        .map(|i| i + 1)
        .expect("a data barrier");
    let mut img = crash::simulate_crash(&run.base, &run.ops, &CrashModel::Prefix { cut }).unwrap();
    let layout = inspect::inspect(&mut img).unwrap().layout;
    let mut garbage = [0xAAu8; BLOCK_SIZE];
    put_u32(&mut garbage, 4092, 0xDEAD_BEEF);
    img.write_block(layout.journal_start + 2, &garbage).unwrap();
    let mut fs = Fs::open(img, MountOptions::default()).unwrap();
    fs.sync().unwrap();
    let mut img = fs.unmount().unwrap();
    let rep = fsck::fsck(&mut img).unwrap();
    assert!(rep.ok(), "{}", rep.summary());
}

#[test]
fn repeated_crash_continuation_preserves_journal_sequence() {
    let out = crash::run_double_crash(fresh(), Workload::Mixed, 40, 12).unwrap();
    assert!(out.ok(), "{:?}", out.second.failure);
    assert!(out.first_recovered);
    assert_eq!(out.second.fsck_errors, 0);
}
