// Private fixture for pilot-acceptance.test.mjs. Use an owner-only Unix
// socket by default. PILOT_TEST_TRANSPORT=streams is an explicit alternative
// for sandboxes that deny listen(2). It tests the real brokerRpc framing and
// EOF handling but cannot attest to filesystem socket access or permissions.
import assert from "node:assert/strict";
import { randomUUID } from "node:crypto";
import { once } from "node:events";
import fs from "node:fs";
import { syncBuiltinESMExports } from "node:module";
import net from "node:net";
import { dirname, join } from "node:path";
import { duplexPair } from "node:stream";

async function listen(t, path, serve) {
  if (process.env.PILOT_TEST_TRANSPORT === "streams") {
    // Test-file process only. Expose a socket inode at exactly one synthetic
    // address, and refuse even an attempted connection to another address.
    fs.writeFileSync(path, "", { mode: 0o600, flag: "wx" });
    const stat = fs.lstatSync;
    const metadata = t.mock.method(fs, "lstatSync", (file, ...args) => {
      const st = stat(file, ...args);
      if (file === path) st.mode = fs.constants.S_IFSOCK | (st.mode & 0o777);
      return st;
    });
    const connect = t.mock.method(net, "createConnection", address => {
      assert.equal(address, path);
      const [client, server] = duplexPair();
      serve(server);
      queueMicrotask(() => client.emit("connect"));
      return client;
    });
    syncBuiltinESMExports();
    t.after(() => {
      connect.mock.restore();
      metadata.mock.restore();
      syncBuiltinESMExports();
    });
    return;
  }
  const server = net.createServer(serve);
  server.listen(path);
  await once(server, "listening");
  t.after(() => new Promise(resolve => server.close(resolve)));
  fs.chmodSync(path, 0o600);
}

export async function brokerFixture(t, root) {
  const path = join(root, "broker.sock");
  const primary = randomUUID();
  const rows = [], requests = [], errors = [];
  const broker = {
    path, rows, enabled: true,
    catalog: [],
    calls: method => requests.filter(r => r.method === method).map(r => r.params),
    disconnect: null,
  };

  // Match the native wire shapes, including the nested manager receipt and
  // the read-only peerCreate probe. No actor, grant, or mutation of the gate.
  function handle({ type, id, method, params: p }) {
    assert.equal(type, "request");
    assert.ok(Number.isSafeInteger(id));
    if (method === "worker.capabilities" || method === "orchestrator.capabilities") {
      assert.deepEqual(p, {});
      return broker.catalog;
    }
    if (method === "orchestrator.peerCreate") {
      assert.deepEqual(p, { cwd: p.cwd, scope: "fleet" });
      assert.ok(p.cwd.startsWith("/"));
      return { key: "fleet", configured: true, enabled: broker.enabled, sessionId: primary };
    }
    if (method === "session.list") {
      assert.deepEqual(p, {});
      return rows;
    }
    if (method === "session.submit") {
      const row = rows.find(row => row.id === p.sessionId);
      assert.ok(row);
      assert.deepEqual(p, { sessionId: row.id, expectedGeneration: row.generation, readyMessage: p.readyMessage });
      assert.ok(p.readyMessage.length);
      return { submitted: true };
    }
    const orc = method === "orchestrator.create";
    assert.ok(orc || method === "session.start", "Unexpected broker method " + method);
    assert.equal(dirname(p.cwd), join(root, "work"));
    assert.ok(fs.lstatSync(p.cwd).isDirectory());
    const selection = ["cwd", "provider", "model", "effort", "approvalMode", "projectRoot"];
    const allowed = selection.concat(orc ? ["scope"] : ["name", "sandbox", "detached", "kind"]);
    assert.deepEqual(Object.keys(p).filter(k => !allowed.includes(k)), []);
    assert.equal(p.projectRoot ?? null, null);
    const sandbox = ["antigravity","grok"].includes(p.provider) ? "read-only" : "workspace-write";
    if (orc) {
      assert.ok(broker.enabled);
      assert.equal(p.scope, "fleet");
    } else {
      assert.equal(p.kind ?? "worker", "worker");
      assert.equal(p.detached, true);
      assert.equal(p.sandbox, sandbox);
    }
    const row = {
      id: randomUUID(), generation: 1, executionState: "active", attachmentState: "detached",
      kind: orc ? "orchestrator" : "worker", name: orc ? "Cyberdeck orchestrator" : p.name,
      provider: p.provider, model: p.model, effort: p.effort, cwd: p.cwd,
      approvalMode: p.approvalMode, sandbox,
      ...(orc ? { orchestratorScope: p.scope } : {}),
    };
    rows.push(row);
    if (!orc) return row;
    const binding = {
      key: "fleet:peer:" + row.id, kind: "peer", scope: { kind: "fleet" }, sessionId: row.id,
      provider: row.provider, model: row.model, effort: row.effort, cwd: row.cwd, sandbox: row.sandbox,
      grant: { subjectSessionId: row.id, scope: { kind: "fleet" } },
    };
    return { created: true, binding, session: row };
  }

  await listen(t, path, socket => {
    let input = "";
    socket.setEncoding("utf8");
    socket.on("data", chunk => {
      input += chunk;
      if (!input.includes("\n")) return;
      try {
        const request = JSON.parse(input);
        requests.push(request);
        const result = handle(request);
        const reply = JSON.stringify({ type: "response", id: request.id, ok: true, result }) + "\n";
        // Model a completed mutation followed by loss of the acknowledgement.
        socket.write(reply.slice(0, 9));
        if (broker.disconnect === request.method) {
          broker.disconnect = null;
          socket.end();
        } else {
          setImmediate(() => socket.end(reply.slice(9)));
        }
      } catch (error) {
        errors.push(error);
        socket.end();
      }
    });
  });
  // Relay deliberately catches transport errors. Never let a malformed
  // request accidentally count as a successful negative case.
  t.after(() => { if (errors.length) throw errors[0]; });
  return broker;
}
