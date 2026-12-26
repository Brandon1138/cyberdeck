#!/usr/bin/env node
import { DatabaseSync } from "node:sqlite";
import { lstatSync, readFileSync, realpathSync } from "node:fs";
import { isAbsolute, join } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { setTimeout as delay } from "node:timers/promises";
import { alias, createDeck, createRelay, failReply, reply, uuid } from "./pilot-core.mjs";
import { createGitHub } from "./pilot-github.mjs";
import { openLedger } from "./pilot-ledger.mjs";
import { loadDirect } from "./pilot-catalog.mjs";
import { createDirect } from "./pilot-direct.mjs";
import { createMaintenance } from "./pilot-maintain.mjs";
import { listenForAnswers } from "./pilot-answer.mjs";
import { createDeliveryWindow } from "./pilot-delivery-window.mjs";

function privateFile(path, directory = false) {
  const stat = lstatSync(path);
  if (stat.uid !== process.getuid() || (stat.mode & 0o077) !== 0 ||
      !(directory ? stat.isDirectory() : stat.isFile())) throw new Error("Owner-only storage required");
}

export function readConfig(root) {
  if (!isAbsolute(root) || realpathSync(root) !== root) throw new Error("Use an absolute physical path");
  privateFile(root, true);
  const filename = join(root, "config.json");
  privateFile(filename);
  const config = JSON.parse(readFileSync(filename, "utf8"));
  if (![config.repoId, config.ownerId, config.armedAt].every(x => Number.isSafeInteger(x) && x > 0) ||
      !/^[a-zA-Z0-9-]+\/[a-zA-Z0-9_.-]+$/.test(config.repo) ||
      ![config.ghPath, config.cyberdeckPath].every(p => typeof p === "string" && isAbsolute(p)) ||
      !config.targets || typeof config.targets !== "object" || Array.isArray(config.targets) ||
      Object.keys(config.targets).length > 20) throw new Error("Invalid configuration");
  const sessions = new Set();
  for (const [name, pin] of Object.entries(config.targets)) {
    if (!alias.test(name) || name === "strigoi" || typeof pin?.sessionId !== "string" ||
        !uuid.test(pin.sessionId) || sessions.has(pin.sessionId) ||
        !Number.isSafeInteger(pin.generation) || pin.generation < 1 ||
        !["cursor","claude","codex","antigravity","grok"].includes(pin.provider) || typeof pin.model !== "string" || !pin.model)
      throw new Error("Invalid peer pin");
    sessions.add(pin.sessionId);
  }
  return config;
}

function acquire(root) {
  // A separate advisory lock leaves the receipt database available to replies.
  // Kernel close on exit releases the lock even after an interrupted send.
  const lock = new DatabaseSync(join(root, "pilot-lock.sqlite"));
  try {
    lock.exec("PRAGMA busy_timeout=0; BEGIN EXCLUSIVE;");
    return lock;
  } catch {
    lock.close();
    throw new Error("A relay is already running");
  }
}

// Only the Mac operator can add a peer, by editing the local pin map.
// Picking up a new roster must never redirect pending replies to another repo.
export function refreshTargets(config, fresh) {
  if (JSON.stringify(config.direct)!==JSON.stringify(fresh.direct))
    throw new Error("Restart required for direct control changes");
  for (const key of ["repo","repoId","ownerId","ghPath","cyberdeckPath","armedAt"]) {
    if (fresh[key] !== config[key]) throw new Error("Restart required for configuration changes");
  }
  for (const key of Object.keys(config.targets)) delete config.targets[key];
  Object.assign(config.targets, fresh.targets);
}

async function input() {
  let text = "";
  process.stdin.setEncoding("utf8");
  for await (const chunk of process.stdin) {
    text += chunk;
    if (text.length > 3001) throw new Error("Reply too long");
  }
  return text.replace(/\n$/, "");
}

const quote = value => "'" + value.replaceAll("'", "'\\''") + "'";
const report = (stage, number) => console.error(new Date().toISOString(), stage, number ?? "");

export async function pilotDirect({root,settings,config,deck,api,ledger,warn=report,clock=Date.now}) {
  if (!settings) return null;
  const {review,operatorPorts}=await import("./pilot-orc.mjs");
  const ports=operatorPorts(root,config,settings,deck);
  const reviewDot=settings.dot ? ({decision,decisionIssue})=>review({
    id:decision.requestId,decision,decisionIssue,api,ledger,deck,config,settings,clock,...ports,
  }) : undefined;
  const maintenance=settings.dot && settings.maintenance
    ? createMaintenance({api,ledger,config,warn,clock,current:ports.current}) : undefined;
  return createDirect({api,ledger,deck,config,settings,warn,clock,reviewDot,maintenance,current:ports.current});
}

export async function main([mode, root, ...args]) {
  process.umask(0o077);
  if (!["check","run","reply","reply-failed","pending"].includes(mode) ||
      args.length !== (["reply","reply-failed"].includes(mode) ? 2 : 0))
    throw new Error("Usage: pilot.mjs check|run|pending STATE or reply STATE ID reply|progress|decision or reply-failed STATE ID CODE");
  const config = readConfig(root);
  const { activeQueue, liveOnly, summarizeQueue } = createDeliveryWindow(config.deliveryWindow);
  const settings = loadDirect(root,config.direct);
  const deck = createDeck(config);
  const api = createGitHub(config);
  if (mode === "check") {
    await api.verify();
    const open = await api.list();
    console.log(JSON.stringify({ privateQueue:true, open:open.length, targets:await deck.status(),
      direct:settings?.catalog.map(p=>p.provider) }));
    return;
  }
  const lock = mode === "run" ? acquire(root) : null;
  const allRecords = openLedger(join(root, "pilot.sqlite"));
  const ledger = mode === "run" ? liveOnly(allRecords) : allRecords;
  let answers,direct;
  try {
    if (mode === "pending") {
      const unfinished = ledger.unfinished();
      const ids = new Set(unfinished.map(({ command }) => command.id));
      const allReceipts = ledger.receipts ? ledger.receipts() : [];
      console.log(JSON.stringify({
        requests: unfinished.map(({ issue, command, events }) => {
          const r = ledger.receiptByRequest?.(command.id);
          return {
            id: command.id,
            issueNumber: issue.number,
            target: command.target,
            status: events.at(-1)?.packet.status ?? "reserved",
            lastProvenStep: r?.lastProvenStep ?? null,
            outcome: r?.outcome ?? null,
            reason: r?.reason ?? null,
            brokerId: r?.brokerId ?? null,
            messageId: r?.messageId ?? null,
          };
        }),
        intake: allReceipts.filter(r => !r.requestId || !ids.has(r.requestId)),
        ...summarizeQueue(ledger),
      }));
      return;
    }
    if (mode === "reply") {
      const packet = reply(ledger, args[0], args[1], await input());
      console.log(JSON.stringify({queued:packet.id,seq:packet.seq}));
      return;
    }
    if (mode === "reply-failed") {
      const packet = failReply(ledger, args[0], await input(), args[1]);
      console.log(JSON.stringify({failed:packet.id,seq:packet.seq,code:args[1]}));
      return;
    }
    const replyCommand = [process.execPath,fileURLToPath(import.meta.url),"reply",root].map(quote).join(" ");
    direct = await pilotDirect({root,settings,config,deck,api,ledger});
    // Keep outstanding requests from earlier releases reachable.
    if (settings) answers = await listenForAnswers(root,{settings,ledger});
    const relay = createRelay({ api: activeQueue(api), ledger, deck, config, direct, replyCommand, warn:report });
    relay.recover();
    let failures = 0, first = true;
    for (;;) {
      try {
        refreshTargets(config, readConfig(root));
        await relay.tick();
        if (failures || first) report("connected");
        first = false;
        failures = 0;
      } catch {
        if (!failures) report("queue unavailable or identity check failed");
        failures = Math.min(failures+1, 5);
      }
      await delay(Math.min(300_000, 15_000 * (2 ** failures)));
    }
  } finally {
    direct?.close();
    answers?.close();
    ledger.close();
    lock?.close();
  }
}

if (process.argv[1] && pathToFileURL(process.argv[1]).href === import.meta.url) {
  main(process.argv.slice(2)).catch(() => {
    report("pilot failed — verify command, private state, request ID, CLI access and single instance");
    process.exitCode = 1;
  });
}
