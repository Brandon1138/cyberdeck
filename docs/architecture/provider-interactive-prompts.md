# Provider interactive prompts: inventory and disposition

A startup dialog can block a worker or an Orc before the operator can reach it remotely.
In MIK-141 a Cursor worker waited behind “Workspace Trust Required” until someone pressed `a`.
The same failure can look like a stall or unsent composer text when detection misses a dialog.

## Unattended startup

Apply the [unattended operation requirement](control-plane.md#unattended-operation) to **both
workers and Orcs**. A local keypress to clear routine startup is a failed acceptance run, even
when the session goes on to answer correctly.

On 2026-12-22, a Claude worker and a Claude Fleet Orc in a fresh temporary directory displayed
“Trust this folder?” with “No, exit” and “Yes, I trust this folder”. Both reported `stalled`.
The Codex Fleet Orc showed “Folder access” and “Trust this folder?” with “Trust and continue”
but reported `blocked-composer`. All three reported `modalOpen: false`. There was no fingerprint
or answer list for the controller. Both Claude sessions later answered. The operator also observed
Plan on the Claude worker, a separate [mode selection failure](claude-adapter.md#auto-only-operation).
The run did not establish a trust grant for the temporary directory.

Use an authorized workspace when one fits the task. Where a grant covers isolated scratch
workspaces, Cyberdeck should provision and verify the exact directory without asking again.
Never trust a shared temporary root to cover its children.

Test each provider and role from a fresh directory with local clients detached.

1. With an applicable grant, prevent the exact prompt or answer it through the broker. Check the
   provider, canonical path, live session, current selection and answer at decision time. Exercise
   both initial selections and reordered choices. A bare Enter can exit Claude.
2. With no grant, an unexpected path or changed dialog, leave trust unchanged. Expose a specific
   remote decision or refusal even before the provider's own remote control is available. Preserve
   the original instruction. Unknown prompts, logins, hooks and permission changes receive no
   implicit approval from a launch request.
3. Check that inspection and waits agree on the blocking prompt. After an authorized resolution,
   verify one submission, one matching result and no pending instruction. Repeat on resume. Report
   any manual intervention separately from the eventual reply.

## Prompt inventory

This document is the acceptance-item inventory: every known prompt surface per provider, what
triggers it, and its disposition. Three dispositions exist:

- **avoid** — Cyberdeck prevents the prompt from ever appearing, by registering the exact worktree
  in the provider's own trust store before the worker spawns. Gated on the operator's
  `cyberdeck modal-answers on --root <repo>` grant; without the grant nothing is written and the
  prompt surfaces exactly as before. The one exception needs no grant: a new empty folder
  that Cyberdeck, or the agent asking for the launch, has just made (below).
- **answer** — the prompt is recognized into a structured descriptor
  (`src/domain/modal-descriptor.ts`) carried on worker truth, and an orchestrator holding the lease
  may press one *enumerated* answer through `worker_ctl answer_modal`, policy- and
  fingerprint-checked, journaled per press. Free text never reaches the PTY.
- **operator-only** — requires an operator decision. Login prompts and anything
  unrecognized are permanently here; per-action permission approvals are here *by policy* (they are
  recognized and described, but `ANSWERABLE_MODAL_KINDS` excludes them — answering them wholesale
  would be `--dangerously-skip-permissions` with extra steps).

## Claude and Codex startup folder decisions

The host broker checks the operator's existing modal-answer grant before provisioning
an exact checkout. A linked checkout must be registered with the granted primary.
An alias, subdirectory, shared root or project with local provider hooks or settings
requires operator inspection. The host checks scope again at the write boundary.
`workspace.trust.requested` in the broker journal records the proposed provider,
cwd and method before the change. A request alone is never evidence of a write.

A folder that Cyberdeck itself made for one launch is trusted without a repository grant while it is
still empty. Its maker leaves `orchestration/created-workspaces/<folder uuid>.json` in the private
state directory for the length of that launch, with the path, device and inode of the directory. The
broker requires an exact match, an owner-only receipt, an empty private folder and no `.git` in any
parent. A request cannot claim this. The write is journaled in the same way. The 501 relay is the only maker
that leaves a receipt, through `direct.brokerState`.

A folder that an agent made for itself is trusted for one launch too, when that agent asks Cyberdeck
for the worker or peer Orc. The broker identifies the agent from its live session, so there is no
receipt to forge. The folder must have been created after the agent's session, and it must be
private to the operator, empty and outside every repository when the broker writes the decision. A
folder with any file in it, an older folder, a linked path and the operator's own launches keep the
provider's question. An existing repository keeps its `modal-answers` grant as the only route. The
provider remembers the decision for that path, so files added later run under it.

If a prompt remains, inspect the worker's `truth.modal` or the peer's
`target.truth.modal`. Both surfaces use `blocked-modal`, `modalOpen: true` and
`kind: "workspace-trust"`. The fingerprint binds the session, generation, cwd
and rendered choice, including the highlight. A changed highlight requires a fresh
decision. A missing or ambiguous choice, a different folder or a previously sent
decision leaves the answer list empty. Human control continues to take priority.

The operator can check `cyberdeck modal-answers status --root <primary-repository>`.
Only the operator can enable that grant. With the grant, the current worker controller
uses `worker_ctl answer_modal` and a bound peer uses `cyberdeck_orchestrator_answer_modal`.
Pass the current fingerprint and an offered ID. Confirm the next state by inspecting
again. A successful press does not establish provider readiness or approve any hooks.

## Common prompt behavior

- Detection: `blockedPromptIndexInTail` (`src/domain/terminal-replay.ts`) decides *that* a modal
  blocks; `describeBlockedModal` decides *which*, over the same stripped tail, and always answers —
  an unmatched dialog is `kind: "unknown"` with an empty answer set, unanswerable by construction.
- The descriptor rides `WorkerTruth.modal` (only in `blocked-modal`), so `threads_list`,
  `worker_events`, and `workers_wait` all describe the same dialog identically.
- `fingerprint` is a hash of (provider, kind, normalized dialog text): stable across redraws,
  different for a different dialog. The broker re-derives it at press time; a stale answer returns
  `MODAL_MISMATCH` with the current descriptor instead of landing on the wrong question.
- Key bytes come only from the static table in `modal-descriptor.ts`, keyed
  (provider, kind, answer id). There is no path from an orchestrator string to the terminal.
- Every press is journaled as an `answer-modal` audit line in the fsynced worker-coordination log
  (controller, worker, provider, kind, fingerprint, answer id, reason), beyond the lease renew that
  authenticated the call.

## Claude

| Prompt | Trigger | On-screen shape | Disposition |
| --- | --- | --- | --- |
| Folder trust | First launch without an accepted entry in `~/.claude.json` | “Do you trust the files in this folder?” or [“Trust this folder?”](#unattended-startup) | **avoid** — under a grant, `ClaudeWorkspaceTrust` sets `projects["<cwd>"].hasTrustDialogAccepted` before launch. Use `trust` or `exit` only for a recognized dialog with verified choices. |
| Plan-mode gate | A session entered Plan | "Would you like to proceed?" | **avoid** — [Auto only](claude-adapter.md#auto-only-operation). Keep `plan-confirm` recognition for diagnosis. A plan confirmation is evidence of mode drift and cannot satisfy startup acceptance. |
| Permission approval | Tool call outside allowed permissions in `prompt` approval mode | "Claude needs your permission…" / "Do you want to proceed?" | **operator-only by policy** — recognized as `permission-approval`, described to the orchestrator, refused with `MODAL_POLICY_DENIED`. |
| Login | Expired/absent credentials | "…needs authentication" | **operator-only always** — `login` has an empty answer set; a keypress cannot answer it safely. |

Note: turn counts may never canonicalize after a trust dialog is answered mid-session — the
provider transcript can begin at a different ordinal than the screen ledger expected. Treat a
post-answer worker's first turn as the screen reports it.

## Codex

| Prompt | Trigger | On-screen shape | Disposition |
| --- | --- | --- | --- |
| Project trust | First launch without a project entry in `~/.codex/config.toml` | “Do you trust the contents of this project?” or [“Folder access”](#unattended-startup) | **avoid** — under a grant, `CodexWorkspaceTrust` appends `[projects."<cwd>"]\ntrust_level = "trusted"` and preserves existing entries at any trust level. Only recognized dialogs allow a broker answer. |
| MCP tool approval | MCP tool call under a config that prompts (`MCP_APPROVAL_PROMPTS_REMAIN` shortfall already warns at dispatch) | "Codex needs your approval…" naming an MCP tool · default `Yes, proceed` | **answer** — reclassified `mcp-approval` when the approval text names MCP or a `cyberdeck_` tool: `approve` (Enter on the default) / `deny` (Esc). Granting covers Cyberdeck's own injected server — the self-inflicted park. |
| Command / patch approval | `Would you like to run the following command / apply the following changes?` | selection list, default `Yes, proceed` | **operator-only by policy** — recognized as `permission-approval`, refused. Prefer fixing the dispatch's approval mode. |
| Login | Expired/absent credentials | "…needs authentication" | **operator-only always**. |

## Cursor

| Prompt | Trigger | On-screen shape | Disposition |
| --- | --- | --- | --- |
| Workspace trust (MIK-141) | Launch in an untrusted workspace | "Workspace Trust Required" · `a` to accept | **answer** — `workspace-trust`: `trust` (`a`) / `dismiss` (Esc). **No avoidance:** bounded investigation (2026-09-07) found no durable CLI trust store — `~/.cursor/cli-config.json` carries only `sandbox.mode`, `~/.cursor/sandbox-policies/*` and `~/.cursor/projects/*` are ephemeral/per-feature state. If the CLI grows a stable store, add a writer beside the Claude/Codex ones. |
| MCP server approval | Session config introduces an unapproved MCP server | "MCP Server Approval Required" | **answer** — `mcp-approval`: `approve` (`a`) / `dismiss`. Cyberdeck's own injected server is normally pre-approved through the session-scoped `cli-config.json` permissions (`mcp-hosting.ts`); this covers the residue. |
| `/run-everything` withholding | Read-only dispatch deliberately withholds auto-run | not a modal — composer text | **avoid at dispatch** — permission resolution already handles it; listed for completeness because it looks like a park. |
| Login | Expired/absent credentials | "cursor-agent needs authentication" | **operator-only always**. |

## Antigravity

| Prompt | Trigger | On-screen shape | Disposition |
| --- | --- | --- | --- |
| Workspace trust | Launch in a cwd absent from `agy` settings `trustedWorkspaces` | trust dialog | **avoid (pre-existing, unconditional)** — `AntigravityWorkspaceTrust` has always written the cwd pre-spawn, before grants existed; left as-is deliberately. The answer-path rule is defensive. |
| Plan gate | `> Plan mode:` awaiting input | composer prompt, not a modal | not a modal — ordinary `awaiting-input`; instructions reach it. |
| Login | Expired/absent credentials | "…needs authentication" | **operator-only always**. |

## Key-byte confidence

A matching fingerprint identifies the dialog. The highlighted choice can still change. Before
acting, verify that the provider-specific action selects the intended answer in the current
layout. Reject a stale or ambiguous selection and surface the updated decision remotely. Test
both the resulting trust state and the session's ability to accept its queued instruction.
