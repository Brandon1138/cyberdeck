# Finding F — partial improvement

Branch `perf2/f-native-inventory`, base `86dea657`. Uncommitted.

Changed `src/persistence/native-agent-activity.ts` (51 lines) and this handoff. After opening and checking inode and size, a cursor at EOF returns the existing observation directly. Unidentified and pending frames still return unknown. This applies to open and closed children. Appends still get read.

## Measurement

Disposable Node 24 fixture compared HEAD and working source in memory. Counted FileHandle.read calls for one session_meta and one task_complete, 100 unchanged observations, then appended task_started. Cold calls 1 before and 1 after. Repeat calls 100 before and 0 after. Append calls 1 before and 1 after. Deep equality passed for repeated observations and across versions. State changed from awaiting-input to working after append with one completed turn.

These were zero-length calls. No claim of saved disk bytes or syscalls. Open, stat and close still run. No live measurement or full inventory benchmark.

## Remaining work

First clock check 23:47:36 EET. Coding stopped by 23:48. No permanent regression test added. Port the disposable count check to the SQLite inventory fixture with a closed child and assert complete rows match across repeat scans. Root binding reads remain serial, SQL synchronous, cursor retention unchanged. Same-inode same-size rewrites remain invisible. Keep EOF projection consistent with normal return path if observation fields change.

## Verification
Node 24.18.0 tsc -p tsconfig.json --noEmit passed. Vitest run --no-cache --configLoader native passed 77/77 across codex-native-agent-inventory, codex-native-binding, codex-native-readiness, worker-truth and worker-truth-observation. Default config loader blocked by EPERM.
