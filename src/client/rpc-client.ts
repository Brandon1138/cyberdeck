import { connect, type Socket } from "node:net";
import {
  ServerFrameSchema,
  type ClientFrame,
  type ServerFrame,
} from "../protocol/frames.js";
import { encodeFrame, JsonlDecoder } from "../protocol/jsonl.js";

interface PendingRequest {
  resolve: (result: unknown) => void;
  reject: (error: RpcError) => void;
  timer?: ReturnType<typeof setTimeout>;
}

export class RpcError extends Error {
  constructor(readonly code: string, message: string) {
    super(message);
    this.name = "RpcError";
  }
}

export class RpcClient {
  readonly fleetProjection = true;
  private readonly decoder = new JsonlDecoder(ServerFrameSchema);
  private readonly pending = new Map<number, PendingRequest>();
  private readonly listeners = new Set<(frame: ServerFrame) => void>();
  private readonly closeListeners = new Set<() => void>();
  private nextRequestId = 1;
  private closed = false;

  private constructor(private readonly socket: Socket) {
    socket.on("data", (chunk) => {
      const bytes = Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk);
      for (const frame of this.decoder.push(bytes)) {
        if (frame.type === "response") {
          const pending = this.pending.get(frame.id);
          if (pending === undefined) continue;
          this.pending.delete(frame.id);
          if (pending.timer !== undefined) clearTimeout(pending.timer);
          if (frame.ok) pending.resolve(frame.result);
          else pending.reject(new RpcError(frame.error.code, frame.error.message));
        } else {
          for (const listener of this.listeners) listener(frame);
        }
      }
    });
    socket.on("close", () => this.handleClose());
    socket.on("error", () => {
      // The close event rejects pending requests with one stable error code.
    });
  }

  static async connect(socketPath: string, timeoutMs?: number): Promise<RpcClient> {
    const socket = connect(socketPath);
    const timer = timeoutMs === undefined ? undefined : setTimeout(() => {
      socket.destroy(new RpcError("CONTROL_PLANE_TIMEOUT", "Broker connection timed out"));
    }, timeoutMs);
    try {
      await new Promise<void>((resolve, reject) => {
        socket.once("connect", resolve);
        socket.once("error", reject);
      });
    } finally { clearTimeout(timer); }
    return new RpcClient(socket);
  }

  request<T = unknown>(method: string, params: unknown, options?: { timeoutMs: number }): Promise<T> {
    if (this.closed) {
      return Promise.reject(new RpcError("BROKER_DISCONNECTED", "Broker connection is closed"));
    }
    const id = this.nextRequestId++;
    const result = new Promise<T>((resolve, reject) => {
      const pending: PendingRequest = {
        resolve: (value) => resolve(value as T),
        reject,
      };
      if (options !== undefined) pending.timer = setTimeout(() => {
        this.pending.delete(id);
        reject(new RpcError("CONTROL_PLANE_TIMEOUT", `${method} exceeded ${options.timeoutMs}ms; outcome unknown. Reconcile durable state before retrying a mutation.`));
      }, options.timeoutMs);
      this.pending.set(id, pending);
    });
    this.sendFrame({ type: "request", id, method, params });
    return result;
  }

  requestWithDeadline<T = unknown>(method: string, params: unknown, timeoutMs: number): Promise<T> {
    return this.request<T>(method, params, { timeoutMs });
  }

  sendFrame(frame: ClientFrame): void {
    if (this.closed) {
      throw new RpcError("BROKER_DISCONNECTED", "Broker connection is closed");
    }
    this.socket.write(encodeFrame(frame));
  }

  onFrame(listener: (frame: ServerFrame) => void): () => void {
    this.listeners.add(listener);
    return () => this.listeners.delete(listener);
  }

  onClose(listener: () => void): () => void {
    if (this.closed) { listener(); return () => {}; }
    this.closeListeners.add(listener);
    return () => this.closeListeners.delete(listener);
  }

  close(): void {
    if (this.closed) return;
    this.socket.end();
  }

  private handleClose(): void {
    if (this.closed) return;
    this.closed = true;
    const error = new RpcError("BROKER_DISCONNECTED", "Broker connection closed");
    for (const pending of this.pending.values()) {
      if (pending.timer !== undefined) clearTimeout(pending.timer);
      pending.reject(error);
    }
    this.pending.clear();
    for (const listener of this.closeListeners) listener();
  }
}
