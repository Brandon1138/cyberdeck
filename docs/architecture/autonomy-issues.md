# Unattended operation — open issues

**22 December 2026 · Dispatch scope.** The operator set the first priority and included direct
501 control. The remaining order is a recommendation. The numbers below are local references.
This record distinguishes the initial evidence from the acceptance needed to close each issue.

The [manifesto](../../MANIFESTO.md) states the goal. [ADR 0002](../adr/0002-unattended-operation.md)
defines the acceptance criteria. A manual recovery can help diagnose a failure, but it does
not close an unattended-operation issue.

| Order | Issue | Evidence | What the operator experiences |
| --- | --- | --- | --- |
| 1 | [Strigoi availability](#1-strigoi-availability) | Operator requirement, outage untested | The operator needs to reach Strigoi precisely when the broker is unavailable. |
| 2 | [Recovery needs a second message](#2-recovery-needs-a-second-message) | Observed | Acknowledgement succeeded, yet work waited for “continue”. |
| 3 | [Uncertain checkpoint writes](#3-uncertain-checkpoint-writes) | Observed | A successor may lack a reliable account of recent decisions. |
| 4 | [Unrecognized trust dialogs](#4-unrecognized-trust-dialogs) | Observed | The operator had to reach the terminal to unblock Claude. |
| 5 | [Claude entered Plan](#5-claude-entered-plan) | Operator observation and launch record | A delegated worker can wait for an avoidable approval. |
| 6 | [Replies without completion](#6-replies-without-completion) | Observed | A working Orc can look unanswered, inviting duplicate instructions. |
| 7 | [Readiness after a reply](#7-readiness-after-a-reply) | Inconclusive | The operator cannot tell whether the Claude Orc can accept more work. |
| 8 | [Recent launches missing from the first page](#8-recent-launches-missing-from-the-first-page) | Observed | A quick check can suggest an existing session was never created. |
| 9 | [501 direct control](#9-501-direct-control) | Reported by 501 | The operator cannot reliably launch and steer the fleet from their remote conversation. |
| 10 | [Ambiguous bulk launch](#10-ambiguous-bulk-launch) | Observed during dispatch | The caller sees a timeout even when every worker was created. |

## 1. Strigoi availability

**First priority.** Keep a usable conversation with Strigoi available when the broker is
unreachable. A conversation must be able to receive a new message and return a meaningful
answer. Separate last-known facts from live facts. The 22 December run did not interrupt the
broker or demonstrate competing controllers. The recovery hold below occurred with a reachable
broker and is a distinct problem.

**Reliability checks for the design**

1. In an isolated environment, begin a conversation and record the current controller, one
   pending request and one completed effect. Interrupt only the broker connection. Verify a new
   question reaches Strigoi through the operator's usual remote path and gets an accurate answer
   during the outage. Record the observed gap in availability.
2. Exercise an unavailable broker, a slow broker and a replacement broker separately. A slow
   response must never produce two controllers. Check that the old controller cannot issue new
   fleet actions once replaced. Never present an unrecorded request as durably accepted.
3. Restore connectivity with new, completed, denied and uncertain requests in flight. Reconcile
   identity, current grants, ownership, outstanding decisions and effects. Verify that a revoked
   grant or a deliberate suspension still wins. Check for lost messages, duplicate workers and
   repeated external effects.
4. Prove a safe return to the prior operating mode with the same evidence intact. Any competing
   authority, lost acknowledged request, repeated effect or failure to honor a stop blocks rollout.

Keep the continuity and control guarantees of [ADR 0001](../adr/0001-strigoi-durable-fleet-orc.md).
The [maintenance procedure](../strigoi-maintenance.md) identifies which parts of the conversation
and control path depend on the broker. Prove failure handling in isolation before live use.

**Requested maintenance.** Strigoi must establish independent custody of its conversation
before rebuilding, restart the intended broker on request, and reattach as the same resident.
Loss of connectivity alone is never a request to restart. See the
[maintenance sequence and failure cases](../adr/0003-resident-maintenance-and-remote-control.md#requested-maintenance).

## 2. Recovery needs a second message

The current resident acknowledged its packet. Diagnostics still showed `foreground-completion-pending`
at revision 382. One Orc creation and four worker starts returned `STRIGOI_FROZEN`.
After the turn ended and the operator sent “continue”, the same resident and broker were
ready at revision 384. The launch inventory had stayed at 799. No late launch was found.

**Close when** a request arriving in the acknowledgement turn survives the transition with
its original scope. Once the gate opens, eligible work proceeds without another user message.
Exercise an expired approval, a lost response and a repeated request. Preserve the gate and
verify that each authorized creation occurs once.

## 3. Uncertain checkpoint writes

The launch summary timed out twice at the 15-second caller deadline with the same mutation ID.
Three subsequent attempts covering two distinct checkpoints returned `INTERNAL_ERROR` with
“Journal changed during validation”, including a retry with the original ID. Diagnostics remained
healthy. Neither a timeout nor a change in resident revision establishes which checkpoint
committed. The causes may differ.

**Close when** the controller can recover an authoritative result by mutation ID after a
lost response. Test a late commit, restart, a concurrent journal append and a genuine validation
failure. Require a single durable record for a successful mutation, bounded recovery and a
clear unresolved outcome where proof is unavailable. Preserve journal integrity checks.

## 4. Unrecognized trust dialogs

In the same fresh directory, a Claude worker and Orc showed “Trust this folder?” while the
broker reported `stalled`. A Codex Orc showed “Folder access” while the broker reported
`blocked-composer`. Each reported `modalOpen: false`. There was no scoped answer available
to the controller. The temporary directory had no demonstrated repository grant. Detection and
permission to answer are independent questions.

**Close when** the [startup cases](provider-interactive-prompts.md#unattended-startup) pass for
both roles. Cover scoped scratch workspaces, changed selections, no grant, an operator refusal
and an authenticated remote decision before provider remote control is available. Verify that
the original task runs once after approval without a local keypress or broader trust.

## 5. Claude entered Plan

The operator saw Plan on the Claude worker. Its recorded request was `read-only` plus
`approvalMode: prompt`. Both documented read-only mappings use Plan. The Claude Orc recorded
`workspace-write` plus `auto` and still encountered the trust dialog. Solving mode selection
alone cannot clear the trust failure.

**Close when** [Auto only](claude-adapter.md#auto-only-operation) holds for worker and Orc
launch and resume. Verify effective native mode and actual write limits independently. Reject
an unsupported combination before dispatch. Include the interactive selection surface so Plan
and Manual cannot reappear as available choices.

## 6. Replies without completion

The Gemini and Grok Orcs showed their expected replies in the wait output. Gemini's text was
interleaved with a spinner. Both still showed zero completed turns and one pending instruction.
The corresponding workers returned matching, provider-backed completions.

**Close when** each Orc's original instruction, first provider turn and result agree across
inspection and waits. Reproduce redraws, delayed evidence, reconnect and replay. Verify one
receipt, no pending copy and no second send. A prompt echo or spinner alone must never settle
a turn.

## 7. Readiness after a reply

The Claude Orc returned its expected provider-backed first reply after the trust prompt cleared.
Its state then read `unknown` with `inputReadiness: unconfirmed`. A second instruction was
outside the launch test. The observation does not establish a delivery failure.

**Close when** a controlled second turn after trust resolution proves safe delivery or exposes
the precise blocker. Maintain the distinction between a completed turn and readiness for input.

## 8. Recent launches missing from the first page

The compact list advertised newest-first ordering. After eight creations, cursor 0 with limit 16
contained none of the new IDs. Cursor 799 returned all eight of 807 sessions. The result repeated
with the same total. This is a discrepancy between the advertised ordering and observed pages.

**Close when** a multi-page test with new arrivals verifies the published cursor semantics
and reliable lookup of the returned IDs. A missing row on one page must never trigger a
replacement launch.

## 9. 501 direct control

501 reported that it could not directly create Orcs and workers through the broker. The
[relay guide](../../contrib/workspace-operator/PILOT.md) describes a paired approval flow.
That documentation does not establish the installed relay's version, pairing or permissions.

**Close when** an authenticated operator can approve a concrete launch in writing or by voice
through 501, receive the broker's identity and receipt, then send work, inspect progress and
collect the result in that conversation. Exercise both roles. Verify refusal, changed scope,
stale consent, replay, revoked pairing and a dropped response. No extra host confirmation,
privilege escalation or forced trip through Strigoi. See
[remote authority](../adr/0003-resident-maintenance-and-remote-control.md#501-as-a-remote-interface).

## 10. Ambiguous bulk launch

During this dispatch, the batch start call hit its 15-second deadline. Inspection found twelve
new workers with the correct parent and workspaces, and later showed all twelve working.
The failed response did not supply their completion targets. A bounded wait also reported a
transport timeout. Neither timeout justified starting a replacement.

A later join retrieved a provider transcript for the first turn of every worker. Eight results
were marked completed. The other four still said `waiting` after a second join on those same
targets. Each of the four reported one canonical turn, no pending instruction and an idle
composer. This differs from issue 6, where canonical turn evidence was missing. The discrepancy
does not establish which instruction the turn fulfilled.

**Close when** a caller can retrieve the original targets and per-item outcomes after a lost
response. Include a mixed-success batch, delayed provider startup and a caller retry. Check
that a repeated request cannot spend approval again or create a duplicate. Compare the
instruction identity and provider turn ordering for each target. A wait should return a
matching receipt or explain why the available turn cannot satisfy that instruction.

## Integration status

The evidence column above describes the starting point. The implementation and local
acceptance checks are separate from rollout to an installed fleet.

| Issues | Implementation | Remaining evidence |
| --- | --- | --- |
| 1 | [Independent supervisor and maintenance coordinator](../strigoi-maintenance.md) | Upgrade a legacy installation safely and verify the actual remote conversation through an outage. |
| 2 | [One follow-up for a frozen dispatch](strigoi-foreground-continuation.md) | Verify the provider consumes the follow-up in the running installation. |
| 3 | Bounded source reads, serialized checkpoint identity and durable confirmation | Repeat under real journal load and recover a lost caller receipt. |
| 4–5 | [Scoped workspace trust](provider-interactive-prompts.md#unattended-startup) and [Claude Auto](../claude-auto.md) | Confirm approved worktrees, actual provider versions and independent read-only enforcement. Arbitrary temporary directories have no implicit grant. |
| 6–8 | Native first-turn evidence, post-turn composer checks and newest-first thread pages | Repeat the original multi-provider exercise on the installed build with separate authorization for new peers. |
| 9 | [501 broker dispatch and paired approval](../../contrib/workspace-operator/PILOT.md) | Confirm actual relay installation, account pairing, speech input and remote result delivery. |
| 10 | Recorded as an additional operational issue | Recover original batch targets after a timeout without repeating a launch. |

## Evidence boundary

The 22 December live startup test used one Fleet Orc and one read-only worker each for Codex,
Claude, Antigravity/Gemini and Grok. Eight distinct sessions were created. At 16:14 UTC, all
four workers and the Claude Orc had matching provider-backed first turns. Two Orc replies were
visible without recorded completion, and the Codex Orc still needed input. The test did not
qualify unattended startup, phone connectivity, restart survival or production failover.
