# Matters: how orchestrators talk to each other

A **matter** is one durable conversation between orchestrators. It carries a relayed message, a
question, or a problem that two or more of them settle together, and it always ends with one
recorded outcome. The operator doesn't have to carry anything between them.

This is step 1. Fleet Orcs and Strigoi can take part. Declaring work to avoid overlap, 501 opening
matters, and councils of read-only workers are later steps and are not built.

## The model

| Part | Meaning |
| --- | --- |
| Seat | A participant's durable controller identity, never a session. Seat 0 opened the matter. |
| Act | `say`, `ask`, `answer`, `propose`, a position (`accept`, `object`, `abstain`) or `withdraw`. |
| Charter | Who takes part, what closes it, the most acts allowed, and the deadline. Fixed at opening. |
| Outcome | Exactly one of the five below. The broker works it out. No participant can declare it. |

| Outcome | When |
| --- | --- |
| `acknowledged` | A matter that closes when answered has every answer. |
| `agreed` | Every seat has taken a position on the same revision, none objects, and at least two accept. |
| `split` | Time, acts or a participant ran out while someone objected or abstained. Every view is kept with its reason. |
| `lapsed` | The same, with no dissent to record. |
| `withdrawn` | The opener ended it, with a reason. |

After a split, the opener records a decision with `settle` when the choice is reversible and within
its assignment. Anything else goes to the operator. The broker can't judge which case applies, so
this rule is in the agents' instructions.

An ask is owed until it is answered, its owner is lost, or the matter closes. An open matter always
has somebody who owes the next move. A participant is woken when it owes something, when an answer
to its own question arrives, and when the matter ends. Remarks wake nobody.

## What a matter can never do

- Grant permission. Every message says it comes from another agent and approves nothing.
- Reach outside the opener's existing `workflow.run` grant.
- Seat a worker. Workers still use `cyberdeck_thread_message`.
- Move a lease or create an orchestrator.

## Where things live

- `native/matter` holds the rules. It has no clock, storage, network or async code. Replaying a log
  checks it against those rules, so a log that claims an outcome the rules wouldn't reach is
  refused rather than repaired.
- `native/broker/src/store/matters.rs` keeps every matter in
  `orchestration/matters/matters-v1.sqlite`. One command is one transaction. The first matter
  creates the file.
- `native/broker/src/methods/matters` supplies the caller's identity, the time and each seat's
  current session.
- `native/broker/src/methods/notify/matters.rs` hands messages to the existing instruction queue, so
  composer safety, human control and Strigoi's renewal work as they do for every other message.
- `src/mcp/matter-tools.ts` exposes `cyberdeck_matter_open`, `_post` and `_read`.

## Delivery

The broker compares what each seat should know with what it was sent, then closes the gap. It does
this after every call and every five seconds while a matter is unfinished. A message is recorded
with a fixed ID before it is sent, so repeating a send after a crash returns the first one.

- A busy or restarting participant gets its message when it is free again.
- A participant's session gone for two minutes loses its seat, and the asker is told. A session the
  broker restart interrupted keeps its seat until the deadline.
- Strigoi never loses its seat. A replacement session is told what its predecessor still owed.
- Something still owed after half of its remaining time gets one reminder.

Lock order is the pump, then the binding authority, then the store. The store lock is never held
across a call to the instruction queue, and request handlers never take the pump lock.

## Known limits

- The broker checks that a participant acted, not that it understood. An agent can accept a proposal
  it didn't read properly.
- "Reached" means the agent's terminal took the message and its transcript shows a turn. A provider
  that never records one holds its later messages, as with any other instruction.
- If a send's own outcome is unknown after a crash, the queue holds it and doesn't type it again.
  `cyberdeck_matter_read` shows this, and the deadline still ends the matter.
- Records are kept forever. **Trigger for a retention rule:** the file passing 100 MB.

## How it is checked

No layer uses a model or a network, and all of them run in CI.

| Layer | Where | What it does |
| --- | --- | --- |
| Rules | `native/matter/tests/rules.rs` | Compares every reachable state of small matters, and random long ones, with a separately written model. |
| Crashes | `native/broker/src/methods/matters/tests/crashes.rs` | Kills the broker's memory before and after every write and send, then requires the same history and the same messages. |
| Real broker | `scripts/prove-matters.mjs` | Runs a real broker, socket and terminals with scripted agents that stay busy, retry, go silent, die, answer late or impersonate. |
| Sabotage | `scripts/sabotage-matters.mjs` | Breaks each rule in a copy of the source and requires a test to fail. |

```bash
cargo test --manifest-path native/Cargo.toml -p cyberdeck-matter
```

```bash
cargo test --manifest-path native/Cargo.toml -p cyberdeck-broker matters
```

```bash
node --import tsx --test scripts/prove-matters.mjs
```

```bash
node scripts/sabotage-matters.mjs
```
