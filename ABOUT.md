# STRATA — Transactional Filesystem and Storage Engine

> An experimental filesystem focused on metadata integrity, crash consistency, and observable I/O behavior.

**Domain:** Storage systems  
**Status:** Proposed research project  
**Project number:** 09 of 10

## About

STRATA explores the boundary between file operations and persistent media. It begins with a block-device model and a small on-disk format, then adds allocation, metadata, caching, and a documented crash-recovery strategy.

## Core subsystems

- A block-device abstraction backed initially by a file or emulator image.
- An on-disk layout with explicit superblock, inode or object metadata, and allocation maps.
- A journaling or copy-on-write transaction design with documented ordering guarantees.
- A page or block cache with measurable eviction and writeback behavior.
- A mount, consistency-check, and recovery path.
- A crash-injection harness that interrupts writes at controlled persistence points.

## Engineering approach

Build the system incrementally from explicit interfaces and testable components. Keep the first version runnable in a simulator or emulator where practical. Document the target architecture, assumptions, invariants, failure modes, and known limitations. Prefer small measurable milestones over broad feature claims.

## Validation goals

- Filesystem consistency after injected crashes.
- Read/write throughput and latency across workload types.
- Metadata-operation cost and cache hit rate.
- Space overhead, fragmentation, and recovery time.

## Initial implementation direction

Use C or Rust for low-level components where appropriate, with Python or shell scripts only for test harnesses, tooling, and reproducible experiments. Keep hardware-specific code behind narrow interfaces. Add unit tests, integration tests, fault-injection tests, and benchmark scripts alongside each subsystem. Select the exact language, target, and build system after writing the first architecture note.

## Scope and limitations

Experimental storage software. Run tests only on disposable images; do not point early versions at valuable data or production disks.

## Suggested repository structure

```text
strata/
├── ABOUT.md
├── docs/          # architecture, design decisions, threat/failure models
├── src/           # implementation
├── tests/         # unit, integration, and fault-injection tests
├── tools/         # build, debug, and experiment tooling
├── benchmarks/    # reproducible performance experiments
└── experiments/  # dated results and research notes
```

## First milestone

1. Write a one-page architecture note that defines the target, interfaces, invariants, and non-goals.
2. Build the smallest end-to-end vertical slice in a simulator or emulator.
3. Add automated tests for normal operation and at least one failure mode.
4. Publish reproducible build and test instructions with measured baseline results.

---

This document describes a project proposal. Capabilities should only be added to the resume after they have been implemented, tested, and supported by evidence.
