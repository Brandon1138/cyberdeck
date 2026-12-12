import type { StrigoiState } from "../domain/strigoi.js";
import type { StrigoiLifecycleOptions } from "./strigoi-lifecycle.js";

export interface PollDeadline { pollBy: number }
export type SuccessionWait = "waiting" | PollDeadline;

/** These episodes require explicit resume. Other holds can clear without operator action. */
export function resumeRequired(state: StrigoiState): boolean {
  return state.hold?.code === "recovery-retries-exhausted"
    || state.hold?.code === "launch-retries-exhausted"
    || state.hold?.code === "launch-configuration-failed"
    || state.hold?.code === "continuity-evidence-unavailable";
}

export function storageFailure(error: unknown): string | undefined {
  for (let depth = 0; depth < 5 && error && typeof error === "object"; depth++) {
    const code = "code" in error ? error.code : undefined;
    if (code === "ENOSPC" || code === "EIO" || code === "EROFS" || code === "STRIGOI_IO_ERROR") return code;
    error = "cause" in error ? error.cause : undefined;
  }
  return undefined;
}

/** Process-local polling policy. Never authorizes a launch, submission or release. */
export class StrigoiSuccessionRetry {
  private progress?: string;
  private delay = 1000;
  private due = 0;
  private boundary: string | undefined;
  private storageHold: { detail: string; resumeFlush?: () => void } | undefined;

  constructor(
    private readonly options: Pick<StrigoiLifecycleOptions, "registry" | "onError">,
    private readonly now: () => number,
    private readonly wake: (due: number) => void,
  ) {}

  reset(): void {
    this.delay = 1000;
    this.due = 0;
    this.boundary = undefined;
    this.storageHold = undefined;
  }

  // A control request or completed drain can reveal new work without a journal revision.
  signal(): boolean {
    if (this.storageBlocked()) return false;
    this.due = 0;
    return true;
  }

  storageBlocked(): boolean { return !!this.storageHold && this.due > this.now(); }

  deferFlushIfBlocked(resume: () => void): boolean {
    if (!this.storageHold) return false;
    this.storageHold.resumeFlush = resume;
    return true;
  }

  // Succession owns its terminal flush and clears the hold via wait/reset. Passive
  // recovery has no such step, so return one skipped pass to the broker serializer.
  reconciled(): void {
    if (!this.storageHold) return;
    const { resumeFlush } = this.storageHold;
    this.reset();
    resumeFlush?.();
  }

  observe(state: StrigoiState, epoch: number): void {
    const t = state.transition;
    const key = JSON.stringify([epoch, state.revision, t?.id, t?.phase, state.incarnation]);
    if (key !== this.progress) {
      this.progress = key;
      this.reset();
    }
  }

  // Session updates are global. Only changes to the resident can break a polling delay.
  private runtime(state: StrigoiState): string | undefined {
    if (!state.activeBinding) return;
    try {
      const record = this.options.registry.get(state.activeBinding.sessionId);
      return JSON.stringify([record.generation, record.exitCode, record.executionState, record.attachmentState, record.attentionState]);
    } catch { return; } // Missing is not proof of death.
  }

  blocked(state: StrigoiState, epoch: number): boolean {
    this.observe(state, epoch);
    if (this.due <= this.now()) return false;
    return !!this.storageHold || this.boundary === this.runtime(state);
  }

  wait(state: StrigoiState, epoch: number, wait: SuccessionWait = "waiting", newerWake = false): void {
    this.observe(state, epoch);
    this.storageHold = undefined;
    if (state.desired !== "enabled" || resumeRequired(state)) { this.reset(); return; }
    const launchAt = state.transition?.nextAttemptAt ? Date.parse(state.transition.nextAttemptAt) : 0;
    // The control timer may already have joined this reconcile. Leave its gate open
    // for the coalesced pass unless a durable launch deadline still applies.
    if (newerWake && launchAt <= this.now()) return;
    this.boundary = this.runtime(state);
    this.arm(launchAt, wait === "waiting" ? undefined : wait.pollBy);
  }

  failed(error: unknown, state?: StrigoiState): void {
    if (state) this.boundary = this.runtime(state);
    const code = storageFailure(error);
    if (code && !this.storageHold) {
      const detail = `Strigoi succession held by storage failure (${code}). Check disk space and write access. Retrying automatically.`;
      this.storageHold = { detail };
      this.options.onError?.(detail);
    }
    this.arm(0);
  }

  /** Never write a second journal entry to report a failed write or alter replay markers. */
  inspect(state: StrigoiState): StrigoiState {
    if (!this.storageHold || state.desired !== "enabled") return state;
    return { ...state, hold: { code: "succession-io-error", detail: this.storageHold.detail, sourceIds: [] } };
  }

  private arm(launchAt: number, pollBy = Infinity): void {
    const now = this.now();
    // A launch may not run early. An unresolved turn must be inspected by its hold deadline.
    this.due = launchAt > now ? launchAt : Math.min(pollBy, now + Math.round(this.delay * (0.8 + Math.random() * 0.2)));
    this.delay = Math.min(300_000, this.delay * 2);
    this.wake(this.due);
  }
}
