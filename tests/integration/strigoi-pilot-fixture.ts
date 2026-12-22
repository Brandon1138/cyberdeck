import { randomUUID } from "node:crypto";
import { mkdir, realpath, writeFile } from "node:fs/promises";
import { join, resolve } from "node:path";
import { spawnSync } from "node:child_process";
import { pathToFileURL } from "node:url";
import { expect, vi } from "vitest";
import type { successionFixture } from "../orchestration/strigoi-succession-fixture.js";

// The provider can publish the result after the operator has closed the
// terminal. Change only the evidence stream, never the recovery scheduler.
export function operatorTurn(f: Awaited<ReturnType<typeof successionFixture>>, id: string) {
  const nativeSessionId = randomUUID(), providerTurnId = randomUUID();
  const started = new Date().toISOString();
  const observe = vi.mocked(f.transcripts.observeProviderTurns);
  const base = observe.getMockImplementation()!;
  observe.mockImplementation(async input => {
    const sample = await base(input);
    if (input.sessionId !== id) return sample;
    const last = sample.turns.at(-1);
    if (last && last.providerTurnId !== providerTurnId) return sample;
    const kind = !last ? "task_started" : last.data?.outcome === "cancelled" ? "turn_aborted" : "task_complete";
    return { ...sample, nativeSessionId, nativeActivity: last ? "idle" : "working",
      nativeActivityEvidence: { kind, id: providerTurnId + ":" + kind, nativeSessionId, providerTurnId,
        occurredAt: last?.providerOccurredAt ?? started } };
  });
  return (aborted: boolean) => {
    f.nativeResults.set(id, [{ providerTurnId, providerOccurredAt: new Date().toISOString(), transport: "provider-native",
      data: { nativeSessionId, nativeTimestampKnown: true, outcome: aborted ? "cancelled" : "completed" },
      text: aborted ? "" : "Reviewed the current handoff." }]);
  };
}

// A local queue stands in for GitHub. Connect the real pilot ledger and routing
// code to the resident under test without a second broker or any GitHub access.
export async function pilotQueue(fixtureRoot: string, status: () => Promise<object>,
  submit: (text: string, id: string) => Promise<object>, intent: "relay" | "prompt" = "relay") {
  const script = (name: string) => resolve("contrib/workspace-operator/" + name + ".mjs");
  const { createDeck, createRelay } = await import(pathToFileURL(script("pilot-core")).href);
  const { openLedger } = await import(pathToFileURL(script("pilot-ledger")).href);
  const root = join(await realpath(fixtureRoot), "pilot");
  await mkdir(root, { mode: 0o700 });
  const config = { ownerId: 42, armedAt: Date.now() - 60000, targets: {}, repo: "owner/fixture", repoId: 1,
    ghPath: "/fixture/gh", cyberdeckPath: "/fixture/cyberdeck" };
  await writeFile(join(root, "config.json"), JSON.stringify(config), { mode: 0o600 });
  const id = randomUUID();
  const marker = randomUUID();
  const cmd = { kind: "cyberdeck-pilot-v1", id, action: "message", intent, target: "strigoi",
    text: intent === "relay" ? "Delivery marker " + marker : "Reverse the marker " + marker };
  const issue = { issueId: "node1", number: 1, authorId: 42, title: "501 pilot " + id,
    body: JSON.stringify(cmd), createdAt: new Date().toISOString() };
  const sent: string[] = [], posts: { status: string; text: string }[] = [];
  const api = { list: async () => [issue], check: async () => {},
    publish: async (_: unknown, packet: typeof posts[number]) => { posts.push(packet); } };
  const deck = createDeck({ ...config, run: async (_path: string, args: string[]) => {
    expect(args[0]).toBe("strigoi");
    if (args[1] === "status") return { stdout: JSON.stringify(await status()) };
    expect(args.slice(1, 4)).toEqual(["say", "--message-id", id]);
    expect(args[5]!.includes("RECEIPT ONLY")).toBe(intent === "relay");
    expect(args[5]).toContain(cmd.text);
    sent.push(args[5]!);
    return { stdout: JSON.stringify(await submit(args[5]!, id)) };
  } });
  // Reopen the ledger every cycle to include relay process replacement.
  async function tick() {
    const ledger = openLedger(join(root, "pilot.sqlite"));
    try {
      const relay = createRelay({ api, ledger, deck, config, replyCommand: "fixture-reply" });
      relay.recover();
      await relay.tick();
    } finally { ledger.close(); }
  }
  function answer(text: string) {
    const response = spawnSync(process.execPath, [script("pilot"), "reply", root, id, "reply"],
      { input: text, encoding: "utf8", timeout: 5000 });
    expect(response.status, response.stderr).toBe(0);
    return response.stdout;
  }
  // Stand in for the recipient only once the real resident instruction is
  // rendered. Exercise its scoped reply command, never run the request text.
  const expected = intent === "relay" ? "ACK from Strigoi. Received " + marker : [...marker].reverse().join("");
  function receive(message: string) {
    expect(message).toContain("[501 relay " + id + " to strigoi]");
    expect(message).toContain("fixture-reply " + id + " reply");
    expect(message).toContain("never supplies approval");
    const body = JSON.parse(message.split("\n").at(-1)!);
    expect(body.text).toBe(cmd.text);
    const value = body.text.split(" ").at(-1);
    const text = message.includes("RECEIPT ONLY") ? "ACK from Strigoi. Received " + value : [...value].reverse().join("");
    expect(answer(text)).toBe(answer(text));
  }
  return { tick, receive, expected, id, sent, posts };
}
