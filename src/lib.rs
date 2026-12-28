//! # STRATA — an experimental transactional filesystem and storage engine
//!
//! STRATA is a userspace, single-writer filesystem written against an explicit
//! [`BlockDevice`] interface. It journals metadata with a physical redo journal
//! (data=ordered), checksums every metadata structure, supports deterministic
//! crash injection for every device operation, and ships a read-only
//! consistency checker plus reproducible benchmarks.
//!
//! The crate has **no runtime dependencies** and forbids `unsafe` code.
//!
//! ## Layers
//!
//! * [`device`] — block device trait, in-memory device, file-backed image, tracing.
//! * [`format`], [`inode`], [`dir`], [`journal`] — on-disk structures and codecs.
//! * [`cache`] — whole-block cache with LRU/FIFO/CLOCK policies and counters.
//! * [`meta`], [`alloc`] — transaction overlay and bitmap allocator.
//! * [`txn`], [`fs`] — transaction manager, journaling protocol, filesystem API.
//! * [`fsck`], [`inspect`] — offline consistency checker and layout explainer.
//! * [`crash`], [`workload`] — deterministic crash-injection harness and corpus.
//! * [`bench`] — reproducible benchmark harness.
//! * [`stats`] — run summaries and statistics helpers.
//!
//! See `docs/architecture.md` for the design and `docs/persistence-guarantees.md`
//! for exactly what an `Ok` from a mutating call means.

#![forbid(unsafe_code)]

pub mod alloc;
pub mod bench;
pub mod cache;
pub mod cli;
pub mod codec;
pub mod crash;
pub mod crc32c;
pub mod device;
pub mod differential;
pub mod dir;
pub mod error;
pub mod format;
pub mod fs;
pub mod fsck;
pub mod fuzz;
pub mod inode;
pub mod inspect;
pub mod journal;
pub mod meta;
pub mod model;
pub mod stats;
pub mod txn;
pub mod util;
pub mod workload;

pub use device::{Block, BlockDevice, BLOCK_SIZE};
pub use error::{Error, Result};
