// Production queue adapter -> relay -> SQLite -> direct/review -> deck.
// Only GraphQL and the broker are simulated. Legacy tests also supply
// the pre-direct CLI for status, worker start, row lookup and guarded prompt.
// The broker regression suite deliberately supplies no usable CLI.
import assert from "node:assert/strict";
import { generateKeyPairSync, randomUUID } from "node:crypto";
import { mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync, utimesSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { brokerFixture } from "./pilot-acceptance-broker.mjs";
import { brokerRpc } from "./operator.mjs";
import * as pilot from "./pilot.mjs";
import { loadDirect } from "./pilot-catalog.mjs";
import { createDeck, createRelay } from "./pilot-core.mjs";
import { createDeliveryWindow } from "./pilot-delivery-window.mjs";
import { createDirect } from "./pilot-direct.mjs";
import { challengeFor, signDecision } from "./pilot-dot.mjs";
import { createGitHub } from "./pilot-github.mjs";
import { openLedger } from "./pilot-ledger.mjs";
import { operatorPorts, review } from "./pilot-orc.mjs";
import { postAnswer, replyKey } from "./pilot-answer.mjs";

export const command = (action, fields) => ({ kind: "cyberdeck-pilot-v1", id: randomUUID(), action, ...fields });
export const launch = (action, target, fields) => command(action, {
  target, workspace: "bench", provider: "codex", model: "gpt-5.6-sol", effort: "high",
  text: "Summarize the synthetic ticket.\nLiteral text: yes / no @fixture", ...fields,
});

function queueFixture(config, clock) {
  const author = { databaseId: config.ownerId };
  const page = nodes => ({ nodes, pageInfo: { hasNextPage: false } });
  const issues = [];
  const queue = {
    dropAfterComment: null,
    post(cmd, overrides) {
      const number = issues.length + 1;
      const issue = {
        author, id: "fixture-" + number, number, state: "OPEN", lastEditedAt: null,
        title: "501 pilot " + cmd.id, body: JSON.stringify(cmd), createdAt: new Date(clock()).toISOString(),
        comments: page([]), ...overrides,
      };
      issues.push(issue);
      return issue;
    },
    packets(cmd) {
      const issue = issues.find(node => node.title === "501 pilot " + cmd.id);
      return issue.comments.nodes.map(c => JSON.parse(c.body.split("\n").slice(3, -1).join("\n")));
    },
    async run(_args, input) {
      const { query, variables: v } = JSON.parse(input);
      if (query.startsWith("mutation")) {
        const node = issues.find(n => n.id === v.id);
        if (query.includes("addComment")) {
          node.comments.nodes.push({ body: v.body, author, lastEditedAt: null });
          if (queue.dropAfterComment === node.id) {
            queue.dropAfterComment = null;
            throw new Error("Connection interrupted after publication");
          }
          return { data: { addComment: { subject: { id: node.id } } } };
        }
        assert.match(query, /closeIssue/);
        node.state = "CLOSED";
        return { data: { closeIssue: { issue: node } } };
      }
      return { data: { viewer: author, repository: {
        databaseId: config.repoId, nameWithOwner: config.repo, isPrivate: true,
        visibility: "PRIVATE", isArchived: false, hasIssuesEnabled: true, owner: author,
        issue: issues.find(n => n.number === v.number), issues: page(issues.filter(n => n.state === "OPEN")),
      } } };
    },
  };
  return queue;
}

export async function fixture(t, { legacyCli = false, makeBroker = brokerFixture, catalog } = {}) {
  // The read-only providers use a second socket under a UUID workspace.
  const root = realpathSync(mkdtempSync(join(catalog ? "/tmp" : tmpdir(), "pilot-")));
  const work = join(root, "work");
  mkdirSync(work, { mode: 0o700 });
  let broker;
  try { broker = await makeBroker(t, root); }
  catch (error) { rmSync(root, { force: true, recursive: true }); throw error; }
  const { privateKey, publicKey } = generateKeyPairSync("ed25519");
  let now = Date.now();
  const clock = () => now;
  const armedAt = now - 60_000;
  const config = {
    repo: "fixture/queue", repoId: 110, ownerId: 121, targets: {}, armedAt,
    ghPath: join(root, "unavailable-gh"), cyberdeckPath: join(root, "cli"),
    direct: {
      identity: "b".repeat(32), armedAt, workspaces: { bench: work }, brokerSocket: broker.path,
      dot: { armedAt, publicKey: publicKey.export({ type: "spki", format: "der" }).toString("base64url") },
    },
  };
  const write = (name, value) => writeFileSync(join(root, name), JSON.stringify(value), { mode: 0o600, flag: "wx" });
  write("config.json", config);
  if (catalog) broker.catalog = catalog;
  write("providers.json", catalog ?? [{ provider: "codex", source: "provider-query", models: ["gpt-5.6-sol"],
    efforts: ["high"], approvalModes: ["prompt"] }]);

  const queue = queueFixture(config, clock);
  // Use the ordinary createDeck(config) path for the broker tests. Even the
  // CLI probe in operatorPorts must be unnecessary when this path is set.
  const log = config.cyberdeckPath + ".log";
  writeFileSync(log, "", { mode: 0o600, flag: "wx" });
  writeFileSync(config.cyberdeckPath, [
    "#!/bin/sh",
    'echo "$1" >> "$0.log"',
    legacyCli ? '[ "$*" = "orchestrator peer-create status --scope fleet" ] || exit 64' : "exit 69",
    "echo 'Peer create: ON · fleet · " + randomUUID() + " · approval: required per create (operator quote journaled)'",
  ].join("\n"), { mode: 0o700, flag: "wx" });
  // Mirror the small src/cli/session.ts surface on the original release.
  // Even the CLI fixture uses the real local protocol client. These cases
  // cannot substitute for proving the CLI-independent regressions below.
  const rpc = brokerRpc(broker.path);
  async function run(_path, args) {
    if (args[0] === "start") {
      const fields = {};
      for (let i = 1; i < args.length; i += 2) fields[args[i]] = args[i + 1];
      const { id } = await rpc("session.start", {
        detached: true,
        provider: fields["--provider"], model: fields["--model"], effort: fields["--effort"],
        cwd: fields["--cwd"], name: fields["--name"], sandbox: fields["--sandbox"],
        approvalMode: fields["--approval-mode"],
      }, 2000);
      return { stdout: id + "\n" };
    }
    if (args.join(" ") === "list --json") return { stdout: JSON.stringify(await rpc("session.list", {}, 2000)) };
    if (args[0] === "send" && args[1] === "--when-ready" && args[3] === "--" && args.length === 6) {
      await rpc("session.submit", { sessionId: args[4], expectedGeneration: Number(args[2]), readyMessage: args[5] }, 2000);
      return { stdout: "" };
    }
    throw new Error("CLI unavailable");
  }

  let direct, ledger, relay;
  const close = () => { direct?.close(); ledger?.close(); };
  t.after(() => { close(); rmSync(root, { force: true, recursive: true }); });
  async function reopen() {
    close();
    const config = pilot.readConfig(root);
    const settings = loadDirect(root, config.direct);
    const deck = createDeck(legacyCli ? { ...config, run } : config);
    const api = createGitHub({ ...config, run: queue.run });
    const window = createDeliveryWindow(config.deliveryWindow);
    ledger = window.liveOnly(openLedger(join(root, "pilot.sqlite")));
    const options = { root, ledger, api, deck, config, settings, clock };
    // At 8776c4ab this wiring lives inside the indefinite run loop. Use
    // the production factory directly when the relay exposes it.
    direct = pilot.pilotDirect ? await pilot.pilotDirect(options) : createDirect({
      ...options, reviewDot: ({ decision, decisionIssue }) => review({
        ...options, ...operatorPorts(root, config, settings, deck), id: decision.requestId, decision, decisionIssue,
      }),
    });
    relay = createRelay({ ...options, api: window.activeQueue(api), direct });
    relay.recover();
  }
  await reopen();

  return {
    broker, queue, reopen, work, rpc,
    get cli() { return readFileSync(log, "utf8").split("\n").filter(Boolean); },
    get ledger() { return ledger; },
    sends: () => broker.calls("session.submit"),
    advance(ms) { now += ms; },
    async tick(cmd, overrides) {
      const issue = cmd && queue.post(cmd, overrides);
      await relay.tick();
      return issue;
    },
    last(cmd) { return queue.packets(cmd).at(-1); },
    decide(command, quote, channel, { otherRepo = false, conversationId = command.conversationId } = {}) {
      const packet = queue.packets(command).find(p => p.status === "approval");
      assert.ok(packet, "Expected a published challenge for " + command.action);
      const approval = otherRepo
        ? challengeFor({ ...config, repoId: 999 }, ledger.get(command.id).issue, command, ledger.session(command.target))
        : JSON.parse(packet.text);
      const input = { command, approval, quote };
      if (command.approval === "paired") Object.assign(input, { channel, conversationId });
      return signDecision(privateKey, input, clock());
    },
    answer(row, cmd, text) {
      assert.equal(dirname(row.cwd), work);
      if (row.sandbox === "read-only") {
        return postAnswer(join(row.cwd,".r" + cmd.id.slice(0,8)),cmd.id,replyKey(config.direct.identity,cmd.id),text);
      }
      const path = join(row.cwd, "501-reply-" + cmd.id + ".txt");
      writeFileSync(path, text, { flag: "wx", mode: 0o600 });
      const stable = new Date(Date.now() - 2_000);
      utimesSync(path, stable, stable);
    },
  };
}
