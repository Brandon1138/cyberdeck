import { randomUUID } from "node:crypto";
import { Readable } from "node:stream";
import { describe, expect, it } from "vitest";
import { proveResidentLineage, readResidentRequest, residentBrokerEnvironment } from "../../src/cli/strigoi-maintenance-resident.js";

describe("resident maintenance invocation", () => {
  it("binds the private audit digest to the request, exact wording and resident", async () => {
    const id = randomUUID(), session = randomUUID();
    const read = (who = session, request = id, text = "Please restart the broker.") =>
      readResidentRequest(who, request, Readable.from([text.slice(0, 3), text.slice(3)]));
    const a = await read();
    expect(await read()).toEqual(a);
    expect(await read(randomUUID())).not.toEqual(a);
    expect(await read(session, randomUUID())).not.toEqual(a);
    expect(await read(session, id, "Please restart the broker!")).not.toEqual(a);
    expect(JSON.stringify(a)).not.toContain("restart");
    for (const text of ["", "  ", "\u0000", "é".repeat(4097)]) {
      await expect(read(session, id, text)).rejects.toThrow();
    }
  });

  it("requires the same process chain on both reads", () => {
    const parent = process.pid + 1, provider = parent + 1;
    const lineage = (pid: number) => pid === process.pid ? parent : pid === parent ? provider : 1;
    expect(() => proveResidentLineage(provider, lineage)).not.toThrow();
    expect(() => proveResidentLineage(provider + 1, lineage)).toThrow();
    expect(() => proveResidentLineage(provider, () => process.pid)).toThrow();
    let count = 0;
    expect(() => proveResidentLineage(provider, pid => ++count < 3 ? lineage(pid) : provider)).toThrow("changed");
  });

  it("never passes the resident's execution environment into the next broker", () => {
    expect(residentBrokerEnvironment({ PATH: "/usr/bin", LANG: "C", NODE_OPTIONS: "--require=bad",
      CYBERDECK_PROCESS_ROLE: "resident", CYBERDECK_WORKER_MODE: "normal", OPENAI_API_KEY: "fixture",
      CODEX_HOME: "/tmp/actor" })).toEqual({ PATH: "/usr/bin", LANG: "C" });
  });
});
