/**
 * The native client uses the same Fleet reader as the terminal. This private,
 * versioned pipe has no listener and no authority beyond the operator socket.
 * Its lifetime is that of Desktop. Closing stdin only drops this client.
 */
import { createInterface } from "node:readline";
import { z } from "zod";
import { brokerSocketPath } from "../broker/app-paths.js";
import { RpcClient, RpcError } from "../client/rpc-client.js";
import { collectAfterSessionChange, FleetSnapshotFeed } from "../client/fleet/snapshot-feed.js";
import type { FleetSnapshot, FleetThread } from "../client/fleet/state.js";
import { createFleetState, threadStatus } from "../client/fleet/transport.js";
import { loadVisitPreferences } from "../client/fleet/visit-preferences.js";
import { isUnreadThread, reconcileReplyWatermarks, markThreadRead } from "../client/fleet/visit-state.js";
import { threadIdentity, taskName } from "../client/fleet/model-labels.js";
import { currentSessionRows } from "../client/fleet/current-sessions.js";
import { threadRuntimePresence } from "../client/fleet/runtime-presence.js";
import { permissionProviderLabel, resolveProviderPermission } from "../client/permission-policy.js";
import { providerAttachesImagesAtLaunch, imageInputRefusal } from "../domain/image-input.js";
import { CANONICAL_PROVIDER_IDS } from "../domain/provider-registration.js";
import { ReasoningEffortSchema, SandboxSchema } from "../domain/session.js";
import { ThreadReadResultSchema } from "../domain/thread.js";

const providers = CANONICAL_PROVIDER_IDS.map(id => {
  const write = resolveProviderPermission(id, "permissioned", "workspace-write");
  const read = resolveProviderPermission(id, "permissioned", "read-only");
  return { id, label: permissionProviderLabel(id), images: providerAttachesImagesAtLaunch(id),
    readOnly: read.ok, readApproval: read.ok ? read.value.nativeMode : undefined,
    approval: write.ok ? write.value.nativeMode : write.message };
});
const message = z.string().max(128_000).refine(t => Boolean(t.trim()));
// Optional for v1 clients. The bundled pipe stamps writes with the Fleet and
// selection the user actually saw, even when the adapter is ahead of the UI.
const context = { connection: z.int().positive().optional(), epoch: z.int().nonnegative().optional() };
const command = z.discriminatedUnion("kind", [
  z.object({ kind: z.literal("select"), id: z.uuid().nullable(), epoch: z.int().nonnegative() }),
  z.object({ kind: z.literal("read"), ...context, id: z.uuid(), turns: z.int().nonnegative(), generation: z.int().positive() }),
  z.object({ kind: z.literal("submit"), ...context, id: z.uuid(), generation: z.int().positive(), message }),
  z.object({ kind: z.literal("start"), ...context, provider: z.enum(CANONICAL_PROVIDER_IDS),
    cwd: z.string().startsWith("/"), model: z.string().trim().min(1).optional(),
    effort: ReasoningEffortSchema.optional(), sandbox: SandboxSchema, message,
    images: z.array(z.string().startsWith("/")).max(8) }),
]);
type Command = z.infer<typeof command>;
const reason = (e: unknown) => e instanceof Error ? e.message : String(e);

function preferencesFor(client: RpcClient) {
  return loadVisitPreferences({
    request: <T>(method: string, params: unknown) => client.requestWithDeadline<T>(method, params, 3500),
  });
}

interface Selection {
  id: string;
  epoch: number;
  generation: number | undefined;
  cursor: number;
  loading: boolean;
  error: string;
  displayed: Set<string>;
}
interface Online {
  socket: RpcClient;
  feed: FleetSnapshotFeed;
  connection: number;
  reading: boolean;
}

const pageSize = 100;
function checkedPage(raw: unknown, target: Selection) {
  const parsed = ThreadReadResultSchema.safeParse(raw);
  if (!parsed.success || parsed.data.fragment || parsed.data.continuation || parsed.data.events.length > pageSize)
    throw Error("Incomplete or invalid conversation page.");
  const page = parsed.data;
  let cursor = target.cursor;
  for (const event of page.events) {
    if (event.sessionId !== target.id || event.cursor <= cursor) throw Error("Unexpected conversation or event order.");
    cursor = event.cursor;
  }
  if (page.nextCursor !== cursor) throw Error("Conversation cursor did not match the page.");
  return page;
}

function threadFor(snapshot: FleetSnapshot, id: string) {
  return snapshot.threads.find(t => t.record.id === id);
}

function freshSnapshot(link: Online) {
  // The legacy snapshot path uses request() for several lookups. Keep even
  // those reads bounded so an unresponsive peer cannot hold the result slot.
  return collectAfterSessionChange({
    request: <T>(method: string, params: unknown) => link.socket.requestWithDeadline<T>(method, params, 5000),
  }, link.feed.snapshot);
}

function writable(thread: FleetThread | undefined, generation: number) {
  return thread && thread.record.generation === generation && thread.record.executionState === "active"
    && !thread.nativeAgent && threadRuntimePresence(thread) === "present" && threadStatus(thread) !== "Needs you"
    && (thread.record.attachmentState === "detached" || thread.record.attachmentState === "watched");
}

/** One pipe, potentially many broker connections. Never queue mutations for reconnect. */
export function createDesktopEngine(output: (packet: object) => void) {
  let ready: Online | undefined;
  let connection = 0;
  let epoch = -1;
  let pending = false;
  let selected: Selection | undefined;
  let state = createFleetState({ threads: [] });
  const marking = new Set<string>();

  function publish() {
    if (!ready) return;
    const snapshot = ready.feed.snapshot;
    if (selected) {
      const generation = threadFor(snapshot, selected.id)?.record.generation;
      // Session history spans generations. Keep the committed cursor while
      // retiring outstanding reads when a row disappears or resumes.
      if (generation !== selected.generation) selected = { ...selected, generation };
    }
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
    output({ kind: "fleet", connection: ready.connection, sessions, projects: snapshot.projects ?? [],
      views: [rows("live"), rows("unread"), rows("history")],
      notice: snapshot.projectionNotice ?? snapshot.nativeAgentNotice });
  }

  function historyError(target: Selection, message: string) {
    if (target.error === message) return;
    target.error = message;
    output({ kind: "historyError", id: target.id, epoch: target.epoch, message });
  }

  // Check both identities after every await. Even the same socket can lose
  // freshness and recover while an older read is in flight.
  async function poll() {
    const target = selected;
    const link = ready;
    if (!link || !target || link.reading || process.stdout.writableNeedDrain) return;
    if (!threadFor(link.feed.snapshot, target.id)) {
      historyError(target, "Session unavailable in Fleet.");
      return;
    }
    link.reading = true;
    try {
      const raw = await link.socket.requestWithDeadline("thread.read",
        { sessionId: target.id, afterCursor: target.cursor, limit: pageSize }, 6500);
      if (target !== selected || link !== ready) return;
      if (!threadFor(link.feed.snapshot, target.id)) return historyError(target, "Session unavailable in Fleet.");
      const page = checkedPage(raw, target);
      if (page.events.length || target.error || target.loading) {
        const events = [];
        for (const { id, kind, source, text, occurredAt, data } of page.events) {
          if (kind === "output" || !text || target.displayed.has(id)) continue;
          target.displayed.add(id);
          events.push({ id, kind, source, text, time: occurredAt,
            transport: typeof data.transport === "string" ? data.transport : undefined });
        }
        // Consume raw PTY rows too, including a full page with no visible text.
        target.cursor = page.nextCursor;
        target.loading = page.events.length === pageSize;
        target.error = "";
        output({ kind: "page", id: target.id, epoch: target.epoch, events, more: target.loading });
        if (target.loading) setImmediate(poll);
      }
    } catch (e) {
      if (target === selected && link === ready) historyError(target, reason(e));
    } finally {
      link.reading = false;
      if (link === ready && selected !== target) void poll();
    }
  }

  async function read(c: Extract<Command, { kind: "read" }>, link: Online) {
    const target = selected;
    const mark = state.replyWatermarks?.[c.id];
    const matches = (snapshot: FleetSnapshot) => {
      const thread = threadFor(snapshot, c.id);
      return thread?.record.generation === c.generation && thread.workerTruth?.canonicalTurns === c.turns;
    };
    if (target?.id !== c.id || !mark || mark.canonicalTurns !== c.turns || mark.generation !== c.generation
      || !matches(link.feed.snapshot) || marking.has(c.id)) return;
    const next = markThreadRead(state, c.id);
    if (next === state) return;
    const current = () => link === ready && target === selected && mark === state.replyWatermarks?.[c.id]
      && matches(link.feed.snapshot);
    marking.add(c.id);
    try {
      const prefs = await preferencesFor(link.socket);
      if (!current()) return;
      if (!prefs) throw Error("Could not verify the read marker.");
      const saved = prefs.replies[c.id];
      if (saved && ((saved.generation ?? 0) > c.generation ||
          (saved.generation === c.generation && saved.canonicalTurns > c.turns))) {
        link.feed.invalidate();
        return;
      }
      const fresh = await freshSnapshot(link);
      if (!current() || !matches(fresh)) return link.feed.invalidate();
      // Send only the explicit read. A concurrent CLI tab change belongs to the CLI.
      if (!saved || saved.generation !== c.generation || saved.canonicalTurns !== c.turns
        || saved.latest !== mark.latest || isUnreadThread({ ...state, replyWatermarks: prefs.replies }, c.id)) {
        const ack = await link.socket.requestWithDeadline<{ saved: boolean }>("fleet.visit.set",
          { replies: { [c.id]: next.replyWatermarks?.[c.id] } }, 5000);
        if (!current()) return;
        if (ack?.saved !== true) throw Error("Read marker was not confirmed.");
      }
      state = markThreadRead(state, c.id);
      publish();
    } catch (e) {
      if (current()) output({ kind: "notice", message: reason(e) });
    } finally {
      marking.delete(c.id);
    }
  }

  const fail = (message: string, unknown = false) => output({ kind: "result", message, unknown });

  async function handle(c: Command) {
    if (c.kind === "select") {
      if (c.epoch <= epoch) return;
      epoch = c.epoch;
      selected = c.id ? {
        id: c.id, epoch, cursor: 0, loading: true, error: "", displayed: new Set(),
        generation: ready && threadFor(ready.feed.snapshot, c.id)?.record.generation,
      } : undefined;
      return poll();
    }
    // v1 has a single result slot. Never let a duplicate consume the actual
    // pending result, including during the read-only preflight.
    if (c.kind !== "read" && pending) {
      return output({ kind: "notice", message: "A submission is already pending." });
    }
    const link = ready;
    if (!link || (c.connection !== undefined && c.connection !== link.connection)
      || (c.epoch !== undefined && c.epoch !== epoch)) {
      if (c.kind !== "read") fail("Connection or selection changed. Review before sending.");
      return;
    }
    if (c.kind === "read") return read(c, link);

    pending = true;
    let dispatched = false;
    try {
      let id;
      if (c.kind === "submit") {
        const target = selected;
        const changed = "Session changed or is controlled elsewhere. Review it before sending.";
        if (target?.id !== c.id || !writable(threadFor(link.feed.snapshot, c.id), c.generation))
          return fail(changed);
        const fresh = await freshSnapshot(link);
        if (link !== ready || target !== selected || !writable(threadFor(fresh, c.id), c.generation)
          || !writable(threadFor(link.feed.snapshot, c.id), c.generation)) return fail(changed);
        dispatched = true;
        const ack = await link.socket.requestWithDeadline<{ submitted: boolean }>("session.submit",
          { sessionId: c.id, readyMessage: c.message, expectedGeneration: c.generation }, 45000);
        if (ack?.submitted !== true) return fail("Submission was not confirmed.", true);
        id = c.id;
      } else {
        if (c.epoch !== undefined && selected) return fail("Select a new conversation before starting.");
        const permission = resolveProviderPermission(c.provider, "permissioned", c.sandbox);
        if (!permission.ok) return fail(permission.message);
        if (c.images.length && !providerAttachesImagesAtLaunch(c.provider))
          return fail(imageInputRefusal(c.provider, c.images.length));
        const application = permission.value.application;
        dispatched = true;
        const record = await link.socket.requestWithDeadline<{ id: string }>("session.startWithPrompt", {
          cwd: c.cwd, provider: c.provider, detached: true, sandbox: c.sandbox,
          approvalMode: application.kind === "approval-mode" ? application.value : "auto",
          model: c.model, effort: c.effort, initialPrompt: c.message, name: taskName(c.message),
          ...(c.images.length ? { imageAttachments: c.images } : {}),
        }, 60000);
        if (!z.uuid().safeParse(record?.id).success) return fail("New session was not confirmed.", true);
        id = record.id;
      }
      output({ kind: "result", id });
      if (link === ready) void poll();
    } catch (e) {
      if (!dispatched) return fail("Could not verify the session. Nothing was sent.");
      const refused = e instanceof RpcError && (["INVALID_REQUEST", "METHOD_NOT_FOUND"].includes(e.code)
        || (c.kind === "submit" && ["SESSION_BUSY", "NOT_SESSION_CONTROLLER", "SESSION_NOT_ACTIVE"].includes(e.code)));
      fail(reason(e), !refused);
    } finally {
      pending = false;
      if (link === ready) link.feed.invalidate();
    }
  }

  async function receive(line: string) {
    let raw: unknown;
    try { raw = JSON.parse(line); } catch { /* Invalid pipe frame. */ }
    const parsed = command.safeParse(raw);
    if (parsed.success) return handle(parsed.data);
    const kind = raw && typeof raw === "object" && "kind" in raw ? raw.kind : undefined;
    if (!pending && (kind === "submit" || kind === "start")) {
      fail("Invalid desktop request. Check the message, model and folder.");
    } else {
      output({ kind: "notice", message: "Invalid desktop request." });
    }
  }

  async function connect(socket: RpcClient, retry: () => void) {
    const feed = new FleetSnapshotFeed(socket);
    const preferences = await preferencesFor(socket);
    state = createFleetState({ threads: [] });
    if (preferences) state = { ...state, replyWatermarks: preferences.replies };
    let closed = false;
    feed.start(() => {
      if (closed) return;
      if (feed.error !== undefined) {
        ready = undefined;
        output({ kind: "offline", message: feed.error });
        return;
      }
      ready ??= { socket, feed, connection: ++connection, reading: false };
      publish();
      void poll();
    }, { closed() {
      if (closed) return;
      closed = true;
      ready = undefined;
      feed.dispose();
      socket.close();
      output({ kind: "offline", message: connection
        ? "Broker disconnected. Showing the last confirmed state."
        : "Broker disconnected before the first Fleet update. Retrying…" });
      retry();
    } });
    // start() can synchronously report a close during the preferences request.
    if (!closed) await feed.refresh().catch(() => { /* The shared feed reports and retries refresh failures. */ });
  }

  function stop() {
    ready?.feed.dispose();
    ready?.socket.close();
    ready = undefined;
  }
  return { connect, poll, receive, stop };
}

export async function desktop(): Promise<void> {
  if (process.env.CYBERDECK_BROKER_SOCKET !== undefined && !process.env.CYBERDECK_BROKER_SOCKET.startsWith("/")) {
    throw Error("CYBERDECK_BROKER_SOCKET must be an absolute path");
  }
  const input = createInterface({ input: process.stdin, crlfDelay: Infinity });
  input.on("close", () => process.exit(0));
  process.stdout.on("error", () => process.exit(0));
  const output = (packet: object) => process.stdout.write(JSON.stringify(packet) + "\n");
  output({ kind: "hello", version: 1, providers,
    efforts: ReasoningEffortSchema.options, socket: brokerSocketPath });
  const engine = createDesktopEngine(output);
  process.once("SIGTERM", () => { engine.stop(); process.exit(0); });
  input.on("line", line => {
    void engine.receive(line).catch(e => output({ kind: "notice", message: reason(e) }));
  });
  setInterval(engine.poll, 750);
  async function connect() {
    let socket;
    try {
      socket = await RpcClient.connect(brokerSocketPath, 3000);
    } catch (e) {
      output({ kind: "offline", message: reason(e) });
      setTimeout(connect, 2200);
      return;
    }
    await engine.connect(socket, () => setTimeout(connect, 1500));
  }
  await connect();
}
