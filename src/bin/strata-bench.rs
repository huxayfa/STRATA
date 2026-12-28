//! Reproducible benchmark CLI for STRATA.
//!
//! Never run against production storage: `--target file:<path>` creates or
//! truncates a disposable raw image at `<path>`. `mem` targets stay entirely
//! in memory and measure STRATA's own CPU/metadata/journal/cache work without
//! kernel or disk I/O.

use std::path::Path;

use strata::bench::{self, BenchConfig, BenchEnvironment, BenchTarget, BenchWorkload};
use strata::cache::CachePolicy;
use strata::cli::{self, Args};
use strata::error::{Error, Result};

fn main() {
    match run() {
        Ok(()) => {}
        Err(e) => {
            eprintln!("strata-bench: {e}");
            std::process::exit(1);
        }
    }
}

const USAGE: &str = "\
STRATA reproducible benchmark harness

Usage: strata-bench <command> [options]

Commands:
  list                          list workloads and notes
  run [--workload NAME]         run one benchmark
    --target mem|file:<path>    disposable image target (default mem)
    --iterations N  --cache-blocks N  --policy lru|fifo|clock
    --warm                      warm the cache before read workloads
    --total-blocks N            image size in 4096-byte blocks (default 16384)
    --seed N                    deterministic workload seed
    --out PATH                  write JSON report to PATH
    --raw-samples PATH          write iteration,ns CSV samples to PATH
    --json                      print JSON report to stdout
  suite [--target mem]          run all eight workloads with the given options
    --out PATH                  write JSON array of reports
  cache-compare                 read_rand_4k across lru/fifo/clock x cold/warm
  fragmentation                 measure data-range free-space fragmentation after churn
    --out PATH                  write JSON array of reports
  recovery                      time mount recovery of pending journal txns
    --total-blocks N --journal-blocks N --pending-txns N (default 4)
    --out PATH                  write JSON report

Workloads:
  create_unlink, mkdir_rmdir, write_seq_4k, write_64k,
  overwrite_4k, read_seq_4k, read_rand_4k, truncate_cycle

Measurement notes:
  * Setup, cache warming/cooling, and unmount are outside the timed loop.
  * Latency is per workload unit (see docs/benchmarks.md); device counters,
    cache statistics and transaction counters are reported alongside it.
  * mem results are not physical-device performance; file results include
    the host filesystem and kernel sync_data behavior.
";

fn write_out(path: &str, text: &str) -> Result<()> {
    if let Some(dir) = Path::new(path).parent() {
        if !dir.as_os_str().is_empty() {
            std::fs::create_dir_all(dir)?;
        }
    }
    std::fs::write(path, text)?;
    Ok(())
}

fn write_samples(path: &str, samples: &[u64]) -> Result<()> {
    let mut s = String::from("iteration,ns\n");
    for (i, ns) in samples.iter().enumerate() {
        s.push_str(&format!("{i},{ns}\n"));
    }
    write_out(path, &s)
}

fn json_array(items: &[String]) -> String {
    let parts: Vec<&str> = items.iter().map(|s| s.trim_end()).collect();
    format!("[\n{}\n]\n", parts.join(",\n"))
}

fn apply_common(cfg: &mut BenchConfig, a: &Args) -> Result<()> {
    if let Some(n) = a.usize("iterations")? {
        cfg.iterations = n as u64;
    }
    if let Some(n) = a.usize("cache-blocks")? {
        cfg.cache_blocks = n;
    }
    if let Some(n) = a.u64("total-blocks")? {
        cfg.total_blocks = n;
    }
    if let Some(s) = a.flag("policy") {
        cfg.policy = cli::parse_policy(s)?;
    }
    if a.has("warm") {
        cfg.warm = true;
    }
    if let Some(s) = a.flag("seed") {
        cfg.seed = s
            .parse::<u64>()
            .map_err(|_| Error::InvalidArgument(format!("invalid seed {s:?}")))?;
    }
    Ok(())
}

fn target_of(a: &Args) -> Result<BenchTarget> {
    match a.flag("target") {
        None => Ok(BenchTarget::Memory),
        Some(s) => BenchTarget::parse(s),
    }
}

fn parse_workload(a: &Args) -> Result<BenchWorkload> {
    match a.flag("workload") {
        None => Ok(BenchWorkload::WriteSeq4k),
        Some(s) => BenchWorkload::parse(s)
            .ok_or_else(|| Error::InvalidArgument(format!("unknown workload {s:?}; use 'list'"))),
    }
}

fn run() -> Result<()> {
    let raw: Vec<String> = std::env::args().skip(1).collect();
    let a = cli::parse(raw)?;
    if a.has("help") || a.pos(0) == Some("help") || a.pos(0).is_none() {
        print!("{USAGE}");
        return Ok(());
    }
    match a.require_pos(0, "command")? {
        "list" => cmd_list(),
        "run" => cmd_run(&a),
        "suite" => cmd_suite(&a),
        "cache-compare" => cmd_cache_compare(&a),
        "recovery" => cmd_recovery(&a),
        "fragmentation" => cmd_fragmentation(&a),
        other => Err(Error::InvalidArgument(format!(
            "unknown command {other:?}; use --help"
        ))),
    }
}

fn cmd_list() -> Result<()> {
    println!("Workloads (default iterations, bytes/op, description):");
    for w in BenchWorkload::ALL {
        println!(
            "  {:<16} {:<6} {:<7} {}",
            w.name(),
            w.default_iterations(),
            w.bytes_per_op(),
            w.description()
        );
    }
    println!("\nTargets: mem, file:<disposable-image-path>");
    println!("Cache policies: lru, fifo, clock");
    Ok(())
}

fn cmd_run(a: &Args) -> Result<()> {
    let w = parse_workload(a)?;
    let mut cfg = BenchConfig::new(w, target_of(a)?);
    apply_common(&mut cfg, a)?;
    let rep = bench::run(&cfg)?;
    let json = rep.to_json();
    if let Some(path) = a.flag("out") {
        write_out(path, &json)?;
    }
    if let Some(path) = a.flag("raw-samples") {
        write_samples(path, &rep.samples_ns)?;
    }
    if a.has("json") {
        print!("{json}");
    } else {
        print!("{}", rep.to_text());
        if let Some(path) = a.flag("out") {
            println!("  wrote JSON report to {path}");
        }
        if let Some(path) = a.flag("raw-samples") {
            println!("  wrote {} raw samples to {path}", rep.samples_ns.len());
        }
    }
    Ok(())
}

fn cmd_suite(a: &Args) -> Result<()> {
    let target = target_of(a)?;
    let mut items = Vec::new();
    for w in BenchWorkload::ALL {
        let mut cfg = BenchConfig::new(w, target.clone());
        apply_common(&mut cfg, a)?;
        let rep = bench::run(&cfg)?;
        if !a.has("json") {
            println!(
                "{:<16} n={:<5} p50={:>9.1}us p99={:>9.1}us ops/s={:>9.1} fsck={}",
                w.name(),
                rep.latency.count,
                rep.latency.p50_ns / 1000.0,
                rep.latency.p99_ns / 1000.0,
                rep.ops_per_sec,
                if rep.fsck_ok { "ok" } else { "ERROR" }
            );
        }
        items.push(rep.to_json());
    }
    let json = json_array(&items);
    if let Some(path) = a.flag("out") {
        write_out(path, &json)?;
        if !a.has("json") {
            println!("wrote {} reports to {path}", items.len());
        }
    }
    if a.has("json") {
        print!("{json}");
    }
    Ok(())
}

fn cmd_cache_compare(a: &Args) -> Result<()> {
    let mut items = Vec::new();
    let mut cfg = BenchConfig::new(BenchWorkload::ReadRand4k, BenchTarget::Memory);
    if let Some(n) = a.usize("iterations")? {
        cfg.iterations = n as u64;
    }
    if let Some(n) = a.usize("cache-blocks")? {
        cfg.cache_blocks = n;
    }
    if let Some(n) = a.u64("total-blocks")? {
        cfg.total_blocks = n;
    }
    if let Some(s) = a.flag("seed") {
        cfg.seed = s
            .parse::<u64>()
            .map_err(|_| Error::InvalidArgument(format!("invalid seed {s:?}")))?;
    }
    for policy in [CachePolicy::Lru, CachePolicy::Fifo, CachePolicy::Clock] {
        for warm in [false, true] {
            cfg.policy = policy;
            cfg.warm = warm;
            let rep = bench::run(&cfg)?;
            if !a.has("json") {
                println!(
                    "policy={:<5} warm={:<5} hit_rate={:.4} misses={:<5} evictions={:<5} p50={:.1}us p99={:.1}us",
                    policy.name(),
                    warm,
                    rep.cache.hit_rate(),
                    rep.cache.misses,
                    rep.cache.evictions,
                    rep.latency.p50_ns / 1000.0,
                    rep.latency.p99_ns / 1000.0
                );
            }
            items.push(rep.to_json());
        }
    }
    let json = json_array(&items);
    if let Some(path) = a.flag("out") {
        write_out(path, &json)?;
        if !a.has("json") {
            println!("wrote {} reports to {path}", items.len());
        }
    }
    if a.has("json") {
        print!("{json}");
    }
    Ok(())
}

fn cmd_recovery(a: &Args) -> Result<()> {
    let total_blocks = a.u64("total-blocks")?.unwrap_or(4096);
    let journal_blocks = a.u64("journal-blocks")?;
    let pending_txns = a.u64("pending-txns")?.unwrap_or(4);
    let rep = bench::run_recovery(total_blocks, journal_blocks, pending_txns)?;
    let json = rep.to_json();
    if let Some(path) = a.flag("out") {
        write_out(path, &json)?;
    }
    if a.has("json") {
        print!("{json}");
    } else {
        print!("{}", rep.to_text());
        let _ = BenchEnvironment::collect();
        if let Some(path) = a.flag("out") {
            println!("wrote JSON report to {path}");
        }
    }
    Ok(())
}

fn cmd_fragmentation(a: &Args) -> Result<()> {
    let total_blocks = a.u64("total-blocks")?.unwrap_or(4096);
    let iterations = a.usize("iterations")?.unwrap_or(64) as u64;
    let rep = bench::run_fragmentation(total_blocks, iterations)?;
    let json = rep.to_json();
    if let Some(path) = a.flag("out") {
        write_out(path, &json)?;
    }
    if a.has("json") {
        print!("{json}");
    } else {
        println!(
            "fragmentation: free_blocks={} free_runs={} index={:.2} largest_run={} live={} created={} deleted={}",
            rep.free_blocks,
            rep.free_runs,
            rep.fragmentation_index,
            rep.largest_free_run,
            rep.live_files,
            rep.created_files,
            rep.deleted_files
        );
        if let Some(path) = a.flag("out") {
            println!("wrote JSON report to {path}");
        }
    }
    Ok(())
}
