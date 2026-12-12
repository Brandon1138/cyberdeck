import { residentUpdates } from "./strigoi-updates.js";
import { StrigoiLifecycle, type StrigoiLifecycleOptions } from "../orchestration/strigoi-lifecycle.js";
import type { StrigoiContinuity } from "../orchestration/strigoi-continuity.js";
import type { SessionRegistry } from "./session-registry.js";
import { StrigoiSuccession, type StrigoiSuccessionOptions } from "../orchestration/strigoi-succession.js";

/** Composition adapter: core startup never waits on provider discovery, preparation or launch. */
export async function composeStrigoiRuntime(options: StrigoiLifecycleOptions & { registry: SessionRegistry; beforeDelete?: (id: string) => Promise<void>; withDeletion?: <T>(id: string, commit: () => Promise<T>) => Promise<T>; continuity?: StrigoiContinuity;
  workers?: import("../orchestration/strigoi-ports.js").StrigoiReconciliationParticipant;
  succession?: Pick<StrigoiSuccessionOptions, "packets" | "sources" | "turns" | "workers" | "delivery" | "activity" | "now"> }) {
  const updates = residentUpdates(options.repository, options.registry);
  const lifecycleOptions = { ...options, repository: updates.repository };
  const lifecycle = new StrigoiLifecycle(lifecycleOptions);
  if (options.succession && !options.continuity) throw new Error("STRIGOI_CONTINUITY_REQUIRED");
  const workers = options.succession?.workers ?? options.workers;
  const succession = options.succession ? new StrigoiSuccession({ ...lifecycleOptions, ...options.succession, ...(workers ? { workers } : {}), lifecycle, continuity: options.continuity! }) : undefined;
  const report = (error: unknown) => options.onError?.(error);
  // Corrupt resident state closes resident work but cannot prevent unrelated Fleet from booting.
  await lifecycle.quiesce().catch(report);
  options.registry.setResidentLifecycle({
    validateReservation: (reservation) => lifecycle.validateReservation(reservation),
    beforeStop: (id) => lifecycle.beforeStop(id),
    beforeResume: (id) => lifecycle.beforeResume(id),
    ...(options.withDeletion ? { withDeletion: options.withDeletion } : {}),
    ...(options.beforeDelete ? { beforeDelete: options.beforeDelete } : {}),
  });
  let unsubscribe: (() => void) | undefined;
  let pending: Promise<void> | undefined, dirty = false, disposed = false;
  const run = (): void => {
    if (disposed || pending) return;
    // Coalesce the complete background pass. Sharing only lifecycle.reconcile() gives every
    // screen-update waiter its own delivery flush when that shared lifecycle promise settles.
    pending = Promise.resolve().then(async () => {
      do {
        if (disposed) return;
        // Timer recovery already reconciled. A new registry update still needs its own pass.
        const refresh = dirty;
        dirty = false;
        try {
          if (refresh) await lifecycle.reconcile();
          if (!disposed && !lifecycle.retry.deferFlushIfBlocked(run)) await options.succession?.delivery?.flush?.();
        } catch (error) { updates.invalidate(); report(error); }
      } while (dirty);
    }).finally(() => {
      pending = undefined;
      if (dirty) run();
    });
  };
  const reconcile = (): void => { dirty = true; run(); };
  return {
    lifecycle, continuity: options.continuity, succession, workers, delivery: options.succession?.delivery,
    // Partial composition remains available only to isolated lifecycle embeddings.
    integration: succession && workers && options.succession?.delivery ? "composed" as const : "incomplete" as const,
    start: () => {
      if (disposed) return;
      unsubscribe ??= options.registry.onSessionUpdate(id => {
        if (updates.changed(id) || options.succession?.delivery?.watchesTarget?.(id)) reconcile();
      });
      reconcile();
    },
    dispose: () => { disposed = true; dirty = false; unsubscribe?.(); lifecycle.dispose(); },
  };
}
