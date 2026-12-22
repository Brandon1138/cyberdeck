import type { StrigoiIdentity } from "../domain/strigoi.js";
import type { AgentActivityPort } from "./agent-activity-port.js";
import type { StrigoiContinuity } from "./strigoi-continuity.js";
import type { StrigoiLifecycle, StrigoiLifecycleOptions } from "./strigoi-lifecycle.js";
import type { StrigoiPacketPort, StrigoiSourcePort, StrigoiReconciliationParticipant, StrigoiSuccessionTurns } from "./strigoi-ports.js";

export interface StrigoiSuccessionOptions extends StrigoiLifecycleOptions {
  lifecycle: StrigoiLifecycle;
  continuity: StrigoiContinuity;
  packets: StrigoiPacketPort;
  sources: StrigoiSourcePort;
  registry: StrigoiLifecycleOptions["registry"] & {
    residentRetirement(sessionId: string, generation: number): Promise<"confirmed" | "unknown">;
  };
  turns: StrigoiSuccessionTurns;
  workers?: StrigoiReconciliationParticipant;
  delivery?: StrigoiReconciliationParticipant & {
    /** Close ordinary turn dispatch, not durable input acceptance. Idempotent across restart. */
    hold(identity: StrigoiIdentity, transitionId: string): Promise<void>;
    flush?(): Promise<void>;
    watchesTarget?(sessionId: string): boolean;
    /** Current durable obligations, not transcript byte counts. Missing evidence never wakes a model. */
    needsAdoption?(identity: StrigoiIdentity, packet: import("../domain/strigoi.js").StrigoiPacketRef): Promise<boolean>;
  };
  activity?: AgentActivityPort;
  now?: () => number;
}
