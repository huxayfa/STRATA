//! Reproducible benchmark harness for STRATA.
//!
//! # What is measured
//!
//! Every benchmark runs a deterministic workload on a freshly formatted,
//! disposable image (`MemDevice`, or a file-backed `FileDevice` image created
//! by the harness). Setup work (format, file creation, prefill), cache
//! warming/cooling and cleanup are **not** included in the reported latency
//! samples; each timed iteration measures exactly one workload unit:
//!
//! * `create_unlink` / `mkdir_rmdir`: one create+remove pair (2 transactions).
//! * `write_seq_4k` / `write_64k` / `overwrite_4k`: one `write_ino` call
//!   (includes the transaction's data flush, journal commit barrier,
//!   checkpoint and journal reset).
//! * `read_seq_4k` / `read_rand_4k`: one `read_ino` call of one 4096-byte
//!   block.
//! * `truncate_cycle`: one `truncate_ino` call alternating shrink and grow.
//!
//! An explicit `sync()` at the end is not timed; therefore per-operation
//! latency does not include the final unmount flush. Durability of each
//! mutating operation *does* include the `FlushTag::Commit` barrier inside its
//! transaction. See `docs/benchmarks.md` for the methodology and caveats.
//!
//! # Honesty about the device
//!
//! `MemDevice` results measure STRATA's CPU, metadata, journaling and cache
//! logic with no kernel or disk in the loop. `FileDevice` results go through
//! `File::sync_data` on the host filesystem: they include the host kernel,
//! host filesystem and storage stack, and are **not** raw-device or physical
//! disk throughput. Flush tags and device block counters are reported so the
//! amplification is visible rather than hidden.

use std::process::Command;
use std::time::Instant;

use crate::cache::{CachePolicy, CacheStats};
use crate::device::{BlockDevice, DeviceCounters, FileDevice, FlushTag, MemDevice, BLOCK_SIZE};
use crate::error::{Error, Result};
use crate::format::FormatOptions;
use crate::fs::{mkfs, Fs, MountOptions};
use crate::fsck;
use crate::stats::{json_f64, json_str, LatencySummary};
use crate::util::SplitMix64;
use crate::workload::{fill_pattern, pattern};

/// A deterministic benchmark workload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BenchWorkload {
    CreateUnlink,
    MkdirRmdir,
    WriteSeq4k,
    Write64k,
    Overwrite4k,
    ReadSeq4k,
    ReadRand4k,
    TruncateCycle,
}

impl BenchWorkload {
    pub const ALL: [BenchWorkload; 8] = [
        BenchWorkload::CreateUnlink,
        BenchWorkload::MkdirRmdir,
        BenchWorkload::WriteSeq4k,
        BenchWorkload::Write64k,
        BenchWorkload::Overwrite4k,
        BenchWorkload::ReadSeq4k,
        BenchWorkload::ReadRand4k,
        BenchWorkload::TruncateCycle,
    ];

    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "create_unlink" | "create" => Some(BenchWorkload::CreateUnlink),
            "mkdir_rmdir" | "mkdir" => Some(BenchWorkload::MkdirRmdir),
            "write_seq_4k" | "write_seq" => Some(BenchWorkload::WriteSeq4k),
            "write_64k" | "write64k" => Some(BenchWorkload::Write64k),
            "overwrite_4k" | "overwrite" => Some(BenchWorkload::Overwrite4k),
            "read_seq_4k" | "read_seq" => Some(BenchWorkload::ReadSeq4k),
            "read_rand_4k" | "read_rand" => Some(BenchWorkload::ReadRand4k),
            "truncate_cycle" | "truncate" => Some(BenchWorkload::TruncateCycle),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            BenchWorkload::CreateUnlink => "create_unlink",
            BenchWorkload::MkdirRmdir => "mkdir_rmdir",
            BenchWorkload::WriteSeq4k => "write_seq_4k",
            BenchWorkload::Write64k => "write_64k",
            BenchWorkload::Overwrite4k => "overwrite_4k",
            BenchWorkload::ReadSeq4k => "read_seq_4k",
            BenchWorkload::ReadRand4k => "read_rand_4k",
            BenchWorkload::TruncateCycle => "truncate_cycle",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            BenchWorkload::CreateUnlink => "create and unlink a fresh file per iteration",
            BenchWorkload::MkdirRmdir => "mkdir and rmdir a fresh directory per iteration",
            BenchWorkload::WriteSeq4k => "sequential 4096-byte writes to a growing file",
            BenchWorkload::Write64k => "sequential 65536-byte writes to a growing file",
            BenchWorkload::Overwrite4k => "4096-byte overwrites at seeded random block offsets",
            BenchWorkload::ReadSeq4k => "sequential 4096-byte reads from a 4096-byte block file",
            BenchWorkload::ReadRand4k => "seeded random 4096-byte reads from a prepared file",
            BenchWorkload::TruncateCycle => "alternating shrink/grow truncate on a 256-block file",
        }
    }

    /// Number of user payload bytes transferred per timed iteration.
    pub fn bytes_per_op(self) -> u64 {
        match self {
            BenchWorkload::WriteSeq4k
            | BenchWorkload::Overwrite4k
            | BenchWorkload::ReadSeq4k
            | BenchWorkload::ReadRand4k => 4096,
            BenchWorkload::Write64k => 65536,
            BenchWorkload::CreateUnlink
            | BenchWorkload::MkdirRmdir
            | BenchWorkload::TruncateCycle => 0,
        }
    }

    /// Sensible default iteration count for each workload.
    pub fn default_iterations(self) -> u64 {
        match self {
            BenchWorkload::CreateUnlink | BenchWorkload::MkdirRmdir => 256,
            BenchWorkload::WriteSeq4k => 1024,
            BenchWorkload::Write64k => 128,
            BenchWorkload::Overwrite4k => 512,
            BenchWorkload::ReadSeq4k | BenchWorkload::ReadRand4k => 1024,
            BenchWorkload::TruncateCycle => 256,
        }
    }

    /// Whether cache warm/cold preparation is meaningful.
    pub fn is_read(self) -> bool {
        matches!(self, BenchWorkload::ReadSeq4k | BenchWorkload::ReadRand4k)
    }
}

/// Where the disposable benchmark image lives.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BenchTarget {
    /// Pure in-memory image: measures STRATA logic without host I/O.
    Memory,
    /// A file-backed raw image; the harness creates/truncates this path.
    /// Never pass a path to real storage or valuable data.
    File(std::path::PathBuf),
}

impl BenchTarget {
    pub fn parse(s: &str) -> Result<Self> {
        match s.to_ascii_lowercase().as_str() {
            "mem" | "memory" => Ok(BenchTarget::Memory),
            other => {
                if other.starts_with("file:") {
                    let p = &s[5..];
                    if p.is_empty() {
                        return Err(Error::InvalidArgument("empty file image path".into()));
                    }
                    Ok(BenchTarget::File(std::path::PathBuf::from(p)))
                } else {
                    Err(Error::InvalidArgument(format!(
                        "unknown benchmark target {s:?}; expected 'mem' or 'file:<path>'"
                    )))
                }
            }
        }
    }

    pub fn label(&self) -> String {
        match self {
            BenchTarget::Memory => "mem".into(),
            BenchTarget::File(p) => format!("file:{}", p.display()),
        }
    }
}

/// Full configuration of one benchmark run.
#[derive(Clone, Debug)]
pub struct BenchConfig {
    pub workload: BenchWorkload,
    pub target: BenchTarget,
    pub total_blocks: u64,
    pub cache_blocks: usize,
    pub policy: CachePolicy,
    /// For read workloads, pre-load the prepared file into the cache before
    /// timing; otherwise `invalidate_cache` is used for a cold cache.
    pub warm: bool,
    pub iterations: u64,
    pub seed: u64,
}

impl BenchConfig {
    pub fn new(workload: BenchWorkload, target: BenchTarget) -> Self {
        Self {
            workload,
            target,
            total_blocks: 16_384, // 64 MiB
            cache_blocks: 64,
            policy: CachePolicy::Lru,
            warm: false,
            iterations: workload.default_iterations(),
            seed: 0x5A5A_1234,
        }
    }

    pub fn validate(&self) -> Result<()> {
        if self.total_blocks < 256 {
            return Err(Error::InvalidArgument("total_blocks must be >= 256".into()));
        }
        if self.cache_blocks == 0 {
            return Err(Error::InvalidArgument("cache_blocks must be >= 1".into()));
        }
        if self.iterations == 0 {
            return Err(Error::InvalidArgument("iterations must be >= 1".into()));
        }
        Ok(())
    }
}

/// Build/configuration information attached to a report.
#[derive(Clone, Debug, Default)]
pub struct BenchEnvironment {
    pub os: &'static str,
    pub arch: &'static str,
    pub pointer_bits: usize,
    pub logical_cpus: Option<usize>,
    pub build: &'static str,
    pub crate_version: &'static str,
    pub rustc: Option<String>,
    pub timestamp_secs: u64,
}

impl BenchEnvironment {
    pub fn collect() -> Self {
        let rustc = Command::new("rustc")
            .arg("--version")
            .output()
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .map(|s| s.trim().to_string());
        Self {
            os: std::env::consts::OS,
            arch: std::env::consts::ARCH,
            pointer_bits: usize::BITS as usize,
            logical_cpus: std::thread::available_parallelism().ok().map(|n| n.get()),
            build: if cfg!(debug_assertions) {
                "debug"
            } else {
                "release"
            },
            crate_version: env!("CARGO_PKG_VERSION"),
            rustc,
            timestamp_secs: crate::util::now_secs(),
        }
    }

    pub fn to_json(&self) -> String {
        format!(
            "{{\"os\": {}, \"arch\": {}, \"pointer_bits\": {}, \"logical_cpus\": {}, \"build\": {}, \"crate_version\": {}, \"rustc\": {}, \"timestamp_secs\": {}}}",
            json_str(self.os),
            json_str(self.arch),
            self.pointer_bits,
            match self.logical_cpus {
                Some(n) => n.to_string(),
                None => "null".into(),
            },
            json_str(self.build),
            json_str(self.crate_version),
            match &self.rustc {
                Some(s) => json_str(s),
                None => "null".into(),
            },
            self.timestamp_secs
        )
    }
}

/// Difference of two [`DeviceCounters`] snapshots.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeviceDelta {
    pub reads: u64,
    pub writes: u64,
    pub flushes: u64,
    pub bytes_read: u64,
    pub bytes_written: u64,
    pub flushes_by_tag: [u64; 7],
}

impl DeviceDelta {
    pub fn between(before: &DeviceCounters, after: &DeviceCounters) -> Self {
        let mut flushes_by_tag = [0u64; 7];
        for i in 0..7 {
            flushes_by_tag[i] = after.flushes_by_tag[i].saturating_sub(before.flushes_by_tag[i]);
        }
        Self {
            reads: after.reads.saturating_sub(before.reads),
            writes: after.writes.saturating_sub(before.writes),
            flushes: after.flushes.saturating_sub(before.flushes),
            bytes_read: after.bytes_read.saturating_sub(before.bytes_read),
            bytes_written: after.bytes_written.saturating_sub(before.bytes_written),
            flushes_by_tag,
        }
    }

    pub fn to_json(&self) -> String {
        let mut tags = String::from("{");
        for (i, tag) in FlushTag::ALL.iter().enumerate() {
            if i > 0 {
                tags.push_str(", ");
            }
            tags.push_str(&format!(
                "{}: {}",
                json_str(tag.name()),
                self.flushes_by_tag[i]
            ));
        }
        tags.push('}');
        format!(
            "{{\"reads\": {}, \"writes\": {}, \"flushes\": {}, \"bytes_read\": {}, \"bytes_written\": {}, \"flushes_by_tag\": {}}}",
            self.reads,
            self.writes,
            self.flushes,
            self.bytes_read,
            self.bytes_written,
            tags
        )
    }
}

/// Difference of two [`crate::txn::TxnStats`] snapshots.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TxnDelta {
    pub committed: u64,
    pub aborted: u64,
    pub blocks_journaled: u64,
    pub blocks_checkpointed: u64,
    pub journal_full: u64,
    pub checkpoint_retries: u64,
}

impl TxnDelta {
    pub fn between(before: &crate::txn::TxnStats, after: &crate::txn::TxnStats) -> Self {
        Self {
            committed: after.committed.saturating_sub(before.committed),
            aborted: after.aborted.saturating_sub(before.aborted),
            blocks_journaled: after
                .blocks_journaled
                .saturating_sub(before.blocks_journaled),
            blocks_checkpointed: after
                .blocks_checkpointed
                .saturating_sub(before.blocks_checkpointed),
            journal_full: after.journal_full.saturating_sub(before.journal_full),
            checkpoint_retries: after
                .checkpoint_retries
                .saturating_sub(before.checkpoint_retries),
        }
    }

    pub fn to_json(&self) -> String {
        format!(
            "{{\"committed\": {}, \"aborted\": {}, \"blocks_journaled\": {}, \"blocks_checkpointed\": {}, \"journal_full\": {}, \"checkpoint_retries\": {}}}",
            self.committed,
            self.aborted,
            self.blocks_journaled,
            self.blocks_checkpointed,
            self.journal_full,
            self.checkpoint_retries
        )
    }
}

/// Result of one benchmark run.
#[derive(Clone, Debug)]
pub struct BenchReport {
    pub config: BenchConfig,
    pub environment: BenchEnvironment,
    pub latency: LatencySummary,
    /// Raw per-iteration nanosecond samples (in iteration order).
    pub samples_ns: Vec<u64>,
    pub elapsed_ns: u128,
    pub total_bytes: u64,
    pub ops_per_sec: f64,
    pub device: DeviceDelta,
    pub cache: CacheStats,
    pub txn: TxnDelta,
    /// `fsck` result on the post-unmount image.
    pub fsck_ok: bool,
    pub fsck_summary: String,
}

impl BenchReport {
    /// Compact human-readable report.
    pub fn to_text(&self) -> String {
        let c = &self.config;
        let mut s = String::new();
        s.push_str(&format!(
            "STRATA benchmark: {} ({}; target {})\n",
            c.workload.name(),
            c.workload.description(),
            c.target.label()
        ));
        s.push_str(&format!(
            "  image_blocks={} cache_blocks={} policy={} warm={} iterations={} seed={}\n",
            c.total_blocks,
            c.cache_blocks,
            c.policy.name(),
            c.warm,
            c.iterations,
            c.seed
        ));
        s.push_str(&format!("  latency: {}\n", self.latency.summary_us()));
        s.push_str(&format!(
            "  elapsed={:.3}s ops/s={:.2} payload_MiB/s={}\n",
            self.elapsed_ns as f64 / 1e9,
            self.ops_per_sec,
            match self.payload_mib_per_sec() {
                Some(v) => format!("{v:.3}"),
                None => "n/a".into(),
            }
        ));
        s.push_str(&format!("  device: {}\n", self.device.to_json()));
        s.push_str(&format!("  cache: {}\n", self.cache.summary()));
        s.push_str(&format!("  txn: {}\n", self.txn.to_json()));
        s.push_str(&format!("  fsck: {}\n", self.fsck_summary));
        s
    }

    /// Payload MiB/s, or `None` for workloads with zero payload bytes.
    pub fn payload_mib_per_sec(&self) -> Option<f64> {
        if self.total_bytes == 0 || self.elapsed_ns == 0 {
            return None;
        }
        let mib = self.total_bytes as f64 / (1024.0 * 1024.0);
        let secs = self.elapsed_ns as f64 / 1e9;
        Some(mib / secs)
    }

    /// Machine-readable JSON report (summary metrics, no raw sample array).
    pub fn to_json(&self) -> String {
        let c = &self.config;
        let b = &self.environment.build;
        let _ = b;
        format!(
            "{{\n  \"workload\": {}, \"description\": {}, \"target\": {},\n  \"config\": {{\"total_blocks\": {}, \"cache_blocks\": {}, \"policy\": {}, \"warm\": {}, \"iterations\": {}, \"seed\": {}}},\n  \"environment\": {},\n  \"latency_ns\": {{\"count\": {}, \"min\": {}, \"mean\": {}, \"p50\": {}, \"p90\": {}, \"p99\": {}, \"max\": {}}},\n  \"elapsed_ns\": {}, \"total_bytes\": {}, \"ops_per_sec\": {}, \"payload_mib_per_sec\": {},\n  \"device\": {},\n  \"cache\": {{\"hits\": {}, \"misses\": {}, \"hit_rate\": {}, \"evictions\": {}, \"dirty_evictions\": {}, \"flush_calls\": {}, \"blocks_written_by_flush\": {}, \"writes\": {}}},\n  \"txn\": {},\n  \"fsck_ok\": {}, \"fsck_summary\": {}\n}}\n",
            json_str(c.workload.name()),
            json_str(c.workload.description()),
            json_str(&c.target.label()),
            c.total_blocks,
            c.cache_blocks,
            json_str(c.policy.name()),
            c.warm,
            c.iterations,
            c.seed,
            self.environment.to_json(),
            self.latency.count,
            self.latency.min_ns,
            json_f64(self.latency.mean_ns),
            json_f64(self.latency.p50_ns),
            json_f64(self.latency.p90_ns),
            json_f64(self.latency.p99_ns),
            self.latency.max_ns,
            self.elapsed_ns,
            self.total_bytes,
            json_f64(self.ops_per_sec),
            match self.payload_mib_per_sec() {
                Some(v) => json_f64(v),
                None => "null".into(),
            },
            self.device.to_json(),
            self.cache.hits,
            self.cache.misses,
            json_f64(self.cache.hit_rate()),
            self.cache.evictions,
            self.cache.dirty_evictions,
            self.cache.flush_calls,
            self.cache.blocks_written_by_flush,
            self.cache.writes,
            self.txn.to_json(),
            self.fsck_ok,
            json_str(&self.fsck_summary)
        )
    }
}

// ---------------------------------------------------------------------------
// Execution
// ---------------------------------------------------------------------------

fn format_opts(cfg: &BenchConfig) -> FormatOptions {
    FormatOptions {
        total_blocks: cfg.total_blocks,
        journal_blocks: None,
        inode_count: None,
        label: "strata-bench".into(),
        uuid: [0xB3; 16],
        created_secs: 0,
    }
}

fn prepare_file<D: BlockDevice>(fs: &mut Fs<D>, path: &str, blocks: u64, seed: u64) -> Result<u64> {
    let ino = fs.create(path)?;
    let chunk_blocks = 16usize; // 64 KiB per setup transaction
    let mut buf = vec![0u8; chunk_blocks * BLOCK_SIZE];
    let mut done = 0u64;
    while done < blocks {
        let n = ((blocks - done) as usize).min(chunk_blocks);
        let bytes = n * BLOCK_SIZE;
        fill_pattern(seed.wrapping_add(done), &mut buf[..bytes]);
        fs.write_ino(ino, done * BLOCK_SIZE as u64, &buf[..bytes])?;
        done += n as u64;
    }
    Ok(ino)
}

fn preload_cache<D: BlockDevice>(fs: &mut Fs<D>, ino: u64, blocks: u64) -> Result<()> {
    let mut buf = [0u8; BLOCK_SIZE];
    for b in 0..blocks {
        fs.read_ino(ino, b * BLOCK_SIZE as u64, &mut buf)?;
    }
    Ok(())
}

/// Timed operation for one iteration; returns bytes transferred.
fn iteration<D: BlockDevice>(fs: &mut Fs<D>, cfg: &BenchConfig, i: u64) -> Result<u64> {
    let w = cfg.workload;
    match w {
        BenchWorkload::CreateUnlink => {
            let p = format!("/bench/f{i}");
            fs.create(&p)?;
            fs.unlink(&p)?;
            Ok(0)
        }
        BenchWorkload::MkdirRmdir => {
            let p = format!("/bench/d{i}");
            fs.mkdir(&p)?;
            fs.rmdir(&p)?;
            Ok(0)
        }
        BenchWorkload::WriteSeq4k => {
            let data = pattern(cfg.seed.wrapping_add(i), BLOCK_SIZE);
            fs.write("/bench/file", i * BLOCK_SIZE as u64, &data)?;
            Ok(BLOCK_SIZE as u64)
        }
        BenchWorkload::Write64k => {
            let data = pattern(cfg.seed.wrapping_add(i), 16 * BLOCK_SIZE);
            fs.write("/bench/file", i * (16 * BLOCK_SIZE) as u64, &data)?;
            Ok((16 * BLOCK_SIZE) as u64)
        }
        BenchWorkload::Overwrite4k => {
            let blk = SplitMix64::new(cfg.seed ^ 0xA5A5_5A5A)
                .nth(i as usize)
                .unwrap_or(0)
                % 256;
            let data = pattern(cfg.seed.wrapping_add(i), BLOCK_SIZE);
            fs.write("/bench/file", blk * BLOCK_SIZE as u64, &data)?;
            Ok(BLOCK_SIZE as u64)
        }
        BenchWorkload::ReadSeq4k => {
            let mut buf = [0u8; BLOCK_SIZE];
            let n = fs.read("/bench/file", i * BLOCK_SIZE as u64, &mut buf)?;
            if n != BLOCK_SIZE {
                return Err(Error::Corrupt(format!("short read: {n} bytes")));
            }
            Ok(BLOCK_SIZE as u64)
        }
        BenchWorkload::ReadRand4k => {
            let blk = SplitMix64::new(cfg.seed ^ 0x5A5A_A5A5)
                .nth(i as usize)
                .unwrap_or(0)
                % 1024;
            let mut buf = [0u8; BLOCK_SIZE];
            let n = fs.read("/bench/file", blk * BLOCK_SIZE as u64, &mut buf)?;
            if n != BLOCK_SIZE {
                return Err(Error::Corrupt(format!("short read: {n} bytes")));
            }
            Ok(BLOCK_SIZE as u64)
        }
        BenchWorkload::TruncateCycle => {
            let size = if i % 2 == 0 {
                16 * BLOCK_SIZE as u64
            } else {
                256 * BLOCK_SIZE as u64
            };
            fs.truncate("/bench/file", size)?;
            Ok(0)
        }
    }
}

fn run_on_device<D: BlockDevice>(
    mut dev: D,
    cfg: &BenchConfig,
    environment: BenchEnvironment,
) -> Result<BenchReport> {
    mkfs(&mut dev, &format_opts(cfg))?;
    let mount = MountOptions {
        cache_blocks: cfg.cache_blocks,
        cache_policy: cfg.policy,
        replay: true,
        clock: crate::fs::Clock::Fixed(1000),
    };
    let mut fs = Fs::open(dev, mount)?;
    fs.mkdir("/bench")?;

    // Prepare the target file(s).
    let mut preload = None;
    let mut preload_blocks = 0u64;
    match cfg.workload {
        BenchWorkload::WriteSeq4k | BenchWorkload::Write64k => {
            fs.create("/bench/file")?;
        }
        BenchWorkload::Overwrite4k => {
            prepare_file(&mut fs, "/bench/file", 256, cfg.seed)?;
        }
        BenchWorkload::ReadSeq4k => {
            let ino = prepare_file(&mut fs, "/bench/file", cfg.iterations, cfg.seed)?;
            preload = Some(ino);
            preload_blocks = cfg.iterations;
        }
        BenchWorkload::ReadRand4k => {
            let ino = prepare_file(&mut fs, "/bench/file", 1024, cfg.seed)?;
            preload = Some(ino);
            preload_blocks = 1024;
        }
        BenchWorkload::TruncateCycle => {
            prepare_file(&mut fs, "/bench/file", 256, cfg.seed)?;
        }
        BenchWorkload::CreateUnlink | BenchWorkload::MkdirRmdir => {}
    }

    // Establish deterministic cache state and settle setup writes.
    fs.sync()?;
    let ino = preload.unwrap_or(1);
    if cfg.workload.is_read() {
        if cfg.warm {
            preload_cache(&mut fs, ino, preload_blocks)?;
        } else {
            fs.invalidate_cache()?;
        }
    }
    fs.reset_cache_stats();
    let txn_before = *fs.txn_stats();
    let dev_before = fs.device().counters();

    let mut samples = Vec::with_capacity(cfg.iterations as usize);
    let mut total_bytes = 0u64;
    let start = Instant::now();
    for i in 0..cfg.iterations {
        let t = Instant::now();
        let bytes = iteration(&mut fs, cfg, i)?;
        samples.push(t.elapsed().as_nanos() as u64);
        total_bytes = total_bytes.saturating_add(bytes);
    }
    let elapsed_ns = start.elapsed().as_nanos();

    let txn_delta = TxnDelta::between(&txn_before, fs.txn_stats());
    let dev_delta = DeviceDelta::between(&dev_before, &fs.device().counters());
    let cache = *fs.cache_stats();
    let latency = LatencySummary::from_samples(&samples);
    let ops_per_sec = if elapsed_ns == 0 {
        0.0
    } else {
        cfg.iterations as f64 / (elapsed_ns as f64 / 1e9)
    };

    // Clean unmount and independent consistency check (outside timed region).
    let mut dev = fs.unmount()?;
    let report = fsck::fsck(&mut dev)?;
    let fsck_summary = report.summary();

    Ok(BenchReport {
        config: cfg.clone(),
        environment,
        latency,
        samples_ns: samples,
        elapsed_ns,
        total_bytes,
        ops_per_sec,
        device: dev_delta,
        cache,
        txn: txn_delta,
        fsck_ok: report.ok(),
        fsck_summary,
    })
}

/// Execute one benchmark on a fresh in-memory image.
pub fn run_memory(cfg: &BenchConfig) -> Result<BenchReport> {
    cfg.validate()?;
    if cfg.total_blocks > 65_536 {
        return Err(Error::InvalidArgument(
            "in-memory benchmark images are capped at 65536 blocks (256 MiB)".into(),
        ));
    }
    let dev = MemDevice::new(cfg.total_blocks)?;
    run_on_device(dev, cfg, BenchEnvironment::collect())
}

/// Execute one benchmark on a disposable file-backed image.
///
/// `cfg.target` must be `BenchTarget::File(path)`. The path is created or
/// truncated; never use this on a real device or a file with valuable data.
pub fn run_file(cfg: &BenchConfig) -> Result<BenchReport> {
    cfg.validate()?;
    let BenchTarget::File(path) = &cfg.target else {
        return Err(Error::InvalidArgument(
            "run_file requires a file target".into(),
        ));
    };
    let dev = FileDevice::create(path, cfg.total_blocks)?;
    run_on_device(dev, cfg, BenchEnvironment::collect())
}

/// Dispatch based on `cfg.target`.
pub fn run(cfg: &BenchConfig) -> Result<BenchReport> {
    match &cfg.target {
        BenchTarget::Memory => run_memory(cfg),
        BenchTarget::File(_) => run_file(cfg),
    }
}

// ---------------------------------------------------------------------------
// Recovery timing
// ---------------------------------------------------------------------------

/// Result of a controlled journal-replay timing experiment.
#[derive(Clone, Debug)]
pub struct RecoveryReport {
    pub environment: BenchEnvironment,
    pub total_blocks: u64,
    pub journal_blocks: u64,
    pub pending_txns: u64,
    pub replayed_txns: u64,
    pub recovery_ns: u128,
    pub fsck_ns: u128,
    pub fsck_ok: bool,
    pub fsck_summary: String,
}

impl RecoveryReport {
    pub fn to_text(&self) -> String {
        format!(
            "STRATA recovery timing: {} pending txn(s), {} replayed, recovery={:.3}ms, fsck={:.3}ms, {}\n",
            self.pending_txns,
            self.replayed_txns,
            self.recovery_ns as f64 / 1e6,
            self.fsck_ns as f64 / 1e6,
            self.fsck_summary
        )
    }

    pub fn to_json(&self) -> String {
        format!(
            "{{\n  \"experiment\": \"recovery_timing\", \"environment\": {},\n  \"total_blocks\": {}, \"journal_blocks\": {}, \"pending_txns\": {}, \"replayed_txns\": {},\n  \"recovery_ns\": {}, \"fsck_ns\": {}, \"fsck_ok\": {}, \"fsck_summary\": {}\n}}\n",
            self.environment.to_json(),
            self.total_blocks,
            self.journal_blocks,
            self.pending_txns,
            self.replayed_txns,
            self.recovery_ns,
            self.fsck_ns,
            self.fsck_ok,
            json_str(&self.fsck_summary)
        )
    }
}

/// Time mount-time recovery of `pending_txns` complete, uncheckpointed journal
/// transactions on a fresh in-memory image.
///
/// The pending transactions target free data blocks (so replay cannot damage
/// live metadata); the experiment measures journal scan, replay, checkpoint
/// and journal reset on a controlled amount of pending work.
pub fn run_recovery(
    total_blocks: u64,
    journal_blocks: Option<u64>,
    pending_txns: u64,
) -> Result<RecoveryReport> {
    if total_blocks < 256 || pending_txns == 0 {
        return Err(Error::InvalidArgument(
            "recovery benchmark needs total_blocks >= 256 and pending_txns >= 1".into(),
        ));
    }
    let opts = FormatOptions {
        total_blocks,
        journal_blocks,
        inode_count: None,
        label: "strata-recovery".into(),
        uuid: [0x3C; 16],
        created_secs: 0,
    };
    let mut dev = MemDevice::new(total_blocks)?;
    let sb = mkfs(&mut dev, &opts)?;
    let layout = sb.validate(total_blocks)?;
    let jsb = crate::journal::read_journal_superblock(&mut dev, &layout)?;
    let cap = crate::journal::log_capacity(&layout);
    let needed = (pending_txns as usize).saturating_mul(3);
    if needed > cap {
        return Err(Error::JournalFull {
            needed,
            capacity: cap,
        });
    }
    let free_start = layout.data_start + 128;
    if free_start + pending_txns >= layout.data_end {
        return Err(Error::OutOfRange(
            "not enough free data blocks for recovery benchmark".into(),
        ));
    }
    let mut pos = jsb.log_start;
    for i in 0..pending_txns {
        let blk = pattern(0xAC00 + i, BLOCK_SIZE);
        let mut data = [0u8; BLOCK_SIZE];
        data.copy_from_slice(&blk);
        let home = (free_start + i) as u32;
        let blocks = crate::journal::encode_transaction(jsb.seq_start + i, &[(home, &data)])?;
        if pos + blocks.len() as u64 > layout.journal_blocks {
            return Err(Error::JournalFull {
                needed: pos as usize + blocks.len(),
                capacity: layout.journal_blocks as usize,
            });
        }
        for (j, b) in blocks.iter().enumerate() {
            dev.write_block(layout.journal_start + pos + j as u64, b)?;
        }
        pos += blocks.len() as u64;
        dev.flush(FlushTag::Commit)?;
    }
    let t0 = Instant::now();
    let fs = Fs::open(
        dev,
        MountOptions {
            cache_blocks: 64,
            cache_policy: CachePolicy::Lru,
            replay: true,
            clock: crate::fs::Clock::Fixed(1000),
        },
    )?;
    let replayed_txns = fs.recovery_info().replayed.len() as u64;
    let recovery_ns = t0.elapsed().as_nanos();
    let mut dev = fs.unmount()?;
    let t1 = Instant::now();
    let rep = fsck::fsck(&mut dev)?;
    let fsck_ns = t1.elapsed().as_nanos();
    Ok(RecoveryReport {
        environment: BenchEnvironment::collect(),
        total_blocks,
        journal_blocks: layout.journal_blocks,
        pending_txns,
        replayed_txns,
        recovery_ns,
        fsck_ns,
        fsck_ok: rep.ok(),
        fsck_summary: rep.summary(),
    })
}

// ---------------------------------------------------------------------------
// Fragmentation measurement
// ---------------------------------------------------------------------------

/// Result of a file-block / free-space fragmentation experiment.
#[derive(Clone, Debug)]
pub struct FragmentationReport {
    pub total_blocks: u64,
    pub data_start: u64,
    pub data_end: u64,
    pub free_blocks: u64,
    pub free_runs: u64,
    /// `free_blocks / free_runs` — higher means free space is split into
    /// smaller, more scattered runs (more fragmented).
    pub fragmentation_index: f64,
    pub largest_free_run: u64,
    pub live_files: usize,
    pub created_files: usize,
    pub deleted_files: usize,
}

impl FragmentationReport {
    pub fn to_json(&self) -> String {
        format!(
            "{{\n  \"experiment\": \"fragmentation\", \"total_blocks\": {}, \"data_start\": {}, \"data_end\": {}, \"free_blocks\": {}, \"free_runs\": {}, \"fragmentation_index\": {}, \"largest_free_run\": {}, \"live_files\": {}, \"created_files\": {}, \"deleted_files\": {}\n}}\n",
            self.total_blocks,
            self.data_start,
            self.data_end,
            self.free_blocks,
            self.free_runs,
            json_f64(self.fragmentation_index),
            self.largest_free_run,
            self.live_files,
            self.created_files,
            self.deleted_files
        )
    }
}

/// Measure data-range free-space fragmentation after a create/delete churn
/// workload.
///
/// The workload alternates between creating small files (random size up to
/// 256 blocks) and deleting a random live file. After churn it walks the block
/// bitmap over `[data_start, data_end)` and counts contiguous free runs.
///
/// Fragmentation index = free_blocks / free_runs. A freshly formatted image has
/// one run, so the index equals the free block count. Churn that punches holes
/// in the free list raises the index toward `free_blocks` (each free block its
/// own run).
pub fn run_fragmentation(total_blocks: u64, iterations: u64) -> Result<FragmentationReport> {
    if total_blocks < 1024 {
        return Err(Error::InvalidArgument(
            "fragmentation benchmark needs total_blocks >= 1024".into(),
        ));
    }
    let opts = FormatOptions {
        total_blocks,
        journal_blocks: None,
        inode_count: None,
        label: "strata-frag".into(),
        uuid: [0x7F; 16],
        created_secs: 0,
    };
    let mut dev = MemDevice::new(total_blocks)?;
    let sb = mkfs(&mut dev, &opts)?;
    let layout = sb.validate(total_blocks)?;

    let mut fs = Fs::open(
        dev,
        MountOptions {
            cache_blocks: 64,
            cache_policy: CachePolicy::Lru,
            replay: true,
            clock: crate::fs::Clock::Fixed(1000),
        },
    )?;
    fs.mkdir("/frag")?;

    let mut rng = SplitMix64::new(0xC0FFEE);
    let mut live: Vec<(u64, String)> = Vec::new();
    let mut created = 0u64;
    let mut deleted = 0u64;
    let mut out_of_space = false;

    for i in 0..iterations {
        let make_delete = !live.is_empty() && rng.below(10) < 3;
        if make_delete || out_of_space {
            if live.is_empty() {
                out_of_space = false;
                continue;
            }
            let idx = rng.below(live.len() as u64) as usize;
            let (ino, path) = live.swap_remove(idx);
            fs.unlink(&path)?;
            deleted += 1;
            let _ = ino;
            out_of_space = false;
        } else {
            let path = format!("/frag/f{i}");
            match fs.create(&path) {
                Ok(ino) => {
                    let size_blocks = 1 + rng.below(257);
                    let size = size_blocks * BLOCK_SIZE as u64;
                    let data = pattern(0xF000 + i, size as usize);
                    if fs.write(&path, 0, &data).is_err() {
                        let _ = fs.unlink(&path);
                        out_of_space = true;
                        continue;
                    }
                    live.push((ino, path));
                    created += 1;
                }
                Err(Error::NoSpace) => {
                    out_of_space = true;
                }
                Err(e) => return Err(e),
            }
        }
    }
    let live_files = live.len();
    let mut dev = fs.unmount()?;

    // Walk the block bitmap over the data range and count free blocks/runs.
    // One bitmap bit per data block; bit `i` of the bitmap region corresponds
    // to data block `data_start + i`.
    let data_blocks = layout.data_end - layout.data_start;
    let mut free_blocks = 0u64;
    let mut free_runs = 0u64;
    let mut largest_free_run = 0u64;
    let mut cur_run = 0u64;
    let mut in_run = false;
    let mut bit_index: u64 = 0;

    for bb in 0..layout.block_bitmap_blocks {
        let bitmap_block = layout.block_bitmap_start + bb;
        let mut buf = [0u8; BLOCK_SIZE];
        dev.read_block(bitmap_block, &mut buf)?;
        for byte in buf {
            for bit in 0..8 {
                if bit_index >= data_blocks {
                    break;
                }
                let allocated = (byte >> bit) & 1 != 0;
                bit_index += 1;
                if !allocated {
                    free_blocks += 1;
                    if !in_run {
                        in_run = true;
                        free_runs += 1;
                        cur_run = 1;
                    } else {
                        cur_run += 1;
                    }
                    largest_free_run = largest_free_run.max(cur_run);
                } else {
                    in_run = false;
                    cur_run = 0;
                }
            }
            if bit_index >= data_blocks {
                break;
            }
        }
        if bit_index >= data_blocks {
            break;
        }
    }

    let fragmentation_index = if free_runs == 0 {
        0.0
    } else {
        free_blocks as f64 / free_runs as f64
    };

    Ok(FragmentationReport {
        total_blocks,
        data_start: layout.data_start,
        data_end: layout.data_end,
        free_blocks,
        free_runs,
        fragmentation_index,
        largest_free_run,
        live_files,
        created_files: created as usize,
        deleted_files: deleted as usize,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workload_names_and_defaults() {
        for w in BenchWorkload::ALL {
            assert_eq!(BenchWorkload::parse(w.name()), Some(w));
            assert!(w.default_iterations() > 0);
            assert!(!w.description().is_empty());
        }
        assert_eq!(
            BenchWorkload::parse("create"),
            Some(BenchWorkload::CreateUnlink)
        );
        assert_eq!(BenchWorkload::parse("unknown"), None);
        assert_eq!(BenchTarget::parse("mem").unwrap(), BenchTarget::Memory);
        assert_eq!(
            BenchTarget::parse("file:/tmp/opencode/x.img").unwrap(),
            BenchTarget::File("/tmp/opencode/x.img".into())
        );
        assert!(BenchTarget::parse("file:").is_err());
        assert!(BenchTarget::parse("disk").is_err());
    }

    #[test]
    fn counter_and_txn_deltas() {
        let mut a = DeviceCounters::default();
        a.record_read();
        a.record_flush(FlushTag::Manual);
        let mut b = a.clone();
        b.record_read();
        b.record_write();
        b.record_flush(FlushTag::Data);
        b.record_flush(FlushTag::Commit);
        b.record_flush(FlushTag::Commit);
        let d = DeviceDelta::between(&a, &b);
        assert_eq!(d.reads, 1);
        assert_eq!(d.writes, 1);
        assert_eq!(d.flushes, 3);
        assert_eq!(d.flushes_by_tag[FlushTag::Commit.index()], 2);
        assert!(d.to_json().contains("\"commit\": 2"));
        let t0 = crate::txn::TxnStats::default();
        let t1 = crate::txn::TxnStats {
            committed: 3,
            blocks_journaled: 9,
            ..t0
        };
        let td = TxnDelta::between(&t0, &t1);
        assert_eq!(td.committed, 3);
        assert_eq!(td.blocks_journaled, 9);
        assert!(td.to_json().contains("\"committed\": 3"));
    }

    #[test]
    fn config_validation() {
        let mut cfg = BenchConfig::new(BenchWorkload::CreateUnlink, BenchTarget::Memory);
        cfg.validate().unwrap();
        cfg.total_blocks = 10;
        assert!(cfg.validate().is_err());
        cfg = BenchConfig::new(BenchWorkload::CreateUnlink, BenchTarget::Memory);
        cfg.cache_blocks = 0;
        assert!(cfg.validate().is_err());
        cfg = BenchConfig::new(BenchWorkload::CreateUnlink, BenchTarget::Memory);
        cfg.iterations = 0;
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn every_benchmark_workload_on_memory_image() {
        for w in BenchWorkload::ALL {
            let mut cfg = BenchConfig::new(w, BenchTarget::Memory);
            cfg.total_blocks = 4096;
            cfg.iterations = 12;
            let rep = run_memory(&cfg).unwrap();
            assert_eq!(rep.latency.count, 12, "{}", w.name());
            assert_eq!(rep.samples_ns.len(), 12);
            assert!(rep.elapsed_ns > 0);
            assert!(rep.fsck_ok, "{}: {}", w.name(), rep.fsck_summary);
            if !w.is_read() {
                assert!(rep.txn.committed > 0, "{}", w.name());
            } else {
                assert_eq!(rep.txn.committed, 0, "{}", w.name());
            }
            assert_eq!(rep.total_bytes, 12 * w.bytes_per_op(), "{}", w.name());
            let json = rep.to_json();
            assert!(json.contains(&format!("\"workload\": \"{}\"", w.name())));
            assert!(rep.to_text().contains("latency:"));
        }
    }

    #[test]
    fn cache_policy_and_warm_option_are_observable() {
        let mut cfg = BenchConfig::new(BenchWorkload::ReadRand4k, BenchTarget::Memory);
        cfg.total_blocks = 4096;
        cfg.iterations = 128;
        cfg.cache_blocks = 32;
        cfg.policy = CachePolicy::Lru;
        cfg.warm = false;
        let cold = run_memory(&cfg).unwrap();
        cfg.warm = true;
        let warm = run_memory(&cfg).unwrap();
        // Warm cache populates the small cache with the first 32 blocks of
        // the prepared file; hit rate is strictly higher than for a cold cache.
        assert!(warm.cache.hit_rate() > cold.cache.hit_rate());
        cfg.policy = CachePolicy::Clock;
        let clock = run_memory(&cfg).unwrap();
        assert!(clock.fsck_ok);
        cfg.policy = CachePolicy::Fifo;
        let fifo = run_memory(&cfg).unwrap();
        assert!(fifo.fsck_ok);
    }

    #[test]
    fn file_backed_benchmark_on_disposable_image() {
        let dir = std::env::temp_dir().join(format!("strata-bench-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("disk.img");
        let mut cfg = BenchConfig::new(BenchWorkload::WriteSeq4k, BenchTarget::File(path.clone()));
        cfg.total_blocks = 1024;
        cfg.iterations = 16;
        let rep = run_file(&cfg).unwrap();
        assert_eq!(rep.latency.count, 16);
        assert!(rep.fsck_ok, "{}", rep.fsck_summary);
        assert!(rep.device.flushes_by_tag[FlushTag::Commit.index()] >= 16);
        assert_eq!(
            rep.config.target.label(),
            format!("file:{}", path.display())
        );
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn fragmentation_reports_sensible_churn_metrics() {
        let rep = run_fragmentation(4096, 64).unwrap();
        assert_eq!(rep.total_blocks, 4096);
        assert!(rep.free_blocks > 0);
        assert!(rep.free_runs > 0);
        assert!(rep.fragmentation_index > 0.0);
        assert!(rep.largest_free_run > 0);
        assert!(rep.created_files > 0);
        // Churn may leave some files live at the end; cleanup deletes them all,
        // so the final image is almost entirely free.
        assert!(rep.deleted_files >= rep.created_files - rep.live_files);
        // Basic measurement invariants: every free block belongs to exactly one
        // run, so runs <= blocks and index >= 1.0 whenever anything is free.
        assert!(rep.free_runs <= rep.free_blocks);
        assert!(rep.fragmentation_index >= 1.0);
        assert!(rep.largest_free_run >= 1);
        let json = rep.to_json();
        assert!(json.contains("\"fragmentation_index\""));
    }

    #[test]
    fn environment_json_is_well_formed() {
        let env = BenchEnvironment::collect();
        let j = env.to_json();
        assert!(j.contains("\"os\":"));
        assert!(j.contains("\"crate_version\": \"0.1.0\""));
        assert!(j.contains("\"build\":"));
    }

    #[test]
    fn recovery_timing_experiment_replays_exact_count() {
        let rep = run_recovery(4096, Some(64), 4).unwrap();
        assert_eq!(rep.replayed_txns, 4);
        assert!(rep.recovery_ns > 0);
        assert!(rep.fsck_ok, "{}", rep.fsck_summary);
        assert!(rep.to_text().contains("recovery="));
        assert!(rep.to_json().contains("\"replayed_txns\": 4"));
        // Capacity and argument validation.
        assert!(run_recovery(4096, Some(8), 10).is_err());
        assert!(run_recovery(4096, Some(64), 0).is_err());
    }
}
