import { spawn, execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import {
  accessSync, chmodSync, closeSync, constants, copyFileSync, fsyncSync, lstatSync, mkdirSync, mkdtempSync,
  openSync, readdirSync, readFileSync, readlinkSync, readSync, realpathSync, renameSync, rmdirSync, rmSync, statSync, unlinkSync,
} from "node:fs";
import { basename, dirname, join, relative, resolve } from "node:path";
import { MaintenanceHold, requireProof, type BrokerImage, type Journal } from "./strigoi-maintenance.js";

export function missing(path: string): boolean {
  try { lstatSync(path); return false; }
  catch (error) { if ((error as NodeJS.ErrnoException).code === "ENOENT") return true; throw error; }
}

export function gone(pid: number): boolean {
  try { process.kill(pid, 0); return false; }
  catch (error) { if ((error as NodeJS.ErrnoException).code === "ESRCH") return true; throw error; }
}

export function syncFile(path: string) {
  const fd = openSync(path, constants.O_RDONLY | constants.O_NOFOLLOW);
  try { fsyncSync(fd); } finally { closeSync(fd); }
}

export function privateDirectory(path: string, create = true) {
  if (create && missing(path)) mkdirSync(path, { mode: 0o700 });
  const stat = lstatSync(path);
  requireProof(stat.isDirectory() && stat.uid === process.getuid!() && (stat.mode & 0o7777) === 0o700,
    "Private maintenance directory unavailable");
}

function trusted(path: string, directory = false) {
  const info = lstatSync(path);
  requireProof((directory ? info.isDirectory() : info.isFile()) && (info.uid === process.getuid!() || info.uid === 0)
    && (info.mode & 0o6022) === 0, "Unsafe build or broker path");
}

function trustedTree(root: string, path: string) {
  requireProof(realpathSync(path) === path && !relative(root, path).startsWith(".."), "Path outside trusted checkout");
  trusted(path);
  for (let parent = dirname(path); ; parent = dirname(parent)) {
    trusted(parent, true);
    if (parent === root) return;
    requireProof(parent !== dirname(parent), "Invalid checkout root");
  }
}

function inode(path: string) {
  const stat = statSync(path, { bigint: true });
  return `${stat.dev}:${stat.ino}`;
}

function image(path: string): BrokerImage {
  trusted(path);
  accessSync(path, constants.X_OK);
  const fd = openSync(path, constants.O_RDONLY | constants.O_NOFOLLOW);
  const digest = createHash("sha256");
  try {
    const buffer = Buffer.allocUnsafe(128 * 1024);
    for (;;) {
      const length = readSync(fd, buffer);
      if (!length) break;
      digest.update(buffer.subarray(0, length));
    }
  } finally { closeSync(fd); }
  return { inode: inode(path), digest: digest.digest("hex") };
}

function matches(a: BrokerImage, b: BrokerImage) {
  return a.inode === b.inode && a.digest === b.digest;
}

/** Keep launcher precedence, but never silently fall back to another binary or the TS broker. */
export function brokerPath(root: string) {
  const packaged = join(root, "dist/native/bin", `${process.platform}-${process.arch}`, "cyberdeck-broker");
  const path = missing(packaged) ? join(root, "native/target/release/cyberdeck-broker") : packaged;
  trustedTree(root, path);
  accessSync(dirname(path), constants.W_OK);
  return path;
}

function fixedCargo(home: string) {
  for (const dir of [join(home, ".cargo/bin"), "/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"]) {
    const path = join(dir, "cargo");
    if (missing(path)) continue;
    // rustup installs a cargo symlink. Invoke by the cargo name, after checking the target.
    trusted(dir, true);
    const resolved = realpathSync(path);
    trusted(resolved);
    trusted(dirname(resolved), true);
    accessSync(path, constants.X_OK);
    return path;
  }
  throw new MaintenanceHold("Trusted Cargo installation not found");
}

const systemEnv = { PATH: "/usr/bin:/bin:/usr/sbin:/sbin", LC_ALL: "C" };

function probe(path: string, flag: "--version" | "--coordination-store-version") {
  const cwd = dirname(path);
  return execFileSync(path, [flag], {
    cwd, timeout: 5000, maxBuffer: 1024, encoding: "utf8", stdio: ["ignore", "pipe", "ignore"],
    env: { ...systemEnv, HOME: cwd, XDG_STATE_HOME: cwd, CYBERDECK_BROKER_SOCKET: join(cwd, "probe.sock") },
  });
}

/** Before broker shutdown an old binary must never get an opportunity to
 * persist a continuity hold while trying to interpret a SQLite selector. */
function selectedSqlite(state: string): boolean {
  const directory = join(state, "orchestration");
  if (missing(directory)) return false;
  const guard = join(directory, "coordination-sqlite.guard");
  const journal = join(directory, "worker-coordination-v1.jsonl");
  const hold = "Worker coordination selection requires offline verification";
  if (missing(guard)) {
    requireProof(missing(journal) ? !readdirSync(directory).some(name =>
      name.startsWith("coordination-sqlite-") || name === "coordination-sqlite.shadow") : lstatSync(journal).isFile(), hold);
    return false;
  }
  privateDirectory(directory, false);
  const marker = lstatSync(guard);
  requireProof(marker.isFile() && marker.nlink === 1 && marker.uid === process.getuid!()
    && (marker.mode & 0o7777) === 0o600 && marker.size <= 512 && missing(join(directory, "coordination-sqlite.shadow"))
    && !missing(journal) && lstatSync(journal).isSymbolicLink(), hold);
  const target = readlinkSync(journal);
  const match = /^coordination-sqlite-([0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12})\/\.$/.exec(target);
  requireProof(match, hold);
  const generation = join(directory, target);
  privateDirectory(generation, false);
  const file = lstatSync(join(generation, "store.sqlite"), { bigint: true });
  // Compare the canonical marker using exact integer device and inode values.
  requireProof(file.isFile() && file.nlink === 1n && file.uid === BigInt(process.getuid!())
    && (file.mode & 0o7777n) === 0o600n
    && readFileSync(guard, "utf8") === `{"id":"${match[1]}","dev":${file.dev},"ino":${file.ino}}`, hold);
  return true;
}

/** Separate target directory even when the running binary is native/target/release. */
export class BrokerArtifacts {
  readonly path: string;
  readonly directory: string;
  private readonly manifest: string;
  private readonly backup: string;
  private readonly candidate: string;
  constructor(readonly root: string, private readonly home: string, requestId: string, private readonly state: string) {
    this.path = brokerPath(root);
    this.manifest = join(root, "native/Cargo.toml");
    this.directory = join(dirname(this.path), ".strigoi-maintenance", requestId);
    this.backup = join(this.directory, "rollback");
    this.candidate = join(this.directory, "candidate");
  }

  current() {
    requireProof(brokerPath(this.root) === this.path, "Selected launcher changed");
    return image(this.path);
  }

  /** Call only after verifying the trusted image and before releasing its proof. */
  private checkStore(path: string, expected: BrokerImage) {
    if (!selectedSqlite(this.state)) return;
    let version: string;
    try { version = probe(path, "--coordination-store-version"); }
    catch { throw new MaintenanceHold("Broker cannot verify SQLite coordination support"); }
    requireProof(version === "cyberdeck-coordination-sqlite-v1\n", "Broker lacks SQLite coordination support");
    requireProof(matches(image(path), expected), "Broker changed during compatibility check");
  }

  private copy(source: string, dest: string) {
    const tmp = mkdtempSync(join(this.directory, "copy-"));
    try {
      const staged = join(tmp, "cyberdeck-broker");
      copyFileSync(source, staged, constants.COPYFILE_EXCL);
      chmodSync(staged, lstatSync(this.path).mode & 0o755);
      const binary = image(staged);
      const version = probe(staged, "--version");
      requireProof(/^\d+\.\d+\.\d+[\w.+-]*$/.test(version.trim()), "Broker version check failed");
      requireProof(matches(image(staged), binary), "Broker changed during preflight");
      syncFile(staged);
      if (!missing(dest)) trusted(dest);
      renameSync(staged, dest);
      syncFile(this.directory);
      return binary;
    } finally { rmSync(tmp, { recursive: true, force: true }); }
  }

  preflight(original: BrokerImage) {
    trustedTree(this.root, this.manifest);
    trustedTree(this.root, join(this.root, "native/Cargo.lock"));
    fixedCargo(this.home);
    requireProof(matches(this.current(), original), "Running artifact changed");
    this.checkStore(this.path, original);
    privateDirectory(this.directory);
    return this.copy(this.path, this.backup);
  }

  private verifyBackup(record: Pick<Journal, "original" | "backup">) {
    privateDirectory(this.directory, false);
    requireProof(matches(this.current(), record.original) && matches(image(this.backup), record.backup),
      "Original or known-good broker changed");
  }

  async build(record: Pick<Journal, "original" | "backup">) {
    // On a retry these files may have spent hours outside the invocation lock.
    this.verifyBackup(record);
    trustedTree(this.root, this.manifest);
    trustedTree(this.root, join(this.root, "native/Cargo.lock"));
    const cargo = fixedCargo(this.home);
    const target = mkdtempSync(join(this.directory, "build-"));
    try {
      const code = await new Promise<number | null>((resolve, reject) => {
        const child = spawn(cargo, [
          "build", "--offline", "--release", "--locked", "--manifest-path", this.manifest,
          "--target-dir", target, "-p", "cyberdeck-broker", "--bin", "cyberdeck-broker",
        ], {
          cwd: this.root, shell: false, stdio: "ignore", timeout: 30 * 60_000,
          env: { ...systemEnv, HOME: this.home, PATH: `${dirname(cargo)}:${systemEnv.PATH}`,
            CARGO_NET_OFFLINE: "true", RUSTUP_AUTO_INSTALL: "0" },
        });
        child.once("error", reject);
        child.once("exit", resolve);
      });
      requireProof(code === 0, "Isolated native build failed");
      const binary = join(target, "release/cyberdeck-broker");
      trustedTree(target, binary);
      return this.copy(binary, this.candidate);
    } finally { rmSync(target, { recursive: true, force: true }); }
  }

  verifyStaging(record: Journal) {
    this.verifyBackup(record);
    this.checkStore(this.backup, record.backup);
    requireProof(record.staged && matches(image(this.candidate), record.staged), "Candidate changed");
    this.checkStore(this.candidate, record.staged);
  }

  install(record: Journal, target: BrokerImage) {
    privateDirectory(this.directory, false);
    const current = this.current();
    if (matches(current, target)) return this.checkStore(this.path, target); // crash after atomic rename
    requireProof(matches(current, record.original) || (record.rollback && record.staged && matches(current, record.staged)),
      "Refusing to overwrite an unexpected executable");
    const path = record.rollback ? this.backup : this.candidate;
    requireProof(matches(image(path), target) && matches(image(this.backup), record.backup),
      "Replacement or known-good broker changed");
    this.checkStore(path, target);
    renameSync(path, this.path);
    syncFile(dirname(this.path));
    syncFile(this.directory);
    requireProof(matches(this.current(), target), "Installed executable mismatch");
  }

  /** After a durable terminal receipt, retire only this request's verified leftovers. */
  protected retire(record: Journal) {
    if (missing(this.directory)) return;
    privateDirectory(this.directory, false);
    if (!missing(this.backup) && matches(image(this.backup), record.backup)) unlinkSync(this.backup);
    if (record.staged && !missing(this.candidate) && matches(image(this.candidate), record.staged)) unlinkSync(this.candidate);
    rmdirSync(this.directory);
  }
}

/** PID alone is insufficient. Verify OS start identity, owner and live state independently of RPC. */
export function processStamp(pid: number, expected?: BrokerImage): string {
  requireProof(pid > 1 && pid !== process.pid && !gone(pid), "Expected process is absent");
  if (process.platform === "linux") {
    const dir = `/proc/${pid}`;
    const stat = readFileSync(join(dir, "stat"), "utf8");
    const fields = stat.slice(stat.lastIndexOf(")") + 2).split(" ");
    const exe = join(dir, "exe");
    const key = inode(exe);
    requireProof(statSync(dir).uid === process.getuid!() && /^[RSDI]$/.test(fields[0] ?? "")
      && /^\d+$/.test(fields[19] ?? "") && basename(readlinkSync(exe)).replace(/ \(deleted\)$/, "") === "cyberdeck-broker"
      && (!expected || expected.inode === key), "Process identity or executable mismatch");
    return `${fields[19]}:${key}`;
  }
  requireProof(process.platform === "darwin", "Unsupported platform for broker identity checks");
  const options = { timeout: 3000, encoding: "utf8" as const, env: systemEnv, maxBuffer: 1024 * 1024 };
  const ps = execFileSync("/bin/ps", ["-ww", "-p", String(pid), "-o", "uid=,stat=,lstart=,comm="], options).trim();
  const match = /^(\d+)\s+([RSIU]\S*)\s+(\w{3}\s+\w{3}\s+\d+\s+\d+:\d+:\d+\s+\d{4})\s+(.+)$/.exec(ps);
  requireProof(match && Number(match[1]) === process.getuid!() && basename(match[4]!) === "cyberdeck-broker",
    "Process owner, state or name mismatch");
  if (expected) {
    const files = execFileSync("/usr/sbin/lsof", ["-nP", "-a", "-p", String(pid), "-d", "txt", "-FfDi"], options);
    const found = files.split(/^ftxt$/m).some(entry => {
      const device = /^D(0x[\da-f]+|\d+)$/im.exec(entry)?.[1];
      const id = /^i(\d+)$/m.exec(entry)?.[1];
      return device && id && `${BigInt(device)}:${id}` === expected.inode;
    });
    requireProof(found, "Running broker does not match the selected executable");
  }
  return match[3]!;
}
