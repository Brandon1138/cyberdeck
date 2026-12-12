import type { PullRequestStatusPort, PullRequestSubject, PullRequestSummary } from "../pr-status.js";
import type { FleetSnapshot, FleetState } from "./state.js";

/** A wakeup is not necessarily a change. The compact tree has no ticking age column. */
export class FleetRenderGate {
  private snapshot?: FleetSnapshot;
  private state?: FleetState;
  private nextClock = 0;
  private nextProbe = 0;
  private subjects: PullRequestSubject[] = [];
  private summaries = new Map<string, PullRequestSummary>();

  constructor(private readonly status: PullRequestStatusPort) {}

  get pullRequests(): ReadonlyMap<string, PullRequestSummary> { return this.summaries; }

  needsFrame(snapshot: FleetSnapshot, state: FleetState, now: number): boolean {
    const changed = this.snapshot !== snapshot;
    // The PR port has no notifications. Sample asynchronous results even while the
    // broker reports unchanged; comparing by map identity would repaint forever.
    let landed = false;
    if (changed || now >= this.nextProbe) {
      this.nextProbe = now + 500;
      if (changed) this.subjects = snapshot.threads.map(({ record }) => ({
        threadId: record.id, cwd: record.cwd,
        ...(record.workspace?.branch === undefined ? {} : { branch: record.workspace.branch }),
      }));
      this.status.refresh(this.subjects);
      const incoming = this.status.states();
      landed = incoming.size !== this.summaries.size;
      for (const [id, value] of incoming) {
        const old = this.summaries.get(id);
        if (old?.number !== value.number || old.state !== value.state) { landed = true; break; }
      }
      if (landed) this.summaries = new Map(incoming);
    }
    return changed || this.state !== state || landed || now >= this.nextClock || state.view === "diagnostics";
  }

  rendered(snapshot: FleetSnapshot, state: FleetState, now: number): void {
    this.snapshot = snapshot;
    this.state = state;
    this.nextClock = Math.min(
      snapshot.currentLayout === "sessions" ? Infinity : now + 1_000,
      state.quitConfirmation?.expiresAt ?? Infinity,
      state.deleteConfirmation?.expiresAt ?? Infinity,
      state.orchestratorPicker?.step === "target" ? state.orchestratorPicker.deleteConfirmation?.expiresAt ?? Infinity : Infinity,
    );
  }
}
