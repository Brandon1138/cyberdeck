import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const fixture = vi.hoisted(() => ({
  state: "",
  executables: new Set<string>(),
  spawn: vi.fn(() => { throw new Error("stop at spawn"); }),
}));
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

import { projectRoot, startDetachedBroker } from "../../src/cli/broker-process.js";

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
  fixture.executables.clear();
  rmSync(fixture.state, { recursive: true, force: true });
});

describe("detached broker implementation", () => {
  it.each([undefined, "ts"])("preserves the node invocation for %s", async (impl) => {
    vi.stubEnv("CYBERDECK_BROKER_IMPL", impl);
    fixture.executables.add(nodeEntry).add(packaged);
    await expect(startDetachedBroker(false)).rejects.toThrow("stop at spawn");
    expect(fixture.spawn).toHaveBeenCalledWith(process.execPath, ["--optimize-for-size", nodeEntry], detached);
  });

  it.each([packaged, release])("selects %s without a node entry", async (binary) => {
    vi.stubEnv("CYBERDECK_BROKER_IMPL", "rust");
    fixture.executables.add(binary).add(release);
    await expect(startDetachedBroker(false)).rejects.toThrow("stop at spawn");
    expect(fixture.spawn).toHaveBeenCalledWith(binary, [], detached);
  });

  it("reports both missing Rust paths and never substitutes node", async () => {
    vi.stubEnv("CYBERDECK_BROKER_IMPL", "rust");
    fixture.executables.add(nodeEntry);
    await expect(startDetachedBroker(false)).rejects.toThrow(`Checked ${packaged} and ${release}`);
    expect(fixture.spawn).not.toHaveBeenCalled();
  });
});
