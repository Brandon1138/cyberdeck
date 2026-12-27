"""Recreate the storage tables from completed clones, retaining every attempt."""

from collections import defaultdict
import json
from math import ceil
from pathlib import Path
from statistics import mean, median
import sys

ROOT = Path(__file__).resolve().parent
INTEGRATED = "native/broker/src/store/coordination_write/benchmark/integrated"
sys.path.insert(0, str(ROOT.parents[1] / INTEGRATED))
from summarize import parse  # noqa: E402


def distribution(numbers, places=2):
    ordered = sorted(numbers)
    ranks = [ordered[ceil(len(numbers) * q / 100) - 1] for q in (50, 95, 99, 100)]
    return " / ".join(f"{n:.{places}f}" for n in ranks)


def section(title, columns, rows):
    print(f"\n## {title}\n")
    print("| " + " | ".join(columns) + " |")
    print("|" + "---|" * len(columns))
    for row in rows:
        print("| " + " | ".join(map(str, row)) + " |")


# The same historical seeds appear in coordination-optimization/*.ndjson.
SEEDS = {
    "small": "1723 4000502 a81d5ee605b3c0e26f86257baf5d6b773841d3db087c4da4517c0c6093be91fa",
    "normal": "50365 337004197 da1ac227af480a91202e9de107f961244223e196f2e046147f4c26f8db82b089",
    "due": "144835 337000616 cf3bb442c948f015fb669ccc08120a96cf18c2a6ac5e0e73668239176dc6ca47",
}


def check_cell(lines, shape, evict, rounds):
    seeds = [line for line in lines if line.startswith("BROKER_SEED ")]
    if seeds != [f"BROKER_SEED {shape} {SEEDS[shape]}"]:
        raise ValueError("Wrong or missing seed")
    order = ["previous", "jsonl", "sqlite"]
    if bool(evict) != (shape == "due"):
        order.reverse()
    expected = []
    for i in range(1, rounds + 1):
        for label in order:
            mode = "jsonl" if label == "jsonl" else "sqlite"
            expected.append(f"BROKER_ARM {i} {label}")
            stages = ["activate"] if mode == "sqlite" else []
            stages.extend(["crash", "recover"] if i == rounds else ["work"])
            for stage in stages:
                expected.append(f"BROKER_ATTEMPT {i} {mode} {stage}")
                if evict:
                    expected.append("POSIX_FADV_DONTNEED")
        order.reverse()
    actual = [line if not line.startswith("POSIX_FADV_DONTNEED") else "POSIX_FADV_DONTNEED"
              for line in lines if line.startswith(("BROKER_ARM ", "BROKER_ATTEMPT ", "POSIX_FADV_DONTNEED"))]
    if actual != expected:
        raise ValueError("Wrong trial order, cache policy or child count")


def read(path, shape, evict, rounds):
    lines = path.read_text(encoding="utf8").splitlines()
    check_cell(lines, shape, evict, rounds)
    groups = parse(lines)
    peaks = defaultdict(list)
    profiles = {}
    attempt = None
    for line in lines:
        if line.startswith("BROKER_ARM "):
            _, number, mode = line.split()
        elif line.startswith("BROKER_ATTEMPT "):
            _, n, inner, stage = line.split()
            if number != n or inner != ("sqlite" if mode == "previous" else mode):
                raise ValueError("Wrong child")
            attempt = stage
            scan = None
        elif line.startswith("BROKER_PHASE_NS "):
            scan = json.loads(line.split(" ", 1)[1])["ns"]
        elif line.startswith("activate sampled_migration_bytes="):
            peaks[mode].append(int(line.split("=")[1]))
        elif line.startswith("BROKER_BENCH "):
            stage = json.loads(line.split(" ", 1)[1])["stage"]
            if stage == "startup" and mode != "jsonl":
                if attempt not in ("work", "crash") or scan is None:
                    raise ValueError("Missing startup scan")
                profiles[mode, int(number)] = scan
    for mode in ("jsonl", "sqlite", "previous"):
        if len(groups[mode, "startup"]) != rounds:
            raise ValueError("Unexpected number of matched starts")
        if mode != "jsonl" and len(peaks[mode]) != rounds:
            raise ValueError("Missing activation")
    return groups, peaks, profiles


def screen(groups):
    def p95(values):
        return sorted(values)[ceil(0.95 * len(values)) - 1]

    def ratios(mode):
        start = groups[mode, "startup"]
        serial = groups[mode, "serial"]
        mixed = groups[mode, "mixed"]
        return (p95([r["wall_ms"] for r in start]),
                max(r["peak_mib"] for r in mixed),
                p95([n for r in serial for n in r["ns"]]),
                p95([n for r in mixed for n in r["ns"][::3]]),
                sum(len(r["ns"]) for r in serial) / sum(r["wall_ms"] for r in serial),
                sum(len(r["ns"]) for r in mixed) / sum(r["wall_ms"] for r in mixed))

    result = []
    for i, (new, base, limit) in enumerate(zip(ratios("sqlite"), ratios("jsonl"),
                                               (0.50, 1.0, 1.1, 1.1, 0.9, 0.9))):
        passed = new <= base * limit if i < 4 else new >= base * limit
        result.append(f"{new / base:.2%} " + ("pass" if passed else "**fail**"))
    return result


def report():
    gates = []
    startup, writes, sizes, phases, recovery = [], [], [], [], []
    for shape in ["small", "normal", "due"]:
        rounds = 3 if shape == "small" else 2
        for evict in [0, 1]:
            cell = shape + ("-advisory" if evict else "-warm")
            groups, peaks, profiles = read(ROOT / f"{shape}-{evict}.txt", shape, evict, rounds)
            gates.append([cell, *screen(groups)])
            for mode in ["jsonl", "previous", "sqlite"]:
                def stage(key):
                    return groups[mode, key]

                def times(key):
                    return [r["wall_ms"] for r in stage(key)]

                def ops(key):
                    return [n * 1e-6 for r in stage(key) for n in r["ns"]]

                def rate(key):
                    return f"{1000 * len(ops(key)) / sum(times(key)):.1f}"

                opens = times("startup")
                starts = stage("startup")
                startup.append([cell, mode, ", ".join(f"{v:.2f}" for v in opens),
                                f"{median(opens):.2f}", distribution(opens),
                                sum(t > 60000 for t in opens),
                                f"{mean(r['cpu_ms'] for r in starts):.1f}",
                                f"{max(r['peak_mib'] for r in starts):.1f}"])
                mixed = ops("mixed")
                writes.append([cell, mode, distribution(ops("serial"), 3), rate("serial"),
                               *(distribution(mixed[i::3], 3) for i in range(3)), rate("mixed")])
                sizes.append([cell, mode, f"{max(r['peak_mib'] for r in stage('mixed')):.1f}",
                              max(r["disk"] for r in starts),
                              max(b["disk"] - a["disk"] for a, b in zip(starts, stage("mixed"))),
                              max(peaks[mode], default="–"),
                              distribution(times("activate")) if mode != "jsonl" else "–"])
                restart, = stage("restart")
                recovery.append([cell, mode, f"{restart['wall_ms']:.2f}", f"{restart['cpu_ms']:.1f}",
                                 f"{restart['peak_mib']:.1f}", f"{times('retry')[0]:.3f}"])
                if mode == "jsonl":
                    continue
                for i in range(1, rounds + 1):
                    scan = profiles[mode, i]
                    keys = ["integrity", "foreign_keys", "heads", "history", "materialize"]
                    count = scan["history_count"] * 1e-6 if mode == "sqlite" else 0
                    phases.append([cell, mode, i, f"{count:.2f}" if count else "–",
                                   *(f"{scan[k] * 1e-6:.2f}" for k in keys),
                                   f"{count + scan['integrity'] * 1e-6:.2f}"])

    print("# Matched storage measurements\n")
    print("Read the [method and verdict](../coordination-recheck.md) first. "
          "Each distribution gives nearest-rank p50 / p95 / p99 / worst. "
          "Previous means b4d6f343. SQLite means the new candidate. "
          "The 60 s column counts storage durations only. No service deadline was measured here.")
    section("Storage screen as a percentage of corrected JSONL",
            ["Cell", "Startup p95 ≤50%", "RSS through mixed ≤100%", "Serial p95 ≤110%",
             "Mixed write p95 ≤110%", "Serial rate ≥90%", "Mixed rate ≥90%"], gates)
    section("Startup", ["Cell", "Mode", "Ordered ms", "Median ms", "Distribution ms",
                        "Over 60 s", "Mean CPU ms", "Peak MiB"], startup)
    section("Durable work", ["Cell", "Mode", "Serial ms", "Commits/s", "Mixed write ms",
                             "First read ms", "Second read ms", "Mixed ops/s"], writes)
    section("Space and activation", ["Cell", "Mode", "Peak through mixed MiB", "After start B",
                                    "Max growth B", "Sampled import peak B", "Import ms"], sizes)
    section("Interrupted restart", ["Cell", "Mode", "Restart ms", "CPU ms", "Peak MiB", "Retry ms"],
            recovery)
    section("Startup phases in ms", ["Cell", "Mode", "Round", "Count", "Integrity", "FK",
                                     "Heads", "History", "Materialize", "Count + integrity"], phases)


if __name__ == "__main__":
    report()
