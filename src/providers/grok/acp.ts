import type { Readable, Writable } from "node:stream";
import { StringDecoder } from "node:string_decoder";
import { nativeId, type GrokConfig } from "./binding.js";
import { confirmEffort } from "./effort.js";

type Packet = Record<string, unknown>;
type Pending = { resolve: (value: Packet) => void; reject: (error: Error) => void; timer?: NodeJS.Timeout };
type Outcome = { outcome: "cancelled" } | { outcome: "selected"; optionId: string };

export interface GrokEvents {
  permission: (title: string, canAllow: boolean) => Promise<boolean>;
  activity: (description: string) => void;
  disconnected: (error: Error) => void;
}

const object = (v: unknown): v is Packet => typeof v === "object" && v !== null && !Array.isArray(v);
const text = (v: unknown) => typeof v === "string" ? v : "";
const cancelled: Outcome = { outcome: "cancelled" };
const MAX_LINE = 8 * 1024 * 1024;
const MAX_OUTPUT = 256 * 1024;

/** The SDK process is the only tool executor. This client supplies no filesystem or terminal RPC. */
export class GrokClient {
  private sequence = 0;
  private readonly pending = new Map<number, Pending>();
  private ended = false;
  private session = "";
  private ready = false;
  private responding = false;
  private requesting = false;
  private requireAsk = false;
  private answer = "";
  private truncated = false;

  constructor(from: Readable, private readonly to: Writable, private readonly events: GrokEvents) {
    const decoder = new StringDecoder("utf8");
    let input = "";
    from.on("data", (chunk: Buffer) => {
      if (this.ended) return;
      input += decoder.write(chunk);
      for (;;) {
        const newline = input.indexOf("\n");
        if (newline < 0 && input.length <= MAX_LINE) break;
        if (newline < 0 || newline > MAX_LINE) return this.fail(new Error("Oversized Grok ACP frame"));
        const raw = input.slice(0, newline);
        input = input.slice(newline + 1);
        if (!raw.trim()) continue;
        try {
          const message: unknown = JSON.parse(raw);
          if (!object(message) || message["jsonrpc"] !== "2.0") throw new Error();
          this.receive(message);
        } catch { return this.fail(new Error("Malformed Grok ACP frame")); }
      }
    });
    from.once("end", () => this.fail(new Error("Grok Build disconnected")));
    from.once("error", () => this.fail(new Error("Grok Build output closed")));
    to.once("error", () => this.fail(new Error("Grok Build input closed")));
  }

  fail(error: Error): void {
    if (this.ended) return;
    this.ended = true;
    for (const p of this.pending.values()) {
      clearTimeout(p.timer);
      p.reject(error);
    }
    this.pending.clear();
    this.events.disconnected(error);
  }

  private send(message: Packet): void {
    if (!this.ended) this.to.write(JSON.stringify({ jsonrpc: "2.0", ...message }) + "\n");
  }

  private request(method: string, params: Packet): Promise<Packet> {
    return new Promise((resolve, reject) => {
      if (this.ended) return reject(new Error("Grok Build disconnected"));
      const id = ++this.sequence;
      const item: Pending = { resolve, reject };
      // Never impose a short startup timeout on model work or a human approval.
      if (method !== "session/prompt") item.timer = setTimeout(() => {
        this.fail(new Error("Grok Build timed out during " + method));
      }, 45_000);
      this.pending.set(id, item);
      this.send({ id, method, params });
    });
  }

  private receive(message: Packet): void {
    const { id, method, result, error, params } = message;
    if (typeof method === "string") {
      if (this.requireAsk && method === "session/update" && object(params) &&
          params["sessionId"] === this.session && object(params["update"]) &&
          params["update"]["sessionUpdate"] === "current_mode_update" &&
          params["update"]["currentModeId"] !== "ask") {
        return this.fail(new Error("Grok Build left read-only Ask mode"));
      }
      if (method === "session/update" && id === undefined && object(params) &&
          this.responding && params["sessionId"] === this.session && object(params["update"])) {
        this.update(params["update"]);
      } else if (method === "session/request_permission" && id !== undefined) {
        void this.permission(params).then(
          (outcome) => this.send({ id, result: { outcome } }),
          () => this.send({ id, result: { outcome: cancelled } }),
        );
      } else if (id !== undefined) {
        this.send({ id, error: { code: -32601, message: "Client method unavailable" } });
      }
      return;
    }
    if (typeof id !== "number") return;
    const pending = this.pending.get(id);
    if (!pending) return;
    this.pending.delete(id);
    clearTimeout(pending.timer);
    if (object(error)) {
      const auth = error["code"] === -32000 || /authenticat|sign in|login/i.test(text(error["message"]));
      pending.reject(new Error(auth ? "Grok Build requires login" : "Grok ACP request failed (" + Number(error["code"]) + ")"));
    } else if (result === null || object(result)) pending.resolve(result ?? {});
    else pending.reject(new Error("Invalid Grok ACP response"));
  }

  private update(update: Packet): void {
    const kind = update["sessionUpdate"];
    const content = update["content"];
    if (kind === "agent_message_chunk" && object(content) && content["type"] === "text") {
      const next = this.answer + text(content["text"]);
      if (next.length > MAX_OUTPUT) this.truncated = true;
      this.answer = next.slice(-MAX_OUTPUT);
    } else if (kind === "tool_call" && !this.requesting) {
      this.events.activity(text(update["title"]) || "tool");
    }
  }

  private async permission(params: unknown): Promise<Outcome> {
    if (!this.responding || this.requesting || !object(params) || params["sessionId"] !== this.session ||
        !object(params["toolCall"]) || !Array.isArray(params["options"])) return cancelled;
    const options = params["options"].filter(object);
    const option = (kind: string) => {
      const matches = options.filter(o => o["kind"] === kind);
      if (matches.length !== 1) return "";
      const id = text(matches[0]?.["optionId"]);
      return options.filter(o => o["optionId"] === id).length === 1 ? id : "";
    };
    const allow = option("allow_once");
    const reject = option("reject_once");
    const title = text(params["toolCall"]["title"]);
    if (!title.trim() || !allow || allow === reject) return cancelled;
    this.requesting = true;
    try {
      const yes = await this.events.permission(title, true);
      const optionId = yes ? allow : reject;
      return optionId && this.responding ? { outcome: "selected", optionId } : cancelled;
    } finally { this.requesting = false; }
  }

  async connect(config: GrokConfig, resume?: string): Promise<string> {
    if (this.sequence || this.ended) throw new Error("Grok Build connection was already used");
    if (!config.model || config.model === "default") throw new Error("Choose an exact Grok Build model ID");
    const init = await this.request("initialize", {
      protocolVersion: 1, clientCapabilities: {}, clientInfo: { name: "cyberdeck", version: "1" },
    });
    if (init["protocolVersion"] !== 1) throw new Error("Unsupported Grok ACP protocol");
    const capabilities = object(init["agentCapabilities"]) ? init["agentCapabilities"] : {};
    const sessions = capabilities["sessionCapabilities"];
    const params = {
      cwd: config.cwd,
      mcpServers: [
        ...(config.mcp ? [{ name: "cyberdeck", ...config.mcp, env: [] }] : []),
        ...(config.reply ? [{ name: "fleet_reply", ...config.reply, env: [] }] : []),
      ],
    };
    let opened: Packet;
    if (resume === undefined) {
      opened = await this.request("session/new", params);
      this.session = nativeId(opened["sessionId"]);
    } else {
      const method = object(sessions) && object(sessions["resume"]) ? "session/resume" :
        capabilities["loadSession"] === true ? "session/load" : undefined;
      if (!method) throw new Error("Grok Build cannot resume this conversation");
      opened = await this.request(method, { ...params, sessionId: nativeId(resume) });
      if (opened["sessionId"] !== undefined && opened["sessionId"] !== resume) throw new Error("Grok resumed a different session");
      this.session = resume;
    }
    // The installed CLI places the resumed identity in _meta even when the
    // ACP result omits the optional top-level sessionId.
    const meta = object(opened["_meta"]) ? opened["_meta"] : {};
    const detail = object(meta["x.ai/sessionDetail"]) ? meta["x.ai/sessionDetail"] : {};
    if (detail["sessionId"] !== undefined && detail["sessionId"] !== this.session) {
      throw new Error("Grok returned a different session");
    }
    if ([detail["cwd"], meta["currentWorkingDirectory"]].some(cwd => cwd !== undefined && cwd !== config.cwd)) {
      throw new Error("Grok returned a different workspace");
    }
    const model = config.model;
    let options = opened["configOptions"];
    if (model) {
      const option = Array.isArray(opened["configOptions"]) ?
        opened["configOptions"].filter(object).find(o => o["category"] === "model" || o["id"] === "model") : undefined;
      const models = object(opened["models"]) ? opened["models"] : {};
      const current = text(option?.["currentValue"]) || text(models["currentModelId"]) || text(detail["currentModelId"]);
      if (!current) throw new Error("Grok Build did not confirm the requested model");
      if (current !== model) {
        if (option) {
          const changed = await this.request("session/set_config_option",
            { sessionId: this.session, configId: option["id"], value: model });
          const next = changed["configOptions"];
          options = next;
          if (!Array.isArray(next) || !next.some(o => object(o) && o["id"] === option["id"] && o["currentValue"] === model)) {
            throw new Error("Grok Build did not accept the requested model");
          }
        } else {
          const changed = await this.request("session/set_model", { sessionId: this.session, modelId: model });
          options = changed["configOptions"];
        }
      }
    }
    if (config.effort != null) {
      await confirmEffort(options, this.session, model, config.effort, (m, p) => this.request(m, p));
    }
    if (config.sandbox === "read-only") {
      // The ACP agent can apply file edits despite the outer CLI sandbox
      // flags. Ask is a session mode with its own file and shell restrictions.
      // Require it again on resume, after any changes to the selected model.
      const modes = object(opened["modes"]) ? opened["modes"] : {};
      if (!Array.isArray(modes["availableModes"]) ||
          !modes["availableModes"].some(m => object(m) && m["id"] === "ask")) {
        throw new Error("Grok Build does not advertise read-only Ask mode");
      }
      this.requireAsk = true;
      await this.request("session/set_mode", { sessionId: this.session, modeId: "ask" });
    }
    this.ready = true;
    return this.session;
  }

  async prompt(message: string): Promise<string> {
    if (!this.ready || this.ended || this.responding) throw new Error("Grok Build is not ready");
    this.answer = "";
    this.truncated = false;
    this.responding = true;
    try {
      const result = await this.request("session/prompt", {
        sessionId: this.session, prompt: [{ type: "text", text: message }],
      });
      if (this.requesting || result["stopReason"] !== "end_turn") throw new Error("Grok Build turn did not complete");
      return (this.truncated ? "[Earlier response truncated]\n" : "") + this.answer;
    } finally { this.responding = false; }
  }
}
