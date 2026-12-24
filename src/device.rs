//! Block-device abstraction and its implementations.
//!
//! STRATA only ever talks to storage through [`BlockDevice`]. Hardware-specific
//! behavior is confined to concrete implementations (`MemDevice`, `FileDevice`,
//! `TracingDevice`, and the crash harness's `RecordingDevice`).
//!
//! Semantics that every implementation must honour:
//!
//! * Block size is fixed at [`BLOCK_SIZE`] (4096) bytes.
//! * `write_block` returning `Ok` means the device accepted the write, **not**
//!   that it is durable. Only a successful `flush` makes prior writes durable.
//! * `flush` is a barrier: after it returns `Ok`, all writes issued before it
//!   can no longer be lost or reordered by the device (in the absence of
//!   hardware that violates its own flush contract).
//! * Crash atomicity of a single block write is **not** promised; the crash
//!   harness models torn writes explicitly.

use crate::error::{Error, Result};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

/// Logical block size in bytes.
pub const BLOCK_SIZE: usize = 4096;

/// A single logical block.
pub type Block = [u8; BLOCK_SIZE];

/// Label attached to a flush barrier. Purely diagnostic: it names which
/// protocol barrier issued the flush and never changes device behavior.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FlushTag {
    /// Data blocks written to home locations before a metadata commit.
    Data,
    /// Journal record (descriptor, data, commit) — the commit point.
    Commit,
    /// Home metadata checkpoint after the commit point.
    Checkpoint,
    /// Journal superblock reset after a completed checkpoint.
    JournalReset,
    /// Explicit `sync` / cache flush outside a transaction.
    Sync,
    /// Clean unmount.
    Unmount,
    /// Direct/manual flush (format, tests).
    Manual,
}

impl FlushTag {
    pub const ALL: [FlushTag; 7] = [
        FlushTag::Data,
        FlushTag::Commit,
        FlushTag::Checkpoint,
        FlushTag::JournalReset,
        FlushTag::Sync,
        FlushTag::Unmount,
        FlushTag::Manual,
    ];

    pub fn name(self) -> &'static str {
        match self {
            FlushTag::Data => "data",
            FlushTag::Commit => "commit",
            FlushTag::Checkpoint => "checkpoint",
            FlushTag::JournalReset => "journal_reset",
            FlushTag::Sync => "sync",
            FlushTag::Unmount => "unmount",
            FlushTag::Manual => "manual",
        }
    }

    /// Array index of this tag in [`DeviceCounters::flushes_by_tag`].
    pub fn index(self) -> usize {
        match self {
            FlushTag::Data => 0,
            FlushTag::Commit => 1,
            FlushTag::Checkpoint => 2,
            FlushTag::JournalReset => 3,
            FlushTag::Sync => 4,
            FlushTag::Unmount => 5,
            FlushTag::Manual => 6,
        }
    }
}

/// I/O counters maintained by every device implementation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeviceCounters {
    pub reads: u64,
    pub writes: u64,
    pub flushes: u64,
    pub bytes_read: u64,
    pub bytes_written: u64,
    pub flushes_by_tag: [u64; 7],
}

impl DeviceCounters {
    pub fn record_read(&mut self) {
        self.reads += 1;
        self.bytes_read += BLOCK_SIZE as u64;
    }

    pub fn record_write(&mut self) {
        self.writes += 1;
        self.bytes_written += BLOCK_SIZE as u64;
    }

    pub fn record_flush(&mut self, tag: FlushTag) {
        self.flushes += 1;
        self.flushes_by_tag[tag.index()] += 1;
    }

    pub fn flushes_of(&self, tag: FlushTag) -> u64 {
        self.flushes_by_tag[tag.index()]
    }
}

/// The storage interface the filesystem is written against.
pub trait BlockDevice {
    /// Number of logical blocks in the device.
    fn block_count(&self) -> u64;

    /// Read the block at `lba` into `buf`.
    fn read_block(&mut self, lba: u64, buf: &mut Block) -> Result<()>;

    /// Write `data` to the block at `lba`.
    fn write_block(&mut self, lba: u64, data: &Block) -> Result<()>;

    /// Flush barrier; see module docs.
    fn flush(&mut self, tag: FlushTag) -> Result<()>;

    /// Cumulative counters for this device.
    fn counters(&self) -> DeviceCounters;

    /// Logical block size (always [`BLOCK_SIZE`] for STRATA).
    fn block_size(&self) -> u32 {
        BLOCK_SIZE as u32
    }

    /// Check an LBA against the geometry, returning `Error::OutOfRange`.
    fn check_lba(&self, lba: u64) -> Result<u64> {
        if lba < self.block_count() {
            Ok(lba)
        } else {
            Err(Error::OutOfRange(format!(
                "block {lba} outside device of {} blocks",
                self.block_count()
            )))
        }
    }
}

/// In-memory block device. Used by tests, the crash harness and benchmarks.
#[derive(Clone)]
pub struct MemDevice {
    data: Vec<u8>,
    counters: DeviceCounters,
}

impl PartialEq for MemDevice {
    /// Images compare equal when their raw bytes match; counters are ignored.
    fn eq(&self, other: &Self) -> bool {
        self.data == other.data
    }
}

impl Eq for MemDevice {}

impl MemDevice {
    /// Create a zero-filled device with `block_count` blocks.
    pub fn new(block_count: u64) -> Result<Self> {
        let bytes = usize::try_from(block_count)
            .ok()
            .and_then(|b| b.checked_mul(BLOCK_SIZE))
            .ok_or_else(|| {
                Error::OutOfRange(format!("device of {block_count} blocks too large"))
            })?;
        let data = vec![0u8; bytes];
        Ok(Self {
            data,
            counters: DeviceCounters::default(),
        })
    }

    /// Wrap existing bytes as a device. Length must be a nonzero multiple of the block size.
    pub fn from_bytes(data: Vec<u8>) -> Result<Self> {
        if data.is_empty() || data.len() % BLOCK_SIZE != 0 {
            return Err(Error::OutOfRange(format!(
                "device image length {} is not a positive multiple of {BLOCK_SIZE}",
                data.len()
            )));
        }
        Ok(Self {
            data,
            counters: DeviceCounters::default(),
        })
    }

    /// Borrow the raw image bytes.
    pub fn as_bytes(&self) -> &[u8] {
        &self.data
    }

    /// Copy out the raw image bytes.
    pub fn to_bytes(&self) -> Vec<u8> {
        self.data.clone()
    }

    pub fn block_count_usize(&self) -> usize {
        self.data.len() / BLOCK_SIZE
    }

    fn offset(&self, lba: u64) -> Result<usize> {
        let lba = self.check_lba(lba)?;
        usize::try_from(lba)
            .ok()
            .and_then(|l| l.checked_mul(BLOCK_SIZE))
            .ok_or_else(|| Error::OutOfRange(format!("block {lba} offset overflow")))
    }
}

impl BlockDevice for MemDevice {
    fn block_count(&self) -> u64 {
        (self.data.len() / BLOCK_SIZE) as u64
    }

    fn read_block(&mut self, lba: u64, buf: &mut Block) -> Result<()> {
        let off = self.offset(lba)?;
        buf.copy_from_slice(&self.data[off..off + BLOCK_SIZE]);
        self.counters.record_read();
        Ok(())
    }

    fn write_block(&mut self, lba: u64, data: &Block) -> Result<()> {
        let off = self.offset(lba)?;
        self.data[off..off + BLOCK_SIZE].copy_from_slice(data);
        self.counters.record_write();
        Ok(())
    }

    fn flush(&mut self, tag: FlushTag) -> Result<()> {
        self.counters.record_flush(tag);
        Ok(())
    }

    fn counters(&self) -> DeviceCounters {
        self.counters.clone()
    }
}

/// File-backed block device: a single raw image file of `block_count * 4096` bytes.
///
/// `flush` calls `File::sync_data`. The host filesystem and drive still sit
/// below this device: STRATA's guarantees are only as strong as the platform's
/// `fsync` implementation and the drive's cache-flush honesty.
pub struct FileDevice {
    file: File,
    block_count: u64,
    writable: bool,
    counters: DeviceCounters,
}

impl FileDevice {
    /// Create (or truncate) a raw image file of `block_count` blocks.
    pub fn create(path: &Path, block_count: u64) -> Result<Self> {
        if block_count == 0 {
            return Err(Error::OutOfRange(
                "image must have at least one block".into(),
            ));
        }
        let size = block_count
            .checked_mul(BLOCK_SIZE as u64)
            .ok_or_else(|| Error::OutOfRange("image size overflow".into()))?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)?;
        file.set_len(size)?;
        file.sync_all()?;
        Ok(Self {
            file,
            block_count,
            writable: true,
            counters: DeviceCounters::default(),
        })
    }

    /// Open an existing image file. `writable = false` gives read-only device semantics.
    pub fn open(path: &Path, writable: bool) -> Result<Self> {
        let file = OpenOptions::new().read(true).write(writable).open(path)?;
        let len = file.metadata()?.len();
        if len == 0 || len % BLOCK_SIZE as u64 != 0 {
            return Err(Error::OutOfRange(format!(
                "image length {len} is not a positive multiple of {BLOCK_SIZE}"
            )));
        }
        Ok(Self {
            file,
            block_count: len / BLOCK_SIZE as u64,
            writable,
            counters: DeviceCounters::default(),
        })
    }
}

impl BlockDevice for FileDevice {
    fn block_count(&self) -> u64 {
        self.block_count
    }

    fn read_block(&mut self, lba: u64, buf: &mut Block) -> Result<()> {
        let lba = self.check_lba(lba)?;
        self.file.seek(SeekFrom::Start(lba * BLOCK_SIZE as u64))?;
        self.file.read_exact(buf)?;
        self.counters.record_read();
        Ok(())
    }

    fn write_block(&mut self, lba: u64, data: &Block) -> Result<()> {
        if !self.writable {
            return Err(Error::Io("device opened read-only".into()));
        }
        let lba = self.check_lba(lba)?;
        self.file.seek(SeekFrom::Start(lba * BLOCK_SIZE as u64))?;
        self.file.write_all(data)?;
        self.counters.record_write();
        Ok(())
    }

    fn flush(&mut self, tag: FlushTag) -> Result<()> {
        if self.writable {
            self.file.sync_data()?;
        }
        self.counters.record_flush(tag);
        Ok(())
    }

    fn counters(&self) -> DeviceCounters {
        self.counters.clone()
    }
}

/// Device wrapper that records a human-readable trace of every operation.
/// Used for optional I/O tracing (`STRATA_TRACE=1` in the CLI) and tests.
pub struct TracingDevice<D: BlockDevice> {
    inner: D,
    trace: Vec<String>,
    echo: bool,
}

impl<D: BlockDevice> TracingDevice<D> {
    pub fn new(inner: D, echo: bool) -> Self {
        Self {
            inner,
            trace: Vec::new(),
            echo,
        }
    }

    pub fn into_inner(self) -> D {
        self.inner
    }

    pub fn trace(&self) -> &[String] {
        &self.trace
    }

    fn push(&mut self, line: String) {
        if self.echo {
            eprintln!("[strata-trace] {line}");
        }
        self.trace.push(line);
    }
}

impl<D: BlockDevice> BlockDevice for TracingDevice<D> {
    fn block_count(&self) -> u64 {
        self.inner.block_count()
    }

    fn read_block(&mut self, lba: u64, buf: &mut Block) -> Result<()> {
        let r = self.inner.read_block(lba, buf);
        self.push(format!("R {lba} {}", if r.is_ok() { "ok" } else { "err" }));
        r
    }

    fn write_block(&mut self, lba: u64, data: &Block) -> Result<()> {
        let r = self.inner.write_block(lba, data);
        self.push(format!("W {lba} {}", if r.is_ok() { "ok" } else { "err" }));
        r
    }

    fn flush(&mut self, tag: FlushTag) -> Result<()> {
        let r = self.inner.flush(tag);
        self.push(format!("F {}", tag.name()));
        r
    }

    fn counters(&self) -> DeviceCounters {
        self.inner.counters()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mem_device_geometry_and_bounds() {
        let mut dev = MemDevice::new(8).unwrap();
        assert_eq!(dev.block_count(), 8);
        assert_eq!(dev.block_size(), 4096);
        let mut buf = [0u8; BLOCK_SIZE];
        assert!(matches!(
            dev.read_block(8, &mut buf),
            Err(Error::OutOfRange(_))
        ));
        assert!(matches!(
            dev.write_block(99, &[0u8; BLOCK_SIZE]),
            Err(Error::OutOfRange(_))
        ));
    }

    #[test]
    fn mem_device_read_write_roundtrip() {
        let mut dev = MemDevice::new(4).unwrap();
        let mut w = [0u8; BLOCK_SIZE];
        for (i, b) in w.iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }
        dev.write_block(2, &w).unwrap();
        let mut r = [0u8; BLOCK_SIZE];
        dev.read_block(2, &mut r).unwrap();
        assert_eq!(r, w);
        dev.read_block(1, &mut r).unwrap();
        assert_eq!(r, [0u8; BLOCK_SIZE]);
        let c = dev.counters();
        assert_eq!(c.writes, 1);
        assert_eq!(c.reads, 2);
        assert_eq!(c.bytes_written, 4096);
        assert_eq!(c.bytes_read, 8192);
    }

    #[test]
    fn mem_device_counters_track_flush_tags() {
        let mut dev = MemDevice::new(2).unwrap();
        dev.flush(FlushTag::Commit).unwrap();
        dev.flush(FlushTag::Data).unwrap();
        dev.flush(FlushTag::Commit).unwrap();
        let c = dev.counters();
        assert_eq!(c.flushes, 3);
        assert_eq!(c.flushes_of(FlushTag::Commit), 2);
        assert_eq!(c.flushes_of(FlushTag::Data), 1);
        assert_eq!(c.flushes_of(FlushTag::Checkpoint), 0);
    }

    #[test]
    fn mem_device_from_bytes_rejects_bad_sizes() {
        assert!(MemDevice::from_bytes(vec![]).is_err());
        assert!(MemDevice::from_bytes(vec![0u8; 4095]).is_err());
        assert!(MemDevice::from_bytes(vec![0u8; 4097]).is_err());
        assert!(MemDevice::from_bytes(vec![0u8; 8192]).is_ok());
    }

    #[test]
    fn file_device_roundtrip_and_readonly() {
        let dir = std::env::temp_dir().join(format!("strata-dev-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("disk.img");
        {
            let mut dev = FileDevice::create(&path, 8).unwrap();
            let mut w = [0u8; BLOCK_SIZE];
            w[0] = 0xAB;
            w[4095] = 0xCD;
            dev.write_block(7, &w).unwrap();
            dev.flush(FlushTag::Manual).unwrap();
            let mut r = [0u8; BLOCK_SIZE];
            dev.read_block(7, &mut r).unwrap();
            assert_eq!(r, w);
            assert_eq!(dev.counters().writes, 1);
            assert_eq!(dev.counters().flushes, 1);
        }
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 8 * 4096);
        {
            let mut ro = FileDevice::open(&path, false).unwrap();
            let mut r = [0u8; BLOCK_SIZE];
            ro.read_block(7, &mut r).unwrap();
            assert_eq!(r[4095], 0xCD);
            assert!(matches!(
                ro.write_block(0, &[0u8; BLOCK_SIZE]),
                Err(Error::Io(_))
            ));
            // Flush on a read-only device is a no-op, not an error.
            ro.flush(FlushTag::Manual).unwrap();
        }
        assert!(FileDevice::open(&dir.join("missing.img"), true).is_err());
        // Bad-size file rejected.
        std::fs::write(dir.join("bad.img"), vec![0u8; 100]).unwrap();
        assert!(FileDevice::open(&dir.join("bad.img"), true).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn tracing_device_records_ops_and_forwards() {
        let mut t = TracingDevice::new(MemDevice::new(4).unwrap(), false);
        t.write_block(1, &[7u8; BLOCK_SIZE]).unwrap();
        t.flush(FlushTag::Commit).unwrap();
        let mut b = [0u8; BLOCK_SIZE];
        t.read_block(1, &mut b).unwrap();
        assert_eq!(b, [7u8; BLOCK_SIZE]);
        t.read_block(99, &mut b).unwrap_err();
        let trace = t.trace().to_vec();
        assert_eq!(trace, vec!["W 1 ok", "F commit", "R 1 ok", "R 99 err"]);
        assert_eq!(t.counters().writes, 1);
        let inner = t.into_inner();
        assert_eq!(inner.counters().reads, 1);
    }
}
