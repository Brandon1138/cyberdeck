import { spawn } from "node:child_process";
import { proveResidentLineage, residentBrokerEnvironment } from "./strigoi-maintenance-resident.js";
import { createHash, randomUUID } from "node:crypto";
import {
  accessSync, closeSync, constants, fstatSync, fsyncSync, lstatSync, openSync, readFileSync, realpathSync, renameSync, unlinkSync, writeFileSync,
} from "node:fs";
import { homedir } from "node:os";
import { dirname, join } from "node:path";
import { setTimeout as pause } from "node:timers/promises";
import { z } from "zod";
import { appStateDirectory, brokerSocketPath } from "../broker/app-paths.js";
import { RpcClient } from "../client/rpc-client.js";
import { DatabaseSync } from "node:sqlite";
import { projectRoot } from "./broker-process.js";
import { BrokerArtifacts, gone, missing, privateDirectory, processStamp, syncFile } from "./strigoi-maintenance-artifacts.js";
import {
  held, maintain, MaintenanceHold, MaintenanceJournal, requireProof, terminalStep,
  type BrokerChannel, type BrokerImage, type Journal, type MaintenanceHost, type MaintenanceReport, type MaintenanceRequest,
} from "./strigoi-maintenance.js";

function privateFile(path: string) {
  const stat = lstatSync(path);
  requireProof(stat.isFile() && stat.nlink === 1 && stat.uid === process.getuid!() && (stat.mode & 0o7777) === 0o600,
    "Unsafe operator proof or journal");
  return stat;
}

export function readPrivate(path: string) {
  requireProof(privateFile(path).size <= 16_384, "Invalid maintenance file");
  return readFileSync(path, "utf8");
}

export function createPrivate(path: string, value: string) {
  const fd = openSync(path, "wx", 0o600);
  try {
    writeFileSync(fd, value);
    fsyncSync(fd);
    return fstatSync(fd);
  } finally { closeSync(fd); }
}

export async function acquire(directory: string) {
  privateDirectory(directory);
  const lock = join(directory, "lock.sqlite");
  if (missing(lock)) {
    try { createPrivate(lock, ""); }
    catch (error) { if ((error as NodeJS.ErrnoException).code !== "EEXIST") throw error; }
  }
  const stat = privateFile(lock);
  const db = new DatabaseSync(lock, { allowExtension: false, timeout: 0 });
  try {
    // SQLite releases this exclusive transaction if the CLI dies. Never remove the lock inode.
    db.exec("BEGIN EXCLUSIVE");
    const current = privateFile(lock);
    requireProof(current.dev === stat.dev && current.ino === stat.ino, "Maintenance lock changed");
    return () => db.close();
  } catch (error) {
    db.close();
    if ((error as { errcode?: number }).errcode === 5) throw new MaintenanceHold("Another maintenance invocation is running");
    throw error;
  }
}

/** The broker authenticates the socket peer against this PID. The approval text conveys no authority. */
export function operatorProof(path: string) {
  if (!missing(path)) {
    const value = readPrivate(path);
    requireProof(/^[1-9]\d{0,9}$/.test(value) && Number(value) <= 0x7fff_ffff && gone(Number(value)),
      "Operator proof is still owned or invalid");
    unlinkSync(path);
  }
  const created = createPrivate(path, String(process.pid));
  return () => {
    const current = privateFile(path);
    requireProof(current.dev === created.dev && current.ino === created.ino && readPrivate(path) === String(process.pid),
      "Operator proof changed");
    unlinkSync(path);
  };
}

function privateSocket(path: string) {
  const socket = lstatSync(path);
  requireProof(socket.isSocket() && socket.uid === process.getuid!() && (socket.mode & 0o777) === 0o600,
    "Expected a private operator broker socket");
  return socket;
}

export async function connectBroker(path: string): Promise<BrokerChannel> {
  const before = privateSocket(path);
  const client = await RpcClient.connect(path, 3000);
  try {
    const after = privateSocket(path);
    requireProof(after.dev === before.dev && after.ino === before.ino, "Broker socket changed");
    return client;
  } catch (error) {
    client.close();
    throw error;
  }
}

interface Installation {
  root: string;
  state: string;
  socket: string;
  home: string;
}

export class LocalMaintenance extends BrokerArtifacts implements MaintenanceHost {
  readonly scope: string;
  readonly processStamp = processStamp;
  readonly proveResidentLineage = proveResidentLineage;
  private readonly journal: string;
  private readonly receipt: string;
  private readonly operator: string;

  constructor(private readonly installation: Installation, readonly requestId: string,
    private readonly origin?: MaintenanceRequest["residentRequest"]) {
    super(installation.root, installation.home, requestId);
    requireProof(z.uuid().safeParse(requestId).success, "A request UUID is required");
    this.scope = createHash("sha256").update(JSON.stringify([installation.state, installation.socket, this.path])).digest("hex");
    this.journal = join(installation.state, "strigoi-maintenance", "current.json");
    this.receipt = join(dirname(this.journal), `${requestId}.json`);
    this.operator = join(installation.state, `maintenance-${requestId}.operator`);
  }

  async run(action: MaintenanceRequest["action"], stopOtherSessions = false) {
    privateDirectory(this.installation.state, false);
    const unlock = await acquire(dirname(this.journal));
    try {
      const unlockInstall = await acquire(dirname(this.directory));
      try {
        const removeProof = operatorProof(this.operator);
        try { return await maintain({ action, requestId: this.requestId, ...(this.origin && { residentRequest: this.origin }),
          ...(stopOtherSessions && { stopOtherSessions }) }, this); }
        finally { removeProof(); }
      } finally { unlockInstall(); }
    } finally { unlock(); }
  }

  load(): Journal | undefined {
    const path = missing(this.receipt) ? this.journal : this.receipt;
    if (missing(path)) return;
    const record = MaintenanceJournal.parse(JSON.parse(readPrivate(path)));
    if (path === this.receipt) requireProof(terminalStep.safeParse(record.step).success, "Invalid maintenance receipt");
    // A crash between the terminal fsync and rename must not block later requests.
    if (path === this.journal && record.scope === this.scope && terminalStep.safeParse(record.step).success) {
      renameSync(path, join(dirname(path), `${record.requestId}.json`));
      syncFile(dirname(path));
      if (record.requestId !== this.requestId) return;
    }
    return record;
  }

  save(record: Journal) {
    const temp = `${this.journal}.${randomUUID()}`;
    createPrivate(temp, JSON.stringify(MaintenanceJournal.parse(record)));
    renameSync(temp, this.journal);
    syncFile(dirname(this.journal));
    if (terminalStep.safeParse(record.step).success) {
      renameSync(this.journal, this.receipt);
      syncFile(dirname(this.journal));
      try { this.retire(record); }
      catch { /* Leave unexpected files untouched. The terminal receipt is already durable. */ }
    }
  }

  override preflight(original: BrokerImage) {
    const log = join(this.installation.state, "broker.log");
    if (!missing(log)) {
      privateFile(log);
      accessSync(log, constants.W_OK);
    }
    return super.preflight(original);
  }

  connect(): Promise<BrokerChannel> {
    return connectBroker(this.installation.socket);
  }

  requireVacant(pid: number) {
    requireProof(gone(pid) && missing(this.installation.socket), "Broker process or socket still present");
  }

  async waitStopped(pid: number) {
    const deadline = Date.now() + 30_000;
    while (Date.now() < deadline) {
      if (gone(pid) && missing(this.installation.socket)) return;
      await pause(100);
    }
    throw new MaintenanceHold("Broker exit was not confirmed");
  }

  async launch(target: BrokerImage, onSpawn: (pid: number) => void) {
    const binary = this.current();
    requireProof(binary.inode === target.inode && binary.digest === target.digest, "Broker changed before launch");
    const { state, socket, home } = this.installation;
    const log = join(state, "broker.log");
    if (!missing(log)) privateFile(log);
    const fd = openSync(log, constants.O_WRONLY | constants.O_APPEND | constants.O_CREAT | constants.O_NOFOLLOW, 0o600);
    let exited = false;
    try {
      const child = spawn(this.path, ["--socket-path", socket, "--state-dir", state], {
        cwd: this.root, shell: false, detached: true, stdio: ["ignore", fd, fd],
        env: { ...(this.origin ? residentBrokerEnvironment(process.env) : process.env), HOME: home, CYBERDECK_BROKER_SOCKET: socket },
      });
      child.once("exit", () => { exited = true; });
      const pid = await new Promise<number | undefined>(resolve => {
        child.once("error", () => resolve(undefined));
        child.once("spawn", () => resolve(child.pid));
      });
      child.unref();
      if (!pid) return;
      onSpawn(pid);
    } finally { closeSync(fd); }
    // A slow journal replay can take minutes. A timeout does not mean the child is gone.
    const deadline = Date.now() + 180_000;
    while (Date.now() < deadline) {
      if (exited) {
        requireProof(missing(socket), "Broker exited with an occupied socket");
        return;
      }
      if (!missing(socket)) {
        try { return await this.connect(); }
        catch (error) {
          if (!["ENOENT", "ECONNREFUSED"].includes((error as NodeJS.ErrnoException).code ?? "")) throw error;
        }
      }
      await pause(100);
    }
    throw new MaintenanceHold("Startup outcome unknown. Reconcile this request before further action.");
  }
}

export async function maintainStrigoi(request: MaintenanceRequest): Promise<MaintenanceReport> {
  try {
    requireProof(request.residentRequest || (!process.env.CYBERDECK_PROCESS_ROLE && !process.env.CYBERDECK_WORKER_MODE),
      "Use the operator shell or the verified resident request route");
    requireProof(!process.env.CYBERDECK_BROKER_IMPL || process.env.CYBERDECK_BROKER_IMPL === "rust",
      "Maintenance requires the native broker");
    const host = new LocalMaintenance({
      root: realpathSync(projectRoot()), state: appStateDirectory, socket: brokerSocketPath, home: homedir(),
    }, request.requestId, request.residentRequest);
    return await host.run(request.action, request.stopOtherSessions);
  } catch (error) { return held(request.requestId, error); }
}
