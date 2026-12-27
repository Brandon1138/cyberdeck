import { randomUUID } from "node:crypto";
import { isAbsolute } from "node:path";
import type { Command } from "commander";
import { z } from "zod";
import { STRIGOI_LATEST_ASTRA, StrigoiSelectionSchema } from "../domain/strigoi.js";
import { LegacyRetirementRequestSchema } from "../domain/strigoi-legacy-retirement.js";
import type { CliProgramContext } from "./program.js";
export function registerStrigoiCommands(program: Command, context: CliProgramContext): void {
  const root = program.command("strigoi").description("Explicit control of the single resident Strigoi");
  const print = (value: unknown) => console.log(JSON.stringify(value, null, 2));
  root.command("maintain")
    .description("Rebuild and replace this native broker once, keeping the resident alive. Reuse the same UUID after interruption.")
    .requiredOption("--request-id <uuid>", "unique operator request, also used to reconcile retries")
    .option("--resident-session <uuid>", "Strigoi only. Pipe the operator’s explicit request through stdin")
    .option("--confirm-rebuild-and-restart", "authorize this request, including recovery of the previous binary if startup fails")
    .option("--stop-other-sessions", "let every other live session end with the old broker; only Strigoi is kept")
    .option("--status", "check this request without preparing, building or restarting")
    .option("--abort", "reattach to the verified running broker or start the known-good copy after confirmed shutdown")
    .action(async options => {
      if ([options.confirmRebuildAndRestart, options.status, options.abort].filter(Boolean).length !== 1) {
        throw new Error("Choose exactly one of --confirm-rebuild-and-restart, --status or --abort");
      }
      if (options.stopOtherSessions && !options.confirmRebuildAndRestart) {
        throw new Error("--stop-other-sessions only applies to --confirm-rebuild-and-restart");
      }
      if (!z.uuid().safeParse(options.requestId).success) throw new Error("--request-id requires a UUID");
      const requestId = options.requestId.toLowerCase();
      const residentRequest = options.residentSession === undefined ? undefined
        : await (await import("./strigoi-maintenance-resident.js")).readResidentRequest(
          options.residentSession.toLowerCase(), requestId);
      const report = await context.maintainStrigoi({
        requestId, ...(residentRequest && { residentRequest }),
        ...(options.stopOtherSessions && { stopOtherSessions: true }),
        action: options.status ? "status" : options.abort ? "abort" : "rebuild-and-restart",
      });
      print(report);
      if (report.outcome === "held" || (options.confirmRebuildAndRestart && report.outcome !== "completed")) process.exitCode = 1;
    });
  root.command("reconnect")
    .description("Reconnect a Strigoi that outlived its broker. Keeps the conversation and restarts nothing.")
    .action(async () => {
      const report = await context.reconnectStrigoi();
      print(report);
      if (report.outcome === "held") process.exitCode = 1;
    });
  // The operator's standing choice: always the newest Astra, at its persistent effort.
  root.command("enable").description("Configure Strigoi; a running Strigoi takes a new model or effort at its next renewal")
    .option("--provider <provider>", "provider", "codex").option("--model <id>", `model id, or ${STRIGOI_LATEST_ASTRA} for the newest Astra at every launch`, STRIGOI_LATEST_ASTRA)
    .requiredOption("--cwd <absolute-path>").option("--effort <effort>", "reasoning effort", "persistent").option("--mutation-id <id>").action(async options => {
      const { mutationId, ...input } = options;
      const selection = StrigoiSelectionSchema.parse(input);
      if (!isAbsolute(selection.cwd)) throw new Error("Strigoi cwd must be absolute");
      print(await context.strigoi("configure", { ...selection, mutationId: mutationId ?? randomUUID() }));
    });
  root.command("watch").description("Follow resident output read-only across renewal").action(async () => { process.exitCode = await context.strigoiWatch(); });
  root.command("status").action(async () => print(await context.strigoi("inspect", {})));
  root.command("reconcile-legacy").description("Inspect legacy retirement evidence; confirmation requires suspended residence and audited PTY provenance")
    .option("--confirm-host-pty-provenance").option("--session-id <id>").option("--generation <number>")
    .option("--pid <number>").option("--transition-id <id>").option("--expected-revision <number>")
    .option("--record-sha256 <hash>").option("--mutation-id <id>").option("--provenance <evidence>")
    .option("--managed-home <absolute-path>").option("--confirm-managed-daemon-provenance")
    .action(async options => {
      if (!options.confirmHostPtyProvenance) { print(await context.strigoi("legacyRetirementInspect", {})); return; }
      const request = LegacyRetirementRequestSchema.parse({ ...options, generation: Number(options.generation),
        pid: Number(options.pid), expectedRevision: Number(options.expectedRevision) });
      print(await context.strigoi("legacyRetirementConfirm", request));
    });
  for (const method of ["suspend", "resume", "disable"] as const) root.command(method).option("--mutation-id <id>")
    .action(async options => print(await context.strigoi(method, { mutationId: options.mutationId ?? randomUUID() })));
  root.command("renew").option("--reason <reason>", "Renewal reason", "operator-request").option("--mutation-id <id>")
    .action(async options => {
      const inspection = await context.strigoi("inspect", {}) as { state: { incarnation: number } };
      print(await context.strigoi("renew", { expectedIncarnation: inspection.state.incarnation, reason: options.reason, mutationId: options.mutationId ?? randomUUID() }));
    });
  root.command("say <message>").option("--message-id <id>").action(async (message, options) =>
    print(await context.strigoi("submit", { message, messageId: options.messageId ?? randomUUID() })));
}
