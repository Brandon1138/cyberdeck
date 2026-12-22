"""Copied to a private PATH as codex and node by prove-strigoi-maintenance.py."""

import fcntl
import json
import os
from pathlib import Path
import select
import sys
import time
import tty
import uuid


def publish(path, value):
    pending = path.with_suffix(".pending")
    pending.write_text(json.dumps(value))
    pending.replace(path)


def serve(root, session):
    # A new launch, even one that immediately exits, invalidates the proof.
    boot = uuid.uuid4().hex
    with (root / "launches").open("a") as log:
        log.write(f"{session} {os.getpid()} {boot}\n")
    with (root / "running").open("x") as lifetime:
        fcntl.flock(lifetime, fcntl.LOCK_EX)
        tty.setraw(0)
        print("› fixture ready\r", flush=True)
        seq = 0
        previous = None
        pending = b""
        deadline = time.monotonic() + 120
        while time.monotonic() < deadline and (root / "alive").is_file():
            # The only side channel is a fixture-local fresh challenge. No
            # transcript, control directive or broker data passes through it.
            challenge = root / "challenge"
            if challenge.exists():
                nonce = challenge.read_text()
                if nonce != previous:
                    previous = nonce
                    seq += 1
                    publish(root / "answer", [session, os.getpid(), os.getppid(), boot, seq, nonce])
            if select.select([0], [], [], 0.02)[0]:
                chunk = os.read(0, 4096)
                if not chunk:
                    return
                pending += chunk
                while b"\n" in pending:
                    line, pending = pending.split(b"\n", 1)
                    if line.startswith(b"probe "):
                        seq += 1
                        nonce = line[6:].decode("ascii")
                        print(f"reply {boot} {seq} {nonce}\r", flush=True)


def main():
    exe = Path(__file__).resolve()
    root = exe.parent.parent
    args = sys.argv[1:]
    if (exe.parent.name != "bin" or not root.name.startswith("cd-proof-")
            or os.environ.get("HOME") != str(root / "home")
            or not (root / "alive").is_file()):
        raise SystemExit("fixture environment required")
    if exe.name == "codex" and args[:2] == ["debug", "models"]:
        print(json.dumps({"models": [{"slug": "fixture-local", "visibility": "list"}]}))
    elif exe.name == "codex" and args == ["remote-control", "start", "--json"]:
        print('{"status":"connected"}')
    elif (exe.name == "node" and len(args) > 2
          and args[0].endswith("/providers/codex/remote-mcp-launch.js")
          and args[1] == "--actor-session" and os.isatty(0)):
        serve(root, str(uuid.UUID(args[2])))
    else:
        raise SystemExit("unexpected fake provider invocation")


if __name__ == "__main__":
    main()
