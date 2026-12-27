#!/usr/bin/env python3
"""Opt-in, provider-free service gate. See docs/coordination-service-matrix.md."""
import argparse
import json
import math
import os
from pathlib import Path
import shutil
import socket
import stat
import subprocess
import sys
import tempfile
import threading
import time
from concurrent.futures import ThreadPoolExecutor

sys.dont_write_bytecode = True
from coordination_service_fixture import (ACTOR, ARCHIVE, CONTROLLER, LOG, check,
                                          digest, encode, seed, uid, verify)

PROFILES = {"smoke": (768_000, 128_000, 96_000),
            "337mb": (337_000_000, 229_000_000, 546_000_000),
            "1gib": (1 << 30, 229_000_000, 546_000_000)}
LEASE = "agent.lease.control"
EVENTS = "agent.worker.events"
MODES = ("jsonl", "sqlite")


def emit(**record):
    print(json.dumps(record, separators=(",", ":"), allow_nan=False), flush=True)


def ms(start):
    return round(1000 * (time.monotonic() - start), 3)


def regular_files(root):
    # No link traversal, in particular through the v1 selector.
    for p in root.rglob("*"):
        meta = p.lstat()
        if stat.S_ISREG(meta.st_mode):
            check(meta.st_uid == os.geteuid() and meta.st_nlink == 1, "Unexpected fixture file")
            yield p, meta.st_size


def disk(root):
    return sum(size for _, size in regular_files(root))


def prepare_cache(root, cache):
    for p, _ in regular_files(root):
        if p.name in (ARCHIVE, "source.jsonl"):
            continue
        with os.fdopen(os.open(p, os.O_RDONLY | os.O_NOFOLLOW), "rb") as f:
            if cache == "warm":
                while f.read(1 << 20):
                    pass
            else:
                os.posix_fadvise(f.fileno(), 0, 0, os.POSIX_FADV_DONTNEED)


def offline(binary, state, env, action, expect_busy=False):
    started = time.monotonic()
    result = subprocess.run([binary, "--state-dir", state, "--coordination-store", action],
                            stdin=subprocess.DEVNULL, capture_output=True, env=env, cwd=state,
                            timeout=15 if expect_busy else 1800)
    if expect_busy:
        check(result.returncode != 0 and b"Stop the broker" in result.stderr,
              "Exclusive offline operation did not refuse a running owner")
    else:
        check(result.returncode == 0, f"Offline {action} failed")
    return ms(started)


def request(path, method, params, refusal=None, barrier=None):
    # One independent socket per call. Release each mixed triple together
    # after connection establishment and count until a complete response.
    with socket.socket(socket.AF_UNIX) as client:
        client.settimeout(180)
        client.connect(str(path))
        body = encode(dict(type="request", id=1, method=method, params=params))
        if barrier:
            barrier.wait(timeout=15)
        start = time.monotonic()
        client.sendall(body)
        with client.makefile("rb") as stream:
            line = stream.readline(1 << 20)
        elapsed = ms(start)
        check(line.endswith(b"\n"), f"No bounded response for {method}")
        reply = json.loads(line)
        check(reply["type"] == "response" and reply["id"] == 1, "Misaddressed response")
        if refusal:
            check(reply["ok"] is False and reply["error"]["code"] == refusal,
                  f"{method} did not refuse with {refusal}")
            return
        check(reply["ok"] is True, f"{method} failed: {reply.get('error', {}).get('code')}")
        return reply.get("result"), elapsed


class Held(RuntimeError):
    pass


def wait_for_owner(child, path):
    deadline = time.monotonic() + 600
    while time.monotonic() < deadline:
        check(child.poll() is None, f"Broker exited before readiness ({child.returncode})")
        if path.exists():
            info = path.lstat()
            check(stat.S_ISSOCK(info.st_mode) and info.st_uid == os.geteuid(), "Unexpected listener")
            try:
                status, _ = request(path, "broker.status", {})
            except ConnectionRefusedError:
                continue
            check(status["pid"] == child.pid, "Child PID mismatch")
            check(status["workers"]["activeWorkers"] == 0, "Unexpected running worker")
            if status["healthy"] is not True:
                raise Held("Broker is not healthy")
            return
        time.sleep(0.01)
    raise TimeoutError("No healthy broker in 600 seconds")


def reap(child):
    deadline = time.monotonic() + 180
    while time.monotonic() < deadline:
        pid, status, usage = os.wait4(child.pid, os.WNOHANG)
        if pid:
            child.returncode = os.waitstatus_to_exitcode(status)
            check(child.returncode == 0, "Unclean broker shutdown")
            return dict(cpuMs=round((usage.ru_utime + usage.ru_stime) * 1000, 3),
                        peakKiB=usage.ru_maxrss // (1024 if sys.platform == "darwin" else 1))
        time.sleep(0.01)
    raise TimeoutError("Broker failed to drain")


def adopt(n):
    return dict(actorSessionId=ACTOR, workerId=uid(0, n), scope="worker",
                action="adopt", mutationId=f"matrix-{n}", reason="synthetic orphan recovery")


def retry(path, n, committed):
    params = adopt(n)
    reply, _ = request(path, LEASE, params)
    check(reply["idempotentReplay"] is True and reply["results"] == [committed[params["mutationId"]]],
          "Retry did not return the exact acknowledged outcome")
    request(path, LEASE, dict(params, action="acquire"), "MUTATION_ID_COLLISION")


def workload(path, count, committed):
    reads, writes = [], []
    query = dict(actorSessionId=ACTOR, workerId=uid(4, 0), view="all", limit=1)
    absent, _ = request(path, EVENTS, dict(query, workerId=uid(9, 0)))
    check(not absent["state"] and not absent["events"], "An archive-only worker entered live state")
    request(path, LEASE, dict(adopt(0), actorSessionId=uid(9, 0)), "ACTOR_NOT_AUTHORIZED")
    with ThreadPoolExecutor(max_workers=3) as pool:
        start = time.monotonic()
        for _ in range(count):
            params = adopt(len(committed))
            barrier = threading.Barrier(3)
            tickets = [pool.submit(request, path, method, body, barrier=barrier)
                       for method, body in [(EVENTS, query), (EVENTS, query), (LEASE, params)]]
            for ticket in tickets[:2]:
                page, duration = ticket.result()
                state, = page["state"]
                event, = page["events"]
                check(state["workerId"] == query["workerId"] and state["lifecycle"] == "working"
                      and event["eventId"] == uid(6, 0) and event["ordinal"] == 1,
                      "Reader observed an inconsistent event page")
                reads.append(duration)
            reply, duration = tickets[2].result()
            result, = reply["results"]
            check(reply["mutationId"] == params["mutationId"] and not reply["idempotentReplay"]
                  and result["workerId"] == params["workerId"] and result["code"] == "ACQUIRED"
                  and result["leaseVersion"] == 2 and result["currentController"] == CONTROLLER,
                  "Unexpected lease outcome")
            committed[params["mutationId"]] = result
            writes.append(duration)
        elapsed = ms(start)
    retry(path, len(committed) - 1, committed)
    return dict(readMs=reads, writeMs=writes, mixedMs=elapsed)


def trial(binary, candidate, state, env, cache, writes, committed, sample, *, exercise=workload):
    path = state.parent / "broker.sock"
    check(not os.path.lexists(path), "Unexpected preexisting listener")
    prepare_cache(state, cache)
    sample["stage"] = "startup"
    start = time.monotonic()
    child = subprocess.Popen([binary, "--state-dir", state, "--socket-path", path],
                             stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                             stderr=subprocess.DEVNULL, cwd=state, env=env)
    try:
        try:
            wait_for_owner(child, path)
            sample["healthyMs"] = ms(start)
        finally:
            sample["observedStartupMs"] = sample.get("healthyMs", ms(start))
        sample["stage"] = "workload"
        offline(candidate, state, env, "verify", expect_busy=True)
        sample.update(exercise(path, writes, committed))
        sample["stage"] = "shutdown"
        shutdown, _ = request(path, "broker.shutdown", {})
        check(shutdown["shuttingDown"] is True, "Shutdown was not acknowledged")
        sample.update(reap(child))
        check(not os.path.lexists(path), "Listener survived clean shutdown")
        sample["diskBytes"] = disk(state)
    finally:
        # Never send a signal to a PID learned via RPC.
        if child.poll() is None:
            child.kill()
            child.wait()


def attempt(root, source, images, profile, cache, dense, mode, spec, writes):
    sample = dict(stage="clone", mode=mode)
    committed = {}
    with tempfile.TemporaryDirectory(dir=root) as tmp:
        state = Path(tmp) / "state"
        state.mkdir()
        directory = state / "orchestration"
        shutil.copytree(source, directory)
        try:
            # Finish writing even a freshly copied fixture before requesting
            # advisory eviction. The broker never sees a shared writable inode.
            for p, _ in regular_files(state):
                with p.open("rb+") as stream:
                    os.fsync(stream.fileno())
            env = environment(Path(tmp))
            if mode == "sqlite":
                sample["stage"] = "activation"
                sample["activationMs"] = offline(images["sqlite"], state, env, "activate")
            check((directory / LOG).is_symlink() == (mode == "sqlite"), "Unexpected authority")
            sample["initialBytes"] = disk(state)
            trial(images[mode], images["sqlite"], state, env, cache, writes, committed, sample)
            sample["stage"] = "verification"
            if mode == "sqlite":
                sample["downgradeMs"] = offline(images[mode], state, env, "downgrade")
            check(len(committed) == writes, "Incomplete mutation workload")
            verify(directory, spec, committed, checkpoint=mode == "jsonl" and dense and profile != "smoke")
            sample.update(stage="verified", outcome="ok")
        except (RuntimeError, OSError, subprocess.TimeoutExpired, ValueError, KeyError,
                threading.BrokenBarrierError) as error:
            if isinstance(error, (TimeoutError, subprocess.TimeoutExpired)):
                outcome = "timeout"
            else:
                outcome = "hold" if isinstance(error, Held) else "failure"
            sample.update(outcome=outcome, reason=str(error) if isinstance(error, RuntimeError)
                          else type(error).__name__)
    return sample


def quantiles(values):
    # Missing readiness is right-censored. Never substitute the observed lower
    # bound as a successful duration or shrink the denominator.
    ordered = sorted(values, key=lambda n: math.inf if n is None else n)
    return {f"p{p}": ordered[math.ceil(p * len(ordered) / 100) - 1]
            for p in (50, 95, 99, 100)} if ordered else None


def summarize(rows, deadline):
    successes = [r for r in rows if r["outcome"] == "ok"]
    writes = [w for r in successes for w in r["writeMs"]]
    return dict(attempts=len(rows), verified=len(successes),
                outcomes={name: sum(r["outcome"] == name for r in rows)
                          for name in ("ok", "failure", "hold", "timeout")},
                deadlineMisses=sum(r.get("healthyMs", math.inf) > deadline for r in rows),
                healthyMs=quantiles([r.get("healthyMs") for r in rows]),
                worstObservedMs=max((r["observedStartupMs"] for r in rows
                                     if "observedStartupMs" in r), default=None),
                peakKiB=max((r["peakKiB"] for r in successes), default=None),
                cpuMs=quantiles([r["cpuMs"] for r in successes]),
                writeMs=quantiles(writes),
                readMs=quantiles([v for r in successes for v in r["readMs"]]),
                commitsPerSecond=(1000 * len(writes) / sum(r["mixedMs"] for r in successes)
                                  if successes else None))


def run(images, root, profile, cache, start):
    smoke = profile == "smoke"
    rounds, writes = (2, 4) if smoke else (20, 16)
    deadline = 120_000 if profile == "1gib" else 60_000
    sizes = PROFILES[profile]
    check(shutil.disk_usage(root).free >= (9 * sizes[0] + 4 * sizes[1] + 3 * sizes[2] + (256 << 20)),
          "Insufficient fixture disk headroom")
    source = root / "seed"
    dense = start == "checkpoint-due"
    spec = seed(source, sizes, writes, dense)
    emit(stage="seed", profile=profile, cache=cache, start=start, files=spec, deadlineMs=deadline)
    rows = {m: [] for m in MODES}
    for i in range(rounds):
        for mode in MODES if i % 2 == 0 else reversed(MODES):
            sample = attempt(root, source, images, profile, cache, dense, mode, spec, writes)
            rows[mode].append(sample)
            emit(round=i + 1, **sample)
    jsonl, sqlite = (summarize(rows[mode], deadline) for mode in MODES)
    complete = jsonl["verified"] == sqlite["verified"] == rounds
    checks = None
    if complete and not smoke:
        checks = dict(socket=sqlite["healthyMs"]["p95"] <= deadline,
                      memory=sqlite["peakKiB"] <= jsonl["peakKiB"],
                      latency=sqlite["writeMs"]["p95"] <= 1.1 * jsonl["writeMs"]["p95"],
                      throughput=sqlite["commitsPerSecond"] >= 0.9 * jsonl["commitsPerSecond"])
    emit(stage="summary", profile=profile, cache=cache, start=start,
         complete=complete, jsonl=jsonl, sqlite=sqlite, thresholds=checks)
    return 0 if complete and (smoke or all(checks.values())) else 2


def environment(root):
    tools = root / "empty"
    tools.mkdir()
    return dict(HOME=str(root), PATH=str(tools), XDG_STATE_HOME=str(root), TMPDIR=str(root), LANG="C")


def image(original, binary):
    meta = original.lstat()
    check(original.is_absolute() and stat.S_ISREG(meta.st_mode) and os.access(original, os.X_OK)
          and meta.st_uid == os.geteuid() and not meta.st_mode & 0o6022,
          "Require an owned, non-symlink, non-writable-by-others test executable")
    shutil.copyfile(original, binary)
    binary.chmod(0o700)
    with binary.open("rb") as stream:
        return digest(stream, binary.stat().st_size)


def main():
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument("--broker", type=Path, required=True, help="Absolute trusted candidate executable")
    parser.add_argument("--baseline", type=Path, help="Absolute corrected JSONL test executable")
    select = parser.add_mutually_exclusive_group(required=True)
    select.add_argument("--smoke", action="store_true")
    select.add_argument("--matrix", choices=("337mb", "1gib"))
    parser.add_argument("--cache", required=True, choices=("warm", "advisory"))
    parser.add_argument("--start", required=True, choices=("normal", "checkpoint-due"))
    opts = parser.parse_args()
    check(sys.platform in ("linux", "darwin"), "Unsupported host")
    check(opts.smoke or opts.baseline, "Matrix requires an explicit --baseline")
    check(opts.cache == "warm" or (sys.platform == "linux" and hasattr(os, "posix_fadvise")),
          "Advisory page eviction requires Linux")
    os.umask(0o077)
    with tempfile.TemporaryDirectory(prefix="cd-mx-", dir="/tmp") as tmp:
        root = Path(tmp)
        images = {mode: root / mode for mode in MODES}
        hashes = dict(jsonl=image(opts.baseline or opts.broker, images["jsonl"]),
                      sqlite=image(opts.broker, images["sqlite"]))
        check(opts.smoke or hashes["jsonl"] != hashes["sqlite"], "Matrix requires distinct builds")
        probe = subprocess.run([images["sqlite"], "--coordination-store-version"], env=environment(root),
                               cwd=root, stdin=subprocess.DEVNULL, capture_output=True, timeout=10)
        check(probe.returncode == 0 and probe.stdout == b"cyberdeck-coordination-sqlite-v1\n",
              "Broker lacks selected-store capability")
        emit(stage="images", platform=sys.platform, arch=os.uname().machine, sha256=hashes)
        return run(images, root, opts.matrix or "smoke", opts.cache, opts.start)


if __name__ == "__main__":
    sys.exit(main())
