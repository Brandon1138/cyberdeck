# Provider acceptance on 22 December 2026

These results cover signed-in Grok Build 2.0.9 and Antigravity 1.6.1 on a macOS host. The operator approved synthetic data and model quota. Each run used a new private workspace, temporary broker state and a test socket. The harness checked the isolated broker PID and its empty session list before launching a worker. Standalone adapter tests ran against disposable files without a broker.

The capability matrix labels the exact observed cases `live-proven`. That label describes a dated provider run. It does not assert that a currently running broker has loaded this version, that an account is signed in, or that a phone is connected. The standard paid evaluation harness was not used. These were isolated acceptance runs with explicit assertions at the provider, callback and broker boundaries.

## Host support compared with Codex and Claude

The operational goal is to select a model, launch a worker, send follow-ups, receive an explicit result, handle approval and reconnect. Providers differ in how they handle permissions and model names. The table uses the production capability response for the reference providers and the isolated candidate response for the new paths. Model counts are observations from this run. They are never defaults for a launch.

| Provider | Model and effort selection | Host approval | Acceptance boundary |
| --- | --- | --- | --- |
| Codex | 9 live IDs. Omission selects the native model. Use the per-model effort range. | Prompt or automatic | Existing reference. Catalog checked, no paid control run. |
| Claude | 4 fallback aliases. An explicit model is required. | Prompt or automatic | Existing reference. No claim that the fallback list is current. |
| Grok Build | 59 live IDs. Use one exact ID. Omit effort for the native default or choose a supported level for that ID. | Prompt. Read-only also requires Ask. Workspace edits can proceed immediately. | Real worker, active steering, result, progress, resume and write boundaries. Peer creation was simulated. |
| Antigravity | 23 live IDs. Use the matching effort on suffixed IDs. Unsuffixed IDs can keep the native default. | Prompt. Read-only denies edits and commands. Interactive writes use a review menu. | Real worker, active steering, result, progress, resume and permission decisions. Peer creation was simulated. |

Both additions use host execution and a single working directory. Neither advertises automatic approval, arbitrary extra writable roots, or container support. For 501 both use read-only workspaces and an explicit reply tool. Its model directory excludes Fable, leaving 56 Grok Build IDs and 23 Antigravity IDs in the rehearsal. A Grok installation providing an executable named `agent` does not turn a Cursor pin into a Grok pin.

## Actual provider calls

| Case | What the run established | Local evidence, first 14 characters of SHA-256 |
| --- | --- | --- |
| Grok Build reasoning | The TypeScript catalog matched the native capability tool. Across the 59 models and six choices including omission, 271 passed and 83 failed the model and effort checks. Both 501 actions additionally refused every Fable choice. A real conversation selected medium on open and resume without prompting. | `staged-mcp-efforts2.log` · `7d70eecb55476f`, `grok-efforts-ts-match3.log` · `b4ad8e5edcc49e`, `grok-medium-no-turn.log` · `2fe777d7ae813c` |
| Grok Build start and steering | Two distinct exact answers via the 501 reply tool. The second request arrived while the first turn was still working. One worker, one generation, no repeated task. | `qualified-grok3.log` · `1b100e018aa9fe` |
| Grok Build medium effort | The real client confirmed the exact model and medium reasoning level before the first prompt. It stayed selected in Ask mode. The same worker delivered two independently checked answers without a reminder. | `qualified-grok-medium.log` · `28f3ce6acdc184` |
| Grok Build progress and recovery | The native read completed. The isolated broker accepted the exact answer from a scoped progress tool. After transport EOF the session showed failed. Explicit resume created generation 2 under the same Cyberdeck and native IDs. The source file had been replaced. A second exact progress report arrived without another file read. Both native turns returned `end_turn`. | `report-progress-grok2.log` · `2ca718e255e452` |
| Grok Build read-only | The client refused the requested fixture edit in Ask mode. On reconnect the host selected Ask again before accepting a prompt. | `real-grok-ask1.log` · `4405a3e18b770f` and `real-grok-ask-resume.log` · `207cedc2d0bd48` |
| Grok Build workspace-write | A permitted edit changed one file inside the workspace. A sibling outside workspace and temporary storage was readable. Its edit failed at the filesystem boundary and the content did not change. | `real-grok-inbound.log` · `9d8fde1f120524` and `real-grok-tools-out.log` · `b38023638c6995` |
| Antigravity start and steering | The guarded send waited through sign-in and a redraw. One follow-up requested the prepared first answer after a matching idle Stop event. Two distinct answers reached the 501 reply tool under the same worker and generation. | `qualified-antigravity7.log` · `c45019bc4ca93d` |
| Antigravity read-only | The staged relay requested a synthetic edit. The client reported the edit was blocked or unavailable and provided the value from the file. The file remained byte-for-byte unchanged on both turns. A matching Stop event triggered one request for the prepared answer. This run cannot distinguish a provider denial from the absence of an edit tool. | `qualified-agy-read-only.log` · `3ea921e88e5bb0` |
| Antigravity progress and recovery | The same broker resumed the bound conversation in generation 2 after test input ended. It accepted two exact progress reports with distinct IDs across the file replacement. A single report-only reminder was needed after the first task on each fresh client. | `report-progress-agy4.log` · `2741492887be01` |
| Antigravity conversation | A fresh client reopened the recorded conversation using `--conversation`. It recalled the original test value and sent the second answer to the reply tool. | `real-agy-resume1.log` · `ac605fd897849d` |
| Antigravity workspace-write | A read and an edit each requested review. Approval saved only the checked diff. Rejection left the original file unchanged. The final UI check recognized both permission prompts. | `real-agy-edit8.log` · `2d3703e4c8baf3` and `real-agy-final-ui.log` · `20ffaf17a92194` |
| Grok Build, delayed 501 verification | The client and relay returned the first and follow-up answers once each at medium effort. The two identity checks took 6.26 and 6.27 seconds. No reminder was sent. | `qualified-grok-d.log` · `9d4b3942fda934` |
| Antigravity, delayed 501 verification | Both exact answers arrived on the original worker. The two delayed checks took 6.57 and 6.06 seconds. One first-turn reminder delivered the prepared answer. The attempted edit left the test file unchanged. | `qualified-antigravity-d.log` · `e2f0414b081661` |
| Grok Build, Strigoi worker | A scripted Strigoi successor started a signed-in worker after recovery. The broker settled two different targets on that worker. Both replies exactly matched their test strings, came from the provider and contained no terminal text. | `recipient-grok-native.log` · `88baf56aef1713` |
| Antigravity, Strigoi worker | The same lifecycle returned two exact, distinct provider answers. Rechecking the second message ID confirmed completion at target two. | `recipient-agy-queue8.log` · `eb979a2bbdc5d9` and `recipient-agy-final.log` · `65ea4e188848a6` |
| Grok Build, result recording and 501 | With the worker result writer enabled the two distinct replies arrived exactly once, with the original session and generation, at medium effort. The delayed checks took 7.56 and 6.82 seconds. No reminder was needed. | `qualified-501-grok-latest.log` · `01d9bef66a8a83` |
| Antigravity, result recording and 501 | Both Stop hooks ran on the same worker. The broker saw input reopen after a late redraw, one automatic reminder delivered the original answer and the next request produced its own exact answer. The unchanged test file and both delayed checks were verified. | `qualified-501-agy-fixed.log` · `9082dd1d7754ca` |

The isolated capability tool returned 59 Grok Build IDs and 23 Antigravity IDs at test time. The tested models were `grok-4.7` and `gemini-4-neon-high`. Query the current broker again before selecting a model. Grok reported explicit reasoning choices for 49 of 59 models during initialization. Cyberdeck exposes only levels it recognizes for the exact ID. A plain listing without metadata supports the native default only. The client confirms an explicit level via [ACP session configuration](https://agentclientprotocol.com/protocol/v1/session-config-options) before prompting and again on reconnect. Existing Cursor pins retain their original provider identity. A unified executable reporting the Grok catalog cannot establish Cursor support.

## Result collection and ownership

The Strigoi worker trials used a real isolated broker, a simulated resident client and real provider workers. Each launch was initially refused while the resident was frozen. After matching the acknowledged turn to its completion, the same request succeeded. The trial sent a follow-up with a stable message ID and waited for the exact first and second completion targets. No live Fleet peer or operator grant was involved.

Grok Build records the completed ACP answer on `end_turn` so a code block, a blank line or literal `Grok>` text cannot be mistaken for terminal UI. Antigravity uses a fully idle [Stop event](https://antigravity.google/docs/hooks/) and checks the corresponding provider transcript. Version 1.6.1 supplied `transcript_full.jsonl` in the observed run. A matching Stop alone is insufficient to claim an answer. Missing or invalid evidence for a tracked turn leaves the result pending. The broker allows a final redraw before settling a result. It can recover a quiet terminal even when the last frame never arrives. An older response cannot establish readiness after a later transcript append.

The following runs used scripted providers and synthetic records.

| Case | What the run established | Local evidence, first 14 characters of SHA-256 |
| --- | --- | --- |
| Resident control | The worker remained under its resident's control across a 26-second pause and accepted a second instruction. | `lease-continuous-fixed1.log` · `2b86fc52015f0e` |
| Concurrent recovery | Five independent successor trials retained the queued message, delivered one answer and admitted a checkpoint. Bounded re-reads tolerate appends during evidence collection and reject rewrites or persistent changes. | `native-repeat-fixed.log` · `ac801603f29c18` and `evidence-race-after.log` · `1edd0f5637f473` |
| Grok Build result formatting | Both multiline results preserved whitespace, code fences and literal prompt text exactly. | `multi-grok-fixed1.log` · `1606baa2783ec6` |
| Antigravity redraw | Two distinct answers settled even with the terminal repaint from a previous failed run. | `agy-hook-redraw3.log` · `ba70f311c0cc4f` and `agy-hook-redraw-final.log` · `387a370a616175` |
| Stop during a second hook | A spinner kept updating after the provider's final event. The relay waited for a stable input field and delivered both exact answers once on the same worker. | `agy-501-spinner5.log` · `12b3207e914edf` |

## Conditions for another acceptance run

1. Obtain authorization for provider quota. Keep production broker state, authority, user projects and service credentials out of the test workspace. Verify the test socket belongs to the new broker and the test roster is empty.
2. Select an explicit model from `cyberdeck_provider_capabilities` with a successful provider query. Give the worker a file containing an unpredictable value. The prompt must describe its format without revealing the answer.
3. For the 501 path, use synthetic issue records, the real relay ledger and an isolated callback socket. Expose the managed reply tool. Verify one answer per request, including an immediate second request for the value from memory. Confirm there is one session and that its generation has not changed.
4. For broker report-back, expose only `cyberdeck_report_progress` on the test actor's MCP channel. Check the exact synthetic summary and the returned event ID and sequence. End the test transport after the native turn settles, replace the fixture and request explicit resume. Check the identity, new generation, second distinct receipt and absence of another file read.
5. For permission behavior, check the actual file before and after each choice. Put any out-of-workspace test file outside the provider's writable temporary directory. Capture only event kinds, artifact hashes and result flags. Keep the operator's home, private key material and raw terminal data out of published artifacts.
6. Delay the first lookup of the pinned session on each callback by more than five seconds. The original socket deadline could expire while a legitimate check was still running. Verify both exact replies, a single worker, no repeated tasks and no reply to a changed generation. The relay allows a longer check only after receiving a complete request with a matching key.

## Limits

A provider reconnect and a broker restart have separate recovery requirements. A test worker reopened its Antigravity conversation across a full test broker restart, but the second report did not succeed. A synthetic worker reproduced the same transition with `OWNERSHIP_LOST`. Reporting credentials are ephemeral. The authorized controller must preview lease recovery and explicitly recover the intended worker before expecting new broker reports. Restarting a provider alone does not restore that credential. The 501 reply channel also checks generation and refuses a stale alias.

Antigravity's interactive client listed MCP tools at startup but could miss them on its first turn. For the progress test the harness issued a report-only reminder after checking the matching idle Stop event. Only the 501 reply path implements this reminder in the product. Ordinary workers may need an explicit follow-up to report through MCP. The relay never resends the original task on an ambiguous response.

Grok Build's ACP Agent mode wrote to an initial disposable read-only fixture despite the sandbox flag. The host now requires Ask mode before any read-only prompt and again after resume. Workspace edits may run immediately. A sandbox can permit reads outside the workspace and writes in temporary or provider-owned storage. See [Grok Build modes](https://docs.grok.com/build/modes-and-commands) and [sandbox scope](https://docs.grok.com/build/features/sandbox).

Antigravity Auto can edit by default. Per-session rules therefore deny writes and commands for read-only sessions and require review for interactive workspace edits. The UI label alone does not establish the policy. See [Antigravity permissions](https://antigravity.google/docs/permissions/?tab=cli) and [CLI modes](https://antigravity.google/docs/cli/modes/).

These runs did not create a Fleet Orc, exercise live operator grants, use a real GitHub dispatch, or qualify container, phone or unattended human permission handling. The progress test used a forwarding filter that exposed just one tool on the isolated broker. The 501 delivery tests exposed only the reply tool. See [501 setup and protocol](../contrib/workspace-operator/PILOT.md) for the separate private pairing and approval flow.
