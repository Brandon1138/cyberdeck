import { readdir, stat } from "node:fs/promises";
import { join } from "node:path";
import { parseNativeContinuityMessage, type NativeContinuityMessage } from "../domain/native-continuity-message.js";
import type { NativeSourceStatus, CaptureWorkerTurns as CaptureProviderTurns } from "../orchestration/session/worker-turn-ports.js";
import { CodexConversationBindingStore, type CodexConversationBinding } from "./codex-conversation-bindings.js";
import { candidateDayDirectories, readCodexMetadata, codexLaunchMatches, codexLaunchFingerprint, ignoreMissing,
  type CodexLaunchIdentity } from "./thread-transcript-lines.js";
import { hasNativeRollouts, NativeSourceError } from "./native-source-observation.js";
import { JsonlOffsetReader } from "./jsonl-offset-reader.js";
import { codexSessionClaims } from "../providers/codex/native-session-identity.js";

interface RolloutVersion { stamp: string; bytes: number }
interface ContinuitySink { native(sessionId: string, id: string, message: NativeContinuityMessage): Promise<void> }
type VisitFrame = Parameters<JsonlOffsetReader["scan"]>[1];
export interface CodexRollout {
  path: string;
  status: "available";
  binding: CodexConversationBinding;
  version: RolloutVersion;
}

type CodexTranscriptResolution =
  | CodexRollout
  | { path?: undefined; binding?: undefined; status: Exclude<NativeSourceStatus, "available">; reason: string };

const CODEX_SESSION_MATCH_WINDOW_MS = 30_000;
const CONTINUITY_BATCH_BYTES = 1024 * 1024;

async function rolloutVersion(path: string): Promise<RolloutVersion | undefined> {
  const info = await stat(path, { bigint: true }).catch(ignoreMissing);
  if (info) return { stamp: `${info.dev}:${info.ino}:${info.size}:${info.mtimeNs}:${info.ctimeNs}`, bytes: Number(info.size) };
}

/** One exact binding path for source reads, with an additional first-brief gate for launch receipts. */
export class CodexConversationDiscovery {
  private readonly codexLaunchClaims = new Map<string, { reader: JsonlOffsetReader; claims: Set<string> }>();
  private readonly verifiedLaunches = new WeakMap<CodexConversationBinding, string>();
  private readonly projections = new WeakMap<JsonlOffsetReader, Promise<void>>();
  constructor(private readonly bindings: CodexConversationBindingStore) {}

  async resolve(input: CaptureProviderTurns, requestedIdentity: CodexLaunchIdentity | undefined,
    root: string): Promise<CodexTranscriptResolution> {
    const { binding, invalid, conflict } = await this.bindings.lookup(input.sessionId);
    const identity: CodexLaunchIdentity | undefined = requestedIdentity === undefined ? binding?.launchIdentity
      : requestedIdentity.id === binding?.launchIdentity?.id && requestedIdentity.text === undefined
        ? { ...binding.launchIdentity, ...requestedIdentity } : requestedIdentity;
    if (invalid) return this.refuse("source-error", "NATIVE_BINDING_INVALID");
    const textHash = identity?.text === undefined ? identity?.textHash : codexLaunchFingerprint(identity.text);
    const candidates: { binding: CodexConversationBinding; version: RolloutVersion }[] = [];
    const launch = identity === undefined ? {} : { launchIdentity: { id: identity.id,
      ...(textHash === undefined ? {} : { textHash }) } };
    if (binding !== undefined) {
      if (binding.cwd !== input.cwd) return this.refuse("conflict", "NATIVE_BINDING_CWD_CONFLICT");
      if (conflict) return this.refuse("conflict", "NATIVE_BINDING_MULTIPLE_CLAIMANTS");
      const version = await rolloutVersion(binding.transcriptPath);
      if (!version) return this.refuse("missing", "NATIVE_SOURCE_MISSING");
      // The immutable binding changes on any file replacement. Even an append to the rollout
      // can introduce a foreign actor. Recheck on every change and never cache legacy tie scans.
      const proof = JSON.stringify([version.stamp, input.codexMarkerRequired, identity?.id, identity?.textHash, textHash]);
      if (this.verifiedLaunches.get(binding) === proof) return this.confirm(binding, version);
      const metadata = await readCodexMetadata(binding.transcriptPath);
      if (metadata?.id !== binding.nativeSessionId || metadata.cwd !== input.cwd) {
        return this.refuse("conflict", "NATIVE_BINDING_CONFLICT");
      }
      // A durable actor binding is source identity, but launch evidence still needs its own brief.
      if (identity !== undefined && !await codexLaunchMatches(binding.transcriptPath, identity)) {
        return this.refuse("unbound", "NATIVE_LAUNCH_IDENTITY_UNAVAILABLE");
      }
      const claims = await this.readCodexLaunchClaims(binding.transcriptPath);
      if (claims.size > 0 && (!claims.has(input.sessionId) || claims.size !== 1)) {
        return this.refuse("conflict", "NATIVE_BINDING_CONFLICT");
      }
      if (input.codexMarkerRequired && !claims.has(input.sessionId)) {
        return this.refuse("unbound", "NATIVE_CONVERSATION_UNBOUND");
      }
      if (claims.size === 0 && identity !== undefined
        && !(Math.abs(Date.parse(metadata.timestamp) - Date.parse(input.createdAt)) <= CODEX_SESSION_MATCH_WINDOW_MS)) {
        return this.refuse("unbound", "NATIVE_LAUNCH_IDENTITY_UNAVAILABLE");
      }
      if (identity === undefined || claims.size === 1 && claims.has(input.sessionId)) {
        const confirmed = await this.confirm(binding, version);
        if (confirmed.status === "available") this.verifiedLaunches.set(binding, proof);
        return confirmed;
      }
      candidates.push({ binding: { ...binding, ...launch }, version });
    }
    const createdAt = Date.parse(input.createdAt);
    const owners = new Map<string, Set<string>>();
    if (binding !== undefined) owners.set(binding.nativeSessionId, new Set([input.sessionId]));
    let conflictingActorClaim = false;
    const foreignPaths = new Set<string>();
    for (const directory of candidateDayDirectories(root, createdAt)) {
      const entries = await readdir(directory, { withFileTypes: true }).catch(
        (error: NodeJS.ErrnoException) => {
          if (error.code === "ENOENT") return [];
          throw error;
        },
      );
      for (const entry of entries) {
        if (!entry.isFile() || !entry.name.endsWith(".jsonl")) continue;
        const path = join(directory, entry.name);
        const version = await rolloutVersion(path);
        if (!version) continue;
        const metadata = await readCodexMetadata(path);
        if (metadata === undefined || metadata.cwd !== input.cwd) continue;
        const claims = await this.readCodexLaunchClaims(path);
        const nativeOwners = owners.get(metadata.id) ?? new Set<string>();
        for (const claim of claims) nativeOwners.add(claim);
        owners.set(metadata.id, nativeOwners);
        // Another actor's exact marker is proof this rollout is foreign, not an ambiguity.
        if (claims.size > 0 && !claims.has(input.sessionId)) {
          foreignPaths.add(path);
          continue;
        }
        const launchMatches = identity !== undefined && await codexLaunchMatches(path, identity);
        // Preserve #148's narrow legacy rule. New launches must carry their own actor marker.
        if (!input.codexMarkerRequired && launchMatches && claims.size === 0
          && Math.abs(Date.parse(metadata.timestamp) - createdAt) <= CODEX_SESSION_MATCH_WINDOW_MS) {
          claims.add(input.sessionId);
          nativeOwners.add(input.sessionId);
        }
        if (claims.has(input.sessionId) && claims.size !== 1) conflictingActorClaim = true;
        if (claims.size === 1 && claims.has(input.sessionId)
          && (identity === undefined || launchMatches) && path !== binding?.transcriptPath) candidates.push({
          binding: { sessionId: input.sessionId, nativeSessionId: metadata.id, transcriptPath: path, cwd: metadata.cwd,
            ...launch }, version,
        });
      }
    }
    if (candidates.length > 1 || conflictingActorClaim) {
      return this.refuse("conflict", "NATIVE_BINDING_AMBIGUOUS");
    }
    if (candidates.length === 0) return await hasNativeRollouts(root, foreignPaths)
      ? this.refuse("unbound", "NATIVE_CONVERSATION_UNBOUND")
      : this.refuse("missing", "NATIVE_SOURCE_MISSING");
    const { binding: match, version } = candidates[0]!;
    if (owners.get(match.nativeSessionId)?.size !== 1) return this.refuse("conflict", "NATIVE_BINDING_AMBIGUOUS");
    if (binding && JSON.stringify(binding.launchIdentity) === JSON.stringify(match.launchIdentity)) {
      return this.confirm(binding, version);
    }
    const claimed = await this.bindings.claim(match, binding,
      async () => (await rolloutVersion(match.transcriptPath))?.stamp === version.stamp);
    if (claimed.invalid) return this.refuse("source-error", "NATIVE_BINDING_INVALID");
    if (claimed.conflict || !claimed.binding) return this.refuse("conflict", "NATIVE_BINDING_MULTIPLE_CLAIMANTS");
    return this.confirm(claimed.binding, version);
  }

  private async confirm(binding: CodexConversationBinding, version: RolloutVersion): Promise<CodexTranscriptResolution> {
    const path = binding.transcriptPath;
    return await this.bindings.current(binding) && (await rolloutVersion(path))?.stamp === version.stamp
      ? { status: "available", path, binding, version }
      : this.refuse("conflict", "NATIVE_BINDING_CONFLICT");
  }

  /** A shared reader's cursor advances before the last continuity write. Hold
   * subsequent observations until publication succeeds or the reader is evicted. */
  project(rollout: CodexRollout, reader: JsonlOffsetReader, visit: VisitFrame, continuity?: ContinuitySink): Promise<void> {
    const tail = this.projections.get(reader) ?? Promise.resolve();
    const next = tail.then(() => this.scan(rollout, reader, visit, continuity));
    this.projections.set(reader, next);
    return next;
  }

  /** JsonlOffsetReader samples its own EOF. Never project past the launch proof,
   * or publish continuity from a scan that raced a replacement or sibling edit. */
  private async scan(rollout: CodexRollout, reader: JsonlOffsetReader, visit: VisitFrame,
    continuity?: ContinuitySink): Promise<void> {
    const { binding, path, version } = rollout;
    const pending: { offset: number; message: NativeContinuityMessage }[] = [];
    const conflict = () => new NativeSourceError("conflict", "NATIVE_BINDING_CONFLICT");
    const validate = async () => {
      if ((await this.confirm(binding, version)).status !== "available") throw conflict();
    };
    let pendingBytes = 0;
    const flush = async (sink: ContinuitySink) => {
      await validate();
      for (const { offset, message } of pending) await sink.native(binding.sessionId, `${path}:${offset}`, message);
      pending.length = pendingBytes = 0;
    };
    let first = true;
    await reader.scan(path, async (line, offset, bytes) => {
      if (offset + bytes > version.bytes || (first && (await rolloutVersion(path))?.stamp !== version.stamp)
        || codexSessionClaims(line).some(actor => actor !== binding.sessionId)) throw conflict();
      first = false;
      await visit(line, offset, bytes);
      if (continuity) {
        const message = parseNativeContinuityMessage("codex", line);
        if (message) {
          pending.push({ offset, message });
          pendingBytes += bytes;
          // A cold replay can span tens of megabytes. Keep at most one batch plus one frame.
          if (pendingBytes >= CONTINUITY_BATCH_BYTES) await flush(continuity);
        }
      }
    });
    if (continuity && pending.length) await flush(continuity);
    await validate();
  }

  private refuse(status: Exclude<NativeSourceStatus, "available">, reason: string): CodexTranscriptResolution {
    return { status, reason };
  }

  private async readCodexLaunchClaims(path: string): Promise<Set<string>> {
    let cached = this.codexLaunchClaims.get(path);
    if (cached === undefined) {
      const claims = new Set<string>();
      cached = { claims, reader: new JsonlOffsetReader(() => claims.clear()) };
      this.codexLaunchClaims.set(path, cached);
    }
    // This is only discovery acceleration. Durable identity, not cache order, owns attribution.
    while (this.codexLaunchClaims.size > 256) this.codexLaunchClaims.delete(this.codexLaunchClaims.keys().next().value!);
    const value = cached;
    await value.reader.scan(path, (line) => { for (const claim of codexSessionClaims(line)) value.claims.add(claim); });
    return new Set(value.claims);
  }
}
