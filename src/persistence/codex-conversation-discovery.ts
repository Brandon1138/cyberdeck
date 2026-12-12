import { readdir, stat } from "node:fs/promises";
import { join } from "node:path";
import type { NativeSourceStatus, CaptureWorkerTurns as CaptureProviderTurns } from "../orchestration/session/worker-turn-ports.js";
import { CodexConversationBindingStore, type CodexConversationBinding } from "./codex-conversation-bindings.js";
import { candidateDayDirectories, readCodexMetadata, codexLaunchMatches, codexLaunchFingerprint, ignoreMissing,
  type CodexLaunchIdentity } from "./thread-transcript-lines.js";
import { hasNativeRollouts } from "./native-source-observation.js";
import { JsonlOffsetReader } from "./jsonl-offset-reader.js";
import { codexSessionClaims } from "../providers/codex/native-session-identity.js";

type CodexTranscriptResolution =
  | { path: string; status: "available"; binding: CodexConversationBinding }
  | { path?: undefined; binding?: undefined; status: Exclude<NativeSourceStatus, "available">; reason: string };

const CODEX_SESSION_MATCH_WINDOW_MS = 30_000;

async function rolloutVersion(path: string): Promise<string | undefined> {
  const info = await stat(path, { bigint: true }).catch(ignoreMissing);
  return info ? `${info.dev}:${info.ino}:${info.size}:${info.mtimeNs}:${info.ctimeNs}` : undefined;
}

/** One exact binding path for source reads, with an additional first-brief gate for launch receipts. */
export class CodexConversationDiscovery {
  private readonly codexLaunchClaims = new Map<string, { reader: JsonlOffsetReader; claims: Set<string> }>();
  private readonly verifiedLaunches = new WeakMap<CodexConversationBinding, string>();
  constructor(private readonly bindings: CodexConversationBindingStore) {}

  async resolve(input: CaptureProviderTurns, requestedIdentity: CodexLaunchIdentity | undefined,
    root: string): Promise<CodexTranscriptResolution> {
    const { binding, invalid, conflict } = await this.bindings.lookup(input.sessionId);
    const identity: CodexLaunchIdentity | undefined = requestedIdentity === undefined ? binding?.launchIdentity
      : requestedIdentity.id === binding?.launchIdentity?.id && requestedIdentity.text === undefined
        ? { ...binding.launchIdentity, ...requestedIdentity } : requestedIdentity;
    if (invalid) return this.refuse("source-error", "NATIVE_BINDING_INVALID");
    const textHash = identity?.text === undefined ? identity?.textHash : codexLaunchFingerprint(identity.text);
    if (binding !== undefined) {
      if (binding.cwd !== input.cwd) return this.refuse("conflict", "NATIVE_BINDING_CWD_CONFLICT");
      if (conflict) return this.refuse("conflict", "NATIVE_BINDING_MULTIPLE_CLAIMANTS");
      const stamp = await rolloutVersion(binding.transcriptPath);
      if (stamp === undefined) return this.refuse("missing", "NATIVE_SOURCE_MISSING");
      // The immutable binding changes on any file replacement. Even an append to the rollout
      // can introduce a foreign actor. Recheck on every change and never cache legacy tie scans.
      const proof = JSON.stringify([stamp, input.codexMarkerRequired, identity?.id, identity?.textHash, textHash]);
      if (this.verifiedLaunches.get(binding) === proof) return this.confirm(binding);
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
        if (stamp === await rolloutVersion(binding.transcriptPath)) this.verifiedLaunches.set(binding, proof);
        return this.confirm(binding);
      }
    }
    const createdAt = Date.parse(input.createdAt);
    const launch = identity === undefined ? {} : { launchIdentity: { id: identity.id,
      ...(textHash === undefined ? {} : { textHash }) } };
    const candidates: CodexConversationBinding[] = binding === undefined ? [] : [{ ...binding, ...launch }];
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
          sessionId: input.sessionId, nativeSessionId: metadata.id, transcriptPath: path, cwd: metadata.cwd,
          ...launch,
        });
      }
    }
    if (candidates.length > 1 || conflictingActorClaim) {
      return this.refuse("conflict", "NATIVE_BINDING_AMBIGUOUS");
    }
    if (candidates.length === 0) return await hasNativeRollouts(root, foreignPaths)
      ? this.refuse("unbound", "NATIVE_CONVERSATION_UNBOUND")
      : this.refuse("missing", "NATIVE_SOURCE_MISSING");
    const match = candidates[0]!;
    if (owners.get(match.nativeSessionId)?.size !== 1) return this.refuse("conflict", "NATIVE_BINDING_AMBIGUOUS");
    if (binding && JSON.stringify(binding.launchIdentity) === JSON.stringify(match.launchIdentity)) {
      return this.confirm(binding);
    }
    const claimed = await this.bindings.claim(match, binding);
    if (claimed.invalid) return this.refuse("source-error", "NATIVE_BINDING_INVALID");
    if (claimed.conflict || !claimed.binding) return this.refuse("conflict", "NATIVE_BINDING_MULTIPLE_CLAIMANTS");
    return this.confirm(claimed.binding);
  }

  private async confirm(binding: CodexConversationBinding): Promise<CodexTranscriptResolution> {
    return await this.bindings.current(binding) ? { status: "available", path: binding.transcriptPath, binding }
      : this.refuse("conflict", "NATIVE_BINDING_CONFLICT");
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
