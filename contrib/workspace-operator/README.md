# Cyberdeck workspace operator MVP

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
