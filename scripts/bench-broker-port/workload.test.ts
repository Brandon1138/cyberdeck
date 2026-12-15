import { existsSync } from "node:fs";
import { readFile, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { describe, expect, it } from "vitest";
import { paths, withFixture } from "./fixture.js";
import { command } from "./launch.js";
import { Lines, Rejected, type Client } from "./wire.js";
import { mix, reads, sequential, writes } from "./workload.js";

describe("private launch", () => {
  it("uses only the private home on both platforms with no inherited provider environment", () => {
    const home = "/tmp/cd-bench-test/home";
    const launch = paths(home, "linux");
    expect(launch.state).toBe(home + "/.local/state/cyberdeck");
    expect(paths(home, "darwin").state).toBe(home + "/Library/Application Support/Cyberdeck");
    expect(launch.env).toEqual({ TMPDIR: home, HOME: home, XDG_STATE_HOME: home + "/.local/state",
      PATH: "/usr/bin:/bin", LC_ALL: "C" });
    for (const impl of ["ts", "rust"] as const) {
      const args = command({ impl, entry: "/path with spaces/broker" }, launch.socket);
      expect(args).toContain(home + "/broker.sock");
      expect(args.join(" ")).not.toContain("/tmp/cyberdeck-");
      if (impl === "ts") {
        expect(args[1]).toBe("--optimize-for-size");
        expect(args.at(-2)).toBe(launch.socket);
      }
    }
  });

  it("creates reproducible, independent copies and removes the entire temp directory even on failure", async () => {
    let used = "";
    const first = await withFixture("small", async ({ home, state }, fixture) => {
      used = home;
      expect(fixture.fileCount).toBe(4);
      expect(fixture.files.reduce((sum, f) => sum + f.bytes, 0)).toBe(fixture.bytes);
      const path = fixture.files[0]!.name;
      const seed = join(paths(join(home, "..", "seed")).state, path);
      await writeFile(join(state, path), "test mutation");
      expect((await readFile(seed)).length).toBe(fixture.files[0]!.bytes);
      return fixture;
    });
    expect(existsSync(join(used, ".."))).toBe(false);
    await expect(withFixture("small", async ({ home }, fixture) => {
      expect(home).not.toBe(used);
      used = home;
      expect(fixture).toEqual(first);
      throw new Error("broken launch");
    })).rejects.toThrow("broken launch");
    expect(existsSync(join(used, ".."))).toBe(false);
  });
});

describe("socket-free wire and workload", () => {
  it("decodes split UTF-8 bytes and coalesced JSONL frames and rejects malformed data", () => {
    const lines = new Lines();
    const response = { type: "response", id: 2, ok: true, result: "💡" };
    const bytes = Buffer.from(JSON.stringify(response) + '\n\n{"type":"fleet-invalidated"}\n');
    const split = bytes.indexOf("💡") + 1;
    expect([...lines.push(bytes.subarray(0, split))]).toEqual([]);
    expect([...lines.push(bytes.subarray(split))]).toEqual([response, { type: "fleet-invalidated" }]);
    expect(() => [...lines.push(Buffer.from("bad\n"))]).toThrow();
  });

  it("excludes session and provider launches, acknowledgements and writable options", () => {
    const requests = reads("/tmp/home");
    for (const method of mix) expect(requests[method]).toBeDefined();
    for (const method of ["session.start", "orchestrator.get", "worker.capabilities",
      "orchestrator.capabilities", "agent.notifications.notice", "agent.worker.wait", "session.rename"]) {
      expect(requests[method]).toBeUndefined();
    }
    expect(JSON.stringify(requests)).not.toMatch(/acknowledge|enabled/u);
  });

  it("counts successful requests sequentially and keeps rejections out of latency samples", async () => {
    const calls: string[] = [];
    const client: Client = {
      async request(method) {
        calls.push(method);
        if (method === "missing") throw new Rejected("METHOD_NOT_FOUND");
      },
      close() {},
    };
    const result = await sequential(client, { present: {}, missing: {}, next: {} }, 2, 30);
    expect(calls).toEqual(["present", "present", "missing", "next", "next"]);
    expect(result.present).toHaveProperty("p99");
    expect(result.missing).toEqual({ unsupported: "call 1: METHOD_NOT_FOUND" });
    client.request = async () => { throw new Error("lost socket"); };
    await expect(sequential(client, { present: {} }, 2, 30)).rejects.toThrow("present: Error: lost socket");
  });

  it("issues distinct, confirmed renames and degrades unsupported writes", async () => {
    const names = new Set();
    const client: Client = {
      async request(method, params) {
        expect(method).toBe("session.rename");
        const { sessionId, name } = params as { sessionId: string; name: string };
        names.add(name);
        return { id: sessionId, name };
      },
      close() {},
    };
    expect(await writes(client, 4)).toMatchObject({ calls: 4 });
    expect(names.size).toBe(4);
    client.request = async () => ({});
    expect(await writes(client, 1)).toHaveProperty("unsupported");
    client.request = async () => { throw new Rejected("not implemented"); };
    expect(await writes(client, 2)).toEqual({ unsupported: "session.rename call 1: not implemented" });
  });
});
