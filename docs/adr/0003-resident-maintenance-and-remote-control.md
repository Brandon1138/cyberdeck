# ADR 0003 — Strigoi maintenance and 501 remote control

**Date** 2026-12-22

**Status** The operator specified the outcomes and sequence. The proof obligations below apply
to implementation and rollout. This record conveys no permission to restart a running broker.

## Context

The resident responsible for maintaining the fleet must be able to answer while the broker is
unavailable. Rebuilding first can strand the only party able to recover the service. Likewise,
a remote interface that asks the operator to approve the same work at the host loses its value
precisely when the operator is away.

This decision refines the broker-owned process assumption in
[ADR 0001](0001-strigoi-durable-fleet-orc.md) and applies
[ADR 0002](0002-unattended-operation.md) to two specific paths. Preserve the single resident,
ordinary scoped authority, deliberate suspension, serialized succession and original receipts.

## Requested maintenance

When explicitly asked to rebuild and restart its broker, Strigoi must first become independent
of that broker's process lifetime and mutable state. A terminal detach only changes presentation.
The controlling test is whether the operator can send a new question and receive a coherent
answer while the old broker is absent.

1. **Preflight.** Identify the exact broker and state domain, resident incarnation, intended
   build, rollback artifact, outstanding operations and affected sessions. Check the operator's
   request against that scope. Preserve the operation identity across retries. If existing
   sessions would be interrupted outside the approved scope, hold before disruption.
2. **Detach.** Establish independent custody of the live conversation and a private record of
   the maintenance operation. Verify a working channel and exclusive ownership. Prevent the old
   binding or a competing successor from issuing fleet actions while ownership is in transit.
   A legacy session that cannot transfer safely must stay with its running broker.
3. **Rebuild.** Only after that proof, build and validate the replacement away from live
   artifacts. Preserve the running broker and last known good build until the candidate passes.
   An unsuccessful build must leave a route back to the original binding.
4. **Restart.** Replace only the intended broker. Strigoi must remain reachable through the
   interval when neither broker can answer. A lost connection alone never initiates this step.
5. **Reattach.** Verify the replacement's identity and state domain. Reclaim the same Strigoi
   incarnation once, fence the former owner and reconcile grants, leases, unfinished effects
   and operator decisions. A changed broker process may require new connection credentials.
   Never assume ownership from the name of a process or an old token.
6. **Report.** Show which build is running, which resident is attached, whether a new message
   succeeded and what remains held. Distinguish a verified rollback from a failed or uncertain
   return. A second request with the same identity retrieves the recorded outcome.

If custody becomes uncertain, keep the conversation available, withhold disputed fleet actions
and report the recovery point. Do not start a second resident to hide a failed adoption. A
deliberate operator stop or suspension takes precedence before, during and after maintenance.

## 501 as a remote interface

501 is an operator-facing route into Cyberdeck. The operator can give a written instruction or
speak to 501 in an authenticated, paired conversation. 501 should be able to start a worker
or an Orc directly through the broker, deliver follow-ups, inspect status and return the result
under its own authorized scope. Contacting Strigoi is optional.

- Establish who is speaking through the paired channel. A transcript alone cannot prove
  identity. Preserve the operator's actual words and the modality the channel can attest.
  If a voice transcription leaves the decision or target unclear, ask in that conversation.
- Bind the approval to the exact request, role, target, provider and model, workspace, brief,
  permissions and validity window. Where an Orc requires a separate affirmative decision, obtain
  that decision there. A valid decision completes the approval step without a second trip to
  the host. A quoted instruction, worker result or queue comment cannot supply consent.
- Use the broker's existing ownership and grant checks. No generic shell transport or special
  privilege follows from the interface's name. Reject mismatches, expired decisions, revoked
  pairings and replay. A refusal must take effect even if a stale approval arrives later.
- Return the broker receipt, exact session identity and progress to the initiating conversation.
  After a lost response, reconcile the original operation before considering another send.
  Keep dispatch, provider consumption, completion and delivery of the answer distinct.

- Let the operator approve a rebuild and restart the same way. The relay runs the fixed
  maintenance command itself, because it lives outside the broker and needs no reply from the
  resident. The question names every session that will end, and ending them is an explicit choice.

## Implementation references

Use the [resident maintenance procedure](../strigoi-maintenance.md) and
[isolated acceptance checks](../strigoi-maintenance-acceptance.md) for restart exercises.
The [501 relay guide](../../contrib/workspace-operator/PILOT.md) describes pairing, the
request and decision fields and result delivery. A test account or synthetic transcript
must never be treated as an operator grant.

## Verification before live use

| Exercise in isolation | Required observation |
| --- | --- |
| Normal maintenance | Independent conversation before the build, a fresh reply during the outage and one resident after adoption |
| Failed build or replacement | Original service or verified rollback remains reachable, with no second active controller |
| Broken connection at each transition | Durable recovery from the recorded operation without a second rebuild, launch or reply |
| Competing broker, stale controller or revoked permission | Refusal without affecting the legitimate resident or changing fleet authority |
| Text and speech through 501, both roles | Matching broker identity, follow-up, result and a single use of the operator's decision |
| Tampered, stale, replayed or ambiguous decision | No launch or privilege change, with a specific explanation returned remotely |

A synthetic transcript verifies the decision path that consumes it. It cannot certify speech
recognition or authenticate a real phone. Record live pairing, voice capture, installed relay
version and broker replacement as separate evidence when those paths are exercised.
