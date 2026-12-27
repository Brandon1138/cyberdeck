import { EventEmitter } from "node:events";
import { describe, expect, it, vi } from "vitest";
import { attachSession, type AttachTransport } from "../../src/client/attach.js";
import type { ClientFrame, ServerFrame } from "../../src/protocol/frames.js";

class FakeInput extends EventEmitter {
  isTTY = true;
  isRaw = false;
  readonly setRawMode = vi.fn((raw: boolean) => { this.isRaw = raw; return this; });
  readonly resume = vi.fn();
  readonly pause = vi.fn();
}

class FakeOutput {
  isTTY = true;
  columns = 120;
  rows = 40;
  readonly chunks: Buffer[] = [];
  write(chunk: string | Uint8Array): boolean {
    this.chunks.push(typeof chunk === "string" ? Buffer.from(chunk) : Buffer.from(chunk));
    return true;
  }
}

class FakeTransport implements AttachTransport {
  readonly sent: ClientFrame[] = [];
  readonly requests: Array<{ method: string; params: unknown }> = [];
  /** Requests and the close, in the order they happened. */
  readonly events: string[] = [];
  attachGate: Promise<void> | undefined;
  /** Held open to observe what the attachment does while a detach is still in flight. */
  detachGate: Promise<unknown> | undefined;
  detachFailure: Error | undefined;
  readonly close = vi.fn(() => {
    this.events.push("close");
    this.closed = true;
  });
  private closed = false;
  private readonly frameListeners = new Set<(frame: ServerFrame) => void>();
  private readonly closeListeners = new Set<() => void>();

  constructor(private readonly sessionKind?: "worker" | "orchestrator", private readonly replay = "REPLAY") {}

  async request<T>(method: string, params: unknown): Promise<T> {
    // The real client ends its socket on close, so anything sent afterwards never reaches the broker.
    if (this.closed) throw new Error("Broker connection is closed");
    this.requests.push({ method, params });
    this.events.push(`request:${method}`);
    if (method === "session.detach") {
      if (this.detachGate !== undefined) await this.detachGate;
      if (this.detachFailure !== undefined) throw this.detachFailure;
      return { detached: true } as T;
    }
    this.emitFrame({
      type: "output",
      sessionId: TEST_SESSION_ID,
      data: Buffer.from("LIVE").toString("base64"),
    });
    if (this.attachGate !== undefined) await this.attachGate;
    return {
      data: Buffer.from(this.replay).toString("base64"),
      ...(this.sessionKind === undefined ? {} : { session: { kind: this.sessionKind } }),
    } as T;
  }
  sendFrame(frame: ClientFrame): void { this.sent.push(frame); }
  onFrame(listener: (frame: ServerFrame) => void): () => void {
    this.frameListeners.add(listener);
    return () => this.frameListeners.delete(listener);
  }
  onClose(listener: () => void): () => void {
    this.closeListeners.add(listener);
    return () => this.closeListeners.delete(listener);
  }
  emitFrame(frame: ServerFrame): void { for (const listener of this.frameListeners) listener(frame); }
  emitClose(): void { for (const listener of this.closeListeners) listener(); }
}

const TEST_SESSION_ID = "11111111-1111-4111-8111-111111111111";

/** Longer than the 25ms escape-coalescing window, so a held bare Esc has been flushed. */
const settleEscape = () => new Promise((resolve) => setTimeout(resolve, 40));

const controlAttachment = (transport: FakeTransport, input: FakeInput) => attachSession({
  sessionId: TEST_SESSION_ID,
  mode: "control",
  transport,
  input,
  output: new FakeOutput(),
  signals: new EventEmitter(),
  closeTransport: false,
});

const inputFrames = (transport: FakeTransport) => transport.sent
  .filter((frame) => frame.type === "input")
  .map((frame) => Buffer.from((frame as { data: string }).data, "base64"));

describe("attachSession", () => {
  it.each(["control", "watch"] as const)("drains %s replay and queued output before an early exit", async mode => {
    const input = new FakeInput();
    const output = new FakeOutput();
    const transport = new FakeTransport("worker", "\u001b[6nready\r\n");
    let release!: () => void;
    transport.attachGate = new Promise<void>(resolve => { release = resolve; });
    const onAttached = vi.fn();
    const attached = attachSession({ sessionId: TEST_SESSION_ID, mode, transport,
      input, output, signals: new EventEmitter(), onAttached });
    const tail = Buffer.from("→ done\r\n");
    for (const chunk of [tail.subarray(0, 1), tail.subarray(1)]) {
      transport.emitFrame({ type: "output", sessionId: TEST_SESSION_ID, data: chunk.toString("base64") });
    }
    transport.emitFrame({ type: "session-ended", sessionId: TEST_SESSION_ID, exitCode: 0 });
    expect(output.chunks).toHaveLength(0);
    release();

    await expect(attached).resolves.toBe(0);
    expect(Buffer.concat(output.chunks).toString()).toBe("ready\r\nLIVE→ done\r\n");
    expect(onAttached).not.toHaveBeenCalled();
    expect(input.setRawMode).not.toHaveBeenCalled();
    expect(input.resume).not.toHaveBeenCalled();
    expect(transport.sent).toEqual([]);
    expect(transport.close).toHaveBeenCalledOnce();
  });

  it("prints a failure from the same read as the response after replay and live output", async () => {
    const input = new FakeInput();
    const output = new FakeOutput();
    const transport = new FakeTransport();
    const attached = attachSession({ sessionId: TEST_SESSION_ID, mode: "control", transport,
      input, output, signals: new EventEmitter(), closeTransport: false });
    // RpcClient dispatches the whole read before the resolved request's .then can run.
    transport.emitFrame({ type: "session-failed", sessionId: TEST_SESSION_ID,
      code: "SESSION_ERRORED", message: "provider failed" });
    transport.emitFrame({ type: "session-ended", sessionId: TEST_SESSION_ID, exitCode: 1 });
    await expect(attached).resolves.toBe(1);
    expect(Buffer.concat(output.chunks).toString()).toBe("REPLAYLIVE\r\nCyberdeck SESSION_ERRORED: provider failed\r\n");
    expect(input.setRawMode).not.toHaveBeenCalled();
    expect(transport.sent).toEqual([]);
    expect(transport.close).not.toHaveBeenCalled();
  });

  it.each([
    { type: "session-ended", exitCode: 0 },
    { type: "session-failed", code: "SESSION_ERRORED", message: "provider failed" },
  ] as const)("preserves $type if the connection closes before replay", async frame => {
    const output = new FakeOutput();
    const transport = new FakeTransport();
    const attached = attachSession({ sessionId: TEST_SESSION_ID, mode: "watch", transport,
      input: new FakeInput(), output, signals: new EventEmitter() });
    transport.emitFrame({ ...frame, sessionId: TEST_SESSION_ID });
    transport.emitClose();
    const failed = frame.type === "session-failed";
    await expect(attached).resolves.toBe(failed ? 1 : 0);
    expect(Buffer.concat(output.chunks).toString()).toBe(failed ? "\r\nCyberdeck SESSION_ERRORED: provider failed\r\n" : "");
    expect(transport.close).toHaveBeenCalledOnce();
  });

  it("filters historical terminal probes while preserving live queries and control input", async () => {
    const input = new FakeInput();
    const output = new FakeOutput();
    const probes = "\u001b[6n\u001b]10;?\u001b\\\u001b]11;?\u001b\\\u001b[?u\u001b[c";
    const prompt = "\u001b[H› Ask Codex to do anything";
    const transport = new FakeTransport("orchestrator", probes + prompt);
    const attached = attachSession({ sessionId: TEST_SESSION_ID, mode: "control", transport,
      input, output, signals: new EventEmitter(), closeTransport: false });
    await new Promise(resolve => setImmediate(resolve));
    expect(Buffer.concat(output.chunks)).toEqual(Buffer.from(prompt + "LIVE"));
    transport.emitFrame({ type: "output", sessionId: TEST_SESSION_ID, data: Buffer.from(probes).toString("base64") });
    expect(Buffer.concat(output.chunks)).toEqual(Buffer.from(prompt + "LIVE" + probes));
    input.emit("data", Buffer.from("\u001b[2;3R"));
    input.emit("data", Buffer.from([0x1d]));
    await expect(attached).resolves.toBe(0);
    expect(inputFrames(transport)).toEqual([Buffer.from("\u001b[2;3R")]);
  });

  it("bridges control input, replay, resize, and Ctrl-] with raw-mode cleanup", async () => {
    const input = new FakeInput();
    const output = new FakeOutput();
    const signals = new EventEmitter();
    const transport = new FakeTransport();
    const attached = attachSession({
      sessionId: TEST_SESSION_ID,
      mode: "control",
      transport,
      input,
      output,
      signals,
    });
    await new Promise((resolve) => setImmediate(resolve));

    input.emit("data", Buffer.from("hello"));
    signals.emit("SIGWINCH");
    input.emit("data", Buffer.from([0x1d]));

    await expect(attached).resolves.toBe(0);
    expect(Buffer.concat(output.chunks).toString()).toBe("REPLAYLIVE");
    expect(transport.sent).toContainEqual({
      type: "input", sessionId: TEST_SESSION_ID, data: Buffer.from("hello").toString("base64"),
    });
    expect(transport.sent).toContainEqual({
      type: "resize", sessionId: TEST_SESSION_ID, cols: 120, rows: 40,
    });
    expect(transport.sent).toContainEqual({ type: "detach", sessionId: TEST_SESSION_ID });
    expect(transport.sent.some((frame) => frame.type === "input" && Buffer.from(frame.data, "base64").includes(0x1b))).toBe(false);
    expect(input.setRawMode).toHaveBeenNthCalledWith(1, true);
    expect(input.setRawMode).toHaveBeenLastCalledWith(false);
  });

  it("durably identifies a Ctrl-] Fleet detach and never forwards the chord", async () => {
    const input = new FakeInput();
    const transport = new FakeTransport();
    const attached = attachSession({
      sessionId: TEST_SESSION_ID,
      mode: "control",
      transport,
      input,
      output: new FakeOutput(),
      signals: new EventEmitter(),
      closeTransport: false,
      detachIdentity: "operator:one",
    });
    await new Promise((resolve) => setImmediate(resolve));

    input.emit("data", Buffer.from("keep"));
    await new Promise((resolve) => setImmediate(resolve));
    expect(transport.requests.some(({ method }) => method === "session.detach")).toBe(false);

    input.emit("data", Buffer.from([0x1d, 0x1d]));
    await expect(attached).resolves.toBe(0);
    expect(transport.sent.some((frame) =>
      frame.type === "input" && Buffer.from(frame.data, "base64").includes(0x1d))).toBe(false);
    expect(transport.requests).toContainEqual({
      method: "session.attach",
      params: { sessionId: TEST_SESSION_ID, detachIdentity: "operator:one" },
    });
    expect(transport.requests).toContainEqual({
      method: "session.detach",
      params: { sessionId: TEST_SESSION_ID },
    });
  });

  it("forwards CSI-u Ctrl-[ and leaves cockpit presentation after Ctrl-] releases control", async () => {
    const input = new FakeInput();
    const transport = new FakeTransport("orchestrator");
    const onExplicitDetach = vi.fn(async () => {
      expect(transport.requests).toContainEqual({
        method: "session.detach",
        params: { sessionId: TEST_SESSION_ID },
      });
    });
    const attached = attachSession({
      sessionId: TEST_SESSION_ID,
      mode: "control",
      transport,
      input,
      output: new FakeOutput(),
      signals: new EventEmitter(),
      detachIdentity: "operator:one",
      onExplicitDetach,
    });
    await new Promise((resolve) => setImmediate(resolve));

    input.emit("data", Buffer.from("\u001b[91;5u"));
    await new Promise((resolve) => setImmediate(resolve));
    expect(transport.sent).toContainEqual({
      type: "input",
      sessionId: TEST_SESSION_ID,
      data: Buffer.from("\u001b[91;5u").toString("base64"),
    });
    expect(transport.requests.some(({ method }) => method === "session.detach")).toBe(false);

    input.emit("data", Buffer.from([0x1d]));
    await expect(attached).resolves.toBe(0);
    expect(onExplicitDetach).toHaveBeenCalledOnce();
    expect(transport.sent.some((frame) => frame.type === "detach")).toBe(false);
  });

  it("finishes the detach RPC before it closes the transport it travelled over", async () => {
    const input = new FakeInput();
    const transport = new FakeTransport("orchestrator");
    let releaseDetach = () => {};
    transport.detachGate = new Promise<void>((resolve) => { releaseDetach = resolve; });
    const attached = attachSession({
      sessionId: TEST_SESSION_ID,
      mode: "control",
      transport,
      input,
      output: new FakeOutput(),
      signals: new EventEmitter(),
      detachIdentity: "operator:one",
    });
    await new Promise((resolve) => setImmediate(resolve));

    input.emit("data", Buffer.from([0x1d]));
    await new Promise((resolve) => setImmediate(resolve));

    // The terminal is already back, but the broker has not answered yet, so the socket has to live.
    expect(input.setRawMode).toHaveBeenLastCalledWith(false);
    expect(transport.close).not.toHaveBeenCalled();

    releaseDetach();
    await expect(attached).resolves.toBe(0);
    expect(transport.events).toEqual(["request:session.attach", "request:session.detach", "close"]);
    expect(transport.close).toHaveBeenCalledOnce();
  });

  it("surfaces a refused detach instead of reporting a release that never happened", async () => {
    const input = new FakeInput();
    const transport = new FakeTransport("orchestrator");
    transport.detachFailure = new Error("SESSION_NOT_FOUND");
    const onExplicitDetach = vi.fn();
    const attached = attachSession({
      sessionId: TEST_SESSION_ID,
      mode: "control",
      transport,
      input,
      output: new FakeOutput(),
      signals: new EventEmitter(),
      detachIdentity: "operator:one",
      onExplicitDetach,
    });
    await new Promise((resolve) => setImmediate(resolve));

    input.emit("data", Buffer.from([0x1d]));
    await expect(attached).rejects.toThrow("SESSION_NOT_FOUND");
    expect(onExplicitDetach).not.toHaveBeenCalled();
    // A failed detach still ends the attachment, so the socket is not left behind.
    expect(transport.close).toHaveBeenCalledOnce();
    expect(input.setRawMode).toHaveBeenLastCalledWith(false);
  });

  it("keeps watch mode read-only and reports socket closure as non-zero", async () => {
    const input = new FakeInput();
    const transport = new FakeTransport();
    const attached = attachSession({
      sessionId: TEST_SESSION_ID,
      mode: "watch",
      transport,
      input,
      output: new FakeOutput(),
      signals: new EventEmitter(),
    });
    await new Promise((resolve) => setImmediate(resolve));
    input.emit("data", Buffer.from("must-not-send"));
    transport.emitClose();
    await expect(attached).resolves.toBe(1);
    expect(transport.sent).toEqual([]);
    expect(input.setRawMode).not.toHaveBeenCalled();
  });

  it("requires a TTY for control mode", async () => {
    const input = new FakeInput();
    input.isTTY = false;
    await expect(attachSession({
      sessionId: TEST_SESSION_ID,
      mode: "control",
      transport: new FakeTransport(),
      input,
      output: new FakeOutput(),
      signals: new EventEmitter(),
    })).rejects.toThrow("TTY");
  });

  it("can detach back to an enclosing fleet without closing its shared transport", async () => {
    const input = new FakeInput();
    const transport = new FakeTransport();
    const attached = attachSession({
      sessionId: TEST_SESSION_ID,
      mode: "control",
      transport,
      input,
      output: new FakeOutput(),
      signals: new EventEmitter(),
      closeTransport: false,
    });
    await new Promise((resolve) => setImmediate(resolve));
    input.emit("data", Buffer.from([0x1d]));

    await expect(attached).resolves.toBe(0);
    expect(transport.close).not.toHaveBeenCalled();
  });

  it("uses Left Arrow as the directional return from a provider thread to the fleet", async () => {
    const input = new FakeInput();
    const transport = new FakeTransport();
    const attached = attachSession({
      sessionId: TEST_SESSION_ID,
      mode: "control",
      transport,
      input,
      output: new FakeOutput(),
      signals: new EventEmitter(),
      closeTransport: false,
    });
    await new Promise((resolve) => setImmediate(resolve));
    input.emit("data", Buffer.from("\u001b[D"));

    await expect(attached).resolves.toBe(0);
    expect(transport.sent).toContainEqual({ type: "detach", sessionId: TEST_SESSION_ID });
    expect(transport.sent.some((frame) => frame.type === "input")).toBe(false);
  });

  it("forwards Left Arrow and bare Esc inside an orchestrator and detaches on Ctrl-]", async () => {
    const input = new FakeInput();
    const transport = new FakeTransport("orchestrator");
    const attached = attachSession({
      sessionId: TEST_SESSION_ID,
      mode: "control",
      transport,
      input,
      output: new FakeOutput(),
      signals: new EventEmitter(),
      closeTransport: false,
    });
    await new Promise((resolve) => setImmediate(resolve));
    input.emit("data", Buffer.from("\u001b[D"));
    await new Promise((resolve) => setImmediate(resolve));

    expect(transport.sent).toContainEqual({
      type: "input",
      sessionId: TEST_SESSION_ID,
      data: Buffer.from("\u001b[D").toString("base64"),
    });
    expect(transport.sent.some((frame) => frame.type === "detach")).toBe(false);

    input.emit("data", Buffer.from([0x1b]));
    await new Promise((resolve) => setImmediate(resolve));
    expect(transport.sent).toContainEqual({
      type: "input",
      sessionId: TEST_SESSION_ID,
      data: Buffer.from([0x1b]).toString("base64"),
    });
    expect(transport.sent.some((frame) => frame.type === "detach")).toBe(false);

    input.emit("data", Buffer.from([0x1d]));
    await expect(attached).resolves.toBe(0);
    expect(transport.sent).toContainEqual({ type: "detach", sessionId: TEST_SESSION_ID });
  });

  it("returns and cleans up raw mode when the provider exits while attached", async () => {
    const input = new FakeInput();
    const transport = new FakeTransport();
    const attached = attachSession({
      sessionId: TEST_SESSION_ID,
      mode: "control",
      transport,
      input,
      output: new FakeOutput(),
      signals: new EventEmitter(),
      closeTransport: false,
    });
    await new Promise((resolve) => setImmediate(resolve));
    transport.emitFrame({ type: "session-ended", sessionId: TEST_SESSION_ID, exitCode: 0 });

    await expect(attached).resolves.toBe(0);
    expect(input.setRawMode).toHaveBeenLastCalledWith(false);
    expect(transport.close).not.toHaveBeenCalled();
  });

  it("returns visibly instead of freezing when the broker marks the provider session failed", async () => {
    const input = new FakeInput();
    const output = new FakeOutput();
    const transport = new FakeTransport("orchestrator");
    const attached = attachSession({
      sessionId: TEST_SESSION_ID,
      mode: "control",
      transport,
      input,
      output,
      signals: new EventEmitter(),
      closeTransport: false,
    });
    await new Promise((resolve) => setImmediate(resolve));

    transport.emitFrame({
      type: "session-failed",
      sessionId: TEST_SESSION_ID,
      code: "SESSION_ERRORED",
      message: "provider API rejected the request",
    });

    await expect(attached).resolves.toBe(1);
    expect(Buffer.concat(output.chunks).toString()).toContain(
      "Cyberdeck SESSION_ERRORED: provider API rejected the request",
    );
    expect(input.setRawMode).toHaveBeenLastCalledWith(false);
    expect(transport.close).not.toHaveBeenCalled();
  });

  it("surfaces asynchronous input rejection instead of silently discarding keystrokes", async () => {
    const input = new FakeInput();
    const output = new FakeOutput();
    const transport = new FakeTransport("orchestrator");
    const attached = attachSession({
      sessionId: TEST_SESSION_ID,
      mode: "control",
      transport,
      input,
      output,
      signals: new EventEmitter(),
      closeTransport: false,
    });
    await new Promise((resolve) => setImmediate(resolve));

    transport.emitFrame({
      type: "protocol-error",
      code: "SESSION_NOT_ACTIVE",
      message: "Session is not active",
    });

    await expect(attached).resolves.toBe(1);
    expect(Buffer.concat(output.chunks).toString()).toContain(
      "Cyberdeck SESSION_NOT_ACTIVE: Session is not active",
    );
    expect(input.setRawMode).toHaveBeenLastCalledWith(false);
  });

  it("detaches a claimed controller if rendering the replay fails", async () => {
    const transport = new FakeTransport();
    const attached = attachSession({
      sessionId: TEST_SESSION_ID,
      mode: "control",
      transport,
      input: new FakeInput(),
      output: { write: () => { throw new Error("terminal write failed"); } },
      signals: new EventEmitter(),
      closeTransport: false,
    });

    await expect(attached).rejects.toThrow("terminal write failed");
    expect(transport.sent).toContainEqual({ type: "detach", sessionId: TEST_SESSION_ID });
  });

  it("forwards a bare Esc to the provider instead of detaching", async () => {
    const input = new FakeInput();
    const transport = new FakeTransport();
    const attached = controlAttachment(transport, input);
    await new Promise((resolve) => setImmediate(resolve));

    input.emit("data", Buffer.from([0x1b]));
    await settleEscape();
    expect(inputFrames(transport)).toContainEqual(Buffer.from([0x1b]));
    expect(transport.sent.some((frame) => frame.type === "detach")).toBe(false);

    input.emit("data", Buffer.from([0x1d]));
    await expect(attached).resolves.toBe(0);
  });

  it("forwards Alt chords whose second byte is a control byte, including Option+Enter", async () => {
    const input = new FakeInput();
    const transport = new FakeTransport();
    const attached = controlAttachment(transport, input);
    await new Promise((resolve) => setImmediate(resolve));

    const chords = [
      Buffer.from([0x1b, 0x0d]),
      Buffer.from([0x1b, 0x01]),
      Buffer.from([0x1b, 0x1a]),
      Buffer.from([0x1b, 0x09]),
      Buffer.from([0x1b, 0x08]),
    ];
    for (const chord of chords) input.emit("data", chord);
    await new Promise((resolve) => setImmediate(resolve));

    for (const chord of chords) expect(inputFrames(transport)).toContainEqual(chord);
    expect(transport.sent.some((frame) => frame.type === "detach")).toBe(false);

    input.emit("data", Buffer.from([0x1d]));
    await expect(attached).resolves.toBe(0);
  });

  it("forwards Option plus a printable key", async () => {
    const input = new FakeInput();
    const transport = new FakeTransport();
    const attached = controlAttachment(transport, input);
    await new Promise((resolve) => setImmediate(resolve));

    input.emit("data", Buffer.from("\u001ba"));
    await new Promise((resolve) => setImmediate(resolve));
    expect(inputFrames(transport)).toContainEqual(Buffer.from("\u001ba"));
    expect(transport.sent.some((frame) => frame.type === "detach")).toBe(false);

    input.emit("data", Buffer.from([0x1d]));
    await expect(attached).resolves.toBe(0);
  });

  it("forwards a Left Arrow split across reads instead of detaching on its Esc", async () => {
    const input = new FakeInput();
    const transport = new FakeTransport();
    const attached = controlAttachment(transport, input);
    await new Promise((resolve) => setImmediate(resolve));

    input.emit("data", Buffer.from([0x1b]));
    await settleEscape();
    input.emit("data", Buffer.from("[D"));
    await new Promise((resolve) => setImmediate(resolve));

    expect(Buffer.concat(inputFrames(transport)).equals(Buffer.from("\u001b[D"))).toBe(true);
    expect(transport.sent.some((frame) => frame.type === "detach")).toBe(false);

    input.emit("data", Buffer.from([0x1d]));
    await expect(attached).resolves.toBe(0);
  });

  it("detaches on Ctrl-] and forwards everything typed before it", async () => {
    const input = new FakeInput();
    const transport = new FakeTransport();
    const attached = controlAttachment(transport, input);
    await new Promise((resolve) => setImmediate(resolve));

    input.emit("data", Buffer.concat([Buffer.from("ab"), Buffer.from([0x1d]), Buffer.from("cd")]));

    await expect(attached).resolves.toBe(0);
    expect(inputFrames(transport)).toContainEqual(Buffer.from("ab"));
    expect(inputFrames(transport).some((chunk) => chunk.includes(0x1d) || chunk.includes(0x63)))
      .toBe(false);
    expect(transport.sent).toContainEqual({ type: "detach", sessionId: TEST_SESSION_ID });
  });

  it("forwards plain Enter unchanged so submission still belongs to the provider", async () => {
    const input = new FakeInput();
    const transport = new FakeTransport();
    const attached = controlAttachment(transport, input);
    await new Promise((resolve) => setImmediate(resolve));

    input.emit("data", Buffer.from([0x0d]));
    await new Promise((resolve) => setImmediate(resolve));
    expect(inputFrames(transport)).toContainEqual(Buffer.from([0x0d]));

    input.emit("data", Buffer.from([0x1d]));
    await expect(attached).resolves.toBe(0);
  });

  it("forwards Option delivered as a composed character rather than an Esc prefix", async () => {
    const input = new FakeInput();
    const transport = new FakeTransport();
    const attached = controlAttachment(transport, input);
    await new Promise((resolve) => setImmediate(resolve));

    // Option+r on a terminal that composes instead of sending Meta. No Esc, so nothing to decode.
    input.emit("data", Buffer.from("®", "utf8"));
    await new Promise((resolve) => setImmediate(resolve));
    expect(inputFrames(transport)).toContainEqual(Buffer.from("®", "utf8"));
    expect(transport.sent.some((frame) => frame.type === "detach")).toBe(false);

    input.emit("data", Buffer.from([0x1d]));
    await expect(attached).resolves.toBe(0);
  });

  it("forwards Esc-prefixed sequences in the same turn they arrive, without a coalescing wait", async () => {
    const input = new FakeInput();
    const transport = new FakeTransport();
    const attached = controlAttachment(transport, input);
    await new Promise((resolve) => setImmediate(resolve));

    const sequences = [
      Buffer.from("\u001b[A"),
      Buffer.from("\u001b[B"),
      Buffer.from("\u001b[C"),
      Buffer.from("\u001b[1;5A"),
      Buffer.from("\u001bOP"),
      Buffer.from("\u001b[15~"),
      Buffer.from("\u001b[13;3u"),
      Buffer.from("\u001b[27u"),
    ];
    for (const sequence of sequences) input.emit("data", sequence);
    // No settle: every one of these resolves on the read that carried it.
    await new Promise((resolve) => setImmediate(resolve));
    for (const sequence of sequences) expect(inputFrames(transport)).toContainEqual(sequence);
    expect(transport.sent.some((frame) => frame.type === "detach")).toBe(false);

    input.emit("data", Buffer.from([0x1d]));
    await expect(attached).resolves.toBe(0);
  });

  it("treats a bracketed paste as data, including a pasted detach byte and cursor sequence", async () => {
    const input = new FakeInput();
    const transport = new FakeTransport();
    const attached = controlAttachment(transport, input);
    await new Promise((resolve) => setImmediate(resolve));

    const paste = Buffer.concat([
      Buffer.from("\u001b[200~first line"),
      Buffer.from([0x0d]),
      Buffer.from("\u001b[D"),
      Buffer.from([0x1d]),
      Buffer.from("second\u001b[201~"),
    ]);
    input.emit("data", paste);
    await new Promise((resolve) => setImmediate(resolve));

    expect(Buffer.concat(inputFrames(transport)).equals(paste)).toBe(true);
    expect(transport.sent.some((frame) => frame.type === "detach")).toBe(false);

    // The chord is live again the moment the paste closes.
    input.emit("data", Buffer.from([0x1d]));
    await expect(attached).resolves.toBe(0);
  });

  it("keeps a paste opaque when its payload and terminator are split across reads", async () => {
    const input = new FakeInput();
    const transport = new FakeTransport();
    const attached = controlAttachment(transport, input);
    await new Promise((resolve) => setImmediate(resolve));

    const reads = [
      Buffer.from("\u001b[200~alpha"),
      Buffer.concat([Buffer.from([0x1d]), Buffer.from("beta\u001b[20")]),
      Buffer.from("1~"),
    ];
    for (const read of reads) {
      input.emit("data", read);
      await new Promise((resolve) => setImmediate(resolve));
    }

    expect(Buffer.concat(inputFrames(transport)).equals(Buffer.concat(reads))).toBe(true);
    expect(transport.sent.some((frame) => frame.type === "detach")).toBe(false);

    input.emit("data", Buffer.from([0x1d]));
    await expect(attached).resolves.toBe(0);
  });

  it("forwards a bare Esc typed immediately before another key as a single Meta chord", async () => {
    const input = new FakeInput();
    const transport = new FakeTransport();
    const attached = controlAttachment(transport, input);
    await new Promise((resolve) => setImmediate(resolve));

    // Option+Enter split by a slow link is reunited rather than degraded into Esc and a submit.
    input.emit("data", Buffer.from([0x1b]));
    input.emit("data", Buffer.from([0x0d]));
    await settleEscape();

    expect(Buffer.concat(inputFrames(transport)).equals(Buffer.from([0x1b, 0x0d]))).toBe(true);
    expect(transport.sent.some((frame) => frame.type === "detach")).toBe(false);

    input.emit("data", Buffer.from([0x1d]));
    await expect(attached).resolves.toBe(0);
  });
});
