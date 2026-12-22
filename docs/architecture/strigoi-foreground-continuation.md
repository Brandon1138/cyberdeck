# Foreground recovery continuation

The Rust broker keeps admission closed during a foreground adoption. An initial
dispatch preflight that returns `STRIGOI_FROZEN` can record demand for one
follow-up in that same Codex conversation. This covers `agent.worker.start`,
each member of `agent.worker.startMany` and `agent.orchestrator.create`.
The original calls still fail. The broker never queues their payloads, approval
quotes or credentials. The original conversation retains the operator's intent.

The optional `transition.foregroundAdoption.continuation` in the resident
journal belongs to the exact receipt and native turn. It carries an instruction
ID, binding digest, blocked operation kinds and delivery status. Deploy the
TypeScript domain schema and Rust store schema together. Older readers cannot
verify records containing the new field. Preserve advanced journals on rollback.

After exact native completion, packet receipt confirmation, participant
reconciliation and admission reopening, the lifecycle can send one broker
instruction to review the interrupted dispatch. A human controller or occupied
composer prevents submission. Release can make the same turn eligible again.
Newer native work, another pending inbox delivery, suspension or changed authority
prevent a stale follow-up. No timer or general-purpose wake is added.

The broker records the attempt before rendering. An unknown submission is
never retyped. A rendered instruction proves only delivery to the composer.
The resident still needs to verify outcomes and current authority. Unclear
intent, ambiguous launches, peer approval, provider prompts and revoked grants
require operator resolution. Recovered context grants no new permissions.
