"""Summarize one completed cloned or growing storage benchmark log per argument."""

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


def parse(source):
    groups = defaultdict(list)
    labels = set()
    active = None
    cloned = False
    successes = 0
    for line in source:
        if "test result: FAILED" in line:
            raise ValueError("Failed comparison")
        if "test result: ok." in line:
            successes += 1
        if "::pairs::compare_cloned_storage ... " in line:
            cloned = True
        if "BROKER_ARM " in line:
            number, label = line.split("BROKER_ARM ", 1)[1].split()
            if not labels and groups:
                raise ValueError("Missing initial arm label")
            active = (int(number), label)
            if active in labels or label not in ("jsonl", "sqlite", "previous"):
                raise ValueError(f"Duplicate or unknown arm {active}")
            labels.add(active)
        if "BROKER_BENCH " not in line:
            continue
        successes = 0
        record = json.loads(line.split("BROKER_BENCH ", 1)[1])
        mode, stage = record["mode"], record["stage"]
        if active:
            # The previous binary knows only its backend, not the build label.
            number, label = active
            backend = "sqlite" if label == "previous" else label
            if record["round"] != number or mode != backend:
                raise ValueError(f"Wrong round or backend for {active}")
        else:
            label = mode
        count = {"serial": 64, "mixed": 32 * 3}.get(stage, 0)
        if len(record["ns"]) != count:
            raise ValueError(f"Wrong sample count for {label} {stage}")
        groups[label, stage].append(record)

    # A completed child alone proves nothing about the final cross-arm digest.
    # Both the last recovery child and the outer Rust test must have passed.
    if successes != 2 or (labels and not cloned):
        raise ValueError("Incomplete parent comparison")
    modes = {mode for mode, _ in groups}
    rounds = len(groups.get(("jsonl", "startup"), ()))
    allowed = {"jsonl", "sqlite"}
    if labels:
        allowed.add("previous")
    elif not cloned:
        allowed.add("shadow")
    if not rounds or not {"jsonl", "sqlite"} <= modes <= allowed:
        raise ValueError("Missing or unexpected comparison mode")
    runs = list(range(1, rounds + 1))
    if labels and labels != {(n, mode) for n in runs for mode in modes}:
        raise ValueError("Missing arm or round")
    # Growing fixtures activate once before round one, then recover in a
    # separate round. Clones activate per round and recover on the final one.
    expected = {}
    for mode in modes:
        if mode != "jsonl":
            stage = "shadow" if mode == "shadow" else "activate"
            expected[mode, stage] = runs if cloned else [0]
        for stage in ("startup", "serial", "mixed"):
            expected[mode, stage] = runs
        for stage in ("restart", "retry"):
            expected[mode, stage] = [rounds if cloned else rounds + 1]
    actual = {key: [r["round"] for r in records] for key, records in groups.items()}
    if actual != expected:
        raise ValueError("Missing, duplicate or misplaced stage")
    return groups


def report(path):
    with open(path, encoding="utf-8") as source:
        groups = parse(source)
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
