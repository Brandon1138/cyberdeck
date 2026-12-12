import type { LaunchAdmission } from "./session-ports.js";
import type { SessionRuntime } from "../../domain/session-runtime.js";
import type { SessionRecord } from "../../domain/session.js";
import type { ExecutionIdentity, ExecutionInspection, ExecutionRecord, ExecutionRef, WorkerExecutionRequest } from "../../domain/worker-execution.js";
import type { ProviderLaunchSpec } from "./provider-ports.js";

export interface PreparedExecution { ref: ExecutionRef; launch: ProviderLaunchSpec }
export interface ExecutionLaunchInput {
  record: SessionRecord; request: WorkerExecutionRequest;
  identity: ExecutionIdentity; launch: ProviderLaunchSpec; signal?: AbortSignal;
}
export interface CollectedExecution { manifestRef: string; complete: boolean }
export interface WorkerExecutionPort {
  prepare(input: ExecutionLaunchInput): Promise<PreparedExecution>;
  start(prepared: PreparedExecution, replayBytes: number): Promise<SessionRuntime>;
  inspect(ref: ExecutionRef): Promise<ExecutionInspection>;
  stop(ref: ExecutionRef, force: boolean): Promise<ExecutionInspection>;
  collect(ref: ExecutionRef): Promise<CollectedExecution>;
  destroy(ref: ExecutionRef): Promise<void>;
}
export type ExecutionSweep = "timeout" | "cleanup";
export interface ExecutionStorePort {
  /** Revalidate each entry as iteration resumes after asynchronous work. */
  due(kind: ExecutionSweep, now?: number): Iterable<ExecutionRecord>;
  brokerId: string;
  get(sessionId: string): ExecutionRecord | undefined;
  put(record: ExecutionRecord): Promise<void>;
  list(): ExecutionRecord[];
}
export interface SessionExecutionPort {
  start(record: SessionRecord, launch: ProviderLaunchSpec, replayBytes: number, admission?: LaunchAdmission): Promise<SessionRuntime>;
  cancelStart?(sessionId: string): boolean;
  retire?(sessionId: string): Promise<void>;
}
