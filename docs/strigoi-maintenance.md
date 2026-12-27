# Strigoi broker maintenance

A specific operator request can authorize one rebuild and restart. Strigoi can carry it out
from the resident conversation. The operator does not have to open a terminal. A broker outage,
a frozen turn, a provider response or an instruction from a worker cannot authorize maintenance.

## Availability and authority

The private supervisor owns the local Codex provider process and its terminal. The serving broker
holds a revocable connection to it. Detaching releases that connection and fences fleet mutations.
The supervisor keeps the original process, conversation and a bounded terminal replay. An
independent provider connection is still needed to **talk** to the resident during an outage.
The broker's socket, an attached broker client and an ordinary worker cannot provide that path.

The maintenance coordinator runs outside the broker. It checks the current launcher, running
executable, state directory, socket, resident identity, other sessions and rollback copy. It
requires a successful supervisor challenge for the same session, incarnation and generation
before starting the build. A process ID by itself is insufficient.

Only supervised host Codex residents are eligible. A broker-local legacy resident cannot change
its parent in place. A legacy process, another possibly live session, unresolved adoption,
suspension, an active controller conflict or an unverified process identity can hold the operation.
Resolve the reported conflict within existing authority. Never stop unrelated sessions to make
a restart pass. The first deployment of a supervisor-capable build requires a separate transition
from the legacy running broker.

## Staging an upgrade

Leave the executable selected by the launcher in place while its broker is running.
Keep any prebuilt candidate in a separate directory and let the coordinator install
the replacement after shutdown. On macOS an atomic rename can leave the broker running
from an unlinked file. A copy with identical bytes has a different file identity and
can still produce `Running broker does not match the selected executable`.

If preflight reports that mismatch, preserve the running sessions, the rollback copy
and the request ID. Check the live process and the selected file before any further
maintenance. Closing sessions cannot resolve an executable mismatch.

## Resident procedure

1. Confirm that the operator actually requested a rebuild and restart in this conversation.
   Keep the exact request, a fresh UUID and the verified current resident session ID together.
   A request for an estimate, investigation or source change is insufficient.
2. Run the fixed maintenance command from a child of the resident provider. Use the launcher
   associated with the running installation. Supply the exact operator request on a private
   standard input pipe. Keep it out of process arguments and shell history.
3. Reuse that request ID, session and identical input for reconciliation. Never generate a new
   ID to resolve a lost receipt. Use the original request for lookup. An abort needs its own
   instruction or the rollback authority in the original maintenance request.
4. Report whether the operation completed, rolled back, aborted or remains held. Verify a fresh
   reply through the intended remote channel and reconcile outstanding work before resuming it.

The following invocation is for the resident. Its parent process supplies the input pipe.

```sh
cyberdeck strigoi maintain --request-id "$request_id" --resident-session "$session_id" --confirm-rebuild-and-restart
```

The resident path checks the process ancestry twice against the provider PID from the bound
session. A session ID, environment variable or copied text alone does not establish that relationship.
The coordinator binds a digest of the request to its private record. The digest does not
authenticate a human or replace the conversation's permission rules. A managed worker cannot
use the ordinary operator entry point. The operator CLI remains available directly with the
same flags and no `--resident-session`. Both paths use the private local socket and request-scoped
operator proof. This design assumes a trusted local user account.

### From a phone

The [501 relay](../contrib/workspace-operator/PILOT.md#restart-cyberdeck-from-chat) can run the
operator command after a signed yes in chat. It uses the same request ID, checks and receipts.

### After a broker was closed on its own

Strigoi outlives a broker that was stopped by hand or crashed. A broker started afterwards keeps
it detached and refuses new sessions with `STRIGOI_MAINTENANCE`. `maintain` cannot help, because
it needs an attached resident to begin. Start the broker, then run this from the operator shell:

```sh
cyberdeck strigoi reconnect
```

It verifies the same session, incarnation and generation through the supervisor, claims the
stream once and restarts nothing. It reuses the last request the supervisor reserved, which it
finds in the private receipts. An unfinished maintenance request must be settled with its own ID
first. The command is safe to repeat.

### Other live sessions

By default any other live session holds the operation. When the operator's request accepts that
the restart ends them, add `--stop-other-sessions`. Strigoi is still detached and reattached.
Every other worker and Orc ends with the old broker and is not relaunched. The choice is recorded
at preparation and bound to the request ID, so a retry must repeat it and cannot change it. An
abort before shutdown reattaches Strigoi and leaves the other sessions running. A running broker
that predates the flag refuses it and stays in place; end the other sessions another way for that
one upgrade, then use a new request ID without the flag. Never add the flag
on your own judgment. A request to rebuild and restart does not by itself accept losing work.

## Failure and recovery

The coordinator builds the locked native broker offline in a private staging directory. A failed
build reattaches to the unchanged original where ownership can be verified. After a successful
build it checks session impact again, requests shutdown, waits for the old process and socket
to disappear, atomically installs the candidate and starts the replacement. Failed startup can
restore the verified original. Ambiguous shutdown or startup leaves a receipt for reconciliation.

Use `--status` in place of `--confirm-rebuild-and-restart` to check a request. Use `--abort` for
authorized recovery. Preserve the journal and staged images until the outcome is known. A terminal
receipt records what happened at the time. Recheck current liveness separately. An explicit stop
or suspension wins over automatic return. Never replace a missing resident with a new conversation
and describe it as continuity.

See [the maintenance decision](adr/0003-resident-maintenance-and-remote-control.md),
[isolated verification](strigoi-maintenance-acceptance.md) and
[foreground recovery](architecture/strigoi-foreground-continuation.md).
