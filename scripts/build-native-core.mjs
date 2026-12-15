import { spawnSync } from "node:child_process";
import { mkdirSync, copyFileSync, chmodSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { join } from "node:path";

const root = fileURLToPath(new URL("../", import.meta.url));
if (!["darwin", "linux"].includes(process.platform) || !["arm64", "x64"].includes(process.arch)) {
  throw new Error(`Native core does not support ${process.platform}-${process.arch}`);
}
const build = spawnSync(
  "cargo",
  [
    "build",
    "--release",
    "--locked",
    "--manifest-path",
    join(root, "native/Cargo.toml"),
    "--target-dir",
    join(root, "native/target"),
    "-p", "cyberdeck-index",
    "-p", "cyberdeck-broker",
  ],
  { stdio: "inherit" },
);
if (build.error) throw build.error;
if (build.status !== 0) process.exit(build.status ?? 1);
for (const base of ["native/bin", "dist/native/bin"]) {
  const target = join(root, base, `${process.platform}-${process.arch}`);
  mkdirSync(target, { recursive: true });
  for (const name of ["cyberdeck-index", "cyberdeck-broker"]) {
    const binary = join(target, name);
    copyFileSync(join(root, "native/target/release", name), binary);
    chmodSync(binary, 0o755);
  }
}
