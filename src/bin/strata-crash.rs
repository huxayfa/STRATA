//! Deterministic crash-injection CLI for STRATA.
//!
//! All experiments run exclusively on in-memory disposable images. See
//! `docs/recovery.md` and `src/crash.rs` for the persistence models and oracle.

use std::path::Path;

use strata::cli::{self, Args};
use strata::crash::{
    baseline_image, matrix_models, run_double_crash, run_fault_matrix, run_matrix, run_workload,
    CrashOutcome, MatrixReport,
};
use strata::device::MemDevice;
use strata::error::{Error, Result};
use strata::stats::json_str;
use strata::workload::Workload;

fn main() {
    match run() {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("strata-crash: {e}");
            std::process::exit(1);
        }
    }
}

const USAGE: &str = "\
STRATA deterministic crash-injection harness (in-memory disposable images)

Usage: strata-crash <command> [options]

Commands:
  list                             list workloads and persistence models
  run [--workload NAME]            run a full crash matrix
    --torn-lengths 0,1,512,2048,4096  byte-prefix lengths for torn writes
    --reorder-seeds N              reorder model seeds per cut (default 2)
    --ordered-suffix-loss          exhaustive suffix-loss counts per cut
    --max-failures N               cap failure details in JSON (default 20)
    --out PATH                     write JSON report to PATH
    --json                         print JSON report to stdout
  double-crash [--workload NAME]   crash, recover, continue, crash again, recover
  faults [--workload NAME|all]    inject a write/flush failure at every op
    --cut1 N                       first crash op cut (default 0)
    --cut2 N                       second crash op cut (default 0)
    --out PATH                     write JSON report to PATH
    --json                         print JSON report to stdout

Workloads: smoke, metadata, data, truncate, mixed
Models: ordered_prefix, ordered_suffix_loss, torn, reordered

Exit codes: 0 all cases passed, 1 CLI/I/O error, 2 one or more crash cases failed.
";

fn baseline() -> Result<MemDevice> {
    strata::crash::baseline_image()
}

fn parse_workload(a: &Args) -> Result<Workload> {
    match a.flag("workload") {
        None => Ok(Workload::Smoke),
        Some(s) => Workload::parse(s)
            .ok_or_else(|| Error::InvalidArgument(format!("unknown workload {s:?}; use 'list'"))),
    }
}

fn write_out(path: &str, text: &str) -> Result<()> {
    if let Some(dir) = Path::new(path).parent() {
        if !dir.as_os_str().is_empty() {
            std::fs::create_dir_all(dir)?;
        }
    }
    std::fs::write(path, text)?;
    Ok(())
}

fn outcome_json(o: &CrashOutcome) -> String {
    format!(
        "{{\"model\": {}, \"description\": {}, \"expected_snapshot\": {}, \"fsck_errors\": {}, \"passed\": {}, \"failure\": {}}}",
        json_str(o.model.name()),
        json_str(&o.model.describe()),
        o.expected_snapshot,
        o.fsck_errors,
        o.passed,
        match &o.failure {
            Some(f) => json_str(f),
            None => "null".into(),
        }
    )
}

fn report_double_json(w: Workload, cut1: usize, cut2: usize, o: &str) -> String {
    format!(
        "{{\n  \"experiment\": \"double_crash\", \"workload\": {}, \"cut1\": {}, \"cut2\": {}, \"outcome\": {}\n}}\n",
        json_str(w.name()),
        cut1,
        cut2,
        o
    )
}

fn run() -> Result<i32> {
    let raw: Vec<String> = std::env::args().skip(1).collect();
    let a = cli::parse(raw)?;
    if a.has("help") || a.pos(0) == Some("help") || a.pos(0).is_none() {
        print!("{USAGE}");
        return Ok(0);
    }
    match a.require_pos(0, "command")? {
        "list" => {
            println!("Workloads:");
            for w in Workload::ALL {
                println!("  {:<10} {}", w.name(), w.description());
            }
            println!("\nPersistence models:");
            println!("  ordered_prefix      every write before cut is durable, in issue order");
            println!(
                "  ordered_suffix_loss flushed writes durable; first k unflushed writes durable"
            );
            println!("  torn                last write torn after N bytes (flush simply absent)");
            println!("  reordered           unflushed writes shuffled/subset by a seeded PRNG");
            println!(
                "\nOracle: recovery -> fsck -> exact metadata + file-data snapshot comparison"
            );
            Ok(0)
        }
        "run" => cmd_run(&a),
        "double-crash" => cmd_double(&a),
        "faults" => cmd_faults(&a),
        other => Err(Error::InvalidArgument(format!(
            "unknown command {other:?}; use --help"
        ))),
    }
}

fn cmd_run(a: &Args) -> Result<i32> {
    let w = parse_workload(a)?;
    let torn_lengths = match a.flag("torn-lengths") {
        Some(s) => cli::parse_usize_list(s)?,
        None => vec![0, 1, 512, 2048, 4096],
    };
    let reorder_seeds = a.u64("reorder-seeds")?.unwrap_or(2);
    let ordered_suffix_loss = a.has("ordered-suffix-loss");
    let max_failures = a.usize("max-failures")?.unwrap_or(20);

    let run = run_workload(baseline()?, w)?;
    let models = matrix_models(&run.ops, ordered_suffix_loss, &torn_lengths, reorder_seeds);
    let mut rep: MatrixReport = run_matrix(&run, &models);
    rep.failures.truncate(max_failures);
    let json = rep.to_json();
    if let Some(path) = a.flag("out") {
        write_out(path, &json)?;
    }
    if a.has("json") {
        print!("{json}");
    } else {
        println!(
            "strata-crash run: workload={} transactions={} ops={} models={}",
            w.name(),
            rep.txns,
            rep.ops,
            rep.total
        );
        for (name, passed, failed) in &rep.by_model {
            println!("  {:<22} passed={:<6} failed={}", name, passed, failed);
        }
        println!("TOTAL: {} passed, {} failed", rep.passed, rep.failed);
        for f in rep.failures.iter().take(5) {
            println!(
                "  FAIL {} -> snap {}: {}",
                f.model.describe(),
                f.expected_snapshot,
                f.failure.as_deref().unwrap_or("")
            );
        }
        if let Some(path) = a.flag("out") {
            println!("wrote JSON report to {path}");
        }
    }
    if rep.ok() {
        Ok(0)
    } else {
        Ok(2)
    }
}

fn cmd_double(a: &Args) -> Result<i32> {
    let w = parse_workload(a)?;
    let cut1 = a.usize("cut1")?.unwrap_or(0);
    let cut2 = a.usize("cut2")?.unwrap_or(0);
    let outcome = run_double_crash(baseline()?, w, cut1, cut2)?;
    let json = report_double_json(w, cut1, cut2, &outcome_json(&outcome.second));
    if let Some(path) = a.flag("out") {
        write_out(path, &json)?;
    }
    if a.has("json") {
        print!("{json}");
    } else {
        println!(
            "strata-crash double-crash: workload={} cut1={} cut2={} first_recovered={} second_passed={}",
            w.name(),
            cut1,
            cut2,
            outcome.first_recovered,
            outcome.second.passed
        );
        if let Some(f) = &outcome.second.failure {
            println!("  failure: {f}");
        }
    }
    if outcome.ok() {
        Ok(0)
    } else {
        Ok(2)
    }
}

fn cmd_faults(a: &Args) -> Result<i32> {
    let workloads: Vec<Workload> = match a.flag("workload") {
        None | Some("all") => Workload::ALL.to_vec(),
        Some(s) => vec![Workload::parse(s).ok_or_else(|| {
            Error::InvalidArgument(format!("unknown workload {s:?}; use 'list'"))
        })?],
    };
    let mut all_ok = true;
    let mut total = 0usize;
    let mut items = Vec::new();
    for w in workloads {
        let rep = run_fault_matrix(baseline_image()?, w)?;
        total += rep.cases;
        if !rep.ok() {
            all_ok = false;
        }
        if !a.has("json") {
            println!(
                "faults {:<10} ops={:<4} passed={:<4} failed={:<3} aborts={:<3} post_commit={:<3} delayed_writeback={}",
                w.name(),
                rep.ops,
                rep.passed,
                rep.failed,
                rep.pre_commit_aborts,
                rep.post_commit_recoveries,
                rep.delayed_writeback_passed
            );
            for f in rep.failures.iter().take(5) {
                println!(
                    "  FAIL op {} ({}): {:?} -> {:?}",
                    f.op, f.kind, f.expected_snapshots, f.failure
                );
            }
        }
        items.push(rep.to_json().trim_end().to_string());
    }
    if a.has("json") {
        let arr = format!("[\n{}\n]\n", items.join(",\n"));
        if let Some(path) = a.flag("out") {
            write_out(path, &arr)?;
        }
        print!("{arr}");
    } else if let Some(path) = a.flag("out") {
        let arr = format!("[\n{}\n]\n", items.join(",\n"));
        write_out(path, &arr)?;
        println!("wrote {} fault reports to {path}", items.len());
        println!("TOTAL: {total} injected fault case(s), ok={all_ok}");
    } else {
        println!("TOTAL: {total} injected fault case(s), ok={all_ok}");
    }
    if all_ok {
        Ok(0)
    } else {
        Ok(2)
    }
}
