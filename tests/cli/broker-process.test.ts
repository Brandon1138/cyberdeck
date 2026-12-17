import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const fixture = vi.hoisted(() => ({
  state: "",
  executables: new Set<string>(),
  connect: vi.fn(),
  spawn: vi.fn(() => { throw new Error("stop at spawn"); }),
}));
vi.mock("../../src/client/rpc-client.js", () => ({ RpcClient: { connect: fixture.connect } }));
vi.mock("../../src/broker/app-paths.js", () => ({
  get appStateDirectory() { return fixture.state; },
  get brokerSocketPath() { return fixture.state + "/unused.sock"; },
}));
vi.mock("node:child_process", () => ({ spawn: fixture.spawn }));
vi.mock("node:fs", async (original) => {
  const fs = await original<typeof import("node:fs")>();
  return {
    ...fs,
    existsSync: (path: string) => fixture.executables.has(path),
    accessSync: (path: string, mode: number) => {
      if (!fixture.executables.has(path) || mode !== fs.constants.X_OK) throw new Error("unavailable");
    },
    statSync: (path: string) => ({ isFile: () => fixture.executables.has(path) }),
  };
});

import { projectRoot, restartDetachedBroker, startDetachedBroker } from "../../src/cli/broker-process.js";

const root = projectRoot();
const packaged = join(root, "dist/native/bin", `${process.platform}-${process.arch}`, "cyberdeck-broker");
const release = join(root, "native/target/release/cyberdeck-broker");
const nodeEntry = join(root, "dist/src/broker/main.js");
const detached = { cwd: root, detached: true, stdio: ["ignore", expect.any(Number), expect.any(Number)] };

beforeEach(() => {
  fixture.state = mkdtempSync(join(tmpdir(), "broker-selector-"));
});
afterEach(() => {
  vi.unstubAllEnvs();
  fixture.spawn.mockClear();
  fixture.connect.mockReset();
  fixture.executables.clear();
  rmSync(fixture.state, { recursive: true, force: true });
});

describe("detached broker implementation", () => {
  it("preserves the node invocation when TypeScript is asked for, even beside a Rust binary", async () => {
    vi.stubEnv("CYBERDECK_BROKER_IMPL", "ts");
    fixture.executables.add(nodeEntry).add(packaged);
    await expect(startDetachedBroker(false)).rejects.toThrow("stop at spawn");
    expect(fixture.spawn).toHaveBeenCalledWith(process.execPath, ["--optimize-for-size", nodeEntry], detached);
    expect(readFileSync(join(fixture.state, "broker.log"), "utf8")).toBe("");
  });

  it.each([
    [undefined, packaged], [undefined, release], ["rust", packaged], ["rust", release],
  ])("with %s selects %s without a node entry", async (impl, binary) => {
    vi.stubEnv("CYBERDECK_BROKER_IMPL", impl);
    fixture.executables.add(binary).add(release);
    await expect(startDetachedBroker(false)).rejects.toThrow("stop at spawn");
    expect(fixture.spawn).toHaveBeenCalledWith(binary, [], detached);
  });

  it("falls back to node by default when no Rust binary exists, and says so in the log", async () => {
    vi.stubEnv("CYBERDECK_BROKER_IMPL", undefined);
    fixture.executables.add(nodeEntry);
    await expect(startDetachedBroker(false)).rejects.toThrow("stop at spawn");
    expect(fixture.spawn).toHaveBeenCalledWith(process.execPath, ["--optimize-for-size", nodeEntry], detached);
    expect(readFileSync(join(fixture.state, "broker.log"), "utf8"))
      .toContain(`Rust broker executable not found (checked ${packaged} and ${release}); starting the TypeScript broker.`);
  });

  it("reports both missing Rust paths and never substitutes node", async () => {
    vi.stubEnv("CYBERDECK_BROKER_IMPL", "rust");
    fixture.executables.add(nodeEntry);
    await expect(startDetachedBroker(false)).rejects.toThrow(`Checked ${packaged} and ${release}`);
    expect(fixture.spawn).not.toHaveBeenCalled();
  });

  it("makes zero shutdown requests when Rust is missing on restart", async () => {
    vi.stubEnv("CYBERDECK_BROKER_IMPL", "rust");
    const request = vi.fn();
    fixture.connect.mockResolvedValue({ request, close: vi.fn() });
    await expect(restartDetachedBroker()).rejects.toThrow(`Checked ${packaged} and ${release}`);
    expect(fixture.connect).not.toHaveBeenCalled();
    expect(request).not.toHaveBeenCalled();
    expect(fixture.spawn).not.toHaveBeenCalled();
  });

  it("reuses the Rust executable selected before shutdown", async () => {
    vi.stubEnv("CYBERDECK_BROKER_IMPL", "rust");
    fixture.executables.add(release);
    const request = vi.fn(async () => { fixture.executables.add(packaged); });
    fixture.connect.mockResolvedValueOnce({ request, close: vi.fn() })
      .mockRejectedValueOnce(Object.assign(new Error("stopped"), { code: "ENOENT" }));
    await expect(restartDetachedBroker()).rejects.toThrow("stop at spawn");
    expect(request).toHaveBeenCalledWith("broker.shutdown", {});
    expect(fixture.spawn).toHaveBeenCalledWith(release, [], detached);
  });
});
