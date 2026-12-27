import { randomUUID } from "node:crypto";
import { lstatSync, readdirSync, renameSync } from "node:fs";
import { join } from "node:path";
import { z } from "zod";
import { appStateDirectory, brokerSocketPath } from "../broker/app-paths.js";
import { privateDirectory, syncFile } from "./strigoi-maintenance-artifacts.js";
import { acquire, connectBroker, createPrivate, operatorProof, readPrivate } from "./strigoi-maintenance-local.js";
import { MaintenanceHold, MaintenanceJournal, requireProof, terminalStep, type BrokerChannel } from "./strigoi-maintenance.js";

const Identity = z.object({
  sessionId: z.uuid(), incarnation: z.int().positive(), generation: z.int().positive(),
});
type Identity = z.infer<typeof Identity>;
const Inspection = z.object({
  ownership: z.string(),
  readiness: z.string(),
  state: z.object({
    desired: z.literal("enabled"), incarnation: z.int().positive(), activeGeneration: z.int().positive(),
    activeBinding: z.object({ sessionId: z.uuid() }),
  }),
});
const Proof = Identity.extend({
  requestId: z.uuid(), phase: z.enum(["detached", "attached", "aborted"]), brokerPid: z.int().min(2), ready: z.literal(true),
});
/** The broker's own fixed codes, such as `supervisor-unverified`. */
const Refusal = z.object({ phase: z.literal("held"), reason: z.string().regex(/^[a-z-]{1,64}$/) });
class Refused extends MaintenanceHold {}
const Receipt = z.strictObject({ requestId: z.uuid(), resident: Identity });

export interface ReconnectReport extends Partial<Identity> {
  outcome: "reconnected" | "already-connected" | "held";
  reason?: string;
  readiness?: string;
}

const same = (a: Identity, b: Identity) =>
  a.sessionId === b.sessionId && a.incarnation === b.incarnation && a.generation === b.generation;

/**
 * The supervisor accepts only the last operation it reserved for this Strigoi. Whichever
 * command reserved it left a receipt, so an orphaned stream is claimed with that same ID.
 */
function lastRequest(directory: string, resident: Identity): string | undefined {
  const found: Array<{ requestId: string; at: number }> = [];
  for (const name of readdirSync(directory)) {
    if (!name.endsWith(".json")) continue;
    const path = join(directory, name);
    const raw: unknown = JSON.parse(readPrivate(path));
    if (name === "reconnect.json") {
      const record = Receipt.parse(raw);
      if (same(record.resident, resident)) found.push({ requestId: record.requestId, at: lstatSync(path).mtimeMs });
      continue;
    }
    const record = MaintenanceJournal.parse(raw);
    requireProof(terminalStep.safeParse(record.step).success,
      "A maintenance request is unfinished. Finish or abort it with its own request ID.");
    // A request refused before the supervisor was proven never reserved anything.
    if (record.supervisor && same(record.resident, resident)) {
      found.push({ requestId: record.requestId, at: lstatSync(path).mtimeMs });
    }
  }
  return found.sort((a, b) => b.at - a.at)[0]?.requestId;
}

async function inspect(client: BrokerChannel) {
  const parsed = Inspection.safeParse(await client.request("strigoi.inspect", {}, { timeoutMs: 15_000 }));
  requireProof(parsed.success, "Strigoi is not enabled, or its state could not be read");
  const { state, ownership, readiness } = parsed.data;
  return { ownership, readiness, resident: {
    sessionId: state.activeBinding.sessionId, incarnation: state.incarnation, generation: state.activeGeneration,
  } };
}

export interface ReconnectHost { state: string; connect(): Promise<BrokerChannel> }

export async function reconnect(host: ReconnectHost): Promise<ReconnectReport> {
  privateDirectory(host.state, false);
  const directory = join(host.state, "strigoi-maintenance");
  const unlock = await acquire(directory);
  let client: BrokerChannel | undefined;
  try {
    client = await host.connect();
    const channel = client;
    const { resident, ownership, readiness } = await inspect(channel);
    if (ownership === "owned") return { outcome: "already-connected", ...resident, readiness };

    const previous = lastRequest(directory, resident);
    const requestId = previous ?? randomUUID();
    if (!previous) {
      // Durable before the supervisor reserves it, so a lost answer can be retried.
      const temporary = join(directory, `.reconnect-${requestId}`);
      createPrivate(temporary, JSON.stringify({ requestId, resident }));
      renameSync(temporary, join(directory, "reconnect.json"));
      syncFile(directory);
    }
    const removeProof = operatorProof(join(host.state, `maintenance-${requestId}.operator`));
    try {
      const step = async (action: "prepare" | "adopt" | "status") => {
        const raw = await channel.request("strigoi.maintenance", { requestId, action,
          ...(action === "prepare" && { approval: { kind: "operator-request", quote: "cyberdeck strigoi reconnect" } }),
        }, { timeoutMs: 15_000 });
        const refusal = Refusal.safeParse(raw);
        if (refusal.success) throw new Refused(`The broker refused to ${action}: ${refusal.data.reason}. Nothing was replaced.`);
        const reply = Proof.safeParse(raw);
        requireProof(reply.success && reply.data.requestId === requestId && same(reply.data, resident),
          "The running Strigoi could not be verified. Nothing was replaced.");
        return reply.data.phase;
      };
      // Claim an operation the supervisor already holds. Reserve one only when it holds none: the
      // broker refuses that while other sessions may be live, because it can lead to a shutdown.
      let phase = previous && await step("status").catch(error => {
        if (!(error instanceof Refused)) throw error;
      });
      phase ??= await step("prepare");
      if (phase === "detached") {
        requireProof(await step("adopt") === "attached", "Reconnection was not confirmed");
      }
      requireProof(await step("status") !== "detached", "Reconnection was not confirmed");
    } finally { removeProof(); }
    const after = await inspect(channel);
    requireProof(after.ownership === "owned" && same(after.resident, resident), "Reconnection was not confirmed");
    return { outcome: "reconnected", ...resident, readiness: after.readiness };
  } finally {
    client?.close();
    unlock();
  }
}

export async function reconnectStrigoi(): Promise<ReconnectReport> {
  try {
    requireProof(!process.env.CYBERDECK_PROCESS_ROLE && !process.env.CYBERDECK_WORKER_MODE, "Use the operator shell");
    return await reconnect({ state: appStateDirectory, connect: () => connectBroker(brokerSocketPath) });
  } catch (error) {
    // Raw RPC and file errors can carry private data.
    return { outcome: "held", reason: error instanceof MaintenanceHold ? error.message
      : "Outcome unverified. Check `cyberdeck strigoi status`, then run this again." };
  }
}
