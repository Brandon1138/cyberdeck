# Experimental browser-to-Mac status bridge

A single-operator prototype for checking a running Cyberdeck broker from a phone or a remote browser. It is not part of the installed Cyberdeck CLI and nothing starts on install.

The browser adds one fixed worker-status request to a queue. The Mac polls outbound, reads
`local.worker.v1.snapshot` on its existing Unix socket, and returns a timestamp and two
counts (terminal and nonterminal). No inbound connection to the Mac. No raw broker output,
repository content, session IDs, prompts, tool access, provider credentials, worker launches,
merges, or deployments. Counts cover the whole broker, including terminal workers still known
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
Mac's socket path. There is one fixed request type and no remote choice of paths or methods.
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

`node --test contrib/status-bridge/bridge.test.mjs`

This checks HTTP roles, durable request and claim semantics, the fixed broker JSONL exchange
over a loopback test fixture, and aggregate-only output. On a host that permits Unix sockets,
set `BRIDGE_TEST_UNIX=1` to run the same exchange using a temporary Unix socket. Both are offline
and start no provider.

A separate change is needed for dispatching an orchestrator brief: an explicit operator grant
for a specific project and action, broker-owned read-only enforcement, a bounded result policy,
and a durable dispatch receipt. Do not add a generic prompt or broker RPC passthrough here.
