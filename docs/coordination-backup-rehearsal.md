# Independent coordination restore rehearsal

This is a disposable fixture test for the [storage runbook](coordination-sqlite-runbook.md).
Use a trusted build of this checkout with Node 24.18 and the locked development
dependencies. The script accepts no state, socket or backup path. It creates a private
temporary home, an empty executable search path and a private Unix socket for each
test broker. It never configures a resident or provider.

```sh
CARGO_TARGET_DIR="$PWD/native/target" node --test scripts/prove-coordination-backup.mjs
```

The binary must be at `$CARGO_TARGET_DIR/debug/cyberdeck-broker`. The test copies
it into the fixture. Run on a Unix host that permits local socket binding.

## Required observations

1. Import the historical synthetic prefix and peer bindings from `p2-coord`.
   Through the broker socket, acknowledge a pending handoff and commit a lease
   request. Restart the private broker. Retry both and acknowledge the next handoff.
   A repeated lease request returns its original result with the replay flag. A
   different operation under that ID must fail with `MUTATION_ID_COLLISION`.
2. Quiesce and use native `verify`. Independently read all ordered SQLite history
   rows through a read-only connection and reconstruct their LF-delimited bytes.
   Pin the history and binding hashes in the test process before calling native
   `downgrade`. Require an exact export, including both new acknowledgements and
   exactly one receipt for the new lease.
3. Write separate owner-read-only files under a mode 0500 directory. Retire the
   source path. Verify both hashes **before** creating fresh state. Use TypeScript
   replay and native `verify`, then `activate` a new generation. Start the restored
   broker and repeat both acknowledgements and the lease retry. Require the same
   complete history, byte-identical second downgrade and identical TypeScript
   projection.
4. Activate again and issue a fresh lease mutation. Check the original history
   prefix, restart and replay both the imported and new receipts. Require no
   change in history across that restart, exactly one occurrence of each receipt
   and a matching TypeScript replay after final export. Recheck the untouched
   backup files.
5. Reject a lost final newline, the valid earlier restart snapshot, the original
   pre-import history, same-length edits, malformed bytes and missing binding data.
   These refusals come from the rehearsal's external digest check. A valid older
   v1 journal can pass structural validation and still lose acknowledged work.
6. Separately attempt to open copied database bytes under the old guard, truncate
   a disposable selection, damage its header, change history without changing its
   length or inode, and substitute a stale regular v1 file beside a valid guard.
   Native verification, automatic startup, activation, recovery and downgrade must
   fail. The guard remains. TypeScript must refuse both load and append.

## Release boundary

This proves an offline restore of coordination history plus the synthetic bindings
required for these requests. The portable backup is a verified v1 export. Obtaining
it currently changes authority on the quiescent source. Copying a selected directory
does not preserve the database inode, and there is no rebind override. Never edit
the guard or use the activation-time source copy as a substitute for later commits.

The test pins the latest known cut outside the backup for the lifetime of one test.
File modes protect against accidental writes. The owner can still change permissions.
Production needs a protected independent record of the latest acknowledged cut,
durable backup storage, whole-state recovery across the other journals, tested
retention and a recovery procedure when the source is already unreadable. No live
backup, remote disaster recovery, power-loss or macOS durability claim follows.
