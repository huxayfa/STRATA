# Security Policy

## Scope

STRATA is an experimental userspace filesystem library and CLI operating on
disposable image files. Its security focus is **safe handling of untrusted
image data** (malformed superblocks, bitmaps, inodes, directories, journal
records) and **safe CLI handling of image paths**.

STRATA does **not** provide confidentiality or authenticity: CRC32C is an
integrity check against accidental corruption, not a MAC; `mode` bits are
stored but not enforced; file data is unencrypted and unchecksummed.

## Supported versions

| Version | Supported |
|---------|-----------|
| 0.1.x (format v1) | Current experimental release; no backported fixes |

## Reporting a vulnerability

Please use GitHub's private vulnerability reporting (Security → Report a
vulnerability) on `Jelvantrix/STRATA`, or open a confidential issue if private
reporting is unavailable. Include:

- affected commit/version and platform,
- the minimal malformed image or input (hex dump or generator script),
- reproduction command and observed vs. expected behavior,
- impact assessment (panic, out-of-bounds read/write, infinite loop, data loss).

**Do not attach real disks or sensitive data.** Generate a minimal synthetic
image instead.

We aim to acknowledge reports within 7 days and provide a fix or documented
mitigation before public disclosure. Reports about panics on malformed images,
integer overflow, unbounded allocation, or path handling are especially
welcome. See [`docs/threat-model.md`](docs/threat-model.md) for the modeled
trust boundary.
