"""Synthetic warmed fleet reads overlapping 50 selected-store lease mutations."""
import argparse
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
import os
from pathlib import Path
from runpy import run_path
import sys
import tempfile
import threading
from types import SimpleNamespace

sys.dont_write_bytecode = True
bench = SimpleNamespace(**run_path(str(Path(__file__).with_name("bench-coordination-service.py"))))
FLEET = "fleet.workerCoordination"


def overlap(path, writes, committed):
    warm, _ = bench.request(path, FLEET, {})
    bench.check(isinstance(warm, list) and len(warm) >= writes, "Missing warmed fleet")
    readers = 4
    barrier = threading.Barrier(readers + 1)
    done = threading.Event()

    def read():
        observed = Counter()
        barrier.wait(timeout=30)
        while not done.is_set() or not observed:
            try:
                view, _ = bench.request(path, FLEET, {})
                bench.check(len(view) == len(warm), "Partial fleet page")
                observed["ok"] += 1
            except RuntimeError as error:
                observed[str(error)] += 1
        return observed

    with ThreadPoolExecutor(max_workers=readers) as pool:
        jobs = [pool.submit(read) for _ in range(readers)]
        try:
            barrier.wait(timeout=30)
            for i in range(writes):
                params = bench.adopt(i)
                reply, _ = bench.request(path, bench.LEASE, params)
                result, = reply["results"]
                bench.check(not reply["idempotentReplay"] and reply["mutationId"] == params["mutationId"]
                            and result["workerId"] == params["workerId"] and result["code"] == "ACQUIRED"
                            and result["leaseVersion"] == 2 and result["currentController"] == bench.CONTROLLER,
                            "Unexpected lease outcome")
                committed[params["mutationId"]] = result
        finally:
            done.set()
        totals = sum((job.result() for job in jobs), Counter())
    bench.retry(path, writes - 1, committed)
    return dict(readers=readers, outcomes=dict(totals), attempts=sum(totals.values()), leases=len(committed))


def main():
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument("--broker", type=Path, required=True, help="Absolute trusted test image")
    args = parser.parse_args()
    os.umask(0o077)
    with tempfile.TemporaryDirectory(prefix="cd-cache-", dir="/tmp") as tmp:
        root = Path(tmp)
        binary = root / "candidate"
        state = root / "state"
        state.mkdir()
        env = bench.environment(root)
        sample = dict(sha256=bench.image(args.broker, binary))
        writes, committed = 50, {}
        directory = state / "orchestration"
        spec = bench.seed(directory, (2_000_000, 128_000, 96_000), writes, False)
        bench.offline(binary, state, env, "activate")
        bench.trial(binary, binary, state, env, "warm", writes, committed, sample, exercise=overlap)
        bench.offline(binary, state, env, "downgrade")
        bench.verify(directory, spec, committed, checkpoint=False)
        bench.emit(**sample)
        bench.check(len(committed) == writes and sample["outcomes"] == {"ok": sample["attempts"]},
                    "A healthy commit blocked a fleet read or lost a mutation")


if __name__ == "__main__":
    main()
