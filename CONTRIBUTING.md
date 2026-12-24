# Contributing to STRATA

Thanks for your interest. STRATA is a research filesystem where correctness and
reproducible evidence take priority over features.

## Ground rules

- **Disposable images only.** Never run tests, tools or benchmarks against a
  production disk or a file containing valuable data.
- `cargo fmt --all`, `cargo clippy --all-targets -- -D warnings`, and
  `cargo test` must pass. `#![forbid(unsafe_code)]` and zero runtime
  dependencies are project invariants.
- Every new on-disk structure needs a documented byte map in
  `docs/on-disk-format.md`, a CRC or strict structural validation, and codec
  tests with malformed inputs.
- Every transaction or recovery change needs crash-harness cases covering the
  new operation sequence and updated guarantees in
  `docs/persistence-guarantees.md` / `docs/transaction-model.md`.
- Every benchmark claim must include a reproducible command and raw JSON under
  `experiments/results/`; never present emulator numbers as hardware results.

## Workflow

1. Open an issue describing the design change or bug, with reproduction steps
   for correctness bugs (image geometry, workload, crash model and cut).
2. Keep changes incremental and runnable at each commit.
3. Add unit/integration tests for the behavior, including boundary conditions
   and malformed-image cases.
4. Update the relevant docs and `docs/milestones.md` with tests actually run.
5. Run `tools/verify.sh` and, for performance changes, `tools/run-benchmarks.sh`.
6. Submit a pull request with a concise summary, exact test results, and any
   known limitations.

## Coding style

- Rust 2021, std only; no `unwrap()`/`expect()` in library code paths that
  handle untrusted input (tests may use them).
- Checked integer arithmetic for all on-disk geometry and offset calculations.
- Explicit `Error` variants; never panic on malformed images.
- Keep hardware-specific behavior behind `BlockDevice`.

See [`docs/architecture.md`](docs/architecture.md) and
[`docs/design-decisions.md`](docs/design-decisions.md) before proposing a
subsystem change.
