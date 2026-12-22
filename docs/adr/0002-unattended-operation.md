# ADR 0002 — Unattended operation is a product requirement

**Date** 2026-12-22

**Status** Accepted as product direction. Implementation choices and live qualification remain
open. This decision applies to design and acceptance work immediately.

## Context

The operator may be away from the host for the entire assignment. A worker can be running,
signed in and attached to the right workspace while making no progress. On 22 December a
folder-trust dialog stranded both a Claude worker and a Claude Fleet Orc. The broker exposed
neither dialog as an actionable question. A separate recovery transition required the operator
to send “continue” after Strigoi had already acknowledged the handoff.

Both failures made a person responsible for a routine state transition. The
[autonomy manifesto](../../MANIFESTO.md) sets the product expectation. This decision defines
what a design must demonstrate to meet it.

## Decision

**Cyberdeck and its agents own every routine step within delegated authority.** A design that
requires an operator at the host to move authorized work forward has an operational defect.
This applies to Fleet Orcs, project Orcs, workers and Strigoi, from admission to result delivery.

| Situation | Required behavior |
| --- | --- |
| The request and existing grant cover the action | Take the scoped action, record the outcome and continue. Avoid redundant questions on every client. |
| Only the operator can decide | Present the exact decision, scope, consequence and recommendation through an authenticated remote channel. Preserve the request and continue independent work. |
| A prompt changes, authority expires or the target changes | Withhold the action. Recheck the target and current authority. Never apply the old answer to a new question. |
| An acknowledgement or result is missing | Reconcile against durable evidence using the original request identity. Do not replay an uncertain effect. |
| The operator intervenes, declines or suspends work | Yield control. Carry the decision through reconnect, restart and succession. |

### Routine operation

Preflight the selected provider, workspace, effective mode and authorization before committing
work. Use an existing scoped grant to prevent or answer a known prompt. Check the target,
current dialog and intended answer immediately before acting. Record the decision so that
recovery can distinguish a question that was answered from one still outstanding.

For managed Claude sessions the only acceptable native mode is **Auto**, including on resume.
Enforce write limits independently. If Auto cannot honor the requested scope, report that
specific incompatibility before launch. Falling back to Plan, widening a read-only request or
turning off permission checks all fail this decision. See the
[Claude adapter requirement](../architecture/claude-adapter.md#auto-only-operation).

### Decisions that require a person

The operator retains authority over new grants, protected actions and choices outside the
assignment. Retain the existing rules for peer creation, worker control, credentials, hooks
and destructive changes. A launch approval alone conveys no blanket trust. Silence carries
no consent.

A genuine decision must be reachable even when the provider is still starting. A phone link
that appears only after the blocked first turn cannot serve as the only route. Bind an answer
to the current request, session and scope. On approval, continue that same request. On denial
or expiry, preserve a clear outcome. If a provider genuinely requires physical presence, state
the limitation before dispatch and exclude that path from unattended support.

### Continuity and control

[ADR 0001](0001-strigoi-durable-fleet-orc.md) establishes one resident identity, serialized
succession, ordinary Orc authority and durable operator suspension. Preserve those guarantees.
An unavailable broker must never turn a stale resident, a process ID or an old approval into
authority to act. Track requests, decisions and effects independently so a handoff can recover
unfinished work without repeating completed actions.

**Strigoi must remain available when the broker is unavailable.** The operator must be able to
reach Strigoi, get an answer and hear which fleet facts or actions cannot currently be verified.
A live process without a working conversation fails this requirement. Re-establish current
authority and reconcile unfinished work before resuming broker-controlled effects.

This availability requirement takes priority over the broker-owned session placement described
in ADR 0001 if that placement prevents continuity. The implementation is open. Retain the single
resident and control guarantees above. The operator specified the sequence for a requested
restart and named 501 as a remote control surface. See
[ADR 0003](0003-resident-maintenance-and-remote-control.md). These decisions grant no standing
restart authority.

## Alternatives considered

| Approach | Consequence |
| --- | --- |
| Document the local recovery steps | A person must notice the stall and return to the machine. Keep such steps for diagnosis only. |
| Forward every prompt to a phone | The operator remains on call for routine work. Some prompts block the phone connection itself. |
| Accept every prompt automatically | A changed dialog or unexpected workspace can grant different access or terminate the session. |
| Resolve authorized work automatically and escalate actual decisions | Requires explicit state, durable receipts and a remote channel that survives the relevant failure. This is the chosen approach. |

## Acceptance and consequences

For a supported path, demonstrate all of the following with local clients detached.

1. Launch a worker and an Orc in a fresh workspace covered by a scoped grant. Verify the
   effective mode and restrictions, one matching result per instruction and no pending duplicate.
   Record zero manual steps for routine work.
2. Repeat without the grant. Demonstrate a remote approval and a refusal on separate runs.
   Change the prompt or revoke the grant before applying an answer. Verify no stale choice,
   write or scope expansion takes effect.
3. Make the broker unavailable in isolation. Send Strigoi a new message through the normal
   remote channel during the outage. Require an answer that distinguishes known state from
   unverified state. Restore connectivity and verify a single authorized controller.
4. Break the connection around admission, delivery and completion. Reconcile outstanding work
   without a second operator message. Verify a deliberate stop persists and an old controller
   cannot act after replacement. Report unresolved external effects explicitly.
5. Report manual interventions, observed results and missing evidence separately for each role
   and provider. A terminal reply alone cannot prove delivery to the controller.

These are release criteria for claims of unattended support. They do not promise exactly-once
execution of arbitrary external actions. Track the current gaps in the
[autonomy issue list](../architecture/autonomy-issues.md).
