"""Summarize one completed compare_broker_storage log per argument."""

from collections import defaultdict
import json
import math
import sys


def percentiles(values):
    ordered = sorted(values)
    return " ".join(
        f"{ordered[math.ceil(p * len(ordered) / 100) - 1]:.3f}"
        for p in (50, 95, 99)
    )


def report(path):
    groups = defaultdict(list)
    with open(path, encoding="utf-8") as source:
        for line in source:
            if "test result: FAILED" in line:
                raise ValueError(f"Failed comparison in {path}")
            if "BROKER_BENCH " in line:
                record = json.loads(line.split("BROKER_BENCH ", 1)[1])
                groups[record["mode"], record["stage"]].append(record)
    rounds = len(groups["jsonl", "startup"])
    modes = {mode for mode, _ in groups}
    if not rounds or "sqlite" not in modes:
        raise ValueError(f"Missing comparison in {path}")
    for mode in modes:
        for stage in ("startup", "serial", "mixed", "restart", "retry"):
            expected = 1 if stage in ("restart", "retry") else rounds
            if len(groups[mode, stage]) != expected:
                raise ValueError(f"Incomplete {mode} {stage} in {path}")
    print(path)
    print("mode stage n p50_ms p95_ms p99_ms total_ms cpu_ms peak_MiB final_bytes ops/s")
    for (mode, stage), records in sorted(groups.items()):
        walls = [r["wall_ms"] for r in records]
        samples = [ns / 1_000_000 for r in records for ns in r["ns"]]
        cpu = sum(r["cpu_ms"] for r in records)
        rss = max(r["peak_mib"] for r in records)
        rate = f"{1000 * len(samples) / sum(walls):.2f}" if samples else "-"
        print(
            mode, stage, len(samples or walls), percentiles(samples or walls),
            f"{sum(walls):.2f}", f"{cpu:.2f}", f"{rss:.2f}", records[-1]["disk"], rate,
        )
        if stage == "mixed":
            for i, name in enumerate(("write", "read-after-write", "warm-read")):
                print(mode, name, len(samples) // 3, percentiles(samples[i::3]))
            base = groups[mode, "startup"][0]["disk"]
            print(mode, "initial_bytes", base, "growth_bytes", records[-1]["disk"] - base)


if __name__ == "__main__":
    for filename in sys.argv[1:]:
        report(filename)
