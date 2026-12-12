import type { StrigoiHold, StrigoiState } from "../domain/strigoi.js";
import type { StrigoiLifecycleOptions } from "./strigoi-lifecycle.js";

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
  private storageHold: StrigoiHold | undefined;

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

  // An initial journal read or passive lifecycle operation can fail before the phase
  // driver is reached. A successful pass must also clear that diagnostic.
  reconciled(): void { if (this.storageHold) this.reset(); }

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

  wait(state: StrigoiState, epoch: number): void {
    this.observe(state, epoch);
    this.storageHold = undefined;
    if (state.desired !== "enabled" || resumeRequired(state)) { this.reset(); return; }
    this.boundary = this.runtime(state);
    const deadline = state.transition?.nextAttemptAt;
    this.arm(deadline ? Date.parse(deadline) : 0);
  }

  failed(error: unknown, state?: StrigoiState): void {
    if (state) this.boundary = this.runtime(state);
    const code = storageFailure(error);
    if (code && !this.storageHold) {
      const detail = `Strigoi succession held by storage failure (${code}). Check disk space and write access. Retrying automatically.`;
      this.storageHold = { code: "succession-io-error", detail, sourceIds: [] };
      this.options.onError?.(detail);
    }
    this.arm(0);
  }

  /** Never write a second journal entry to report a failed write or alter replay markers. */
  inspect(state: StrigoiState): StrigoiState {
    return this.storageHold && state.desired === "enabled" ? { ...state, hold: { ...this.storageHold, sourceIds: [] } } : state;
  }

  private arm(deadline: number): void {
    const now = this.now();
    // Keep durable launch/replacement deadlines exact. Jitter remains effective at the cap.
    this.due = deadline > now ? deadline : now + Math.round(this.delay * (0.8 + Math.random() * 0.2));
    this.delay = Math.min(300_000, this.delay * 2);
    this.wake(this.due);
  }
}
