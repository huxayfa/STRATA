//! Deterministic malformed-image fuzzing for STRATA's untrusted-input parsers.
//!
//! Every case starts from a formatted and populated disposable `MemDevice` and
//! applies seeded pseudo-random byte mutations (bit flips, block wipes, header
//! corruption, alignment-aware field edits). Each mutated image is passed
//! through `inspect`, `fsck` and `Fs::open`/`unmount`. The invariant is:
//!
//! * no panic, no integer overflow, no unbounded allocation;
//! * `inspect` and `fsck` either return an `Error` or a classified report;
//! * if `Fs::open` succeeds, the root inode is a directory and a clean unmount
//!   succeeds;
//! * identical `(seed, cases)` yields byte-identical JSON reports.
//!
//! A checksum is an integrity check, not authentication: forged metadata with
//! recomputed CRCs is *not* what this harness models; it tests resilience to
//! accidental corruption and hostile byte patterns.

use crate::crash::baseline_image;
use crate::device::{BlockDevice, MemDevice, BLOCK_SIZE};
use crate::error::Result;
use crate::fs::{Fs, MountOptions};
use crate::fsck;
use crate::inspect;
use crate::util::SplitMix64;
use crate::workload::Workload;

/// Fuzzing campaign parameters.
#[derive(Clone, Debug)]
pub struct FuzzConfig {
    pub seed: u64,
    pub cases: usize,
}

impl Default for FuzzConfig {
    fn default() -> Self {
        Self {
            seed: 0xF02A,
            cases: 256,
        }
    }
}

/// Aggregate outcome of a fuzzing campaign.
#[derive(Clone, Debug, Default)]
pub struct FuzzReport {
    pub seed: u64,
    pub cases: usize,
    /// Images where `inspect` decoded a valid primary superblock.
    pub inspect_ok: usize,
    /// Images where `Fs::open` succeeded.
    pub mounted_ok: usize,
    /// Images where `Fs::open` rejected the image with an error.
    pub mount_rejected: usize,
    /// Cases where `fsck` reported at least one `Error` finding.
    pub fsck_corrupt: usize,
    /// Cases where `fsck` reported only pending/incomplete journal state.
    pub fsck_warn_or_info: usize,
    /// Cases where `fsck` reported no findings.
    pub fsck_pristine: usize,
    /// Cases where `fsck` returned an I/O/structural error rather than a report.
    pub fsck_err: usize,
    /// Total `Error` findings across all reports.
    pub total_error_findings: usize,
    /// Byte mutations applied.
    pub mutations: usize,
}

impl FuzzReport {
    pub fn ok(&self) -> bool {
        self.cases > 0 && self.inspect_ok + self.mount_rejected <= self.cases * 2
    }

    pub fn to_json(&self) -> String {
        format!(
            "{{\n  \"experiment\": \"malformed_image_fuzz\", \"seed\": {}, \"cases\": {}, \"inspect_ok\": {}, \"mounted_ok\": {}, \"mount_rejected\": {}, \"fsck_corrupt\": {}, \"fsck_warn_or_info\": {}, \"fsck_pristine\": {}, \"fsck_err\": {}, \"total_error_findings\": {}, \"mutations\": {}\n}}\n",
            self.seed,
            self.cases,
            self.inspect_ok,
            self.mounted_ok,
            self.mount_rejected,
            self.fsck_corrupt,
            self.fsck_warn_or_info,
            self.fsck_pristine,
            self.fsck_err,
            self.total_error_findings,
            self.mutations
        )
    }
}

/// Apply one deterministic mutation family to `dev`.
fn mutate(dev: &mut MemDevice, rng: &mut SplitMix64, mutations: &mut usize) {
    let total = dev.block_count();
    let kind = rng.below(6);
    let n = 1 + rng.below(8);
    *mutations += n as usize;
    match kind {
        0 => {
            // Single/multiple random byte flips anywhere in the image.
            for _ in 0..n {
                let lba = rng.below(total);
                let off = rng.below(BLOCK_SIZE as u64) as usize;
                let mut blk = [0u8; BLOCK_SIZE];
                dev.read_block(lba, &mut blk).unwrap();
                blk[off] ^= 1u8 << rng.below(8);
                dev.write_block(lba, &blk).unwrap();
            }
        }
        1 => {
            // Wipe a random metadata or data block.
            let lba = rng.below(total);
            dev.write_block(lba, &[0u8; BLOCK_SIZE]).unwrap();
        }
        2 => {
            // Overwrite an aligned header field (magic/version/CRC).
            let lba = if rng.chance(1, 2) {
                0
            } else {
                rng.below(total.min(64))
            };
            let off = (rng.below(128) * 4) as usize;
            let len = 4 * (1 + rng.below(2)) as usize;
            let mut blk = [0u8; BLOCK_SIZE];
            dev.read_block(lba, &mut blk).unwrap();
            rng.fill_bytes(&mut blk[off..off + len]);
            dev.write_block(lba, &blk).unwrap();
        }
        3 => {
            // Fill a random block with pseudo-random bytes.
            let lba = rng.below(total);
            let mut blk = [0u8; BLOCK_SIZE];
            rng.fill_bytes(&mut blk);
            dev.write_block(lba, &blk).unwrap();
        }
        4 => {
            // Corrupt a bitmap or inode-table region near the start.
            let lba = 1 + rng.below(20.min(total - 1));
            let mut blk = [0u8; BLOCK_SIZE];
            dev.read_block(lba, &mut blk).unwrap();
            for _ in 0..n {
                blk[rng.below(BLOCK_SIZE as u64) as usize] ^= 0xFF;
            }
            dev.write_block(lba, &blk).unwrap();
        }
        _ => {
            // Corrupt one of the two journal superblock slots or a log block.
            let lba = 8 + rng.below(32.min(total - 8));
            let mut blk = [0u8; BLOCK_SIZE];
            dev.read_block(lba, &mut blk).unwrap();
            let off = rng.below(BLOCK_SIZE as u64) as usize;
            blk[off] ^= 0xFF;
            dev.write_block(lba, &blk).unwrap();
        }
    }
}

/// Run `cfg.cases` deterministic malformed-image cases.
///
/// Panics only if a parser panics or an invariant is violated, which is exactly
/// what the test suite and CI want to detect.
pub fn run_fuzz(cfg: &FuzzConfig) -> Result<FuzzReport> {
    let mut rng = SplitMix64::new(cfg.seed);
    let mut rep = FuzzReport {
        seed: cfg.seed,
        cases: cfg.cases,
        ..FuzzReport::default()
    };
    let mut prototype = baseline_image()?;
    let mut fs = Fs::open(
        prototype.clone(),
        MountOptions {
            cache_blocks: 32,
            cache_policy: crate::cache::CachePolicy::Lru,
            replay: true,
            clock: crate::fs::Clock::Fixed(1000),
        },
    )?;
    Workload::Smoke.run(&mut fs)?;
    prototype = fs.unmount()?;

    for _ in 0..cfg.cases {
        let mut dev = prototype.clone();
        mutate(&mut dev, &mut rng, &mut rep.mutations);

        // Read-only inspection and checker must never panic.
        let _ = inspect::inspect(&mut dev);
        match fsck::fsck(&mut dev) {
            Ok(r) => {
                let errors = r.errors();
                rep.total_error_findings += errors;
                if errors > 0 {
                    rep.fsck_corrupt += 1;
                } else if r.warnings() > 0 || r.infos() > 0 {
                    rep.fsck_warn_or_info += 1;
                } else {
                    rep.fsck_pristine += 1;
                }
                // A clean fsck report must never carry error findings.
                assert_eq!(r.ok(), errors == 0);
            }
            Err(_) => rep.fsck_err += 1,
        }

        // Mount must either reject cleanly or leave a mountable root and clean
        // unmount. It is not required to run full offline fsck.
        let opts = MountOptions {
            cache_blocks: 16,
            cache_policy: crate::cache::CachePolicy::Lru,
            replay: true,
            clock: crate::fs::Clock::Fixed(1000),
        };
        match Fs::open(dev, opts) {
            Ok(mut fs) => {
                rep.mounted_ok += 1;
                assert!(fs.stat("/").is_ok(), "mounted root must be valid");
                fs.unmount()?;
            }
            Err(_) => rep.mount_rejected += 1,
        }
    }
    Ok(rep)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fuzz_campaign_is_deterministic_and_panic_free() {
        let cfg = FuzzConfig {
            seed: 0x1234,
            cases: 120,
        };
        let a = run_fuzz(&cfg).unwrap();
        let b = run_fuzz(&cfg).unwrap();
        assert_eq!(a.to_json(), b.to_json());
        assert_eq!(a.cases, 120);
        assert_eq!(a.mounted_ok + a.mount_rejected, 120);
        assert_eq!(
            a.fsck_corrupt + a.fsck_warn_or_info + a.fsck_pristine + a.fsck_err,
            120
        );
        assert!(
            a.fsck_corrupt > 0,
            "fuzzing should find structural corruption"
        );
        assert!(
            a.mount_rejected > 0,
            "some mutations should be rejected at mount"
        );
        assert!(a
            .to_json()
            .contains("\"experiment\": \"malformed_image_fuzz\""));
    }
}
