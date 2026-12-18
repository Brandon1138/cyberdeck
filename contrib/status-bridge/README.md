# Experimental browser-to-Mac status bridge

A single-operator prototype for checking a running Cyberdeck broker from a phone or a remote browser. It is not part of the installed Cyberdeck CLI and nothing starts on install.

By default the browser adds one fixed worker-status request to a queue. The Mac polls outbound, reads
`local.worker.v1.snapshot` on its existing Unix socket, and returns a timestamp and two
counts (terminal and nonterminal). No inbound connection to the Mac. No raw broker output,
repository content, session IDs, prompts, tool access, provider credentials, worker launches,
merges, or deployments in status mode. Counts cover the whole broker, including terminal workers still known
to it; they do not represent per-project or actively executing counts.

## Try it locally

Use Node 24.18+ and this checkout. Start with a Cyberdeck broker already running as your login
user. Use your `CYBERDECK_BROKER_SOCKET` override if set. The default is
`/tmp/cyberdeck-$(id -u).sock`. Neither bridge process starts or
restarts the broker.

Generate two **different** 32-byte hex secrets (for instance with `openssl rand -hex 32`).
Keep them in a password or secret manager, out of URLs, shell history, chat, source and logs.
For a local test, use a private SQLite directory and supply the following environment values
to the respective command:

| Process | Environment | Command |
| --- | --- | --- |
| Queue | `BRIDGE_DB` (absolute file path in an existing private directory), `BRIDGE_DISPATCH_TOKEN`, `BRIDGE_WORKER_TOKEN`, optional `BRIDGE_PORT` (default 8751) | `node contrib/status-bridge/bridge.mjs queue` |
| Mac poller | `BRIDGE_URL=http://127.0.0.1:8751`, `BRIDGE_WORKER_TOKEN`, `BRIDGE_BROKER_SOCKET` | `node contrib/status-bridge/bridge.mjs worker` |

Open `http://127.0.0.1:8751/`, enter only the dispatcher token and hit **New status request**.
Use **Check last request** to fetch the result. If the send fails, **Retry same request**
reuses the existing ID. It never silently submits new work. The page retains only the request ID in tab storage; enter the
dispatcher token again on reload. With the Mac poller off, a submitted job remains queued
until pickup or expiry; a live poller with a missing broker reports **broker unavailable**.

## Remote pilot (not deployed by this change)

Deploy only the queue and these browser assets on an owner-approved host, with a persistent
private SQLite directory and Node 24.18+. It listens on loopback; front it with a trusted HTTPS
reverse proxy at a dedicated origin, ideally behind an additional owner-only access policy that
both the browser and the Mac poller can satisfy. Preserve the `Authorization` header for the
app, don't log it or request bodies, and set request/rate limits at the proxy. The Mac worker
needs only its own token and that HTTPS origin; the browser needs only the dispatcher token.
This prototype has shared role credentials and no multi-user identity, admin panel, token
distribution, hosted service, or macOS login/startup automation. Restart with rotated credentials
to revoke access, or stop the Mac poller to stop status collection.

The queue and Mac communicate only via normal HTTPS; the browser and queue never receive the
Mac's socket path. Status mode has one fixed request type and no remote choice of paths or methods.
The per-job claim token is distinct from the worker credential and is not returned to the
browser. At most one poller can claim a job. A lost claim or lost completion does not reassign
the job. It expires instead, so an expired job says **no result**, not **nothing ran**. This
prototype keeps requests and their idempotency IDs for up to 24 hours of active maintenance
(pruning on dispatcher traffic). A missing request ID can only create work if its embedded
issuance time is less than ten minutes old. An ID that has been pruned cannot create work
again. The queue allows one minute of clock lead for clients. Queued jobs expire after ten
minutes and claims after thirty seconds. There is a 512-record capacity; use a private queue for this pilot, not a public API.

Live operator acceptance: from a phone on a separate network, with the Mac awake but locked,
request status and verify one result with the broker's timestamp. Then stop the poller and
confirm that new requests stay queued, rather than looking like they ran. This requires actual
hosting and Mac setup. Do not treat the localhost tests as that acceptance.

## Tests

`node --test contrib/status-bridge/*.test.mjs`

This checks HTTP roles, durable request and claim semantics, the fixed broker JSONL exchange
over a loopback test fixture, and aggregate-only output. On a host that permits Unix sockets,
set `BRIDGE_TEST_UNIX=1` to run the same exchange using a temporary Unix socket. Both are offline
and start no provider.

## One opt-in Scout under Strigoi

This independent mode checks one question: **does the selected repo's root README.md document
how to run its tests locally?** It does not execute those tests. A local operator selects the
absolute path of **one** approved repo and opts into a **one-use** Scout poller. Pick a clean,
public checkout for the first trial. The local broker starts its existing read-only Cursor
Composer Scout under the active Strigoi binding; it does not forward text to the general
Strigoi session or open a remote command interface. A queued job is not proof of launch.

1. With Strigoi already running, confirm that you authorize Cursor to read the exact repo. Use
   Cyberdeck's existing `scout-egress status --root /absolute/repository` and grant this exact
   root yourself if appropriate. This is a separate, persistent operator grant; the bridge
   never turns it on. Revoke it after the trial if it was granted just for this purpose.
   The README instruction is a task scope, not a filesystem sandbox confining Cursor to one
   file; the broker's existing read-only and source-egress policy controls actual access.
2. On the queue, set a third, independent `BRIDGE_SCOUT_WORKER_TOKEN` to enable this job type.
   The status worker cannot claim or complete this job. On the Mac, use the same Scout token,
   `BRIDGE_URL` and `BRIDGE_BROKER_SOCKET`, plus `BRIDGE_SCOUT_ROOT` and
   `BRIDGE_SCOUT_RECEIPT`. The latter is a **new absolute file path in an existing owner-only
   directory**. Keep the receipt after the job; reuse never starts another Scout. Set
   `BRIDGE_SCOUT_ARTIFACT_ROOT` only if you use a nondefault broker `scouts` directory.
   Run `node contrib/status-bridge/bridge.mjs scout-worker` from regular Terminal.
3. Using the **dispatcher** credential, post `{"id":"<epoch-ms>-<uuid-v4>","kind":"readme-test-instructions"}`
   to `/v1/jobs`. Generate the ID when dispatching (`Date.now() + "-" + crypto.randomUUID()`);
   use that same ID when retrying the HTTP enqueue. The experimental browser page remains a
   status-only client. Check the returned job ID with `GET /v1/jobs/<id>`.
4. The only successful remote answer is `documented`, `not-documented`, or `inconclusive`.
   No README text, card prose, checkout path, artifact handle, or session ID is returned.
   The fuller Scout result remains in Cyberdeck. The poller does not consume Strigoi's artifact
   cursor, grant permissions, create or restart Strigoi, or fall back to a normal worker.

One native Scout launch may consume Cursor usage. The Scout receives a 90-second broker
wall-clock budget. An unconfirmed launch is **not** retried: the local receipt is written
before the launch call, and the poller exits after one claim or a bounded wait. If launch or
observation fails, check the receipt and broker locally before explicitly arming a fresh one.
No hosted service, automatic startup, live provider verification, or workspace-write mode
is included in this pilot.

## 501 pilot: one approved Cyberdeck regression-test review

This is a distinct, opt-in action. It is not a general remote prompt or terminal
tool. It asks a read-only Cursor Composer Scout to inspect the Codex persistent
composer footer and relevant tests at Cyberdeck commit
`812f5b11ba06ca9d7ab4b35dba21fc964792f0b0`. It must not edit files or run tests.
One Scout can consume Cursor usage; the broker wall-clock budget is 90 seconds,
not a token or spending cap. The operator must explicitly approve the live run.

1. Use a fresh, clean checkout of the public repo at that exact commit. The
   bridge code and checkout being reviewed are separate. In Cyberdeck, select
   a dedicated actor for 501 whose broker binding is **workspace** scope for
   this exact checkout; record its session ID. This prototype does not create
   that actor or change its grant. It refuses Fleet/resident bindings and never
   looks up or acts as Strigoi. Only this fixed read-only Scout capability is
   exposed by the poller, regardless of what other grants the local actor has.
2. Confirm `scout-egress status --root /absolute/repository` and grant read-only
   Cursor Scout access to that exact root only if separately approved. The
   broker's egress scope is the checkout, not a file-level sandbox. Do not use
   a private checkout or one containing local material. Revoke a trial-only
   grant after the run. The review does not change policy.
3. Pick one fresh dispatch ID (`Date.now() + "-" + crypto.randomUUID()`).
   After approval, arm the queue and Mac poller with that exact
   `BRIDGE_REVIEW_JOB_ID`. Set `BRIDGE_REVIEW_WORKER_TOKEN` on both sides, a
   separate secret from every existing role. The Mac also needs
   `BRIDGE_REVIEW_ACTOR` (the workspace actor's session ID),
   `BRIDGE_REVIEW_ROOT`, and `BRIDGE_REVIEW_RECEIPT` (an unused absolute path
   inside an owner-only directory). Use the existing HTTPS origin and broker
   socket settings. Like the other pilot modes, the operator starts
   `node contrib/status-bridge/bridge.mjs review-worker` manually. No
   installer, remote configuration, standing authorization, or broker
   restart is part of this change.
4. Via the private dispatcher, POST `{ "id": "<approved-id>", "kind": "persistent-footer-review" }`
   to `/v1/jobs`, then use `GET /v1/jobs/<approved-id>`. Keep the dispatcher
   private; an unauthenticated route cannot arm a run. The Mac does not accept
   a remote actor, repo, prompt, provider, or override. The queue checks the
   same approval ID independently, and retries must keep that ID unchanged.

A finished review returns its broker session ID and one bounded code:
`typescript-test`, `rust-test`, `both-tests`, `covered`, or `inconclusive`.
The actual evidence card remains local. The UI for worker status is not a
review dispatcher. A one-use write-ahead receipt prevents a second launch.
If the launch reply is lost, the poller tries to recover the exact attempt by
its unique name, exact checkout, parent identity and verified Scout state.
A retained start-failure row is not a review result. If no exact job can be
recovered, report **launch unconfirmed** and investigate the same receipt and
session history; never issue a replacement automatically. Stop the poller and
remove the temporary queue after acceptance. A Mac/real-provider live run
must separately prove arming, launch, result and cleanup; fixture coverage
only exercises the control path.
