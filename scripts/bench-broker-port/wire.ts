import { connect } from "node:net";
import { ServerFrameSchema } from "../../src/protocol/frames.js";
import { encodeFrame } from "../../src/protocol/jsonl.js";

export class Rejected extends Error {}
export interface Client {
  request(method: string, params: object, timeoutMs?: number): Promise<unknown>;
  close(): void;
}

// Full catalogs span hundreds of socket reads. Join once per frame to avoid a quadratic
// Buffer.concat cost on the driver. Each benchmark connection has one request in flight.
export class Lines {
  private parts: Buffer[] = [];
  private bytes = 0;

  *push(chunk: Buffer) {
    while (chunk.length) {
      const end = chunk.indexOf(10);
      const part = end < 0 ? chunk : chunk.subarray(0, end);
      this.bytes += part.length;
      if (this.bytes > 128 * 1024 ** 2) throw new Error("Broker JSONL frame exceeded 128 MiB");
      this.parts.push(part);
      if (end < 0) return;
      const line = this.parts.length === 1 ? part : Buffer.concat(this.parts, this.bytes);
      this.parts = [];
      this.bytes = 0;
      if (line.length) yield ServerFrameSchema.parse(JSON.parse(line.toString("utf8")));
      chunk = chunk.subarray(end + 1);
    }
  }
}

interface Pending {
  resolve(value: unknown): void;
  reject(error: Error): void;
  timer: NodeJS.Timeout;
}

export function openClient(path: string, signal: AbortSignal, timeoutMs = 5000): Promise<Client> {
  return new Promise((resolve, reject) => {
    signal.throwIfAborted();
    const socket = connect(path);
    const lines = new Lines();
    let pending: Pending | undefined, id = 0;
    const connecting = setTimeout(() => fail(new Error("Connect timed out at " + path)), timeoutMs);
    function fail(error: Error) {
      clearTimeout(connecting);
      signal.removeEventListener("abort", cancel);
      socket.destroy();
      reject(error);
      if (pending) {
        clearTimeout(pending.timer);
        pending.reject(error);
        pending = undefined;
      }
    }
    const cancel = () => fail(new Error("Benchmark cancelled"));
    signal.addEventListener("abort", cancel, { once: true });
    socket.on("error", fail);
    socket.once("close", () => fail(new Error("Broker disconnected at " + path)));
    socket.on("data", (chunk: Buffer) => {
      try {
        for (const frame of lines.push(chunk)) {
          if (frame.type === "protocol-error") throw new Error(frame.code + ": " + frame.message);
          if (frame.type !== "response") continue;
          if (!pending || frame.id !== id) throw new Error("Unexpected response id " + frame.id);
          clearTimeout(pending.timer);
          if (frame.ok) pending.resolve(frame.result);
          else pending.reject(new Rejected(frame.error.code + ": " + frame.error.message));
          pending = undefined;
        }
      } catch (error) {
        fail(new Error("Invalid broker frame: " + String(error).slice(0, 1000)));
      }
    });
    socket.once("connect", () => {
      clearTimeout(connecting);
      resolve({
        request(method, params, timeout = 30_000) {
          return new Promise((accept, refuse) => {
            if (socket.destroyed || pending) throw new Error("Connection closed or busy: " + method);
            const timer = setTimeout(() => fail(new Error(method + " timed out after " + timeout + " ms")), timeout);
            pending = { resolve: accept, reject: refuse, timer };
            socket.write(encodeFrame({ type: "request", id: ++id, method, params }));
          });
        },
        close() { fail(new Error("Client closed")); },
      });
    });
  });
}
