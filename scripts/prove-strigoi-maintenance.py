"""Opt-in local acceptance. No installed broker, default socket or real provider."""

import argparse
import base64
from contextlib import contextmanager
import fcntl
import hashlib
import json
import os
from pathlib import Path
import pty
import select
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import uuid


HERE = Path(__file__).resolve().parent
RPC = "strigoi.maintenance"
IDENTITY = {"sessionId", "incarnation", "generation", "supervisorPid"}
FIELDS = IDENTITY | {"phase", "requestId", "brokerPid", "ready"}
TIMEOUT = 10


class Failure(Exception):
    pass


def require(condition, detail):
    if not condition:
        raise Failure(detail)


def await_value(description, probe):
    deadline = time.monotonic() + TIMEOUT
    while time.monotonic() < deadline:
        result = probe()
        if result:
            return result
        time.sleep(0.025)
    raise Failure("timeout waiting for " + description)


def build(root):
    env = dict(os.environ, CARGO_BUILD_JOBS="3", CARGO_PROFILE_DEV_DEBUG="0",
               CARGO_PROFILE_TEST_DEBUG="0", CARGO_INCREMENTAL="0")
    env.setdefault("CARGO_TARGET_DIR", str(root / "target"))
    proc = subprocess.run(
        ["cargo", "--offline", "build", "--manifest-path", "native/Cargo.toml",
         "--locked", "--no-default-features", "-p", "cyberdeck-broker",
         "--bin", "cyberdeck-broker", "--message-format=json-render-diagnostics"],
        cwd=HERE.parent, check=True, stdout=subprocess.PIPE, env=env)
    manifest = HERE.parent / "native/broker/Cargo.toml"
    artifacts = [Path(row["executable"]) for row in map(json.loads, proc.stdout.splitlines())
                 if row.get("executable") and row["manifest_path"] == str(manifest)
                 and row["target"]["name"] == "cyberdeck-broker"]
    require(len(artifacts) == 1, "expected one broker artifact from this checkout")
    return artifacts[0]


def digest(path):
    return hashlib.sha256(path.read_bytes()).digest()


def stage(source, dest, corrupt=False):
    expected = digest(source)
    shutil.copyfile(source, dest)
    if corrupt:
        with dest.open("ab") as candidate:
            candidate.write(b"fault")
    if digest(dest) != expected:
        raise Failure("staged broker digest mismatch")
    dest.chmod(0o700)


@contextmanager
def operator(state, request, pid=None):
    path = state / f"maintenance-{request}.operator"
    fd = os.open(path, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600)
    try:
        with os.fdopen(fd, "w") as marker:
            marker.write(str(pid or os.getpid()))
            marker.flush()
            yield
    finally:
        path.unlink()


def validate(row, request, broker_pid, identity, phase):
    require(isinstance(row, dict) and FIELDS <= row.keys() <= FIELDS | {"reason"},
            "incomplete or unexpected maintenance response fields")
    require(row["requestId"] == request and type(row["brokerPid"]) is int
            and row["brokerPid"] == broker_pid,
            "wrong operation or serving broker")
    actual = row["phase"] if row["phase"] in ("held", "attached", "detached", "aborted") else "invalid"
    require(actual == phase, f"expected {phase}, got {actual}")
    if "reason" in row:
        require(isinstance(row["reason"], str), "invalid maintenance reason")
    if phase == "held":
        require(row["ready"] is False and row.get("reason"), "ambiguous refusal")
        return
    require(type(row["ready"]) is bool and (phase == "aborted" or row["ready"]),
            "maintenance not ready")
    for field in IDENTITY:
        require(row[field] == identity[field] and type(row[field]) is type(identity[field]),
                f"maintenance changed {field}")
    require(row["supervisorPid"] > 1 and row["supervisorPid"] != broker_pid,
            "no independent supervisor")


def request_on(stream, pid, method, params):
    with stream.makefile("rb") as reader:
        def send(index, name, args):
            frame = dict(type="request", id=index, method=name, params=args)
            stream.sendall(json.dumps(frame).encode() + b"\n")
            reply = json.loads(reader.readline(1024 * 1024))
            require(reply["type"] == "response" and reply["id"] == index
                    and type(reply["ok"]) is bool, "uncorrelated broker response")
            return reply

        status = send(1, "broker.status", {})
        require(status["ok"] and status["result"]["healthy"] is True
                and status["result"]["pid"] == pid, "socket does not belong to this test child")
        active = status["result"]["workers"]["activeWorkers"]
        require(type(active) is int and active == 0, "unexpected worker in fixture")
        return send(2, method, params)


class Fixture:
    def __init__(self, root):
        self.root = root
        self.state = root / "state"
        self.sock = root / "broker.sock"
        self.bin = root / "bin"
        self.work = root / "work"
        self.binary = root / "dist/native/cyberdeck-broker"
        home = root / "home"
        codex = home / ".codex"
        for directory in (self.state, self.bin, self.work, self.binary.parent, codex):
            directory.mkdir(mode=0o700, parents=True)
        (root / "alive").touch()
        (codex / "auth.json").write_text("{}")
        self.env = dict(HOME=str(home), CODEX_HOME=str(codex), PATH=str(self.bin),
                        TMPDIR=str(root), XDG_STATE_HOME=str(self.state),
                        CYBERDECK_BROKER_SOCKET=str(self.sock), LANG="C")
        provider = (HERE / "strigoi-maintenance-provider.py").read_text()
        require(not any(c.isspace() for c in sys.executable), "Python path must fit a shebang")
        for name in ("codex", "node"):
            path = self.bin / name
            path.write_text(f"#!{sys.executable} -I\n" + provider)
            path.chmod(0o700)
        self.child = None
        self.identity = {}
        self.boot = None
        self.seq = 0

    def single_launch(self):
        launches = (self.root / "launches").read_text().splitlines()
        require(launches == [f"{self.identity['sessionId']} {self.pid} {self.boot}"],
                "provider was replaced or launched more than once")

    def challenge(self):
        nonce = uuid.uuid4().hex
        pending = self.root / "challenge.pending"
        pending.write_text(nonce)
        pending.replace(self.root / "challenge")

        def answer():
            path = self.root / "answer"
            if path.exists():
                reply = json.loads(path.read_text())
                if reply[-1] == nonce:
                    return reply

        actor, pid, parent, boot, seq, _ = await_value("fresh provider challenge", answer)
        if self.boot is None:
            self.pid, self.boot = pid, boot
            self.identity["supervisorPid"] = parent
        require(actor == self.identity["sessionId"] and parent == self.identity["supervisorPid"]
                and pid == self.pid and boot == self.boot and seq == self.seq + 1,
                "provider identity, parent or sequence discontinuity")
        self.seq = seq
        self.single_launch()

    def stopped(self):
        with (self.root / "running").open() as lifetime:
            try:
                fcntl.flock(lifetime, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                return False
            return True

    def exchange(self, method, params):
        require(self.child.poll() is None, "test broker already exited")
        with socket.socket(socket.AF_UNIX) as stream:
            stream.settimeout(TIMEOUT)
            stream.connect(str(self.sock))
            return request_on(stream, self.child.pid, method, params)

    def rpc(self, method, **params):
        reply = self.exchange(method, params)
        if reply["ok"] is not True:
            raise Failure(f"{method} failed: {reply['error']['code']}")
        return reply["result"]

    def start(self):
        require(not self.sock.exists(), "broker socket still present")
        with (self.root / "broker.log").open("ab") as log:
            self.child = subprocess.Popen(
                [self.binary, "--socket-path", self.sock, "--state-dir", self.state],
                cwd=self.work, env=self.env, stdin=subprocess.DEVNULL,
                stdout=log, stderr=log, start_new_session=True)

        def ready():
            if self.child.poll() is not None:
                denied = b"Operation not permitted" in (self.root / "broker.log").read_bytes()
                raise Failure("broker startup denied (EPERM)" if denied else "broker exited at startup")
            return self.sock.is_socket()

        await_value("isolated broker socket", ready)
        self.rpc("broker.status")

    def shutdown(self, request=None):
        if request is not None:
            self.only_resident()
            self.maintenance("status", request, "detached")
            self.challenge()
        else:
            require(self.stopped() and self.suspended(), "unexpected live resident at cleanup")
        require(self.rpc("broker.shutdown")["shuttingDown"] is True, "shutdown refused")
        require(self.child.wait(TIMEOUT) == 0 and not self.sock.exists(),
                "test broker did not shut down cleanly")

    def close(self):
        # Only the owned child handle may be signalled. Never signal RPC PIDs.
        (self.root / "alive").unlink(missing_ok=True)
        if self.child and self.child.poll() is None:
            self.child.terminate()
            try:
                self.child.wait(TIMEOUT)
            except subprocess.TimeoutExpired:
                self.child.kill()
                self.child.wait(TIMEOUT)
        if (self.root / "running").exists():
            await_value("fake provider exit", self.stopped)

    def maintenance(self, action, request, phase, refusal=()):
        params = dict(action=action, requestId=request)
        if action == "prepare":
            params["approval"] = dict(kind="operator-request", quote="Synthetic maintenance test")
        reply = self.exchange(RPC, params)
        if reply["ok"] is not True:
            code = reply["error"]["code"]
            if phase == "held" and code.endswith(refusal):
                return
            raise Failure(f"{RPC} {action} failed: {code}")
        try:
            validate(reply["result"], request, self.child.pid, self.identity, phase)
        except Failure as err:
            raise Failure(f"{RPC} {action}: {err}") from err

    def inspect_active(self):
        reply = self.rpc("strigoi.inspect")
        state = reply["state"]
        if state.get("hold"):
            raise Failure(f"resident hold: {state['hold']['code']}")
        if reply["ownership"] != "owned" or reply["readiness"] not in ("passive", "ready"):
            return False
        runtime = reply["runtime"]
        actor = state["activeBinding"]["sessionId"]
        generation = state["activeGeneration"]
        require(type(generation) is int and type(state["incarnation"]) is int
                and state["desired"] == "enabled" and runtime["id"] == actor
                and runtime["generation"] == generation and runtime["executionState"] == "active"
                and runtime["exitCode"] is None and state["incarnation"] > 0 and generation > 0,
                "inconsistent resident runtime")
        current = dict(sessionId=actor, incarnation=state["incarnation"], generation=generation)
        if not self.identity:
            self.identity = current
        require(current.items() <= self.identity.items(), "resident identity changed")
        return True

    def suspended(self):
        reply = self.rpc("strigoi.inspect")
        return reply["state"]["desired"] == "suspended" and reply["ownership"] != "owned"

    def only_resident(self):
        sessions = self.rpc("session.list")
        require(len(sessions) == 1 and sessions[0]["id"] == self.identity["sessionId"]
                and sessions[0]["generation"] == self.identity["generation"],
                "expected exactly the original resident in the isolated session catalog")

    def roundtrip(self):
        await_value("owned active Strigoi", self.inspect_active)
        self.only_resident()
        self.challenge()
        actor = self.identity["sessionId"]
        nonce = uuid.uuid4().hex
        data = base64.b64encode(f"probe {nonce}\n".encode()).decode()
        require(self.rpc("session.send", sessionId=actor, data=data)["sent"] is True,
                "provider write rejected")
        expected = f"reply {self.boot} {self.seq + 1} {nonce}".encode()

        def replay():
            return base64.b64decode(self.rpc("session.snapshot", sessionId=actor)["data"])

        def answered():
            snapshot = replay()
            require(snapshot.count(expected) <= 1, "duplicate provider output")
            return expected in snapshot

        await_value("provider PTY reply", answered)
        self.seq += 1
        self.challenge()

    def prepare(self, request):
        self.only_resident()
        self.maintenance("prepare", request, "detached")
        self.maintenance("prepare", request, "detached")
        self.maintenance("status", request, "detached")
        self.challenge()

    def inject_stage_failure(self):
        before = (self.binary.stat().st_ino, digest(self.binary))
        try:
            stage(self.binary, self.binary.with_suffix(".bad"), corrupt=True)
        except Failure as err:
            require(str(err) == "staged broker digest mismatch", "unrelated staging failure")
        else:
            raise Failure("corrupt stage accepted")
        require(before == (self.binary.stat().st_ino, digest(self.binary)),
                "failed stage modified running binary")

    def prove(self):
        artifact = build(self.root)
        stage(artifact, self.binary)
        # Another checkout may also be publishing into a shared Cargo target.
        source = str(HERE.parent / "native/broker/src/main.rs").replace(" ", "\\ ")
        require(source in artifact.with_suffix(".d").read_text()
                and digest(artifact) == digest(self.binary), "broker build changed under fixture")
        self.start()
        first = self.child.pid
        empty = str(uuid.uuid4())
        with operator(self.state, empty):
            self.maintenance("prepare", empty, "held")
        print("PASS  missing resident held without shutdown", flush=True)

        self.rpc("strigoi.configure", provider="codex", model="fixture-local",
                 cwd=str(self.work), mutationId=str(uuid.uuid4()))
        self.roundtrip()
        print("PASS  isolated Rust broker and simulated Codex PTY answered", flush=True)

        denied = ("UNAUTHORIZED", "FORBIDDEN", "OPERATOR_REQUIRED", "DENIED")
        self.maintenance("prepare", str(uuid.uuid4()), "held", denied)
        mismatch = str(uuid.uuid4())
        with operator(self.state, mismatch, pid=first):
            self.maintenance("prepare", mismatch, "held", denied)
        self.roundtrip()
        print("PASS  quote alone and mismatched caller PID refused", flush=True)

        stale = str(uuid.uuid4())
        with operator(self.state, stale):
            self.prepare(stale)
            self.inject_stage_failure()
            self.maintenance("abort", stale, "aborted")
            self.roundtrip()
            print("PASS  corrupt stage aborted, original broker still owns provider", flush=True)

        request = str(uuid.uuid4())
        with operator(self.state, request):
            self.prepare(request)
            candidate = self.binary.with_suffix(".next")
            stage(self.binary, candidate)
            self.shutdown(request)
            # The challenge is generated only after wait() and socket removal.
            self.challenge()
            require(not self.sock.exists(), "unexpected broker returned during outage")
            print("PASS  same provider answered while test broker absent", flush=True)
            candidate.replace(self.binary)
            self.start()
            require(self.child.pid != first, "replacement broker PID unchanged")
            with operator(self.state, stale):
                self.maintenance("adopt", stale, "held", ("STALE", "STALE_REQUEST", "MISMATCH"))
            self.maintenance("status", request, "detached")
            # A stale adopter must not be able to write through the session API.
            blocked = self.exchange("session.send", dict(
                sessionId=self.identity["sessionId"], data=base64.b64encode(b"probe stale\n").decode()))
            require(blocked["ok"] is False and blocked["error"]["code"].startswith(
                ("SESSION_", "STRIGOI_", "NOT_SESSION_CONTROLLER")), "unfenced or unknown PTY")
            self.challenge()
            self.maintenance("adopt", request, "attached")
            self.maintenance("adopt", request, "attached")
            self.maintenance("status", request, "attached")
            self.roundtrip()
            print("PASS  stale adoption refused, current adoption and retry preserve PTY", flush=True)

        self.rpc("session.stop", sessionId=self.identity["sessionId"])
        await_value("intentional provider stop", self.stopped)
        await_value("operator suspension and release of ownership", self.suspended)
        self.single_launch()
        self.shutdown()
        print("PASS  intentional stop released provider and suspended Strigoi")


def fixture_checks(test):
    """Usable without bind(2). This mode never certifies a broker."""
    def codex(*args):
        data = subprocess.check_output([test.bin / "codex", *args], env=test.env,
                                       cwd=test.work, timeout=TIMEOUT)
        return json.loads(data)

    require(codex("debug", "models")["models"][0]["slug"] == "fixture-local", "fake catalog")
    require(codex("remote-control", "start", "--json")["status"] == "connected", "fake preflight")
    session = str(uuid.uuid4())
    test.identity = dict(sessionId=session, incarnation=1, generation=1)
    master, slave = pty.openpty()
    try:
        launcher = test.root / "dist/src/providers/codex/remote-mcp-launch.js"
        test.child = subprocess.Popen([test.bin / "node", launcher, "--actor-session", session],
                                      env=test.env, cwd=test.work, stdin=slave, stdout=slave)
        test.challenge()
        require(not test.stopped(), "provider is not holding the lifetime lock")
        nonce = uuid.uuid4().hex
        os.write(master, f"probe {nonce}\n".encode())
        output = bytearray()

        def replied():
            if select.select([master], [], [], 0.05)[0]:
                output.extend(os.read(master, 4096))
            return f"reply {test.boot} 2 {nonce}".encode() in output

        await_value("fixture PTY reply", replied)
        test.seq += 1
        test.challenge()
        (test.root / "alive").unlink()
        require(test.child.wait(TIMEOUT) == 0 and test.stopped(), "provider failed to exit")
    finally:
        os.close(slave)
        os.close(master)
    print("PASS  fixture catalog, preflight, PTY, fresh challenges, single launch and exit")

    test.binary.write_bytes(b"synthetic build")
    test.inject_stage_failure()
    request = str(uuid.uuid4())
    with operator(test.state, request):
        path = test.state / f"maintenance-{request}.operator"
        require(path.stat().st_mode & 0o777 == 0o600 and path.read_text() == str(os.getpid()),
                "invalid operator file")
    require(not path.exists(), "operator file leaked")
    print("PASS  corrupt stage refused without replacement, private marker created and removed")

    pid = test.child.pid
    row = dict(test.identity, requestId=request, brokerPid=pid, phase="detached", ready=True)
    validate(row, request, pid, test.identity, "detached")
    for bad in (dict(phase="held"), dict(ready=False), dict(ready=1), dict(requestId="wrong"),
                dict(brokerPid=0), dict(supervisorPid=pid), dict(generation=2),
                dict(incarnation=2), dict(sessionId="other"), dict(secret="unexpected")):
        try:
            validate({**row, **bad}, request, pid, test.identity, "detached")
        except Failure:
            continue
        raise Failure("unsafe detached proof accepted")
    print("PASS  detached validator rejected 10 unsafe variants")

    for claimed, workers in [(pid, 0), (0, 0), (pid, 1)]:
        client, peer = socket.socketpair()
        with client, peer:
            client.settimeout(1)
            peer.settimeout(1)
            status = dict(pid=claimed, healthy=True, workers=dict(activeWorkers=workers))
            for index, result in enumerate([status, row], 1):
                reply = dict(type="response", id=index, ok=True, result=result)
                peer.sendall(json.dumps(reply).encode() + b"\n")
            allowed = claimed == pid and workers == 0
            try:
                reply = request_on(client, pid, RPC, dict(action="status", requestId=request))
            except Failure:
                require(not allowed, "rejected valid fixture peer")
            else:
                require(allowed and reply["result"] == row, "unsafe fixture peer accepted")
            client.shutdown(socket.SHUT_WR)
            with peer.makefile("rb") as reader:
                sent = [json.loads(line)["method"] for line in reader]
            require(sent == ["broker.status"] + ([RPC] if allowed else []), "unsafe wire request")
    print("PASS  socket pair gated RPC on child PID and empty worker inventory")
    print("FIXTURE ONLY  native broker maintenance was not exercised")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--fixture", action="store_true", help=fixture_checks.__doc__)
    args = parser.parse_args()
    os.umask(0o077)
    with tempfile.TemporaryDirectory(prefix="cd-proof-", dir="/tmp") as directory:
        test = Fixture(Path(directory).resolve())
        try:
            if args.fixture:
                fixture_checks(test)
            else:
                test.prove()
        finally:
            test.close()


if __name__ == "__main__":
    try:
        main()
    except (Failure, OSError, subprocess.SubprocessError) as err:
        sys.exit(f"FAIL  {err}")
