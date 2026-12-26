# Product

## Register

product

## Users

Developers coordinating several local AI coding agents from a terminal. They need to move quickly
between repositories and conversations, understand which agent needs attention, and intervene
without losing durable work when panes or terminal clients close.

## Product Purpose

Cyberdeck is a provider-neutral local cockpit for durable agent sessions. It keeps provider process
ownership in the broker, projects familiar views through tmux, and makes agent state, model choice,
delegation, steering, stopping, deletion, and bounded orchestration explicit. Success means the user
can work primarily through one chosen orchestrator while retaining direct inspection and control of
every worker thread.

Design for the operator who has left the computer. Routine work within the existing grant must
continue unattended. A genuine decision must be reachable remotely, including during startup
and recovery. See the [autonomy manifesto](MANIFESTO.md) and
[ADR 0002](docs/adr/0002-unattended-operation.md).

## Brand Personality

Familiar, truthful, restrained.

## Anti-references

- Speculative multi-panel dashboards that obscure the active task.
- Provider-branded behavior, rankings, implicit model choices, or silent fallback.
- Decorative terminal interfaces that trade density or keyboard fluency for novelty.
- Controls whose label hides whether an action stops a process, detaches a view, or deletes history.

## Design Principles

- Start from the proven Claude Code Agents interaction pattern and change only what provider
  neutrality and honest lifecycle semantics require.
- Keep projects, agent state, the latest meaningful preview, and recency visible at a glance.
- Treat detached sessions as the same durable runtime, never as disposable background work.
- Let tmux own layout and navigation while the broker owns every provider process and PTY.
- Keep messages passive by default; waking another agent must be explicit, bounded, and auditable.
- Give human control attachments priority over every automated writer.
- Add features only after daily use demonstrates that they earn space in the interface.

## Accessibility & Inclusion

The interface is keyboard-first, never communicates state through color alone, remains legible in
reduced-color terminals, preserves standard tmux and terminal shortcuts, and degrades cleanly in
narrow panes. Motion is limited to state refreshes and terminal cursor behavior.
