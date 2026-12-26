// Run with node --test contrib/workspace-operator/pilot-acceptance.test.mjs.
// See pilot-acceptance-broker.mjs for the sandbox stream transport.
import assert from "node:assert/strict";
import { randomUUID } from "node:crypto";
import { test } from "node:test";
import { join } from "node:path";
import { command, fixture, launch } from "./pilot-acceptance-fixture.mjs";

async function lookup(x, action, fields) {
  const cmd = command(action, fields);
  await x.tick(cmd);
  const packet = x.last(cmd);
  assert.equal(packet?.status, "completed", JSON.stringify(packet));
  return JSON.parse(packet.text);
}

async function conversation(x, start, row, { useHandle = false } = {}) {
  assert.equal(row.cwd, join(x.work, start.id));
  const target = start.target;
  const status = await lookup(x, "status", { target });
  assert.equal(status.state, "active");
  assert.equal(status.sessionId, row.id);
  assert.equal(status.generation, row.generation);
  assert.deepEqual(status.latestRequest, { id: start.id, status: "forwarded" });

  const destination = { target };
  if (useHandle) {
    assert.deepEqual(status.handle, { target, launchId: start.id, sessionId: row.id, generation: row.generation });
    destination.handle = status.handle;
  }
  const message = command("message", { ...destination, inReplyTo: start.id, text: "Which ticket? <synthetic> @fixture" });
  for (const [cmd, answer] of [[start, "Ticket 501"], [message, "Ticket 501 <verified> @fixture"]]) {
    if (cmd === message) await x.tick(message);
    const sends = x.sends().filter(p => p.sessionId === row.id && p.readyMessage.includes(cmd.id));
    assert.equal(sends.length, 1);
    assert.equal(sends[0].expectedGeneration, row.generation);
    assert.ok(sends[0].readyMessage.includes(JSON.stringify(cmd.text)));
    assert.equal(x.last(cmd).status, "forwarded");
    x.answer(row, cmd, answer);
    await x.reopen();
    await x.tick();
    const result = await lookup(x, "result", { requestId: cmd.id });
    assert.equal(result.requestId, cmd.id);
    assert.equal(result.sessionId, row.id);
    assert.equal(result.target, target);
    if (useHandle) assert.deepEqual(result.handle, status.handle);
    assert.equal(result.status, "reply");
    assert.equal(result.text, answer);
    assert.equal(x.queue.packets(cmd).filter(p => p.status === "reply").length, 1);
  }
  assert.deepEqual((await lookup(x, "status", destination)).latestRequest, { id: message.id, status: "reply" });
  if (useHandle) {
    const handle = { ...status.handle, sessionId: randomUUID() };
    const crossed = command("message", { target, handle, inReplyTo: start.id, text: "Do not redirect" });
    await x.tick(crossed);
    assert.equal(x.last(crossed).status, "rejected");
  }
  assert.equal(x.sends().filter(p => p.sessionId === row.id).length, 2);
}

test("501 standby matrix keeps all eight role and provider pins through signed decisions, replies and restart", async t => {
  const catalog = [
    ["codex","gpt-6-luna"], ["claude","haiku"], ["antigravity","gemini-helium-low"], ["grok","grok-4.7"],
  ].map(([provider,model]) => ({
    provider, models:[model], efforts:["low"], modelEfforts:{[model]:["low"]},
    approvalModes:[provider==="claude"?"auto":"prompt"],
    source:provider==="claude"?"fallback-catalog":"provider-query",
  }));
  const x = await fixture(t,{catalog});
  const requests = ["start-worker","start-orc"].flatMap(action => catalog.map(({provider,models}) =>
    launch(action,provider+"-"+action,{provider,model:models[0],effort:"low",text:"Stand by. Return READY.",
      ...(action==="start-orc"?{approval:"paired",conversationId:randomUUID()}:{})})));
  for (const request of requests) x.queue.post(request);
  await x.tick();
  assert.equal(x.broker.rows.length,4);
  for (const orc of requests.slice(4)) {
    assert.equal(x.last(orc).status,"approval");
    x.queue.post(x.decide(orc,"Yes","text"));
  }
  x.advance(65_000);
  // Lose one status response, before the launch, without losing the request.
  x.broker.disconnect="orchestrator.peerCreate";
  await x.tick();
  assert.equal(new Set(x.broker.rows.map(r=>r.id)).size,8);
  for (const request of requests) {
    const row=x.broker.rows.find(r=>r.cwd===join(x.work,request.id));
    assert.equal(x.last(request).status,"forwarded");
    assert.deepEqual([row.provider,row.model,row.effort,row.kind],
      [request.provider,request.model,"low",request.action==="start-orc"?"orchestrator":"worker"]);
    assert.equal(row.approvalMode,row.provider==="claude"?"auto":"prompt");
    assert.equal(row.sandbox,["grok","antigravity"].includes(row.provider)?"read-only":"workspace-write");
    assert.equal(x.sends().filter(p=>p.sessionId===row.id && p.expectedGeneration===1 && p.readyMessage.includes(request.id)).length,1);
    await x.answer(row,request,"READY");
  }
  await x.tick();
  await x.reopen();
  await x.tick();
  for (const request of requests) {
    assert.equal(x.last(request).status,"reply");
    assert.equal(x.last(request).text,"READY");
    assert.equal(x.queue.packets(request).filter(p=>p.status==="reply").length,1);
  }
  assert.equal(x.broker.calls("session.start").length,4);
  assert.equal(x.broker.calls("orchestrator.create").length,4);
  assert.equal(x.sends().length,8);
  assert.deepEqual(x.cli,[]);
});

test("owner worker and signed Orc keep distinct pins and answer follow-ups across restarts", async t => {
  const x = await fixture(t, { legacyCli: true });
  const worker = launch("start-worker", "research");
  const orc = launch("start-orc", "lead");
  await x.tick(worker);
  await x.tick(orc);
  assert.equal(x.last(worker).status, "forwarded");
  assert.equal(x.last(orc).status, "approval");
  assert.equal(x.broker.rows.length, 1);
  const decision = x.decide(orc, "Yes!");
  await x.reopen();
  await x.tick(decision);
  assert.deepEqual(x.broker.calls("orchestrator.create"), [{
    projectRoot: null, scope: "fleet", cwd: join(x.work, orc.id),
    provider: orc.provider, model: orc.model, effort: orc.effort, approvalMode: "prompt",
  }]);
  await x.reopen();
  await x.tick();
  const [first, second] = x.broker.rows;
  assert.equal(first.kind, "worker");
  assert.equal(second.orchestratorScope, "fleet");
  assert.notEqual(first.id, second.id);
  assert.equal(x.sends().length, 2);
  await conversation(x, worker, first);
  await conversation(x, orc, second);
  const crossed = command("message", { target: worker.target, inReplyTo: orc.id, text: "Wrong conversation" });
  await x.tick(crossed);
  assert.equal(x.last(crossed).status, "rejected");
  assert.equal(x.sends().length, 4);
  assert.equal(x.broker.rows.length, 2);
});

test("non-owner, edited and ambiguous replies cannot approve, and explicit No is final", async t => {
  const x = await fixture(t, { legacyCli: true });
  const orc = launch("start-orc", "lead");
  await x.tick(orc);
  for (const quote of ["sure", "yes, and start two", "yes\nno", ""]) assert.throws(() => x.decide(orc, quote));
  for (const change of [{ author: { databaseId: 222 } }, { lastEditedAt: new Date().toISOString() }]) {
    const invalid = x.decide(orc, "yes");
    await x.tick(invalid, change);
    assert.equal(x.ledger.get(invalid.id), null);
  }
  assert.equal(x.last(orc).status, "approval");
  const yes = x.decide(orc, "yes");
  await x.tick(x.decide(orc, "No."));
  assert.equal(x.last(orc).status, "rejected");
  await x.reopen();
  await x.tick(yes);
  assert.equal(x.last(yes).status, "rejected");
  assert.equal(x.ledger.session(orc.target).phase, "rejected");
  assert.equal(x.broker.rows.length, 0);
  assert.equal(x.sends().length, 0);
});

test("a signed decision cannot move between pending aliases or outlive the 120 second window", async t => {
  const x = await fixture(t, { legacyCli: true });
  const a = launch("start-orc", "first"), b = launch("start-orc", "second");
  await x.tick(a);
  await x.tick(b);
  const crossed = { ...x.decide(a, "yes"), requestId: b.id, challenge: x.decide(b, "yes").challenge };
  const elsewhere = x.decide(a, "yes", undefined, { otherRepo: true });
  const altered = { ...x.decide(a, "no"), quote: "yes" };
  const stale = x.decide(a, "YES");
  for (const cmd of [crossed, elsewhere, altered, stale]) {
    if (cmd === stale) x.advance(120_000);
    await x.tick(cmd);
    assert.equal(x.last(cmd).status, "rejected");
  }
  assert.equal(x.broker.rows.length, 0);
  assert.equal(x.last(a).status, "approval");
  assert.equal(x.last(b).status, "approval");
  x.advance(780_000);
  await x.reopen();
  await x.tick();
  for (const cmd of [a, b]) assert.equal(x.last(cmd).status, "rejected");
  assert.equal(x.broker.calls("orchestrator.create").length, 0);
});

test("signed decision replay and a lost publication ack reconcile to one launch and one prompt", async t => {
  const x = await fixture(t, { legacyCli: true });
  const orc = launch("start-orc", "lead");
  const issue = await x.tick(orc);
  const yes = x.decide(orc, "yes");
  x.queue.dropAfterComment = issue.id;
  await x.tick(yes);
  assert.equal(x.queue.dropAfterComment, null);
  assert.ok(x.ledger.pending().some(e => e.packet.id === orc.id));
  await x.reopen();
  await x.tick(yes);
  await x.tick(x.decide(orc, "yes"));
  await x.tick(orc);
  await x.reopen();
  await x.tick();
  assert.equal(x.broker.calls("orchestrator.create").length, 1);
  assert.equal(x.sends().length, 1);
  assert.equal(x.sends()[0].sessionId, x.broker.rows[0].id);
  assert.equal(x.last(orc).status, "forwarded");
  assert.equal(x.ledger.pending().length, 0);
  const seq = x.queue.packets(orc).map(p => p.seq);
  assert.deepEqual(seq, Array.from({ length: seq.length }, (_, i) => i + 1));
  assert.ok(x.ledger.intakeLog().some(e => e.requestId === yes.id && e.reason === "duplicate-request-id-conflict"));
});

test("lost worker launch response reconciles one exact row without relaunching", async t => {
  const x = await fixture(t, { legacyCli: true });
  const worker = launch("start-worker", "research");
  x.broker.disconnect = "session.start";
  await x.tick(worker);
  assert.equal(x.broker.disconnect, null);
  await x.reopen();
  await x.tick(worker);
  assert.equal(x.last(worker).status, "forwarded");
  assert.equal(x.broker.calls("session.start").length, 1);
  assert.equal(x.sends().length, 1);
  assert.equal(x.sends()[0].sessionId, x.broker.rows[0].id);
});

test("lost Orc binding receipt cannot be replaced by a matching session.list row", async t => {
  const x = await fixture(t, { legacyCli: true });
  const orc = launch("start-orc", "lead");
  await x.tick(orc);
  const yes = x.decide(orc, "yes");
  x.broker.disconnect = "orchestrator.create";
  await x.tick(yes);
  assert.equal(x.broker.disconnect, null);
  await x.reopen();
  await x.tick(yes);
  await x.tick(x.decide(orc, "yes"));
  assert.equal(x.broker.calls("orchestrator.create").length, 1);
  assert.equal(x.broker.rows.length, 1);
  assert.equal(x.sends().length, 0, "a row alone cannot prove Fleet peer ownership");
  assert.equal(x.last(orc).status, "unknown");
});

test("reusing the session ID in a newer generation cannot redirect a brief or publish an answer", async t => {
  const x = await fixture(t, { legacyCli: true });
  const worker = launch("start-worker", "research");
  await x.tick(worker);
  const [row] = x.broker.rows;
  assert.equal(x.last(worker).status, "forwarded");
  row.generation++;
  x.answer(row, worker, "Answer from a different generation");
  await x.reopen();
  const status = await lookup(x, "status", { target: worker.target });
  assert.equal(status.state, "unavailable");
  const message = command("message", { target: worker.target, inReplyTo: worker.id, text: "Still there?" });
  await x.tick(message);
  assert.equal(x.last(message).status, "rejected");
  assert.equal(x.sends().length, 1);
  const result = await lookup(x, "result", { requestId: worker.id });
  assert.equal(result.status, "forwarded");
  assert.doesNotMatch(result.text, /different generation/);
});

// Regression: the configured broker is reachable but the relay cannot run
// the Cyberdeck CLI. A test double for deck.launchWorker would miss this.
test("direct broker starts and steers a worker with no CLI or resident", async t => {
  const x = await fixture(t);
  assert.deepEqual(await x.rpc("session.list", {}, 2000), [], "fixture broker must be reachable");
  const worker = launch("start-worker", "research");
  await x.tick(worker);
  assert.deepEqual(x.cli, [], "a configured direct launch must not shell out to start or list");
  const starts = x.broker.calls("session.start");
  assert.equal(starts.length, 1);
  const [p] = starts;
  assert.equal(p.provider, worker.provider);
  assert.equal(p.model, worker.model);
  assert.equal(p.effort, worker.effort);
  assert.equal(p.approvalMode, "prompt");
  assert.equal(p.name, "501 " + worker.target + " " + worker.id);
  await conversation(x, worker, x.broker.rows[0], { useHandle: true });
  assert.equal(x.broker.calls("session.start").length, 1);
  assert.equal(x.broker.calls("orchestrator.peerCreate").length, 0);
  assert.deepEqual(x.cli, []);
});

for (const legacyCli of [true, false]) {
  const path = legacyCli ? "CLI adapter" : "direct broker";
  test(path + " EOF after guarded submit is unknown and never causes a second send", async t => {
    const x = await fixture(t, { legacyCli });
    x.broker.disconnect = "session.submit";
    const worker = launch("start-worker", "research");
    await x.tick(worker);
    assert.equal(x.broker.disconnect, null, "must have reached guarded broker submit");
    assert.equal(x.last(worker).status, "unknown");
    await x.reopen();
    await x.tick(worker);
    await x.tick();
    assert.equal((await lookup(x, "result", { requestId: worker.id })).status, "unknown");
    assert.equal(x.broker.calls("session.start").length, 1);
    assert.equal(x.broker.calls("session.submit").length, 1);
    if (!legacyCli) assert.deepEqual(x.cli, []);
  });
}

test("direct broker reads the Fleet gate and cannot turn it on even for a signed yes", async t => {
  const x = await fixture(t);
  x.broker.enabled = false;
  const orc = launch("start-orc", "lead");
  await x.tick(orc);
  const yes = x.decide(orc, "yes");
  await x.tick(yes);
  assert.ok(x.broker.calls("orchestrator.peerCreate").length > 0, "missing Fleet status RPC");
  assert.equal(x.last(yes).status, "rejected");
  assert.equal(x.broker.calls("orchestrator.create").length, 0);
  assert.equal(x.sends().length, 0);
  assert.deepEqual(x.cli, []);
});

// The paired client attests to the exact received text and its channel.
// A transcript is fixture input here. No microphone or transcription service.
for (const [action, channel, method] of [
  ["start-worker", "text", "session.start"],
  ["start-orc", "voice-transcript", "orchestrator.create"],
]) {
  const other = channel === "text" ? "voice-transcript" : "text";

  test("paired " + channel + " yes authorizes only one " + action + " and its exact brief", async t => {
    const x = await fixture(t);
    const start = launch(action, "paired", { approval: "paired", conversationId: randomUUID() });
    await x.tick(start);
    assert.equal(x.last(start)?.status, "approval", JSON.stringify(x.last(start)));
    assert.equal(x.broker.rows.length, 0);
    assert.throws(() => x.decide(start, "yes", channel, { conversationId: randomUUID() }));
    assert.throws(() => x.decide(start, "yes, unless busy", channel));
    const yes = x.decide(start, "Yes.", channel);
    assert.equal(yes.channel, channel);
    assert.equal(yes.quote, "Yes.");
    assert.equal(yes.conversationId, start.conversationId);
    for (const edit of [{ channel: other }, { conversationId: randomUUID() }, { quote: "No." }]) {
      const changed = { ...x.decide(start, "Yes.", channel), ...edit };
      await x.tick(changed);
      assert.equal(x.last(changed).status, "rejected");
      assert.equal(x.last(start).status, "approval");
      assert.equal(x.broker.rows.length, 0);
    }
    await x.reopen();
    await x.tick(yes);
    assert.equal(x.broker.calls(method).length, 1, JSON.stringify(x.last(yes)));
    assert.equal(x.broker.calls("orchestrator.peerCreate").length > 0, action === "start-orc");
    await x.reopen();
    await x.tick(yes);
    await x.tick();
    const [row] = x.broker.rows;
    assert.equal(row.kind, action === "start-orc" ? "orchestrator" : "worker");
    assert.equal(x.sends().length, 1);
    await conversation(x, start, row, { useHandle: true });
    assert.equal(x.broker.rows.length, 1);
    assert.equal(x.broker.calls(method).length, 1);
    assert.deepEqual(x.cli, []);
  });

  test("paired " + other + " no closes " + action + " despite a later signed yes", async t => {
    const x = await fixture(t);
    const start = launch(action, "decline", { approval: "paired", conversationId: randomUUID() });
    await x.tick(start);
    const stale = x.decide(start, "yes", other);
    x.advance(120_000);
    await x.tick(stale);
    assert.equal(x.last(stale).status, "rejected");
    assert.equal(x.last(start).status, "approval");
    const no = x.decide(start, "No!", other);
    const yes = x.decide(start, "yes", channel);
    assert.equal(no.channel, other);
    assert.equal(no.quote, "No!");
    x.broker.enabled = false;
    await x.tick(no);
    assert.equal(x.last(no).status, "completed");
    assert.equal(JSON.parse(x.last(no).text).status, "declined");
    assert.equal(x.last(start).status, "rejected");
    await x.reopen();
    await x.tick(yes);
    assert.equal(x.last(yes).status, "rejected");
    assert.equal(x.broker.rows.length, 0);
    assert.equal(x.sends().length, 0);
    assert.deepEqual(x.cli, []);
  });
}
