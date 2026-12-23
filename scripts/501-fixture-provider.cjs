// Only copied into the private PATH of prove-501-native.mjs. No network or provider account.
const fs = require("node:fs");
const { basename, dirname, join } = require("node:path");
const root = dirname(__dirname);
const alive = join(root, "fixture-live");
if (!basename(root).startsWith("pilot-") || process.env.HOME !== join(root, "home") ||
    !fs.existsSync(alive)) process.exit(125);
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
      ? { config: {}, origins: {}, layers: [] } : { userAgent: "501-fixture" };
    console.log(JSON.stringify({ id: request.id, result }));
  });
  process.stdin.on("end", () => process.exit(0));
  setTimeout(() => process.exit(1), 15000);
  return;
}
if (!process.stdin.isTTY || !process.cwd().startsWith(root + "/")) process.exit(125);
process.stdin.setRawMode(true);
// A connected app server precedes the interactive Codex input and footer.
const ready = "› Ask Codex to do anything\r\nGPT-5.6-Sol high · /pilot\r\n← for agents · ? for shortcuts";
let inputOpen = false;
process.stdout.write("Connecting to app-server…");
setTimeout(() => {
  inputOpen = true;
  process.stdout.write("\x1b[2J\x1b[H" + ready);
}, 150);
setInterval(() => { if (!fs.existsSync(alive)) process.exit(0); }, 100);
setTimeout(() => process.exit(1), 120000);
process.stdin.on("end", () => process.exit(0));
let pending = "";
process.stdin.on("data", data => {
  if (!inputOpen) process.exit(125);
  pending += data.toString();
  if (pending.length > 65536) process.exit(125);
  // Echo the unpredictable request from the PTY, never from a queue or ledger file.
  const found = /pilot-echo\(([a-f0-9-]{36})\)/.exec(pending);
  if (!found) return;
  pending = pending.slice(found.index + found[0].length);
  const requestId = found[1];
  if (dirname(process.cwd()) !== join(root, "work")) process.exit(125);
  fs.appendFileSync(join(root, "deliveries"), requestId + "\n");
  fs.writeFileSync("501-reply-" + requestId + ".txt", "Echo " + requestId, { flag: "wx", mode: 0o600 });
  process.stdout.write("\r\n• Answer recorded\r\n\r\n" + ready);
});
