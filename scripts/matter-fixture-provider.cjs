// Only copied into the private PATH of prove-matters.mjs. No network or provider account.
// It behaves like a terminal agent that notes whatever is submitted to it. What the agent
// then does is decided by the script, through the same MCP tools a real one would call.
const fs = require("node:fs");
const crypto = require("node:crypto");
const { basename, dirname, join } = require("node:path");
const root = dirname(__dirname);
if (!basename(root).startsWith("cd-matter-") || process.env.HOME !== join(root, "home") ||
    !fs.existsSync(join(root, "alive"))) process.exit(125);
const args = process.argv.slice(2);
if (args[0] === "debug" && args[1] === "models") {
  console.log(JSON.stringify({ models: [{
    slug: "gpt-5.6-sol", visibility: "list", supported_reasoning_levels: [{ effort: "high" }],
  }] }));
  return;
}
if (args[0] === "remote-control" || args[0] === "--version") {
  console.log('{"status":"connected"}');
  return;
}
if (!process.stdin.isTTY && args.includes("app-server")) {
  const lines = require("node:readline").createInterface({ input: process.stdin });
  lines.on("line", line => {
    const request = JSON.parse(line);
    if (request.id === undefined) return;
    const result = request.method === "config/read"
      ? { config: {}, origins: {}, layers: [] } : { userAgent: "matter-fixture" };
    console.log(JSON.stringify({ id: request.id, result }));
  });
  process.stdin.on("end", () => process.exit(0));
  setTimeout(() => process.exit(1), 15000);
  return;
}
if (!process.stdin.isTTY) process.exit(125);
const actor = args[args.indexOf("--actor-session") + 1];
if (!/^[0-9a-f-]{36}$/.test(actor)) process.exit(125);
// The conversation file a real agent keeps, which is what lets its session be resumed.
const day = new Date().toISOString().slice(0, 10).split("-");
const saved = join(process.env.CODEX_HOME, "sessions", ...day);
fs.mkdirSync(saved, { recursive: true });
const rollout = join(saved, "rollout-" + actor + ".jsonl");
const record = (type, payload) => {
  const timestamp = new Date().toISOString();
  fs.appendFileSync(rollout, JSON.stringify({ timestamp, type, payload: { ...payload, timestamp } }) + "\n");
};
if (!fs.existsSync(rollout)) {
  record("session_meta", { id: crypto.randomUUID(), cwd: process.cwd(), originator: "codex-tui", source: "cli" });
  record("turn_context", { cwd: process.cwd(), model: "gpt-5.6-sol", developer_instructions: "[cyberdeck-native-session:" + actor + "]" });
}
process.stdin.setRawMode(true);
const footer = "\r\nGPT-5.6-Sol high · /matter\r\n← for agents · ? for shortcuts";
const ready = "› Ask Codex to do anything" + footer;
const working = "• Working (3s • esc to interrupt)\r\n\r\n" + ready;
const flag = name => fs.existsSync(join(root, name + "-" + actor));
let open = false, busy = false, pending = "";
process.stdout.write("Connecting to app-server…");
const draw = () => process.stdout.write("\x1b[2J\x1b[H" + (busy ? working : ready));
setTimeout(() => { open = true; busy = flag("busy"); draw(); }, 150);
setInterval(() => {
  if (!fs.existsSync(join(root, "alive"))) process.exit(0);
  if (flag("die")) process.exit(1);
  if (open && busy !== flag("busy")) { busy = !busy; draw(); }
}, 50);
setTimeout(() => process.exit(1), 180000);
process.stdin.on("end", () => process.exit(0));
process.stdin.on("data", data => {
  if (!open) process.exit(125);
  pending += data.toString();
  // Enter submits only outside a bracketed paste.
  const end = pending.lastIndexOf("\x1b[201~");
  if (pending.includes("\x1b[200~") && end < 0) return;
  if (!/\r|\x1b\[13u/.test(pending.slice(end < 0 ? 0 : end))) return;
  const text = pending.replace(/\x1b\[(20[01]~|13u)/g, "").replace(/\r/g, "\n").trim();
  pending = "";
  if (!text) return;
  fs.appendFileSync(join(root, "inbox"), JSON.stringify({ actor, pid: process.pid, text }) + "\n");
  // One turn, recorded as a real agent records it. The broker sends nothing more until it sees one.
  const turn_id = crypto.randomUUID();
  record("event_msg", { type: "task_started", turn_id });
  record("event_msg", { type: "user_message", message: text });
  record("event_msg", { type: "task_complete", turn_id, last_agent_message: "Noted" });
  process.stdout.write("\r\n• Noted\r\n\r\n" + ready);
});
