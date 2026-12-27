# Strigoi maintenance restart acceptance

Run from the root of the **integrated checkout** on a Unix fixture host with Python 3.9+, the offline native dependencies and permission to bind a private Unix socket.

```sh
rtk proxy python3 -I -B scripts/prove-strigoi-maintenance.py --fixture
rtk proxy env CARGO_TARGET_DIR="$PWD/native/target" \
  CARGO_BUILD_JOBS=3 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 \
  CARGO_INCREMENTAL=0 python3 -I -B scripts/prove-strigoi-maintenance.py
```

Only the second command can certify the broker scenario. It must exit zero through the intentional stop. An unsupported RPC, a timeout or denied socket bind fails the run. The fixture command checks the fake provider on a real PTY, operator file handling, stage corruption, unsafe detached replies and the wire client over an unnamed socket pair. It requires no broker.

## What the native run exercises

1. Build the checkout's Rust broker with Cargo offline, locked and without allocator features. Copy the build under a fresh private directory. The broker receives explicit home, state, working directory and socket paths. Its entire PATH contains two fake executables. The fake `codex` answers discovery and preflight using an empty synthetic login placeholder. The fake `node` plays the interactive provider at the launcher boundary. No installed daemon, model, tmux session or CLI distribution participates.
2. Require an authenticated prepare without a resident to hold. Configure Strigoi with the synthetic model. Check ownership via `strigoi.inspect` and exchange fresh challenges via `session.send` and `session.snapshot`. Reject quote-only prepare and a marker naming the wrong PID.
3. Use `strigoi.maintenance` with one lowercase request UUID per operation, including retries. The caller exclusively creates and holds `<state>/maintenance-<requestId>.operator` mode 0600 containing its decimal PID. Only prepare carries the audit quote. Verify detached and ready against the served PID, the original session, incarnation, generation and the provider's independently observed parent PID. Corrupt a staged copy, detect the digest mismatch, abort and verify the original broker still drives the PTY.
4. Prepare again, verify the staged copy and recheck status before shutting down only the isolated child. The same caller keeps the operator marker in place through `broker.shutdown`, restart and adoption. After child exit and socket removal, issue a fresh file challenge to the fake provider. It must answer with the same launch UUID, PID, parent, session and next sequence number. This private side channel tests continuity while the broker is absent. Ordinary PTY replies share that counter.
5. Replace the disposable executable with the verified copy of the same build. Start a new broker on the same state and socket. Reject adoption under the aborted request, check that session writes remain fenced, then adopt and repeat the same request. Require attached status, exactly one provider launch, the same catalog identity and a new PTY reply. Use `session.stop` to verify provider exit by lifetime lock release and persisted operator suspension via inspect.

The harness checks the broker contract directly. Staging and corruption belong to the test driver. This does not qualify CLI orchestration, cross-version migration, a real provider, or a host restart. Cleanup targets only the private temporary tree and owned child handles. The fake provider also exits on fixture removal or a 120-second deadline.

## CLI and resident initiation

Run these checks with a freshly built debug broker under `native/target` or the explicit
`CARGO_TARGET_DIR` used for that build. Use the repository's Node toolchain and installed
development dependencies.

```sh
rtk proxy node --test scripts/prove-strigoi-cli.mjs
rtk proxy node --test scripts/prove-501-native.mjs
```

The first harness uses the production maintenance coordinator, native broker, supervisor,
process checks and PTY. Its private build shim deliberately fails once, then stages the
prebuilt broker. It verifies the original is usable after failure, rejects an unrelated
caller with the right session ID, initiates a replacement from the fixture provider, checks
a repeated request and requires a fresh PTY reply from the original generation.

To test an upgrade, set `CYBERDECK_TEST_PREVIOUS_BROKER` to an absolute path to a
trusted, distinct, supervisor-capable binary when running `prove-strigoi-cli.mjs`.
The harness copies that executable into its private launcher. It checks the original
digest after a failed build and the candidate digest after the successful handoff.
The default run uses the same binary for both stages.

The same harness then starts a second live session and restarts the private broker through the
501 relay, with a signed decision and an in-memory queue. It checks that the request is refused
without `stopOtherSessions`, that the second session ends, and that the resident keeps its
process, session and launch record.

To exercise a signed upgrade with only the resident present, run the first harness
again in its single-session mode. Use distinct trusted test binaries. This variant
submits `maintain-strigoi` with `stopOtherSessions=false`, requires an empty stopping
list and signs the exact challenge. It verifies the new PID and digest, continuity
of the original resident and a fresh PTY response. Run both variants to cover
the refusal and stop paths as well.

```sh
CYBERDECK_TEST_PREVIOUS_BROKER="$previous_test_binary" CYBERDECK_TEST_SIGNED_SOLO=1 \
  node --test scripts/prove-strigoi-cli.mjs
```

The second harness pairs synthetic keys and a simulated issue queue with the real local broker.
It covers both roles with both text and voice-transcript approval, altered-channel refusal,
reopened ledgers, direct follow-up, exact results and duplicate prevention. It never uses an
installed relay, a real account or a microphone.

These are isolated acceptance checks. A successful run does not certify a production installation,
a live voice channel, an authenticated phone session or an operating system reboot.
An upgrade run covers only the two tested binaries with fixture data.
See the [operator procedure](strigoi-maintenance.md).
