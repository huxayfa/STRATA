#!/usr/bin/env python3
"""Summarize STRATA's raw experiment JSON reports (standard library only).

Usage: python3 experiments/analyze.py [results_dir]
"""

import glob
import json
import os
import sys


def load(path):
    with open(path, encoding="utf-8") as f:
        return json.load(f)


def table(headers, rows):
    widths = [max(len(str(h)), *(len(str(r[i])) for r in rows)) for i, h in enumerate(headers)]
    print("  ".join(str(h).ljust(w) for h, w in zip(headers, widths)))
    print("  ".join("-" * w for w in widths))
    for r in rows:
        print("  ".join(str(r[i]).ljust(w) for i, w in enumerate(widths)))


def main():
    root = sys.argv[1] if len(sys.argv) > 1 else os.path.join(os.path.dirname(__file__), "results")
    crash_files = sorted(glob.glob(os.path.join(root, "crash-*.json")))
    if crash_files:
        print("== Crash matrices ==")
        rows = []
        total = passed = failed = 0
        for p in crash_files:
            d = load(p)
            rows.append([
                os.path.basename(p), d["transactions"], d["ops"],
                d["total"], d["passed"], d["failed"],
            ])
            total += d["total"]
            passed += d["passed"]
            failed += d["failed"]
        table(["file", "txns", "ops", "cases", "passed", "failed"], rows)
        print(f"  TOTAL: {passed}/{total} passed, {failed} failed")

    for name in ("bench-mem-suite.json", "bench-file-suite.json"):
        p = os.path.join(root, name)
        if not os.path.exists(p):
            continue
        print(f"\n== {name} ==")
        rows = []
        for r in load(p):
            lat = r["latency_ns"]
            rows.append([
                r["workload"], r["config"]["iterations"],
                f"{lat['p50']/1000:.1f}", f"{lat['p99']/1000:.1f}",
                f"{r['ops_per_sec']:.1f}", f"{r['cache']['hit_rate']:.4f}",
                r["device"]["writes"], r["device"]["flushes"],
                "ok" if r["fsck_ok"] else "ERROR",
            ])
        table(
            ["workload", "n", "p50_us", "p99_us", "ops/s", "hit_rate", "dev_writes", "flushes", "fsck"],
            rows,
        )

    p = os.path.join(root, "bench-cache-compare.json")
    if os.path.exists(p):
        print("\n== Cache policy comparison ==")
        rows = []
        for r in load(p):
            lat = r["latency_ns"]
            rows.append([
                r["config"]["policy"], r["config"]["warm"],
                f"{r['cache']['hit_rate']:.4f}", r["cache"]["misses"],
                r["cache"]["evictions"],
                f"{lat['p50']/1000:.1f}", f"{lat['p99']/1000:.1f}",
            ])
        table(["policy", "warm", "hit_rate", "misses", "evictions", "p50_us", "p99_us"], rows)

    p = os.path.join(root, "bench-recovery.json")
    if os.path.exists(p):
        r = load(p)
        print("\n== Recovery timing ==")
        table(
            ["pending", "replayed", "recovery_ms", "fsck_ms", "fsck_ok"],
            [[
                r["pending_txns"], r["replayed_txns"],
                f"{r['recovery_ns']/1e6:.3f}", f"{r['fsck_ns']/1e6:.3f}", r["fsck_ok"],
            ]],
        )


if __name__ == "__main__":
    main()
