import type { StrigoiRepository, StrigoiState } from "../orchestration/strigoi-ports.js";
import type { SessionRegistry } from "./session-registry.js";

/** A scheduling hint only. Launch and delivery always re-read canonical authority. */
export function residentUpdates(source: StrigoiRepository, registry: SessionRegistry) {
  let revision = -1, active: string | undefined, successor: string | undefined, predecessor: string | undefined;
  let previous: string | undefined;
  function boundary(id: string): string | undefined {
    try {
      const row = registry.get(id), truth = registry.workerTruth(id);
      return JSON.stringify([row.generation, row.executionState, row.exitCode, row.attachmentState, row.attentionState,
        registry.ownsProcess(id), truth.modalOpen, truth.composerOccupied, truth.state, truth.pendingInstructions,
        truth.completedTurns, truth.canonicalTurns]);
    } catch { return undefined; } // A detached launch may publish evidence without a catalog row.
  }
  function observe(state: StrigoiState): StrigoiState {
    if (state.revision < revision) return state; // An idempotent CAS can return an earlier receipt.
    revision = state.revision;
    const transition = state.transition;
    const moving = transition && !["complete", "aborted"].includes(transition.phase);
    successor = moving ? transition.successor?.sessionId : undefined;
    predecessor = moving ? transition.predecessor?.sessionId : undefined;
    if (active !== state.activeBinding?.sessionId) {
      active = state.activeBinding?.sessionId;
      previous = active ? boundary(active) : undefined;
    }
    return state;
  }
  const repository: StrigoiRepository = {
    read: async () => observe(await source.read()),
    compareAndSwap: async (...args) => observe(await source.compareAndSwap(...args)),
    confirmMutation: id => source.confirmMutation(id),
    retentionPins: () => source.retentionPins(),
  };
  return {
    repository,
    changed(id: string): boolean {
      // Launch, checkpoint and adoption evidence may change without a visible screen change.
      if (id === predecessor || id === successor) return true;
      if (id !== active) return false;
      const next = boundary(id);
      if (next !== undefined && next === previous) return false;
      previous = next;
      return true;
    },
    invalidate() { previous = undefined; },
  };
}
