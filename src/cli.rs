//! Minimal in-tree command-line argument parsing and tracing setup.
//!
//! STRATA has no runtime dependencies, so the CLI uses a small deterministic
//! parser. Options taking a value are listed explicitly (`--name value` or
//! `--name=value`), boolean flags never consume a following positional, and
//! unknown options are rejected rather than silently ignored.

use crate::cache::CachePolicy;
use crate::device::{BlockDevice, TracingDevice};
use crate::error::{Error, Result};

/// Options that consume one following argument.
const VALUE_OPTS: &[&str] = &[
    "blocks",
    "size-mib",
    "journal-blocks",
    "inode-count",
    "label",
    "uuid",
    "created-secs",
    "cache-blocks",
    "policy",
    "out",
    "workload",
    "target",
    "iterations",
    "torn-lengths",
    "reorder-seeds",
    "cut1",
    "cut2",
    "seed",
    "total-blocks",
    "pending-txns",
    "max-failures",
];

/// Boolean flags (never consume the next argument).
const BOOL_OPTS: &[&str] = &[
    "force",
    "json",
    "ordered-suffix-loss",
    "warm",
    "help",
    "trace",
];

/// Parsed command line.
#[derive(Clone, Debug, Default)]
pub struct Args {
    options: Vec<(String, Option<String>)>,
    positionals: Vec<String>,
}

impl Args {
    /// Last value of `--name` (or `Some("1")` for a bare boolean flag).
    pub fn flag(&self, name: &str) -> Option<&str> {
        self.options
            .iter()
            .rev()
            .find(|(k, _)| k == name)
            .and_then(|(_, v)| v.as_deref())
    }

    pub fn has(&self, name: &str) -> bool {
        self.options.iter().any(|(k, _)| k == name)
    }

    pub fn u64(&self, name: &str) -> Result<Option<u64>> {
        match self.flag(name) {
            None => Ok(None),
            Some(v) => v.parse::<u64>().map(Some).map_err(|_| {
                Error::InvalidArgument(format!("--{name} expects an integer, got {v:?}"))
            }),
        }
    }

    pub fn usize(&self, name: &str) -> Result<Option<usize>> {
        match self.flag(name) {
            None => Ok(None),
            Some(v) => v.parse::<usize>().map(Some).map_err(|_| {
                Error::InvalidArgument(format!("--{name} expects an integer, got {v:?}"))
            }),
        }
    }

    pub fn pos(&self, i: usize) -> Option<&str> {
        self.positionals.get(i).map(|s| s.as_str())
    }

    pub fn require_pos(&self, i: usize, what: &str) -> Result<&str> {
        self.pos(i).ok_or_else(|| {
            Error::InvalidArgument(format!("missing {what} (positional argument {})", i + 1))
        })
    }

    pub fn positional(&self) -> &[String] {
        &self.positionals
    }
}

/// Parse `argv` (excluding the program name).
pub fn parse<I: IntoIterator<Item = String>>(argv: I) -> Result<Args> {
    let mut args = Args::default();
    let mut it = argv.into_iter();
    while let Some(a) = it.next() {
        if let Some(rest) = a.strip_prefix("--") {
            if rest.is_empty() {
                return Err(Error::InvalidArgument("empty long option".into()));
            }
            if let Some((k, v)) = rest.split_once('=') {
                if !VALUE_OPTS.contains(&k) && !BOOL_OPTS.contains(&k) {
                    return Err(Error::InvalidArgument(format!("unknown option --{k}")));
                }
                args.options.push((k.to_string(), Some(v.to_string())));
            } else if VALUE_OPTS.contains(&rest) {
                let v = it.next().ok_or_else(|| {
                    Error::InvalidArgument(format!("option --{rest} requires a value"))
                })?;
                if v.starts_with("--") {
                    return Err(Error::InvalidArgument(format!(
                        "option --{rest} requires a value, found --{v}"
                    )));
                }
                args.options.push((rest.to_string(), Some(v)));
            } else if BOOL_OPTS.contains(&rest) {
                args.options.push((rest.to_string(), Some("1".to_string())));
            } else {
                return Err(Error::InvalidArgument(format!("unknown option --{rest}")));
            }
        } else if a.starts_with('-') && a.len() > 1 {
            return Err(Error::InvalidArgument(format!(
                "unexpected short option {a:?}; use --help"
            )));
        } else {
            args.positionals.push(a);
        }
    }
    Ok(args)
}

/// Parse a cache policy name.
pub fn parse_policy(s: &str) -> Result<CachePolicy> {
    CachePolicy::parse(s).ok_or_else(|| {
        Error::InvalidArgument(format!("unknown cache policy {s:?} (lru, fifo, clock)"))
    })
}

/// Parse a comma-separated list of non-negative integers (`""` yields empty).
pub fn parse_usize_list(s: &str) -> Result<Vec<usize>> {
    if s.trim().is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for part in s.split(',') {
        let v = part.trim().parse::<usize>().map_err(|_| {
            Error::InvalidArgument(format!("invalid integer {part:?} in list {s:?}"))
        })?;
        out.push(v);
    }
    Ok(out)
}

/// Wrap `dev` in a tracing device when `STRATA_TRACE=1` (or `true`).
pub fn maybe_trace<D: BlockDevice>(dev: D) -> TracingDevice<D> {
    let on = std::env::var("STRATA_TRACE")
        .map(|v| matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
        .unwrap_or(false);
    TracingDevice::new(dev, on)
}

/// Parse an optional 32-hex-character UUID, or generate one from time when
/// `--uuid auto` (or omitted) is used.
pub fn parse_uuid(s: &str) -> Result<[u8; 16]> {
    if s.eq_ignore_ascii_case("auto") {
        let mut rng = crate::util::SplitMix64::new(crate::util::now_nanos() as u64);
        return Ok(crate::util::uuid_from_rng(&mut rng));
    }
    let clean: String = s.chars().filter(|c| *c != '-').collect();
    if clean.len() != 32 {
        return Err(Error::InvalidArgument(
            "uuid must be 32 hex digits or 'auto'".into(),
        ));
    }
    let mut out = [0u8; 16];
    for i in 0..16 {
        out[i] = u8::from_str_radix(&clean[i * 2..i * 2 + 2], 16)
            .map_err(|_| Error::InvalidArgument(format!("uuid {s:?} is not hexadecimal")))?;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_options_and_positionals() {
        let a = parse(
            [
                "format",
                "/tmp/x.img",
                "--blocks=1024",
                "--label",
                "my disk",
                "--force",
            ]
            .into_iter()
            .map(String::from),
        )
        .unwrap();
        assert_eq!(a.pos(0), Some("format"));
        assert_eq!(a.pos(1), Some("/tmp/x.img"));
        assert_eq!(a.u64("blocks").unwrap(), Some(1024));
        assert_eq!(a.flag("label"), Some("my disk"));
        assert!(a.has("force"));
        assert_eq!(a.u64("missing").unwrap(), None);
        assert_eq!(a.require_pos(0, "command").unwrap(), "format");
        assert!(a.require_pos(9, "extra").is_err());
    }

    #[test]
    fn rejects_bad_values_and_short_options() {
        assert!(parse(["-x"].into_iter().map(String::from)).is_err());
        let a = parse(["--blocks", "abc"].into_iter().map(String::from)).unwrap();
        assert!(a.u64("blocks").is_err());
        assert!(a.usize("blocks").is_err());
        assert!(parse(["--unknown"].into_iter().map(String::from)).is_err());
        assert!(parse(["--blocks"].into_iter().map(String::from)).is_err());
        assert!(parse_policy("lru").unwrap() == CachePolicy::Lru);
        assert!(parse_policy("clock").unwrap() == CachePolicy::Clock);
        assert!(parse_policy("nope").is_err());
        assert_eq!(parse_usize_list("0, 1, 4096").unwrap(), vec![0, 1, 4096]);
        assert!(parse_usize_list("0,x").is_err());
    }

    #[test]
    fn uuid_parsing() {
        let u = parse_uuid("00112233-4455-6677-8899-aabbccddeeff").unwrap();
        assert_eq!(u[0], 0x00);
        assert_eq!(u[15], 0xff);
        let auto = parse_uuid("auto").unwrap();
        assert_ne!(auto, [0u8; 16]);
        assert!(parse_uuid("xyz").is_err());
    }
}
