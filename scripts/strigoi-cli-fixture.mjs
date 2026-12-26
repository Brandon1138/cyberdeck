// The real CLI for the private installation in prove-strigoi-cli.mjs. Only the
// installation paths differ from the packaged entry point.
import assert from "node:assert/strict";
import { lstatSync, realpathSync } from "node:fs";
import { basename, dirname, join } from "node:path";
import { register } from "tsx/esm/api";
const socket = process.env.CYBERDECK_BROKER_SOCKET;
const root = realpathSync(dirname(socket));
assert.match(basename(root), /^cd-proof-[a-zA-Z0-9]+$/);
assert.equal(process.env.HOME, join(root, "home"));
assert.ok(lstatSync(join(root, "alive")).isFile());
register();
const { createProgram } = await import("../src/cli/full-program.ts");
const { LocalMaintenance } = await import("../src/cli/strigoi-maintenance-local.ts");
await createProgram({
  maintainStrigoi: request => new LocalMaintenance({ home: process.env.HOME, state: join(root, "state"), root, socket },
    request.requestId).run(request.action, request.stopOtherSessions),
}).parseAsync(process.argv);
