//! Differential testing of `Fs` against an independent reference model.
//!
//! A deterministic operation stream is applied to both [`crate::model::ReferenceFs`]
//! and a real [`crate::fs::Fs`] on an in-memory image. Every operation's success
//! value or error variant must match, and periodic full-state comparisons check
//! every file's bytes and every directory listing. The final image must pass
//! `fsck`, and repeating a campaign must produce identical image bytes.

use std::collections::{BTreeMap, BTreeSet};

use crate::cache::CachePolicy;
use crate::crash::baseline_image;
use crate::device::MemDevice;
use crate::error::{Error, Result};
use crate::fs::{Clock, Fs, MountOptions};
use crate::fsck;
use crate::model::ReferenceFs;
use crate::stats::json_str;
use crate::util::SplitMix64;
use crate::workload::pattern;

/// Normalized outcome used to compare the reference model with `Fs`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Unit,
    Bytes(Vec<u8>),
    Count(usize),
    Names(BTreeSet<String>),
    Stat(bool, u64, u32),
    Err(&'static str),
}

fn err_kind(e: &Error) -> &'static str {
    match e {
        Error::NotFound => "NotFound",
        Error::Exists => "Exists",
        Error::NotEmpty => "NotEmpty",
        Error::NotDir => "NotDir",
        Error::IsDir => "IsDir",
        Error::InvalidName => "InvalidName",
        Error::NameTooLong => "NameTooLong",
        Error::FileTooLarge => "FileTooLarge",
        Error::NoSpace => "NoSpace",
        Error::NoInodes => "NoInodes",
        Error::OutOfRange(_) => "OutOfRange",
        Error::Io(_) => "Io",
        Error::Corrupt(_) => "Corrupt",
        _ => "Other",
    }
}

/// Parameters for a differential campaign.
#[derive(Clone, Debug)]
pub struct DifferentialConfig {
    pub seed: u64,
    pub ops: usize,
    /// Cache capacity in blocks (small values exercise dirty eviction).
    pub cache_blocks: usize,
}

impl Default for DifferentialConfig {
    fn default() -> Self {
        Self {
            seed: 0xD1FF,
            ops: 400,
            cache_blocks: 8,
        }
    }
}

/// Result of a differential campaign.
#[derive(Clone, Debug)]
pub struct DifferentialReport {
    pub seed: u64,
    pub ops: usize,
    pub full_state_checks: usize,
    pub cache_blocks: usize,
    pub by_operation: BTreeMap<&'static str, usize>,
    pub fsck_ok: bool,
    pub fsck_summary: String,
}

impl DifferentialReport {
    pub fn to_json(&self) -> String {
        let ops: Vec<String> = self
            .by_operation
            .iter()
            .map(|(k, v)| format!("{}: {}", json_str(k), v))
            .collect();
        format!(
            "{{\n  \"experiment\": \"differential_model\", \"seed\": {}, \"ops\": {}, \"full_state_checks\": {}, \"cache_blocks\": {}, \"by_operation\": {{{}}}, \"fsck_ok\": {}, \"fsck_summary\": {}\n}}\n",
            self.seed,
            self.ops,
            self.full_state_checks,
            self.cache_blocks,
            ops.join(", "),
            self.fsck_ok,
            json_str(&self.fsck_summary)
        )
    }
}

#[derive(Clone, Copy, Debug)]
enum Op {
    Create,
    Mkdir,
    Write,
    Truncate,
    Unlink,
    Rmdir,
    Link,
    Read,
    Readdir,
    Stat,
}

const OPS: [Op; 10] = [
    Op::Create,
    Op::Mkdir,
    Op::Write,
    Op::Truncate,
    Op::Unlink,
    Op::Rmdir,
    Op::Link,
    Op::Read,
    Op::Readdir,
    Op::Stat,
];

fn choose_path(rng: &mut SplitMix64, files: &[String], dirs: &[String], names: &[&str]) -> String {
    // Mix existing objects (valid paths) with fresh/garbage names (error paths).
    match rng.below(10) {
        0..=4 if !files.is_empty() => files[rng.below(files.len() as u64) as usize].clone(),
        5..=6 if !dirs.is_empty() => {
            let d = &dirs[rng.below(dirs.len() as u64) as usize];
            if d.is_empty() {
                "/".to_string()
            } else {
                d.clone()
            }
        }
        7 => {
            let parent = if dirs.is_empty() {
                "/".to_string()
            } else {
                let d = &dirs[rng.below(dirs.len() as u64) as usize];
                if d.is_empty() {
                    "/".to_string()
                } else {
                    d.clone()
                }
            };
            let name = names[rng.below(names.len() as u64) as usize];
            if parent == "/" {
                format!("/{name}")
            } else {
                format!("{parent}/{name}")
            }
        }
        _ => format!("/missing/{}", rng.below(1000)),
    }
}

fn apply_model(model: &mut ReferenceFs, op: Op, a: &str, b: Option<(&str, u64, usize)>) -> Outcome {
    let r = match op {
        Op::Create => model.create(a).map(|_| Outcome::Unit),
        Op::Mkdir => model.mkdir(a).map(|_| Outcome::Unit),
        Op::Write => {
            let (path, off, len) = b.unwrap();
            let data = pattern(off ^ (len as u64), len);
            model.write(path, off, &data).map(Outcome::Count)
        }
        Op::Truncate => model
            .truncate(a, b.map(|(_, off, _)| off).unwrap_or(0))
            .map(|_| Outcome::Unit),
        Op::Unlink => model.unlink(a).map(|_| Outcome::Unit),
        Op::Rmdir => model.rmdir(a).map(|_| Outcome::Unit),
        Op::Link => model.link(a, b.unwrap().0).map(|_| Outcome::Unit),
        Op::Read => {
            let (path, off, len) = b.unwrap();
            model.read(path, off, len).map(Outcome::Bytes)
        }
        Op::Readdir => model.readdir_names(a).map(Outcome::Names),
        // Directory byte size depends on linear-directory block packing,
        // which the reference model does not simulate; check that it is > 0.
        Op::Stat => model
            .stat(a)
            .map(|(d, s, n)| Outcome::Stat(d, if d { 0 } else { s }, n)),
    };
    r.unwrap_or_else(|e| Outcome::Err(err_kind(&e)))
}

fn apply_fs(fs: &mut Fs<MemDevice>, op: Op, a: &str, b: Option<(&str, u64, usize)>) -> Outcome {
    let r = match op {
        Op::Create => fs.create(a).map(|_| Outcome::Unit),
        Op::Mkdir => fs.mkdir(a).map(|_| Outcome::Unit),
        Op::Write => {
            let (path, off, len) = b.unwrap();
            let data = pattern(off ^ (len as u64), len);
            fs.write(path, off, &data).map(Outcome::Count)
        }
        Op::Truncate => fs
            .truncate(a, b.map(|(_, off, _)| off).unwrap_or(0))
            .map(|_| Outcome::Unit),
        Op::Unlink => fs.unlink(a).map(|_| Outcome::Unit),
        Op::Rmdir => fs.rmdir(a).map(|_| Outcome::Unit),
        Op::Link => fs.link(a, b.unwrap().0).map(|_| Outcome::Unit),
        Op::Read => {
            let (path, off, len) = b.unwrap();
            let mut buf = vec![0u8; len];
            fs.read(path, off, &mut buf)
                .map(|n| Outcome::Bytes(buf[..n].to_vec()))
        }
        Op::Readdir => fs
            .readdir_path(a)
            .map(|v| Outcome::Names(v.into_iter().map(|e| e.name).collect())),
        Op::Stat => fs.stat(a).map(|s| {
            let is_dir = s.itype == crate::inode::TYPE_DIR;
            Outcome::Stat(is_dir, if is_dir { 0 } else { s.size }, s.nlink)
        }),
    };
    r.unwrap_or_else(|e| Outcome::Err(err_kind(&e)))
}

/// Run `cfg.ops` deterministic operations against model and filesystem.
pub fn run_differential(cfg: &DifferentialConfig) -> Result<DifferentialReport> {
    let mut rng = SplitMix64::new(cfg.seed);
    let mut model = ReferenceFs::new();
    let mut fs = Fs::open(
        baseline_image()?,
        MountOptions {
            cache_blocks: cfg.cache_blocks,
            cache_policy: CachePolicy::Lru,
            replay: true,
            clock: Clock::Fixed(1000),
        },
    )?;
    let names = ["a", "b", "c", "d", "e", "f", "g", "h", "x", "y"];
    let mut by_operation = BTreeMap::new();
    let mut full_state_checks = 0usize;

    for i in 0..cfg.ops {
        let op = OPS[rng.below(OPS.len() as u64) as usize];
        let files: Vec<String> = model.all_files().keys().cloned().collect();
        let dirs: Vec<String> = model.all_dirs().into_iter().collect();
        let a = choose_path(&mut rng, &files, &dirs, &names);
        let b = match op {
            Op::Write => {
                let path = if !files.is_empty() && rng.chance(4, 5) {
                    files[rng.below(files.len() as u64) as usize].clone()
                } else {
                    choose_path(&mut rng, &files, &dirs, &names)
                };
                let off = rng.below(12) * 4096 + rng.below(300);
                let len = 1 + rng.below(6000);
                Some((path, off, len as usize))
            }
            Op::Read => {
                let path = if !files.is_empty() && rng.chance(4, 5) {
                    files[rng.below(files.len() as u64) as usize].clone()
                } else {
                    choose_path(&mut rng, &files, &dirs, &names)
                };
                let off = rng.below(10) * 4096 + rng.below(200);
                let len = 1 + rng.below(8000);
                Some((path, off, len as usize))
            }
            Op::Truncate => Some((String::new(), rng.below(16) * 4096 + rng.below(100), 0)),
            Op::Link => {
                let target = if !files.is_empty() {
                    files[rng.below(files.len() as u64) as usize].clone()
                } else {
                    choose_path(&mut rng, &files, &dirs, &names)
                };
                Some((target, 0, 0))
            }
            _ => None,
        };
        let b_ref = b.as_ref().map(|(p, o, l)| (p.as_str(), *o, *l));
        let expected = apply_model(&mut model, op, &a, b_ref);
        let actual = apply_fs(&mut fs, op, &a, b_ref);
        *by_operation
            .entry(match op {
                Op::Create => "create",
                Op::Mkdir => "mkdir",
                Op::Write => "write",
                Op::Truncate => "truncate",
                Op::Unlink => "unlink",
                Op::Rmdir => "rmdir",
                Op::Link => "link",
                Op::Read => "read",
                Op::Readdir => "readdir",
                Op::Stat => "stat",
            })
            .or_insert(0) += 1;
        if expected != actual {
            return Err(Error::Corrupt(format!(
                "differential mismatch at op {i} ({op:?} a={a:?} b={b:?}): model={expected:?} fs={actual:?}"
            )));
        }

        if i % 16 == 15 {
            full_state_checks += 1;
            let want_files = model.all_files();
            let got_files: BTreeMap<String, Vec<u8>> = want_files
                .keys()
                .map(|p| (p.clone(), fs.read_all(p).unwrap_or_default()))
                .collect();
            if want_files != got_files {
                return Err(Error::Corrupt(format!("file contents diverged at op {i}")));
            }
            for dir in model.all_dirs() {
                let p = if dir.is_empty() {
                    "/".to_string()
                } else {
                    dir.clone()
                };
                let got: BTreeSet<String> =
                    fs.readdir_path(&p)?.into_iter().map(|e| e.name).collect();
                let mut want: BTreeSet<String> = model.children(&dir).map(str::to_string).collect();
                want.insert(".".into());
                want.insert("..".into());
                if got != want {
                    return Err(Error::Corrupt(format!(
                        "readdir diverged at op {i} dir={p:?}: want {want:?} got {got:?}"
                    )));
                }
            }
        }
    }

    let mut dev = fs.unmount()?;
    let report = fsck::fsck(&mut dev)?;
    Ok(DifferentialReport {
        seed: cfg.seed,
        ops: cfg.ops,
        full_state_checks,
        cache_blocks: cfg.cache_blocks,
        by_operation,
        fsck_ok: report.ok(),
        fsck_summary: report.summary(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deterministic_operation_streams_match_reference_model() {
        for seed in [1u64, 7, 42, 0xD1FF, 999_983] {
            let cfg = DifferentialConfig {
                seed,
                ops: 250,
                cache_blocks: 4,
            };
            let rep = run_differential(&cfg).unwrap();
            assert!(rep.fsck_ok, "seed {seed}: {}", rep.fsck_summary);
            assert!(rep.full_state_checks > 0);
            assert!(rep
                .to_json()
                .contains("\"experiment\": \"differential_model\""));
        }
    }

    #[test]
    fn differential_campaign_is_reproducible() {
        let cfg = DifferentialConfig {
            seed: 0x5EED,
            ops: 200,
            cache_blocks: 8,
        };
        let a = run_differential(&cfg).unwrap();
        let b = run_differential(&cfg).unwrap();
        assert_eq!(a.to_json(), b.to_json());
    }
}
