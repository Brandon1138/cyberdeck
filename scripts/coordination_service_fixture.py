"""Deterministic, receipt-heavy v1 history for bench-coordination-service.py."""

import hashlib
import json
import os
from pathlib import Path

ORACLES = Path(__file__).resolve().parents[1] / "native/broker/tests/oracles/p2-coord"
LOG = "worker-coordination-v1.jsonl"
ARCHIVE = LOG + ".00000000-0000-4000-8000-000000000001.archive"
INBOX = "instructions.jsonl"
AT = "2026-12-15T00:00:00.000Z"
ACTOR = "11111111-1111-4111-8111-111111111111"
CONTROLLER = "orchestrator:fleet"


def check(condition, message):
    if not condition:
        raise RuntimeError(message)


def uid(group, n):
    return f"10000000-0000-4000-8{group:03}-{n:012}"


def encode(row):
    return (json.dumps(row, separators=(",", ":")) + "\n").encode()


def digest(stream, remaining):
    result = hashlib.sha256()
    while remaining:
        block = stream.read(min(remaining, 1 << 20))
        check(block, "Truncated fixture")
        result.update(block)
        remaining -= len(block)
    return result.hexdigest()


def write_rows(path, minimum, rows):
    count = size = 0
    proof = hashlib.sha256()
    with path.open("xb", buffering=1 << 20) as out:
        for line in rows:
            out.write(line)
            proof.update(line)
            size += len(line)
            count += 1
            if size >= minimum:
                break
        out.flush()
        os.fsync(out.fileno())
    return {"count": count, "bytes": size, "sha256": proof.hexdigest()}


def instructions():
    i = 0
    while True:
        yield encode(dict(id=uid(7, i), messageId=uid(8, i), actorSessionId=ACTOR,
                          targetSessionId=uid(4, i % 127), status="completed", hop=0,
                          message="Synthetic checkpoint " * 24, createdAt=AT, updatedAt=AT))
        i += 1


def history(targets, dense=False, archive=False):
    # Reuse synthetic oracle shapes. Omit the registration request hash after
    # changing the historical IDs. Only fresh RPCs can issue credentials.
    with (ORACLES / "journal.jsonl").open() as source:
        rows = [json.loads(next(source)) for _ in range(13)]
    orphan, renewal = rows[0], rows[12]
    worker = orphan["subjects"][0]["subjectId"]
    orphan["receipts"][0].pop("requestHash", None)
    for i in range(targets):
        orphan["transactionId"] = uid(1, i)
        orphan["subjects"][0]["lease"]["leaseId"] = uid(2, i)
        orphan["audits"][0]["auditId"] = uid(3, i)
        yield encode(orphan).replace(worker.encode(), uid(0, i).encode())

    # As in a checkpointed journal, retain historical audits and receipts
    # even when the subject revision has been superseded. Include closed events.
    tx_group = 9 if archive else 5
    original = renewal["subjects"][0]
    i = 0
    while True:
        k = i % 127
        subject = uid(9 if archive else 4, k)
        mutation = f"fixture-renew-{i}"
        renewal["transactionId"] = uid(tx_group, i)
        original["lease"]["leaseId"] = uid(2, k + targets)
        renewal["subjects"] = [original] if dense or i < 127 else []
        renewal["liveness"] = []
        if not i:
            renewal["liveness"] = [dict(controller=dict(controllerId=CONTROLLER,
                familyId=CONTROLLER, scope=dict(kind="fleet", scopeId="fleet")),
                session=dict(sessionId=ACTOR, generation=1), observedAt=AT,
                state="connected", reason="synthetic disconnected controller")]
        audit, receipt = renewal["audits"][0], renewal["receipts"][0]
        audit["auditId"] = uid(3, i + targets)
        audit["mutationId"] = receipt["mutationId"] = receipt["result"]["mutationId"] = mutation
        renewal["events"] = []
        if i % 8 == 0:
            renewal["events"] = [dict(schemaVersion=1, eventId=uid(6, i), ordinal=i // 8 + 1,
                sequence=i // (8 * 127) + 1, workerId=subject, taskId=subject,
                controllerLeaseVersion=4, kind="PROGRESS", severity="info",
                interventionRequired=False, summary="Synthetic progress", continuation="continuing",
                evidenceRefs=[], changedAssumptions=[], timestamp=AT, receivedAt=AT,
                submissionHash="b" * 64, state="closed")]
        yield encode(renewal).replace(worker.encode(), subject.encode())
        i += 1


def seed(directory, sizes, targets, dense):
    directory.mkdir()
    with (ORACLES / "bindings.jsonl").open("rb") as source:
        binding = source.readline()
    check(json.loads(binding)["sessionId"] == ACTOR, "Unexpected synthetic oracle binding")
    (directory / "bindings.jsonl").write_bytes(binding)
    spec = {LOG: write_rows(directory / LOG, sizes[0], history(targets, dense)),
            INBOX: write_rows(directory / INBOX, sizes[1], instructions()),
            ARCHIVE: write_rows(directory / ARCHIVE, sizes[2], history(0, archive=True))}
    check(spec[LOG]["count"] >= targets + 127, "Seed too short for the requested workload")
    return spec


def check_checkpoint(stream, archive, spec, targets):
    # A checkpoint retains every transaction and all receipt/audit occurrences.
    # The rotating 127 workers keep only their first and last subject revisions.
    count = spec["count"]
    with archive.open("rb") as source:
        check(digest(source, spec["bytes"]) == spec["sha256"] and not source.read(1),
              "Checkpoint did not preserve the original input")
        source.seek(0)
        for i in range(count):
            expected = json.loads(source.readline())
            if targets + 127 <= i < count - 127:
                expected["subjects"] = []
            check(json.loads(stream.readline()) == expected, f"Checkpoint row {i} differs")


def verify(directory, spec, committed, checkpoint):
    archives = [p for p in directory.glob(LOG + ".*.archive") if p.name != ARCHIVE]
    check(len(archives) == int(checkpoint), "Unexpected checkpoint stratum")
    for name in [ARCHIVE, INBOX, LOG]:
        path = directory / name
        check(path.is_file() and not path.is_symlink(), f"Missing regular {name}")
        with path.open("rb") as stream:
            if name == LOG and checkpoint:
                check_checkpoint(stream, archives[0], spec[LOG], len(committed))
            else:
                check(digest(stream, spec[name]["bytes"]) == spec[name]["sha256"],
                      f"Changed synthetic prefix in {name}")
            if name != LOG:
                check(not stream.read(1), f"Unexpected append in {name}")
                continue
            pending = dict(committed)
            disconnects = 0
            for line in stream:
                check(line.endswith(b"\n"), "Uncommitted tail after shutdown")
                transaction = json.loads(line)
                receipt, = transaction["receipts"]
                key = receipt["mutationId"]
                if key.startswith(f"broker:orc-liveness:{ACTOR}:1:disconnected:"):
                    observation, = transaction["liveness"]
                    check(observation["state"] == "disconnected" and
                          observation["session"] == dict(sessionId=ACTOR, generation=1)
                          and receipt["operation"] == "liveness", "Incorrect startup correction")
                    disconnects += 1
                    continue
                check(key in pending, "Missing, duplicate or unacknowledged mutation")
                result = pending.pop(key)
                subject, = transaction["subjects"]
                audit, = transaction["audits"]
                outcome, = receipt["result"]["outcomes"]
                check(receipt["operation"] == "adopt" and audit["mutationId"] == key and
                      audit["outcome"] == outcome["code"] == result["code"] and
                      audit["subjectId"] == subject["subjectId"] == outcome["subjectId"] == result["workerId"]
                      and subject["lease"]["version"] == outcome["leaseVersion"] == result["leaseVersion"]
                      and subject["lease"]["expiresAt"] == outcome["leaseExpiresAt"] == result["leaseExpiresAt"]
                      and subject["lease"]["controller"]["controllerId"] == CONTROLLER,
                      "Subject, audit, receipt and acknowledged response differ")
            check(not pending and disconnects == 1, "Lost acknowledgement or startup correction")
