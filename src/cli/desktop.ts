/**
 * The native client uses the same Fleet reader as the terminal. This private,
 * versioned pipe has no listener and no authority beyond the operator socket.
 * Its lifetime is that of Desktop. Closing stdin only drops this client.
 */
import { createInterface } from "node:readline";
import { z } from "zod";
import { brokerSocketPath } from "../broker/app-paths.js";
import { RpcClient, RpcError } from "../client/rpc-client.js";
import { FleetSnapshotFeed } from "../client/fleet/snapshot-feed.js";
import { createFleetState, threadStatus } from "../client/fleet/transport.js";
import { loadVisitPreferences } from "../client/fleet/visit-preferences.js";
import { isUnreadThread, reconcileReplyWatermarks, markThreadRead } from "../client/fleet/visit-state.js";
import { threadIdentity, taskName } from "../client/fleet/model-labels.js";
import { currentSessionRows } from "../client/fleet/current-sessions.js";
import { threadRuntimePresence } from "../client/fleet/runtime-presence.js";
import { permissionProviderLabel, resolveProviderPermission } from "../client/permission-policy.js";
import { providerAttachesImagesAtLaunch, imageInputRefusal } from "../domain/image-input.js";
import { CANONICAL_PROVIDER_IDS } from "../domain/provider-registration.js";
import { ReasoningEffortSchema, SandboxSchema, type SessionRecord } from "../domain/session.js";
import type { ThreadReadResult } from "../domain/thread.js";

const providers = CANONICAL_PROVIDER_IDS.map(id => {
  const write = resolveProviderPermission(id, "permissioned", "workspace-write");
  return { id, label: permissionProviderLabel(id), images: providerAttachesImagesAtLaunch(id),
    readOnly: resolveProviderPermission(id, "permissioned", "read-only").ok,
    approval: write.ok ? write.value.nativeMode : write.message };
});
const message = z.string().max(128_000).refine(t => Boolean(t.trim()));
const command = z.discriminatedUnion("kind", [
  z.object({ kind: z.literal("select"), id: z.uuid().nullable(), epoch: z.int().nonnegative() }),
  z.object({ kind: z.literal("read"), id: z.uuid(), turns: z.int(), generation: z.int() }),
  z.object({ kind: z.literal("submit"), id: z.uuid(), generation: z.int().positive(), message }),
  z.object({ kind: z.literal("start"), provider: z.enum(CANONICAL_PROVIDER_IDS),
    cwd: z.string().startsWith("/"), model: z.string().trim().min(1).optional(),
    effort: ReasoningEffortSchema.optional(), sandbox: SandboxSchema, message,
    images: z.array(z.string().startsWith("/")).max(8) }),
]);
type Command = z.infer<typeof command>;
const output = (packet: object) => process.stdout.write(JSON.stringify(packet) + "\n");
const reason = (e: unknown) => e instanceof Error ? e.message : String(e);

function preferencesFor(client: RpcClient) {
  return loadVisitPreferences({
    request: <T>(method: string, params: unknown) => client.requestWithDeadline<T>(method, params, 3500),
  });
}

export async function desktop(): Promise<void> {
  if (process.env.CYBERDECK_BROKER_SOCKET !== undefined && !process.env.CYBERDECK_BROKER_SOCKET.startsWith("/")) {
    throw Error("CYBERDECK_BROKER_SOCKET must be an absolute path");
  }
  const input = createInterface({ input: process.stdin, crlfDelay: Infinity });
  input.on("close", () => process.exit(0));
  process.stdout.on("error", () => process.exit(0));
  output({ kind: "hello", version: 1, providers,
    efforts: ReasoningEffortSchema.options, socket: brokerSocketPath });
  let client: RpcClient | undefined;
  let feed: FleetSnapshotFeed | undefined;
  let ready = false;
  let pending = false;
  let selected: { id: string; cursor: number; epoch: number; loading: boolean } | undefined;
  let state = createFleetState({ threads: [] });
  let reading = false;
  let historyError = "";
  let stopped = false;

  function publish() {
    if (!feed || !ready) return;
    const snapshot = feed.snapshot;
    state = reconcileReplyWatermarks(state, snapshot);
    const sessions = snapshot.threads.map(t => {
      const r = t.record;
      return { id: r.id, name: r.name || r.role || r.id.slice(0, 8), cwd: r.cwd,
        provider: r.provider, identity: threadIdentity(r), status: threadStatus(t),
        generation: r.generation ?? 0, turns: t.workerTruth?.canonicalTurns ?? 0,
        unread: isUnreadThread(state, r.id), presence: threadRuntimePresence(t),
        active: r.executionState === "active", controlled: r.attachmentState === "controlled", native: Boolean(t.nativeAgent),
        orc: r.kind === "orchestrator", pinned: Boolean(r.pinned), sandbox: r.sandbox,
        preview: r.latestPreviewKind === "assistant" ? r.latestPreview : undefined };
    });
    function rows(listView: "live" | "unread" | "history") {
      const items = [];
      for (const row of currentSessionRows(snapshot, { ...state, listView })) {
        if (row.kind === "folder") items.push({ key: row.cwd, label: row.label ?? row.cwd, depth: 0 });
        if (row.kind === "thread") items.push({ key: row.thread.record.id, depth: row.tree?.depth ?? 1 });
      }
      return items;
    }
    output({ kind: "fleet", sessions, projects: snapshot.projects ?? [],
      views: [rows("live"), rows("unread"), rows("history")],
      notice: snapshot.projectionNotice ?? snapshot.nativeAgentNotice });
  }

  // Fetch only the selected transcript. Discard replies to old selections even
  // on A -> B -> A. The cursor advances over raw PTY data without rendering it.
  async function poll() {
    const target = selected;
    const connection = client;
    if (!connection || !target || !ready || reading || process.stdout.writableNeedDrain) return;
    reading = true;
    try {
      const page = await connection.requestWithDeadline<ThreadReadResult>("thread.read",
        { sessionId: target.id, afterCursor: target.cursor, limit: 100 }, 6500);
      if (target !== selected || connection !== client) return;
      if (page.events.length || historyError || target.loading) {
        const events = page.events.filter(e => e.sessionId === target.id && e.kind !== "output" && e.text)
          .map(({ id, kind, source, text, occurredAt, data }) =>
            ({ id, kind, source, text, time: occurredAt, transport: data?.transport }));
        target.loading = page.events.length === 100;
        output({ kind: "page", id: target.id, epoch: target.epoch, events, more: target.loading });
        historyError = "";
      }
      if (page.nextCursor > target.cursor) {
        target.cursor = page.nextCursor;
        if (page.events.length === 100) setImmediate(poll);
      }
    } catch (e) {
      if (target === selected && connection === client && historyError !== reason(e)) {
        historyError = reason(e);
        output({ kind: "historyError", id: target.id, epoch: target.epoch, message: historyError });
      }
    } finally { reading = false; if (selected !== target) void poll(); }
  }

  async function handle(c: Command) {
    if (c.kind === "select") {
      selected = c.id ? { id: c.id, epoch: c.epoch, cursor: 0, loading: true } : undefined;
      historyError = "";
      return poll();
    }
    if (c.kind === "read") {
      const mark = state.replyWatermarks?.[c.id];
      if (!client || !ready || !mark || c.turns !== mark.canonicalTurns || c.generation !== mark.generation) return;
      const next = markThreadRead(state, c.id);
      if (next === state) return;
      const read = next.replyWatermarks?.[c.id];
      const connection = client;
      const prefs = await preferencesFor(connection);
      if (!prefs || connection !== client || mark !== state.replyWatermarks?.[c.id]) return;
      await client.requestWithDeadline("fleet.visit.set", { view: prefs.view ?? "live", replies: { [c.id]: read } }, 5000);
      if (mark === state.replyWatermarks?.[c.id]) state = markThreadRead(state, c.id);
      publish();
      return;
    }
    const fail = (message: string, unknown = false) => output({ kind: "result", message, unknown });
    if (pending || !client || !ready) return fail("Broker is unavailable or still processing a message.");
    pending = true;
    try {
      let id;
      if (c.kind === "submit") {
        const thread = feed?.snapshot.threads.find(t => t.record.id === c.id);
        if (!thread || thread.record.executionState !== "active" || thread.nativeAgent || thread.record.generation !== c.generation ||
            threadRuntimePresence(thread) !== "present" || thread.record.attachmentState === "controlled")
          return fail("Session changed or is controlled elsewhere. Review it before sending.");
        await client.requestWithDeadline("session.submit", { sessionId: c.id, readyMessage: c.message,
          expectedGeneration: c.generation }, 45000);
        id = c.id;
      } else {
        const permission = resolveProviderPermission(c.provider, "permissioned", c.sandbox);
        if (!permission.ok) return fail(permission.message);
        if (c.images.length && !providerAttachesImagesAtLaunch(c.provider))
          return fail(imageInputRefusal(c.provider, c.images.length));
        const application = permission.value.application;
        const record = await client.requestWithDeadline<SessionRecord>("session.startWithPrompt", {
          cwd: c.cwd, provider: c.provider, detached: true, sandbox: c.sandbox,
          approvalMode: application.kind === "approval-mode" ? application.value : "auto",
          model: c.model, effort: c.effort, initialPrompt: c.message, name: taskName(c.message),
          ...(c.images.length ? { imageAttachments: c.images } : {}),
        }, 60000);
        id = record.id;
      }
      output({ kind: "result", id });
      feed?.invalidate();
      void poll();
    } catch (e) {
      fail(reason(e), !(e instanceof RpcError) || !["SESSION_BUSY", "NOT_SESSION_CONTROLLER",
        "SESSION_NOT_ACTIVE", "INVALID_REQUEST", "METHOD_NOT_FOUND"].includes(e.code));
    } finally { pending = false; }
  }

  input.on("line", line => {
    try {
      void handle(command.parse(JSON.parse(line))).catch(e => output({ kind: "notice", message: reason(e) }));
    } catch { output({ kind: "result", message: "Invalid desktop request. Check the message, model and folder." }); }
  });
  setInterval(poll, 750);
  async function connect() {
    try {
      const socket = await RpcClient.connect(brokerSocketPath, 3000);
      client = socket;
      const current = new FleetSnapshotFeed(socket);
      feed = current;
      const preferences = await preferencesFor(socket);
      if (preferences) state = { ...state, replyWatermarks: preferences.replies };
      const notify = () => {
        if (current !== feed) return;
        ready = !current.error;
        if (current.error) output({ kind: "offline", message: current.error });
        else { publish(); void poll(); }
      };
      current.start(notify, { closed() {
        ready = false; current.dispose(); client = undefined; feed = undefined;
        output({ kind: "offline", message: "Broker disconnected. Showing the last confirmed state." });
        if (!stopped) setTimeout(connect, 1500);
      } });
      await current.refresh().catch(() => {});
    } catch (e) {
      ready = false;
      output({ kind: "offline", message: reason(e) });
      if (!stopped) setTimeout(connect, 2200);
    }
  }
  process.once("SIGTERM", () => { stopped = true; feed?.dispose(); client?.close(); process.exit(0); });
  await connect();
}
