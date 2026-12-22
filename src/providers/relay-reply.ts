// An opt-in local MCP server for 501's private, read-only workspaces.
// It has no broker or GitHub client. The only possible operation is one answer
// to one request already registered on a local socket by the running relay.
import { constants, lstatSync, realpathSync } from "node:fs";
import { createHash } from "node:crypto";
import { open } from "node:fs/promises";
import { createConnection } from "node:net";
import { basename, dirname, isAbsolute, join } from "node:path";
import { pathToFileURL } from "node:url";
import type { CyberdeckMcpLaunch } from "./provider.js";

const uuid = /^[a-f0-9]{8}-[a-f0-9]{4}-4[a-f0-9]{3}-[89ab][a-f0-9]{3}-[a-f0-9]{12}$/u;
const marker = ".501-reply-v1";
export const REPLY_SERVER = "fleet_reply";
export const REPLY_TOOL = "reply_to_501";

export function hasReplyPort(cwd: string): boolean {
  if (!isAbsolute(cwd) || !uuid.test(basename(cwd))) return false;
  try {
    const dir = lstatSync(cwd);
    const flag = lstatSync(join(cwd, marker));
    return realpathSync(cwd) === cwd && dir.isDirectory() && flag.isFile() && flag.nlink === 1 &&
      dir.uid === process.getuid?.() && flag.uid === dir.uid && flag.size === 0 &&
      (dir.mode & 0o077) === 0 && (flag.mode & 0o077) === 0;
  } catch { return false; }
}

export function relayServer(cwd: string, mcp: CyberdeckMcpLaunch) {
  return { command: mcp.nodePath, args: [join(dirname(mcp.cliPath), "providers/relay-reply.js"), cwd] };
}

type Message = Record<string, unknown>;
const isObject = (data: unknown): data is Message => !!data && typeof data === "object" && !Array.isArray(data);
const refuse = () => { throw new Error("Unverified 501 request"); };

async function send(cwd: string, args: unknown) {
  if (!isObject(args) || Object.keys(args).sort().join() !== "requestId,text") return refuse();
  const { requestId: id, text } = args;
  if (typeof id !== "string" || !uuid.test(id) || typeof text !== "string" || !text.trim() ||
      text.length > 3000 || !hasReplyPort(cwd)) return refuse();
  await sendPacket(cwd, id, { text });
}

async function sendPacket(cwd: string, id: string, payload: { text: string } | { finished: string }) {
  const path = join(cwd, ".r" + id.slice(0,8));
  const port = lstatSync(path);
  if (!port.isSocket() || port.uid !== process.getuid?.() || port.mode & 0o077) return refuse();
  const fd = await open(join(cwd, ".501-" + id + ".key"), constants.O_RDONLY | constants.O_NOFOLLOW | constants.O_NONBLOCK);
  let key: string;
  try {
    const info = await fd.stat();
    if (info.uid !== port.uid || !info.isFile() || info.nlink !== 1 || info.size !== 64 || info.mode & 0o077) return refuse();
    key = await fd.readFile("utf8");
    if (!/^[a-f0-9]{64}$/u.test(key)) return refuse();
  } finally { await fd.close(); }
  await new Promise<void>((resolve, reject) => {
    const socket = createConnection(path);
    let response = "";
    // The local relay revalidates the pinned session via a broker command
    // with a 20-second timeout. Keep the client's deadline outside that wait.
    socket.setTimeout(25000, () => socket.destroy(new Error("Timeout")));
    socket.once("error", reject);
    socket.once("connect", () => socket.end(JSON.stringify({id, key, ...payload})));
    socket.on("data", chunk => {
      response += chunk;
      if (response.length > 16) socket.destroy(new Error("Invalid response"));
    });
    socket.once("end", () => response === "queued" ? resolve() : reject(new Error("Refused")));
    socket.once("close", () => reject(new Error("Closed")));
  });
}

// A workspace MCP server can become usable only on the next AGY turn.
// A Stop is never an answer. Send only a digest of the completed input.
// The relay checks it against the original request before any follow-up.
export async function antigravityFinished(cwd: string, event: unknown) {
  if (!hasReplyPort(cwd) || !isObject(event) || event["hookEventName"] !== "Stop" ||
      event["cwd"] !== cwd || event["fullyIdle"] !== true || event["executionNum"] !== 0 ||
      event["continuationActive"] !== false || event["terminationReason"] !== "NO_TOOL_CALL" ||
      event["error"] || (event["rootConversationId"] && event["rootConversationId"] !== event["conversationId"])) return;
  const input = event["lastUserInput"];
  if (typeof input !== "string" || !input.startsWith("501 read-only operator request.")) return;
  const id = /\nDeliver the answer once using the fleet_reply MCP tool reply_to_501 with requestId ([a-f0-9-]{36}) and text /u.exec(input)?.[1];
  if (!id || !uuid.test(id)) return;
  await sendPacket(cwd, id, { finished: createHash("sha256").update(input).digest("hex") });
}

async function stopHook(cwd: string) {
  let input = "";
  process.stdin.setEncoding("utf8");
  for await (const chunk of process.stdin) {
    input += chunk;
    if (input.length > 128 * 1024) return;
  }
  await antigravityFinished(cwd, JSON.parse(input));
}

const tool = {
  name: REPLY_TOOL, description: "Deliver one plain-text answer to a pending 501 request in this workspace.",
  inputSchema: { type:"object", properties: { requestId:{type:"string",format:"uuid"}, text:{type:"string",minLength:1,maxLength:3000} },
    required:["requestId","text"], additionalProperties:false },
};

export async function serveReply(cwd: string): Promise<void> {
  if (!hasReplyPort(cwd)) return refuse();
  let buffer = "";
  let initialized = false;
  process.stdin.setEncoding("utf8");
  for await (const chunk of process.stdin) {
    buffer += chunk;
    for (;;) {
      const index = buffer.indexOf("\n");
      if (index < 0 && buffer.length < 32768) break;
      if (index < 0 || index > 32768) return refuse();
      const raw = buffer.slice(0,index);
      buffer = buffer.slice(index+1);
      if (!raw.trim()) continue;
      const message: unknown = JSON.parse(raw);
      if (!isObject(message) || message["jsonrpc"] !== "2.0") return refuse();
      const { id, method, params } = message;
      if (id === undefined) continue;
      if (typeof id !== "number" && typeof id !== "string") return refuse();
      const reply = (result: object) => process.stdout.write(JSON.stringify({jsonrpc:"2.0",id,result})+"\n");
      if (method === "initialize" && isObject(params)) {
        const requested = params["protocolVersion"];
        const protocolVersion = typeof requested === "string" &&
          ["2024-11-05","2025-03-26","2025-06-18","2025-11-25"].includes(requested) ? requested : "2025-11-25";
        reply({protocolVersion, capabilities:{tools:{}}, serverInfo:{name:REPLY_SERVER,version:"1.0.0"}});
        initialized = true;
      } else if (method === "ping") reply({});
      else if (initialized && method === "tools/list") reply({tools:[tool]});
      else if (initialized && method === "tools/call" && isObject(params) && params["name"] === REPLY_TOOL) {
        try {
          await send(cwd,params["arguments"]);
          reply({content:[{type:"text",text:"queued"}]});
        } catch { reply({isError:true,content:[{type:"text",text:"refused"}]}); }
      } else process.stdout.write(JSON.stringify({jsonrpc:"2.0",id,error:{code:-32601,message:"Method unavailable"}})+"\n");
    }
  }
}

if (process.argv[1] && pathToFileURL(process.argv[1]).href === import.meta.url) {
  if (process.argv[3] === "--agy-stop") {
    void stopHook(process.argv[2] ?? "").catch(() => {}).finally(() => process.stdout.write("{}\n"));
  } else void serveReply(process.argv[2] ?? "").catch(() => { process.exitCode = 1; });
}
