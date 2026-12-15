import { createHash } from "node:crypto";
import { createReadStream } from "node:fs";
import { cp, mkdir, mkdtemp, readdir, readFile, rm, stat } from "node:fs/promises";
import { join } from "node:path";
import { generate, type Shape } from "../bench-state-fixtures.js";

export const shapes: Record<"small" | "default", Shape> = {
  small: { threads: 30, snapshots: 100, coordinationMiB: 2, instructions: 100, bindings: 20 },
  default: { threads: 600, snapshots: 10_000, coordinationMiB: 300, instructions: 10_000, bindings: 1000 },
};

export function paths(home: string, platform = process.platform) {
  const xdg = join(home, ".local", "state");
  const state = platform === "linux" ? join(xdg, "cyberdeck") : join(home, "Library", "Application Support", "Cyberdeck");
  return {
    home, state, socket: join(home, "broker.sock"),
    env: { HOME: home, XDG_STATE_HOME: xdg, TMPDIR: home, PATH: "/usr/bin:/bin", LC_ALL: "C" },
  };
}

export type Launch = ReturnType<typeof paths>;

async function inventory(root: string) {
  const files = [];
  let bytes = 0;
  for (const name of (await readdir(root, { recursive: true })).sort()) {
    const path = join(root, name);
    const info = await stat(path);
    if (!info.isFile()) continue;
    const hash = createHash("sha256");
    for await (const chunk of createReadStream(path)) hash.update(chunk);
    files.push({ name, bytes: info.size, sha256: hash.digest("hex") });
    bytes += info.size;
  }
  return { fileCount: files.length, bytes, files };
}

export async function withFixture<T>(name: keyof typeof shapes,
    work: (launch: Launch, fixture: Fixture) => Promise<T>) {
  const root = await mkdtemp("/tmp/cd-bench-");
  try {
    const source = paths(join(root, "seed"));
    const launch = paths(join(root, "home"));
    await mkdir(source.state, { recursive: true, mode: 0o700 });
    const shape = shapes[name];
    const old = process.env.CYBERDECK_INSTRUCTION_INDEX;
    let journals;
    // BENCH_SEED_DIR: a steady-state seed made by prepare-seed.ts (already migrated once).
    const seed = process.env.BENCH_SEED_DIR;
    if (seed) {
      journals = JSON.parse(await readFile(join(seed, "journals.json"), "utf8"));
      await cp(join(seed, "home"), launch.home, { recursive: true, force: false, errorOnExist: true });
    } else {
      try {
        delete process.env.CYBERDECK_INSTRUCTION_INDEX;
        journals = await generate(source.state, shape);
      } finally {
        if (old !== undefined) process.env.CYBERDECK_INSTRUCTION_INDEX = old;
      }
      await cp(source.home, launch.home, { recursive: true, force: false, errorOnExist: true });
    }
    const fixture = { name, shape, seed: seed ?? null, journals, ...await inventory(launch.state) };
    return await work(launch, fixture);
  } finally {
    await rm(root, { recursive: true, force: true });
  }
}

export interface Fixture {
  name: keyof typeof shapes;
  shape: Shape;
  journals: Awaited<ReturnType<typeof generate>>;
  fileCount: number;
  bytes: number;
  files: { name: string; bytes: number; sha256: string }[];
}
