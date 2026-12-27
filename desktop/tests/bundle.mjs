// Exercise the signed, ordinary app without visual-test features or a development PATH.
// A selection file only appears after the Rust view receives the private Fleet snapshot.
import { spawn, execFileSync } from "node:child_process";
import { once } from "node:events";
import { fileURLToPath } from "node:url";
import { existsSync, readdirSync, readFileSync } from "node:fs";
import { join } from "node:path";
import assert from "node:assert/strict";
import { fixture, until } from "./fixture.mjs";

const bundle = fileURLToPath(new URL("../target/Cyberdeck Desktop.app", import.meta.url));
execFileSync("/usr/bin/codesign", ["--verify", "--deep", "--strict", bundle]);
const f = await fixture();
let app;
try {
  const support = join(f.env.HOME, "Library/Application Support/Cyberdeck Desktop");
  app = spawn(join(bundle, "Contents/MacOS/cyberdeck-desktop"), [], {
    cwd: f.root,
    env: { ...process.env, ...f.env },
    stdio: "inherit",
  });
  const selected = await until("signed app Fleet selection", () => {
    if (app.exitCode !== null || app.signalCode) throw Error("Desktop exited before reading Fleet");
    if (!existsSync(support)) return false;
    const file = readdirSync(support).find(name => name.startsWith("selection-"));
    return file && readFileSync(join(support, file), "utf8");
  }, 45000);
  assert.equal(selected, f.id);
  assert.ok((await f.rpc("session.list")).every(s => s.attachmentState === "detached"));
  console.log("PASS signed app opened the isolated Fleet without attaching to any terminal");
} finally {
  if (app?.pid && app.exitCode === null && !app.signalCode) {
    const closed = once(app, "exit");
    app.kill("SIGTERM");
    await closed;
  }
  await f.close();
}
