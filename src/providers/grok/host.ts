import { spawn } from "node:child_process";
import { readFile, lstat, realpath } from "node:fs/promises";
import { isAbsolute } from "node:path";
import { pathToFileURL } from "node:url";
import { randomUUID } from "node:crypto";
import { grokTurnWriter } from "../../persistence/grok-turns.js";
import { GrokClient } from "./acp.js";
import { boundId, publishBinding, type GrokConfig } from "./binding.js";

const MAX_INPUT = 4 * 1024 * 1024;
const READY = "Grok>";
const WORKING = "Grok Build working";
const PERMISSION = "Grok Build permission";
const write = (value: string) => process.stdout.write(value);
const plain = (value: string) => value.replace(/[\p{Cc}\p{Cf}\p{Zl}\p{Zp}]/gu, " ");

// Model text, prompts and tool titles must never emit a terminal control or a state marker.
export function display(value: string): string {
  return value.split(/\r?\n/u).map((part) => "  " + plain(part).replace(/Grok>|Grok Build (?:approval|permission|working)/gu,
    (match) => "quoted " + match)).join("\n");
}

export function grokCommand(c: GrokConfig): string[] {
  if (!["workspace-write", "read-only"].includes(c.sandbox)) throw new Error("Unsupported Grok sandbox");
  if (!c.model || !/^[a-zA-Z0-9][a-zA-Z0-9._:-]*$/u.test(c.model) ||
      ["default", "constructor", "prototype"].includes(c.model)) throw new Error("Invalid Grok model");
  const args = ["--sandbox", c.sandbox === "read-only" ? "read-only" : "workspace", "--permission-mode", "default",
    "--no-memory", "--no-subagents"];
  if (c.reply) args.push("--allow", "MCPTool(fleet_reply__reply_to_501)");
  return [...args, "agent", "--no-leader", "--model", c.model, "stdio"];
}

async function privateJson(path: string): Promise<unknown> {
  const stat = await lstat(path);
  if (!isAbsolute(path) || !stat.isFile() || stat.nlink !== 1 || stat.uid !== process.getuid?.() ||
      (stat.mode & 0o077) !== 0 || stat.size > 2 * 1024 * 1024) throw new Error("Invalid Grok Build launch file");
  return JSON.parse(await readFile(path, "utf8"));
}

export async function runHost(argv: string[]): Promise<void> {
  const [file, mode, initial] = argv;
  if (!file || !mode || !["new", "resume"].includes(mode) || (mode === "resume" && initial !== undefined)) {
    throw new Error("Invalid Grok Build launch");
  }
  const config = await privateJson(file) as GrokConfig;
  if (!/^[\w-]{1,128}$/u.test(config.id) || !isAbsolute(config.binding) ||
      await realpath(config.cwd) !== await realpath(process.cwd()) ||
      (config.kind !== null && (!config.mcp || config.mcp.args.length !== 4 ||
      config.mcp.args[1] !== "mcp" || config.mcp.args[2] !== "--actor-session" ||
      config.mcp.args[3] !== config.id))) throw new Error("Grok Build launch identity mismatch");
  const resume = mode === "resume" ? boundId(config, await privateJson(config.binding)) : undefined;
  const command = grokCommand(config);
  // Disable terminal echo before the provider handshake. The terminal must
  // never display a broker frame or a pasted approval while we await ACP.
  if (process.stdin.isTTY) process.stdin.setRawMode(true);
  const child = spawn("grok", command, {
    cwd: config.cwd, stdio: ["pipe", "pipe", "pipe"], shell: false,
    env: { ...process.env, GROK_DISABLE_AUTOUPDATER: "1", GROK_SANDBOX_AUTO_ALLOW_BASH: "0",
      GROK_SANDBOX: config.sandbox === "read-only" ? "read-only" : "workspace",
      GROK_CURSOR_MCPS_ENABLED: "0", GROK_CLAUDE_MCPS_ENABLED: "0",
      GROK_CURSOR_HOOKS_ENABLED: "0", GROK_CLAUDE_HOOKS_ENABLED: "0",
      GROK_CURSOR_SKILLS_ENABLED: "0", GROK_CLAUDE_SKILLS_ENABLED: "0",
      ...(config.sandbox === "read-only" ? { GROK_WRITE_FILE: "0" } : {}) },
  });
  let waiting: ((yes: boolean) => void) | undefined;
  let active = true;
  let finished = false;
  // The scoped 501 tool can answer before ACP sends end_turn. Preserve
  // framed follow-ups received in that window without overlapping prompts.
  const pending: string[] = [];
  let pendingBytes = 0;
  let input = "";
  let instructions = config.instructions;
  let recordAnswer: Awaited<ReturnType<typeof grokTurnWriter>>;
  let diagnostics = "";
  child.stderr.setEncoding("utf8").on("data", (chunk: string) => {
    diagnostics = (diagnostics + chunk).slice(-4096);
    if (/sandbox[^\n]{0,192}(?:failed|not in effect|could not be applied|unavailable|disabled)|failed to (?:apply|enable|initialize) [^\n]{0,32}sandbox/i.test(diagnostics)) {
      client.fail(new Error("Grok Build sandbox unavailable"));
    } else if (/authentication required|login required|not logged in/i.test(diagnostics)) {
      client.fail(new Error("Grok Build requires login"));
    }
  });
  function close(error?: Error) {
    if (finished) return;
    finished = true;
    if (error) {
      process.exitCode = 1;
      write("\nGrok Build stopped. " + plain(error.message).slice(0, 256) + "\n");
    }
    waiting?.(false);
    waiting = undefined;
    if (process.stdin.isTTY) process.stdin.setRawMode(false);
    process.stdin.pause();
    child.stdin.end();
    if (child.exitCode === null && child.signalCode === null) {
      const timeout = setTimeout(() => child.kill("SIGTERM"), 2_000);
      timeout.unref();
      child.once("exit", () => clearTimeout(timeout));
    }
  }
  const client = new GrokClient(child.stdout, child.stdin, {
    disconnected: close,
    activity: title => write("\n" + display(title.slice(0, 240)) + "\n" + WORKING + "\n"),
    permission: title => new Promise<boolean>((resolve) => {
      if (finished || waiting) return resolve(false);
      waiting = resolve;
      input = "";
      write("\nGrok Build approval " + randomUUID() + "\n" + display(plain(title.slice(0, 640))) +
        "\n1. Allow once    2. Deny\n" + PERMISSION + "\n");
    }),
  });
  child.once("error", () => client.fail(new Error("Cannot start the grok executable")));
  process.once("SIGTERM", () => close());
  process.once("SIGHUP", () => close());
  process.stdin.once("end", () => close());

  async function turn(message: string) {
    if (finished || active || !message.trim()) return;
    active = true;
    write("\x1b[2J\x1b[H" + WORKING + "\n");
    try {
      // The top-level CLI's --rules is ignored by agent stdio. Deliver role
      // context with the first real turn of each connection, including resume.
      // Opening the session alone must never trigger a model call.
      const request = instructions
        ? "Cyberdeck session instructions\n" + instructions + "\n\nCurrent request\n" + message
        : message;
      instructions = null;
      const answer = await client.prompt(request);
      if (!finished && recordAnswer) await recordAnswer(answer, message);
      if (!finished) {
        const next = pending.shift();
        active = false;
        write("\x1b[2J\x1b[HGrok Build response\n" + display(answer) + "\n");
        if (next === undefined) write(READY + " ");
        else {
          pendingBytes -= Buffer.byteLength(next);
          void turn(next);
        }
      }
    } catch (error) { close(error as Error); }
  }
  function line(value: string) {
    if (finished) return;
    if (waiting) {
      // An instruction delivered during a modal can never answer the modal.
      if (value !== "1" && value !== "2") return;
      const resolve = waiting;
      waiting = undefined;
      write("\n" + WORKING + "\n");
      resolve(value === "1");
      return;
    }
    if (!value.startsWith("CD1 ")) {
      if (!active && value) void turn(value);
      return;
    }
    const payload = value.slice(4);
    const decoded = Buffer.from(payload, "base64");
    const message = decoded.toString("utf8");
    if (Buffer.from(message).toString("base64") !== payload) return close(new Error("Invalid Grok input frame"));
    if (!message.trim()) return;
    if (!active) return void turn(message);
    if (pending.length >= 32 || pendingBytes + decoded.length > MAX_INPUT) {
      return close(new Error("Grok Build follow-up queue full. Check undelivered instructions."));
    }
    pending.push(message);
    pendingBytes += decoded.length;
  }
  try {
    if (config.initialInstructionId && (resume || !initial?.trim())) throw new Error("Missing Grok launch brief");
    const sessionId = await client.connect(config, resume);
    if (finished) return;
    if (!resume) await publishBinding(config, sessionId);
    recordAnswer = await grokTurnWriter(config, sessionId, resume !== undefined);
    if (finished) return;
    active = false;
    if (initial !== undefined && initial.trim()) void turn(initial);
    else write(READY + " ");
    process.stdin.setEncoding("utf8");
    process.stdin.on("data", (chunk: string) => {
      if (finished) return;
      for (const char of chunk) {
        if (char === "\r" || char === "\n") {
          const value = input;
          input = "";
          line(value);
        } else if (char === "\x7f" || char === "\b") {
          input = input.slice(0, -1);
        } else if (char === "\x03" || char === "\x04") {
          close();
          return;
        } else if (char >= " ") {
          input += char;
          if (input.length > MAX_INPUT) return close(new Error("Grok input exceeds the frame limit"));
        }
      }
      if (!active && !input.startsWith("CD1 ")) write("\r\x1b[2K" + READY + " " + plain(input));
    });
  } catch (error) { close(error as Error); }
}

if (process.argv[1] && pathToFileURL(process.argv[1]).href === import.meta.url) {
  void runHost(process.argv.slice(2)).catch(() => {
    process.stderr.write("Invalid or missing Grok Build session binding\n");
    process.exitCode = 1;
  });
}
