# Cyberdeck workspace operator

Use the [501 phone relay](PILOT.md) to start and prompt Cyberdeck workers,
request a Fleet Orc for individual operator approval, or talk to an existing
Orc. The Mac can handle launches, follow-ups and result lookups directly.
Only explicitly addressing Strigoi routes a message to the resident. The
relay uses a dedicated private Issues queue and its own local ledger.
Both legacy job runners below are independent of it.

## Legacy single-workspace jobs

One owner-approved workspace, one native Codex job at a time. This is separate
from the Cursor Scout prototypes and does not create or use Strigoi. The operator
submits a task and follows the same job ID to the broker session and result.
Normal launches use the broker's read-only Codex worker, prompt approvals and
a three-minute broker-owned wall-clock allocation. No arbitrary broker methods,
paths, models, approval replies, restart or direct host shell are exposed.

## Runtime boundaries

- Bind a dedicated workspace actor on the Mac through Cyberdeck. The poller
  verifies this actor is the active holder of the exact bound root and that
  it has the broker's worker-start grant. It refuses Fleet/resident bindings.
  A read-only filesystem policy is not a file-read allowlist: start with a
  public/sanitized workspace and review the local Codex permission profile.
- Use only a **private** HTTPS origin in front of the loopback queue;
  owner access control in addition to two independent tokens is recommended.
  The Mac polls outbound; no inbound ports on the Mac. Deploy a single queue
  process with a persistent owner-only state directory and a single Mac poller
  with its own owner-only state directory. Do not mount either database publicly
  or log request bodies/auth. Trust the queue host: it stores briefs and bounded
  worker-authored results, and it can instruct the poller. Do not put secrets,
  private transcripts, or approval quotes in briefs. Results are untrusted text.
- The dispatcher token authorizes admission. The chat-side operator must get
  Brandon's approval for the particular job before dispatch. It is not a
  standing approval for arbitrary tasks, and the token is not given to the
  user in chat or to any worker. Use fresh independent random 32-byte tokens
  from a secret manager, not URLs or terminal history.
- The queue accepts one queued or running job. An unclaimed job expires after
  ten minutes. The Mac writes a durable launch receipt first. If a launch
  response is lost, the job is marked unknown and blocks subsequent jobs.
  Do not reset the SQLite state or send a replacement until the owner reconciles
  the exact job name and session in Fleet. For this MVP, unknown reconciliation
  is manual; preserve the databases and stop the poller if necessary.
- A disconnected poller resumes the same correlated broker result when it
  has a session ID and completion target. It never clicks through approval
  prompts or invents a result on timeout. Stop the poller and remove routing
  or rotate credentials to revoke access. Stopping the bridge does not stop
  native work already accepted by Cyberdeck.

## One-time setup by owner

Use Node 24.18+ and this checkout. Nothing starts on install. Configure the
values using your normal secret and process manager, then run one queue and
one Mac poller:

| Process | Settings | Command |
| --- | --- | --- |
| Queue | `OPERATOR_STATE_DIR`, `OPERATOR_DISPATCH_TOKEN`, `OPERATOR_MAC_TOKEN` | `node operator.mjs queue` |
| Mac | `OPERATOR_STATE_DIR`, `OPERATOR_MAC_TOKEN`, `OPERATOR_ORIGIN`, `OPERATOR_BROKER_SOCKET`, `OPERATOR_WORKSPACE`, `OPERATOR_ACTOR` | `node operator.mjs mac` |

The HTTPS reverse proxy should forward Authorization to 127.0.0.1:8752,
limit request sizes and rates, and avoid recording private task data. The Mac
origin must not contain credentials or a path. Run with a dedicated state
directory whose permissions are 0700. Explicitly approve any standing hosting
or startup setup before enabling it. This draft itself deploys nothing.

The authenticated dispatcher posts `{"id":"<UUID>","brief":"<approved task>"}`
to `/jobs`, and reads `GET /jobs/<UUID>`. Keep the same ID and exact brief after
an ambiguous enqueue; do not generate a replacement. The result is a job
state, optional Cyberdeck session ID, and a short result. Approval prompts or
unconfirmed launch outcomes need manual follow-up. There is no general
fleet management surface, sign-in flow, or subscription meter in this cut.

## Verification

Run `node --test operator.test.mjs`. These fixtures use the HTTP queue,
workspace grant stub, normal Codex launch contract, durable receipt, and
worker wait API. They don't connect to a real Mac or provider. First live
acceptance is one useful user-approved job in the selected workspace: capture
the real broker session ID and its completed output in the original chat.

## Prepared persistent relay deployment (Fly.io example)

The Docker context contains only the queue and entrypoint. The entrypoint refuses
to boot if the state volume is missing and drops to the node user. The sole
unauthenticated route, `GET /healthz`, returns only liveness. All dispatch,
polling and results routes still require their separate bearer roles. The app
can use a public TLS endpoint with private authenticated access; never expose
the SQLite file or put the Mac broker on the internet.

After explicit hosting approval, choose one account and app name, confirm the
regional quote, provision one shared Machine and one 1 GB persistent volume
named `operator_data` in the same region, and keep replica count at one. Use the
provided `fly.toml.example` and set both role secrets through Fly's secret
facility, not in TOML. Do not mount credentials into the source tree. No default
machine will be provisioned by this repo. Don't use a production/client account
or a temporary sandbox for the standing queue.

Before enabling a standing relay, verify a supported durable sign-in/secret
path for the dispatcher runtime. The Mac token and dispatcher token are
different: store the Mac token only in the relay and a local secret manager;
put the dispatcher's token only in the relay and that verified runtime.
Do not paste tokens into chat, repo files, CI logs, or internal task notes.
If that path is unavailable, stop before paying for hosting rather than cycling
ephemeral pairing as a workaround.

Bind the existing workspace actor and start one poller manually once; add
login startup only if separately approved. First prove the published endpoint
answers `/healthz` and rejects unauthenticated job requests; verify the approved
roles cannot cross paths. Then do one actual user-approved job and observe its
session and real result. No more demo reviews are necessary. To turn the
connection off, stop the poller and remove routing or rotate secrets; keep the
receipt databases until any accepted work is reconciled.

## Free hosting mode: dedicated private GitHub Issues queue

Use this in place of the HTTP queue while experimenting. No Fly deployment,
GitHub Actions, self-hosted runner, webhook or incoming Mac connection is
required. 501 uses its existing authenticated GitHub integration to create an
issue only after the owner approves that task. The Mac uses an expiring
fine-grained token scoped to **one** private personal queue repo (Issues
read/write; no Contents or Administration grant). Store it locally in Keychain
or your normal secret manager. Never paste the token into chat. It is not the
API key for Codex.

1. Create a separate empty **private** repository, enable Issues, and leave
   collaborators/workflows disabled. Grant the installed GitHub connector
   access to that repo. Before arming the poller, verify the connector can
   read private metadata and create/read issue records. Identify the exact
   GitHub **numeric user ID** that authors an issue from that connection
   (it might not be the same as the owner). Use a benign setup issue which
   does not use a launch title or envelope for this check.
2. Keep the existing dedicated 501 workspace actor active. In addition to
   the Mac-side workspace/state/actor/broker variables in this README, set
   `OPERATOR_GITHUB_REPO` (owner/name), `OPERATOR_GITHUB_REPO_ID`,
   `OPERATOR_GITHUB_DISPATCHER_ID`, and `OPERATOR_GITHUB_TOKEN` locally.
   Do not set HTTP queue credentials in GitHub mode. Run one
   `node github-queue.mjs` process. Stop it to pause new pickups.
3. For each task after owner approval, create an issue titled
   `501 workspace job <uuid>`, where the body is raw JSON with exactly
   `kind: "cyberdeck-job-v2"`, `id: "<same uuid>"`, `brief: "<approved brief>"`,
   `selection: {"provider":"codex","model":"<exact model ID>","effort":"medium"}`,
   and `expiresAt: "<ISO UTC date-time>"`. The user chooses the plan and model
   before enqueue. GitHub mode accepts Codex at low, medium, or high only and
   refuses implicit defaults. The broker still validates availability; an
   unconfirmed or substituted selection pauses the queue without a retry. The time must not exceed one hour
   from GitHub issue creation. Do not edit the issue after submission; the
   Mac saves the accepted brief locally and does not reread it into the
   running job. Look up the same ID before considering a replacement.
4. The Mac polls about every 15 seconds while idle, faster while following
   one active session. It posts an escaped result comment with that session
   ID and closes resolved issues. Uncertain execution leaves the issue open
   and pauses later jobs. Use Fleet to inspect the same attempt, not a second
   issue. The poller checks the numeric repo ID and private visibility at
   start, at pickup and before writeback. Do not add teammates or change
   visibility while it is in use. Use only a public/sanitized workspace for
   this experiment and never put secrets or private transcript material in
   issues or task output; GitHub stores them and can send notifications.

`node --test operator.test.mjs github-queue.test.mjs` exercises both transports,
repo visibility, dispatcher identity, replayed writeback, and pause on unknown
state. It is offline fixture coverage; actual GitHub access plus Mac/provider
operation is still an owner-enabled step. Keep the two SQLite files unless
all previously accepted jobs are reconciled. One Mac poller only.

### Recovering a paused known-session job

Restarting only the listener with the same two databases checks the exact
previous session if its launch was uncertain. Recovery does not call any start
method. It verifies the recorded workspace, parent, worker name, selected
provider/model/effort, sandbox, and approval mode before reconciling. If the
session is terminal, it prefers a completed broker result for that turn;
otherwise it reports the terminal state and closes the original issue with a
follow-up result. A missing session or unverifiable/nonterminal state leaves
the queue paused. A provider-input request is never auto-approved or treated as
completion; the listener may continue observing the same worker until its result
or terminal state is known. Acknowledgment of a process launch still does not
prove the provider accepted the first turn.
