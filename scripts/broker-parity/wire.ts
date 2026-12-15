import type { Duplex } from "node:stream";

export interface Response {
  type: "response";
  id: number;
  ok: boolean;
  result?: unknown;
  error?: { code: string; message: string };
}

interface Pending {
  resolve: (frame: Response) => void;
  reject: (error: Error) => void;
  timer: NodeJS.Timeout;
}

// A pipelined conversation on one connection. Buffer by LF (UTF-8 may span chunks).
// Keep unsolicited frames in arrival order, separate from the request-ordered results.
export class Wire {
  readonly pushes: unknown[] = [];
  private next = 0;
  private pending = new Map<number, Pending>();
  private partial = "";
  private failure?: Error;

  constructor(private readonly io: Duplex) {
    io.setEncoding("utf8");
    io.on("data", (chunk: string) => {
      try {
        const lines = (this.partial + chunk).split("\n");
        this.partial = lines.pop()!;
        for (const line of lines) if (line.length) this.accept(JSON.parse(line));
      } catch (e) { this.abort(e as Error); }
    });
    io.on("error", err => this.abort(err));
    io.on("close", () => this.abort(new Error("Broker disconnected")));
  }

  private accept(frame: Response | { type: string }) {
    if (frame.type !== "response") {
      if (!["fleet-invalidated", "local-worker-telemetry", "event", "output", "session-ended", "session-failed"].includes(frame.type)) {
        throw new Error("Unexpected broker frame " + JSON.stringify(frame).slice(0, 500));
      }
      this.pushes.push(frame);
      return;
    }
    const response = frame as Response;
    const pending = this.pending.get(response.id);
    if (!pending || typeof response.ok !== "boolean"
      || (!response.ok && (typeof response.error?.code !== "string" || typeof response.error.message !== "string"))) {
      throw new Error("Invalid or uncorrelated response " + JSON.stringify(frame).slice(0, 500));
    }
    this.pending.delete(response.id);
    clearTimeout(pending.timer);
    pending.resolve(response);
  }

  private abort(error: Error) {
    this.failure ??= error;
    for (const p of this.pending.values()) {
      clearTimeout(p.timer);
      p.reject(error);
    }
    this.pending.clear();
    this.io.destroy();
  }

  check() {
    if (this.failure) throw this.failure;
  }

  request(method: string, params: unknown, timeout = 30_000, sent?: () => void): Promise<Response> {
    this.check();
    const id = ++this.next;
    const line = JSON.stringify({ type: "request", id, method, params }) + "\n";
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => this.abort(new Error(method + " id=" + id + " timeout after " + timeout + "ms")), timeout);
      this.pending.set(id, { resolve, reject, timer });
      this.io.write(line, error => {
        if (error) this.abort(error);
        else sent?.();
      });
    });
  }

  close() {
    this.abort(new Error("Client closed"));
  }
}
