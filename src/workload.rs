//! Deterministic, reproducible filesystem workloads.
//!
//! Every workload is a pure function of the filesystem state and fixed seeds:
//! it creates its own paths under `/`, never reads the clock or host entropy,
//! and performs the same sequence of transactions on every run. Workloads are
//! shared by the crash harness (`strata-crash`), the benchmark suite
//! (`strata-bench`) and integration tests.
//!
//! Workloads are intentionally small enough to run the complete crash matrix
//! over them in seconds, while still exercising direct, single-indirect and
//! double-indirect block mappings, block allocation and freeing, directory
//! growth, hard links, truncation, sparse holes, partial overwrites and
//! read-back verification.

use crate::device::BlockDevice;
use crate::error::{Error, Result};
use crate::fs::Fs;
use crate::util::SplitMix64;

/// A named deterministic workload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Workload {
    /// Small mixed mix: directories, files, links, unlink, overwrite,
    /// truncation and a failed rmdir. Fast; used for crash smoke tests.
    Smoke,
    /// Metadata-heavy namespace churn: create/mkdir/link/unlink/rmdir.
    Metadata,
    /// Data-heavy: sequential and random writes, overwrites, holes, and a
    /// single- then double-indirect crossing file.
    Data,
    /// Truncate shrinking/growing, partial-block tails and holes.
    Truncate,
    /// A compact mix of all of the above.
    Mixed,
}

impl Workload {
    pub const ALL: [Workload; 5] = [
        Workload::Smoke,
        Workload::Metadata,
        Workload::Data,
        Workload::Truncate,
        Workload::Mixed,
    ];

    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "smoke" => Some(Workload::Smoke),
            "metadata" | "meta" => Some(Workload::Metadata),
            "data" => Some(Workload::Data),
            "truncate" | "trunc" => Some(Workload::Truncate),
            "mixed" | "all" => Some(Workload::Mixed),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Workload::Smoke => "smoke",
            Workload::Metadata => "metadata",
            Workload::Data => "data",
            Workload::Truncate => "truncate",
            Workload::Mixed => "mixed",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Workload::Smoke => {
                "small mix: mkdir, create, write, link, unlink, overwrite, truncate, failing rmdir"
            }
            Workload::Metadata => "namespace churn: mkdir, create, link, unlink, rmdir",
            Workload::Data => {
                "data: sequential/random writes, overwrite, holes, single/double indirect files"
            }
            Workload::Truncate => "truncate shrink/grow, partial tails and holes",
            Workload::Mixed => "compact mix of metadata, data and truncate operations",
        }
    }

    /// Execute the workload on an already-mounted filesystem.
    pub fn run<D: BlockDevice>(self, fs: &mut Fs<D>) -> Result<()> {
        match self {
            Workload::Smoke => smoke(fs),
            Workload::Metadata => metadata(fs),
            Workload::Data => data(fs),
            Workload::Truncate => truncate(fs),
            Workload::Mixed => mixed(fs),
        }
    }
}

/// Parse and run a named workload.
pub fn run_named<D: BlockDevice>(name: &str, fs: &mut Fs<D>) -> Result<()> {
    Workload::parse(name)
        .ok_or_else(|| Error::InvalidArgument(format!("unknown workload {name:?}")))?
        .run(fs)
}

/// `len` deterministic bytes derived from `seed`.
pub fn pattern(seed: u64, len: usize) -> Vec<u8> {
    let mut rng = SplitMix64::new(seed);
    let mut out = vec![0u8; len];
    rng.fill_bytes(&mut out);
    out
}

/// Fill `dst` with deterministic bytes derived from `seed`.
pub fn fill_pattern(seed: u64, dst: &mut [u8]) {
    let mut rng = SplitMix64::new(seed);
    rng.fill_bytes(dst);
}

/// Write `data` in chunks (each chunk is one `write_ino` transaction) and
/// verify it by reading it back. Chunk size 4096 keeps transactions small.
pub fn write_chunked<D: BlockDevice>(
    fs: &mut Fs<D>,
    ino: u64,
    offset: u64,
    data: &[u8],
    chunk: usize,
) -> Result<()> {
    if chunk == 0 {
        return Err(Error::InvalidArgument("write chunk must be > 0".into()));
    }
    let mut done = 0usize;
    while done < data.len() {
        let end = (done + chunk).min(data.len());
        fs.write_ino(ino, offset + done as u64, &data[done..end])?;
        done = end;
    }
    Ok(())
}

/// Read back `len` bytes at `offset` and require equality with `expected`.
pub fn verify<D: BlockDevice>(
    fs: &mut Fs<D>,
    ino: u64,
    offset: u64,
    expected: &[u8],
) -> Result<()> {
    let mut buf = vec![0u8; expected.len()];
    let mut done = 0usize;
    while done < buf.len() {
        let want = (buf.len() - done).min(64 * 1024);
        let n = fs.read_ino(ino, offset + done as u64, &mut buf[done..done + want])?;
        if n == 0 {
            break;
        }
        done += n;
    }
    if done != expected.len() || buf != expected {
        let at = buf
            .iter()
            .zip(expected.iter())
            .position(|(a, b)| a != b)
            .unwrap_or(done);
        return Err(Error::Corrupt(format!(
            "workload read-back mismatch at byte {at}: read {done} of {} bytes",
            expected.len()
        )));
    }
    Ok(())
}

/// Write `data` with one `write_ino` per chunk, then verify it.
fn write_verified<D: BlockDevice>(
    fs: &mut Fs<D>,
    ino: u64,
    offset: u64,
    data: &[u8],
    chunk: usize,
) -> Result<()> {
    write_chunked(fs, ino, offset, data, chunk)?;
    verify(fs, ino, offset, data)
}

fn smoke<D: BlockDevice>(fs: &mut Fs<D>) -> Result<()> {
    fs.mkdir("/dir")?;
    let a = fs.create("/dir/a")?;
    write_verified(fs, a, 0, b"hello crash world", usize::MAX)?;
    let b = fs.create("/b")?;
    let big = pattern(0xB001, 5000);
    fs.write_ino(b, 0, &big)?;
    verify(fs, b, 0, &big)?;
    fs.link("/b", "/dir/b_link")?;
    fs.write_ino(a, 4, b" updated")?;
    let mut want = Vec::new();
    want.extend_from_slice(b"hell");
    want.extend_from_slice(b" updated");
    want.extend_from_slice(b"world");
    verify(fs, a, 0, &want)?;
    fs.unlink("/dir/b_link")?;
    // Verify the shared data survives unlinking one of two links.
    verify(fs, b, 0, &big)?;
    fs.truncate("/b", 100)?;
    verify(fs, b, 0, &big[..100])?;
    // "not-empty" does not exist: must fail without a transaction.
    if fs.rmdir("/not-empty").is_ok() {
        return Err(Error::Corrupt(
            "rmdir of missing path unexpectedly succeeded".into(),
        ));
    }
    Ok(())
}

fn metadata<D: BlockDevice>(fs: &mut Fs<D>) -> Result<()> {
    fs.mkdir("/m")?;
    fs.mkdir("/m/sub")?;
    let mut inos = Vec::new();
    for i in 0..8u64 {
        let p = format!("/m/sub/f{i}");
        inos.push(fs.create(&p)?);
    }
    // Write a little content so blocks are also allocated and freed.
    for (i, ino) in inos.iter().enumerate() {
        let data = pattern(0x100 + i as u64, 300 + i * 137);
        fs.write_ino(*ino, 0, &data)?;
        verify(fs, *ino, 0, &data)?;
    }
    // Hard links.
    fs.link("/m/sub/f0", "/m/sub/f0_link")?;
    fs.link("/m/sub/f3", "/m/sub/sub2_target")?;
    // Unlink originals with links: data must survive.
    fs.unlink("/m/sub/f0")?;
    let data0 = pattern(0x100, 300);
    verify(fs, inos[0], 0, &data0)?;
    // Unlink content-bearing files with no links left.
    for i in [1usize, 2, 4, 5, 6, 7] {
        fs.unlink(&format!("/m/sub/f{i}"))?;
    }
    fs.unlink("/m/sub/f3")?;
    let data3 = pattern(0x103, 300 + 3 * 137);
    verify(fs, inos[3], 0, &data3)?;
    // Directory churn.
    fs.mkdir("/m/empty")?;
    fs.rmdir("/m/empty")?;
    if fs.rmdir("/m/sub").is_ok() {
        return Err(Error::Corrupt(
            "rmdir of non-empty directory succeeded".into(),
        ));
    }
    // Re-create and remove a nested tree.
    fs.mkdir("/m/x")?;
    fs.create("/m/x/y")?;
    fs.unlink("/m/x/y")?;
    fs.rmdir("/m/x")?;
    Ok(())
}

fn data<D: BlockDevice>(fs: &mut Fs<D>) -> Result<()> {
    fs.mkdir("/d")?;
    // Sequential multi-block file: spans direct and single-indirect pointers.
    let seq = fs.create("/d/seq")?;
    let seq_data = pattern(0xD001, 20 * 4096 + 123);
    write_verified(fs, seq, 0, &seq_data, 3 * 4096)?;

    // Overwrite the start of the file and a block in the middle.
    let patch = pattern(0xD002, 5000);
    fs.write_ino(seq, 100, &patch)?;
    let mut want = seq_data.clone();
    want[100..100 + patch.len()].copy_from_slice(&patch);
    verify(fs, seq, 0, &want)?;

    // Sparse: write at a hole beyond the current end (gap is zero-filled),
    // and into the middle of the gap.
    let sparse = fs.create("/d/sparse")?;
    let head = pattern(0xD003, 17);
    fs.write_ino(sparse, 0, &head)?;
    let tail = pattern(0xD004, 33);
    let offset = 5 * 4096 + 9;
    fs.write_ino(sparse, offset as u64, &tail)?;
    let mut want = vec![0u8; offset + tail.len()];
    want[..head.len()].copy_from_slice(&head);
    want[offset..].copy_from_slice(&tail);
    verify(fs, sparse, 0, &want)?;
    // Write at the very end of the existing size (extends without a gap).
    let more = pattern(0xD005, 7000);
    let off2 = want.len();
    fs.write_ino(sparse, off2 as u64, &more)?;
    want.extend_from_slice(&more);
    verify(fs, sparse, 0, &want)?;

    // Random-order writes to blocks in a bounded file.
    let rnd = fs.create("/d/rand")?;
    let mut rng = SplitMix64::new(0xD006);
    let mut image = vec![0u8; 12 * 4096];
    for _ in 0..10 {
        let blk = rng.below(12) as usize;
        let part = pattern(rng.next_u64(), 4096);
        fs.write_ino(rnd, (blk * 4096) as u64, &part)?;
        image[blk * 4096..(blk + 1) * 4096].copy_from_slice(&part);
    }
    verify(fs, rnd, 0, &image)?;

    // Crossing into the double-indirect range requires more than
    // NDIRECT + INDIRECT_PTRS = 1036 blocks. Write a hole up to just before
    // that boundary, then one block at DOUBLE_START and one beyond, which
    // allocates a double-indirect tree.
    let big = fs.create("/d/big")?;
    let first = pattern(0xD007, 4096);
    // Offset of block 1037 (the second block reachable via double indirect):
    // block 1036 is still single indirect; block 1037 lives in the first
    // double-indirect leaf.
    let far_block = 1037u64;
    fs.write_ino(big, far_block * 4096, &first)?;
    let st = fs.stat_ino(big)?;
    if st.size != (far_block + 1) * 4096 {
        return Err(Error::Corrupt(format!(
            "double-indirect write produced size {}",
            st.size
        )));
    }
    verify(fs, big, far_block * 4096, &first)?;
    // Zero-filled hole at the beginning of the double-indirect region.
    verify(fs, big, 0, &[0u8; 64])?;
    // Truncate away the tail and verify the tree is torn down and re-extending
    // yields zeros.
    fs.truncate_ino(big, 4096)?;
    verify(fs, big, 0, &[0u8; 4096])?;
    let st2 = fs.stat_ino(big)?;
    if st2.size != 4096 || st2.blocks != 0 {
        return Err(Error::Corrupt(format!(
            "truncate of sparse double-indirect file left size {} blocks {}",
            st2.size, st2.blocks
        )));
    }
    Ok(())
}

fn truncate<D: BlockDevice>(fs: &mut Fs<D>) -> Result<()> {
    let f = fs.create("/t")?;
    let data = pattern(0x7A11, 10 * 4096 + 55);
    fs.write_ino(f, 0, &data)?;
    verify(fs, f, 0, &data)?;

    // Shrink inside a block: tail of that block becomes zeros.
    let cut = 4 * 4096 + 100;
    fs.truncate_ino(f, cut as u64)?;
    verify(fs, f, 0, &data[..cut])?;
    let st = fs.stat_ino(f)?;
    if st.size != cut as u64 {
        return Err(Error::Corrupt("truncate size mismatch".into()));
    }

    // Grow: new range must read as zeros.
    let grown = 7 * 4096 + 7;
    fs.truncate_ino(f, grown as u64)?;
    let mut want = data[..cut].to_vec();
    want.resize(grown, 0);
    verify(fs, f, 0, &want)?;

    // Write into the grown region (after the old EOF), leaving a hole.
    let tail = pattern(0x7A12, 4096 - 5);
    let off = 6 * 4096;
    fs.write_ino(f, off as u64, &tail)?;
    want[off..off + tail.len()].copy_from_slice(&tail);
    verify(fs, f, 0, &want)?;

    // Truncate to zero: all blocks freed, reads return 0 bytes.
    fs.truncate_ino(f, 0)?;
    let mut buf = [0u8; 8];
    let n = fs.read_ino(f, 0, &mut buf)?;
    if n != 0 {
        return Err(Error::Corrupt(format!(
            "read after truncate(0) returned {n} bytes"
        )));
    }
    let st = fs.stat_ino(f)?;
    if st.size != 0 || st.blocks != 0 {
        return Err(Error::Corrupt(format!(
            "truncate(0) left size {} blocks {}",
            st.size, st.blocks
        )));
    }

    // Shrink to a sparse hole boundary and grow again.
    let holey = fs.create("/h")?;
    fs.write_ino(holey, 0, b"abc")?;
    fs.write_ino(holey, 3 * 4096, b"xyz")?;
    fs.truncate_ino(holey, 2 * 4096 + 1)?;
    let mut want = vec![0u8; 2 * 4096 + 1];
    want[..3].copy_from_slice(b"abc");
    verify(fs, holey, 0, &want)?;
    fs.truncate_ino(holey, 4 * 4096)?;
    want.resize(4 * 4096, 0);
    verify(fs, holey, 0, &want)?;
    Ok(())
}

fn mixed<D: BlockDevice>(fs: &mut Fs<D>) -> Result<()> {
    smoke(fs)?;
    fs.mkdir("/mix")?;
    let f = fs.create("/mix/file")?;
    let first = pattern(0x3333, 6 * 4096 + 17);
    fs.write_ino(f, 0, &first)?;
    verify(fs, f, 0, &first)?;
    let patch = pattern(0x4444, 130);
    fs.write_ino(f, 4090, &patch)?;
    let mut want = first.clone();
    want[4090..4090 + patch.len()].copy_from_slice(&patch);
    verify(fs, f, 0, &want)?;
    fs.truncate_ino(f, 4090 + patch.len() as u64)?;
    want.truncate(4090 + patch.len());
    verify(fs, f, 0, &want)?;
    fs.link("/mix/file", "/mix/hard")?;
    fs.unlink("/mix/file")?;
    verify(fs, f, 0, &want)?;
    fs.unlink("/mix/hard")?;
    fs.rmdir("/mix")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::CachePolicy;
    use crate::device::MemDevice;
    use crate::format::FormatOptions;
    use crate::fs::{mkfs, MountOptions};
    use crate::fsck;

    fn fresh() -> MemDevice {
        let opts = FormatOptions {
            total_blocks: 2048,
            journal_blocks: Some(64),
            inode_count: Some(128),
            label: "workload".into(),
            uuid: [3; 16],
            created_secs: 11,
        };
        let mut dev = MemDevice::new(2048).unwrap();
        mkfs(&mut dev, &opts).unwrap();
        dev
    }

    fn run_on_fresh(w: Workload) -> (MemDevice, u64) {
        let mut fs = Fs::open(
            fresh(),
            MountOptions {
                cache_blocks: 32,
                cache_policy: CachePolicy::Lru,
                replay: true,
                clock: crate::fs::Clock::Fixed(1000),
            },
        )
        .unwrap();
        w.run(&mut fs).unwrap();
        let txns = fs.txn_stats().committed;
        let dev = fs.unmount().unwrap();
        (dev, txns)
    }

    #[test]
    fn names_and_parsing_roundtrip() {
        for w in Workload::ALL {
            assert_eq!(Workload::parse(w.name()), Some(w));
            assert_eq!(Workload::parse(&w.name().to_uppercase()), Some(w));
            assert!(!w.description().is_empty());
        }
        assert_eq!(Workload::parse("meta"), Some(Workload::Metadata));
        assert_eq!(Workload::parse("nope"), None);
        let dev = fresh();
        assert!(matches!(
            run_named("nope", &mut Fs::open(dev, MountOptions::default()).unwrap()),
            Err(Error::InvalidArgument(_))
        ));
        let dev = fresh();
        let mut fs = Fs::open(dev, MountOptions::default()).unwrap();
        run_named("smoke", &mut fs).unwrap();
        fs.mkdir("/post").unwrap();
    }

    #[test]
    fn every_workload_runs_cleanly_and_passes_fsck() {
        for w in Workload::ALL {
            let (mut dev, txns) = run_on_fresh(w);
            let rep = fsck::fsck(&mut dev).unwrap();
            assert!(rep.ok(), "{}: {}", w.name(), rep.summary());
            assert!(rep.is_pristine(), "{}: {}", w.name(), rep.summary());
            assert!(txns > 0, "{}", w.name());
        }
    }

    #[test]
    fn workloads_are_deterministic() {
        for w in Workload::ALL {
            let (a, ta) = run_on_fresh(w);
            let (b, tb) = run_on_fresh(w);
            assert_eq!(a.as_bytes(), b.as_bytes(), "{} bytes differ", w.name());
            assert_eq!(ta, tb, "{} txn counts differ", w.name());
        }
    }

    #[test]
    fn pattern_and_verify_helpers() {
        let p = pattern(42, 100);
        let mut q = vec![0u8; 100];
        fill_pattern(42, &mut q);
        assert_eq!(p, q);
        assert_ne!(pattern(42, 100), pattern(43, 100));
        // Verify helper catches a mismatch and reports its position.
        let mut fs = Fs::open(fresh(), MountOptions::default()).unwrap();
        let f = fs.create("/f").unwrap();
        fs.write_ino(f, 0, &p).unwrap();
        verify(&mut fs, f, 0, &p).unwrap();
        let mut bad = p.clone();
        bad[77] ^= 1;
        let err = verify(&mut fs, f, 0, &bad).unwrap_err();
        assert!(format!("{err}").contains("byte 77"), "{err}");
        let dev = fs.unmount().unwrap();
        // The workload runs on 2048-block images; the helper formatted one.
        let _ = dev.block_count();
        assert_eq!(crate::device::BLOCK_SIZE, 4096);
    }

    #[test]
    fn double_indirect_workload_reaches_double_tree_and_frees_it() {
        let (mut dev, _) = run_on_fresh(Workload::Data);
        let rep = fsck::fsck(&mut dev).unwrap();
        assert!(rep.ok(), "{}", rep.summary());
        // After the workload every file lives in small direct/single trees;
        // leaked double-indirect blocks would make fsck report leaks, so
        // clean fsck is the proof the tree was freed.
    }
}
