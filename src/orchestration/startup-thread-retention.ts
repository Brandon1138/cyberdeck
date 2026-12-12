import type { SessionRecord } from "../domain/session.js";
import {
  selectExpiredThreads,
  type ThreadRetentionPolicy,
} from "../domain/thread-retention.js";

export interface StartupSessionCatalog {
  load(): Promise<SessionRecord[]>;
  compactIfNeeded?(): Promise<void>;
  compact(records: readonly SessionRecord[]): Promise<void>;
}

export interface StartupScoutReportCleanup {
  remove(sessionId: string): Promise<void>;
}

export interface StartupClaudeBindingCleanup {
  dropClaudeBinding(sessionId: string): Promise<void>;
  dropTurnLedger?(sessionId: string): Promise<void>;
  dropCodexBinding?(sessionId: string): Promise<void>;
}

export interface StartupThreadRetentionPorts {
  protectedSessionIds?: ReadonlySet<string>;
  skipDestructiveRetention?: boolean;
  catalog: StartupSessionCatalog;
  scoutReports: StartupScoutReportCleanup;
  claudeBindings: StartupClaudeBindingCleanup;
}

export async function retainStartupThreads(
  ports: StartupThreadRetentionPorts,
  policy: ThreadRetentionPolicy,
  now: number = Date.now(),
): Promise<SessionRecord[]> {
  const loaded = await ports.catalog.load();
  if (ports.skipDestructiveRetention) return loaded;
  const expired = new Set(selectExpiredThreads(loaded, policy, now).filter((id) => !ports.protectedSessionIds?.has(id)));
  if (expired.size === 0) {
    await ports.catalog.compactIfNeeded?.();
    return loaded;
  }

  await Promise.allSettled(
    loaded
      .filter((record) => expired.has(record.id))
      .map(async (record) => {
        if (record.profile === "scout") await ports.scoutReports.remove(record.id);
        await ports.claudeBindings.dropClaudeBinding(record.id);
        await ports.claudeBindings.dropCodexBinding?.(record.id);
        await ports.claudeBindings.dropTurnLedger?.(record.id);
      }),
  );

  const retained = loaded.filter((record) => !expired.has(record.id));
  await ports.catalog.compact(retained);
  return retained;
}
