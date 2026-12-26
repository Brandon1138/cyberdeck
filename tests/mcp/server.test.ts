import { PassThrough } from "node:stream";
import { describe, expect, it, vi } from "vitest";
import { agentMethods } from "../../src/broker/server/agent-methods.js";
import { AgentControlService, type ThreadListPage } from "../../src/orchestration/agent-control-service.js";
import {
  handleMcpRequest,
  resolveLaunchConversationId,
  runMcpServer,
  type McpBrokerTransport,
  type McpServerContext,
} from "../../src/mcp/server.js";

const ACTOR = "11111111-1111-4111-8111-111111111111";
const CONVERSATION = "33333333-3333-4333-8333-333333333333";
const SOCKET = "/tmp/cyberdeck-test.sock";

function context(
  transport?: McpBrokerTransport,
  identity: Partial<McpServerContext["identity"]> = {},
  brokerUnavailable?: string,
): McpServerContext {
  return {
    identity: { actorSessionId: ACTOR, brokerSocketPath: SOCKET, ...identity },
    ...(transport === undefined ? {} : { transport: withoutNoticePiggyback(transport) }),
    ...(brokerUnavailable === undefined ? {} : { brokerUnavailable }),
  };
}

/**
 * Every tool result asks the broker for a pending notice afterwards. The routing tests below
 * assert the one broker method a tool maps to, so the notice round trip is answered here, empty,
 * without reaching the scripted transport; the piggyback has its own tests.
 */
function withoutNoticePiggyback(transport: McpBrokerTransport): McpBrokerTransport {
  return {
    request: <T,>(method: string, params: unknown): Promise<T> => method === "agent.notifications.peek"
      ? Promise.resolve(undefined as T)
      : transport.request<T>(method, params),
  };
}

function payload(response: Record<string, unknown> | undefined, index = 0): Record<string, unknown> {
  const content = (response?.result as { content: Array<{ text: string }> }).content;
  return JSON.parse(content[index]!.text) as Record<string, unknown>;
}

interface JsonSchema {
  type?: string;
  const?: unknown;
  enum?: unknown[];
  default?: unknown;
  description?: string;
  deprecated?: boolean;
  properties?: Record<string, JsonSchema>;
  items?: JsonSchema;
  required?: string[];
  additionalProperties?: boolean;
  oneOf?: JsonSchema[];
  anyOf?: JsonSchema[];
  allOf?: JsonSchema[];
  not?: JsonSchema;
  if?: JsonSchema;
  then?: JsonSchema;
  maximum?: number;
  exclusiveMinimum?: number;
  exclusiveMaximum?: number;
  maxItems?: number;
}

describe("Cyberdeck MCP server", () => {
  it("advertises semantic Cyberdeck tools", async () => {
    const response = await handleMcpRequest(context({ request: vi.fn() }), {
      jsonrpc: "2.0",
      id: 1,
      method: "tools/list",
    });
    expect(response).toMatchObject({
      result: {
        tools: expect.arrayContaining([
          expect.objectContaining({ name: "cyberdeck_threads_list" }),
          expect.objectContaining({ name: "cyberdeck_thread_read" }),
          expect.objectContaining({ name: "cyberdeck_scout_read" }),
          expect.objectContaining({ name: "cyberdeck_worker_start" }),
          expect.objectContaining({ name: "cyberdeck_workers_start" }),
          expect.objectContaining({ name: "cyberdeck_workers_wait" }),
          expect.objectContaining({ name: "cyberdeck_provider_capabilities" }),
          expect.objectContaining({ name: "cyberdeck_orchestrator_inspect" }),
          expect.objectContaining({ name: "cyberdeck_orchestrator_stop" }),
          expect.objectContaining({ name: "cyberdeck_orchestrator_force_stop" }),
          expect.objectContaining({ name: "cyberdeck_orchestrator_create" }),
          expect.objectContaining({ name: "cyberdeck_signal_exception" }),
          expect.objectContaining({ name: "cyberdeck_report_progress" }),
          expect.objectContaining({ name: "cyberdeck_respond_checkpoint" }),
        ]),
      },
    });
    const tools = (response?.result as {
      tools: Array<{
        name: string;
        inputSchema: JsonSchema;
      }>;
    }).tools;
    const workerStart = tools.find(({ name }) => name === "cyberdeck_worker_start");
    expect(workerStart?.inputSchema.properties?.provider?.enum).toEqual([
      "codex",
      "claude",
      "cursor",
      "antigravity",
      "grok",
    ]);
    expect(workerStart?.inputSchema.properties).toHaveProperty("effort");
    expect(workerStart?.inputSchema.properties?.approvalMode?.enum).toEqual(["prompt", "auto"]);
    expect(workerStart?.inputSchema.properties?.profile?.enum).toEqual(["scout"]);
    expect(workerStart?.inputSchema.properties).toHaveProperty("brief");
    const scoutBudget = (workerStart?.inputSchema.properties?.brief as {
      properties?: {
        budget?: {
          properties?: {
            maxTokens?: { deprecated?: boolean; description?: string };
          };
        };
      };
    } | undefined)?.properties?.budget?.properties?.maxTokens;
    expect(scoutBudget).toMatchObject({
      deprecated: true,
      description: expect.stringContaining("ignored for termination"),
    });
    expect((workerStart?.inputSchema.properties?.leasePolicy as { default?: string } | undefined)?.default)
      .toBeUndefined();
    const threadRead = tools.find(({ name }) => name === "cyberdeck_thread_read") as {
      inputSchema: { required?: string[]; properties?: { limit?: { maximum?: number; default?: number } } };
    } | undefined;
    expect(threadRead?.inputSchema.required).toContain("afterCursor");
    expect(threadRead?.inputSchema.properties?.limit?.maximum).toBe(100);
    expect(threadRead?.inputSchema.properties?.limit?.default).toBe(1);
    const workersStart = tools.find(({ name }) => name === "cyberdeck_workers_start");
    const workersWait = tools.find(({ name }) => name === "cyberdeck_workers_wait");
    for (const schema of [workerStart?.inputSchema, workersStart?.inputSchema.properties?.workers?.items]) {
      expect(schema?.oneOf?.[0]?.allOf).toContainEqual(expect.objectContaining({
        if: { properties: { provider: { const: "claude" } }, required: ["provider"] },
        then: expect.objectContaining({ properties: { approvalMode: { const: "auto" } } }),
      }));
    }
    expect(workersStart?.inputSchema.properties?.workers?.maxItems).toBe(64);
    expect(workersWait?.inputSchema.properties?.targets?.maxItems).toBe(64);
    expect(workersWait?.inputSchema.properties?.settleOnIntervention?.default).toBe(false);

    const singleBudget = workerStart?.inputSchema.properties?.budget;
    const batchBudget = workersStart?.inputSchema.properties?.workers?.items?.properties?.budget;
    expect(batchBudget).toEqual(singleBudget);
    expect(singleBudget).toMatchObject({
      type: "object",
      required: ["resource", "allocation"],
      additionalProperties: false,
      properties: {
        schemaVersion: { type: "integer", const: 1, default: 1 },
        resource: { enum: ["weekly", "session"] },
        allocation: {
          required: ["unit", "amount"],
          properties: {
            unit: { enum: ["percent", "tokens", "wall-clock-ms"] },
            amount: { exclusiveMinimum: 0 },
          },
        },
        policy: {
          properties: {
            softLimitRatio: { default: 0.8 },
            hardLimitRatio: { const: 1 },
            softAction: { const: "wrap-up" },
            hardAction: { const: "stop" },
          },
        },
      },
    });
    expect(singleBudget?.properties?.allocation?.allOf?.[0]?.then?.properties?.amount?.maximum).toBe(100);
    expect(workerStart?.inputSchema.oneOf?.[1]?.not?.anyOf?.map((entry) => entry.required?.[0]))
      .toContain("budget");
    expect(workersStart?.inputSchema.properties?.workers?.items?.oneOf?.[1]?.not?.anyOf
      ?.map((entry) => entry.required?.[0])).toContain("budget");
  });

  it("routes worker reporting wrappers through one compact submission method", async () => {
    const request = vi.fn(async () => ({ code: "accepted", eventId: "event-1" }));
    await handleMcpRequest(context({ request: request as never }), {
      jsonrpc: "2.0",
      id: "progress",
      method: "tools/call",
      params: {
        name: "cyberdeck_report_progress",
        arguments: { eventId: "event-1", summary: "tests pass" },
      },
    });
    await handleMcpRequest(context({ request: request as never }), {
      jsonrpc: "2.0",
      id: "checkpoint",
      method: "tools/call",
      params: {
        name: "cyberdeck_respond_checkpoint",
        arguments: {
          eventId: "event-2",
          correlationId: "checkpoint-2",
          summary: "still green",
        },
      },
    });
    expect(request).toHaveBeenNthCalledWith(1, "worker.event.submit", {
      workerId: ACTOR,
      kind: "PROGRESS",
      severity: "info",
      interventionRequired: false,
      continuation: "continuing",
      eventId: "event-1",
      summary: "tests pass",
    });
    expect(request).toHaveBeenNthCalledWith(2, "worker.event.submit", {
      workerId: ACTOR,
      kind: "CHECKPOINT",
      severity: "info",
      interventionRequired: false,
      continuation: "continuing",
      eventId: "event-2",
      summary: "still green",
      checkpointCorrelationId: "checkpoint-2",
    });
  });

  it("adds the bound actor identity to every broker operation", async () => {
    const request = vi.fn(async () => [{ id: "worker" }]);
    const response = await handleMcpRequest(context({ request: request as never }), {
      jsonrpc: "2.0",
      id: "call-1",
      method: "tools/call",
      params: { name: "cyberdeck_threads_list", arguments: {} },
    });
    expect(request).toHaveBeenCalledWith("agent.thread.list", { actorSessionId: ACTOR });
    expect(response).toMatchObject({ id: "call-1", result: { content: [{ type: "text" }] } });
  });

  it("routes generation-checked Orc inspection and stop requests through the broker", async () => {
    const request = vi.fn(async () => ({ outcome: "STOP_REQUESTED" }));
    const targetSessionId = "22222222-2222-4222-8222-222222222222";
    await handleMcpRequest(context({ request: request as never }), {
      jsonrpc: "2.0",
      id: "inspect-orc",
      method: "tools/call",
      params: {
        name: "cyberdeck_orchestrator_inspect",
        arguments: { targetSessionId },
      },
    });
    await handleMcpRequest(context({ request: request as never }), {
      jsonrpc: "2.0",
      id: "stop-orc",
      method: "tools/call",
      params: {
        name: "cyberdeck_orchestrator_stop",
        arguments: { targetSessionId, expectedGeneration: 4, reason: "stale controller" },
      },
    });

    expect(request).toHaveBeenNthCalledWith(1, "agent.orchestrator.inspect", {
      actorSessionId: ACTOR,
      targetSessionId,
    });
    expect(request).toHaveBeenNthCalledWith(2, "agent.orchestrator.stop", {
      actorSessionId: ACTOR,
      targetSessionId,
      expectedGeneration: 4,
      reason: "stale controller",
    });
  });

  it("routes peer-orchestrator creation through the broker with the caller's actor identity", async () => {
    const request = vi.fn(async () => ({ outcome: "CREATED" }));
    const approval = { kind: "per-create", quote: "yes, create it", channel: "remote-control" };
    await handleMcpRequest(context({ request: request as never }), {
      jsonrpc: "2.0",
      id: "create-orc",
      method: "tools/call",
      params: {
        name: "cyberdeck_orchestrator_create",
        arguments: {
          provider: "codex",
          model: "gpt-6.1-sol",
          cwd: "/repo/two",
          brief: "pick up PR #61",
          reason: "continue from the phone",
          approval,
        },
      },
    });

    expect(request).toHaveBeenCalledWith("agent.orchestrator.create", {
      actorSessionId: ACTOR,
      provider: "codex",
      model: "gpt-6.1-sol",
      cwd: "/repo/two",
      brief: "pick up PR #61",
      reason: "continue from the phone",
      approval,
    });
    // A peer naming its creator's id would otherwise act with the creator's grant.
    await handleMcpRequest(context({ request: request as never }), {
      jsonrpc: "2.0",
      id: "create-orc-spoof",
      method: "tools/call",
      params: {
        name: "cyberdeck_orchestrator_create",
        arguments: {
          actorSessionId: "99999999-9999-4999-8999-999999999999",
          provider: "codex",
          model: "gpt-6.1-sol",
          cwd: "/repo/two",
          reason: "spoof",
        },
      },
    });
    expect(request).toHaveBeenLastCalledWith("agent.orchestrator.create", expect.objectContaining({
      actorSessionId: ACTOR,
    }));
  });

  it("advertises bounded optional approval and the express-approval contract for peer creation", async () => {
    const listed = (await handleMcpRequest(context({ request: vi.fn() }), {
      jsonrpc: "2.0",
      id: 2,
      method: "tools/list",
    }))?.result as { tools: Array<{ name: string; description: string; inputSchema: JsonSchema }> };
    const create = listed.tools.find(({ name }) => name === "cyberdeck_orchestrator_create");
    // Only providers the orchestrator catalog can host the MCP server in; never Antigravity.
    expect(create?.inputSchema.properties?.provider?.enum).toEqual(["codex", "claude", "cursor", "antigravity", "grok"]);
    expect(create?.inputSchema.required).toEqual(["provider", "model", "cwd", "reason"]);
    expect(create?.inputSchema.properties?.approval).toEqual({
      type: "object",
      properties: {
        kind: { type: "string", enum: ["per-create", "standing"] },
        quote: { type: "string", minLength: 1, maxLength: 500 },
        channel: { type: "string", enum: ["remote-control", "terminal", "fleet", "other"] },
        grantedAt: { type: "string", format: "date-time" },
      },
      required: ["kind", "quote", "channel"],
      additionalProperties: false,
    });
    expect(create?.description).toContain("APPROVAL_REQUIRED");
    expect(create?.description).toContain("quoted verbatim in approval.quote");
    expect(create?.description).toContain("your grant unchanged and may create peers under the same rule");
    expect(create?.description).not.toMatch(/\bat most\b|\bcap\b|\blimit\b/);
  });

  it("reads one semantic thread event per page by default", async () => {
    const request = vi.fn(async () => ({ events: [], nextCursor: 0 }));
    const sessionId = "22222222-2222-4222-8222-222222222222";
    await handleMcpRequest(context({ request: request as never }), {
      jsonrpc: "2.0",
      id: "thread-read",
      method: "tools/call",
      params: {
        name: "cyberdeck_thread_read",
        arguments: { sessionId, afterCursor: 0 },
      },
    });
    expect(request).toHaveBeenCalledWith("agent.thread.read", {
      actorSessionId: ACTOR,
      sessionId,
      afterCursor: 0,
      limit: 1,
      maxBytes: 16 * 1024,
    });
  });

  it("routes bounded Scout artifact reads with an explicit byte cursor", async () => {
    const request = vi.fn(async () => ({ text: "card", nextByte: 4, complete: true }));
    const sessionId = "22222222-2222-4222-8222-222222222222";
    await handleMcpRequest(context({ request: request as never }), {
      jsonrpc: "2.0",
      id: "scout-read",
      method: "tools/call",
      params: {
        name: "cyberdeck_scout_read",
        arguments: { sessionId, artifact: "card", afterByte: 0 },
      },
    });
    expect(request).toHaveBeenCalledWith("agent.scout.read", {
      actorSessionId: ACTOR,
      sessionId,
      artifact: "card",
      afterByte: 0,
    });
  });

  it("reads provider capabilities from the broker, which is the surface that asks the CLIs", async () => {
    const request = vi.fn(async () => [{
      provider: "codex",
      models: ["gpt-5.6-luna", "gpt-5.7-nova"],
      efforts: ["low"],
      approvalModes: ["auto"],
      modelIdRule: "",
      notes: [],
      source: "provider-query",
      observedAt: "2026-08-16T00:00:00.000Z",
    }]);
    const response = await handleMcpRequest(context({ request: request as never }), {
      jsonrpc: "2.0",
      id: 2,
      method: "tools/call",
      params: { name: "cyberdeck_provider_capabilities", arguments: { provider: "codex" } },
    });
    expect(request).toHaveBeenCalledWith("worker.capabilities", { provider: "codex" });
    const text = ((response?.result as { content: Array<{ text: string }> }).content[0]!.text);
    // A model that exists only because the provider just listed it still reaches the orchestrator.
    expect(JSON.parse(text)).toEqual([expect.objectContaining({
      provider: "codex",
      models: ["gpt-5.6-luna", "gpt-5.7-nova"],
      source: "provider-query",
    })]);
  });

  it("serves the stored catalog, marked as a stand-in, when no broker can be reached", async () => {
    const response = await handleMcpRequest(
      context(undefined, {}, "Cyberdeck broker is unreachable at /tmp/missing.sock"),
      {
        jsonrpc: "2.0",
        id: 2,
        method: "tools/call",
        params: { name: "cyberdeck_provider_capabilities", arguments: { provider: "codex" } },
      },
    );
    const text = ((response?.result as { content: Array<{ text: string }> }).content[0]!.text);
    expect(JSON.parse(text)).toEqual([expect.objectContaining({
      provider: "codex",
      models: ["gpt-5.6-luna", "gpt-5.6-terra", "gpt-5.6-sol", "gpt-5.3-codex-spark"],
      // The stand-in carries the per-model ranges too, so an orchestrator reading it offline is
      // told what Spark accepts rather than being left to infer it from the provider's range.
      modelEfforts: expect.objectContaining({
        "gpt-5.3-codex-spark": ["low", "medium", "high", "xhigh"],
      }),
      source: "fallback-catalog",
      fallbackReason: "Cyberdeck broker is unreachable at /tmp/missing.sock",
    })]);
  });

  it("routes one blocking wait request for multiple workers", async () => {
    const request = vi.fn(async () => ({ timedOut: false, results: [] }));
    await handleMcpRequest(context({ request: request as never }), {
      jsonrpc: "2.0",
      id: 3,
      method: "tools/call",
      params: {
        name: "cyberdeck_workers_wait",
        arguments: {
          targets: [{ sessionId: "22222222-2222-4222-8222-222222222222", completionTarget: 1 }],
        },
      },
    });
    expect(request).toHaveBeenCalledWith("agent.worker.wait", {
      actorSessionId: ACTOR,
      targets: [{ sessionId: "22222222-2222-4222-8222-222222222222", completionTarget: 1 }],
    });
  });

  it("advertises a bounded, projectable thread listing and a segmented wait", async () => {
    const response = await handleMcpRequest(context({ request: vi.fn() }), {
      jsonrpc: "2.0",
      id: "schema",
      method: "tools/list",
    });
    const tools = (response?.result as {
      tools: Array<{
        name: string;
        description: string;
        inputSchema: { properties?: Record<string, { enum?: string[]; default?: unknown; maximum?: number; type?: string }> };
      }>;
    }).tools;
    const list = tools.find(({ name }) => name === "cyberdeck_threads_list");
    expect(list?.description).toContain("createdAt descending, then session ID ascending");
    expect(list?.description).toContain("zero-based offset");
    expect(list?.description).toContain("match exact session IDs");
    expect(list?.inputSchema.properties?.view?.enum).toEqual(["status", "full"]);
    expect(list?.inputSchema.properties?.view?.default).toBe("status");
    expect(list?.inputSchema.properties?.limit?.maximum).toBe(200);
    expect(list?.inputSchema.properties?.cursor?.type).toBe("integer");
    const wait = tools.find(({ name }) => name === "cyberdeck_workers_wait");
    expect(wait?.inputSchema.properties?.timeoutSeconds?.maximum).toBe(600);
    expect(wait?.inputSchema.properties).toHaveProperty("waitId");
    expect(wait?.description).toContain("90s");
    expect(wait?.description).toContain("incomplete");
    expect(wait?.description).toContain("intervention-required");
  });

  it("forwards paging and projection arguments to the broker listing", async () => {
    const request = vi.fn(async () => ({ view: "status", threads: [], total: 0 }));
    await handleMcpRequest(context({ request: request as never }), {
      jsonrpc: "2.0",
      id: "list",
      method: "tools/call",
      params: { name: "cyberdeck_threads_list", arguments: { view: "full", limit: 10, cursor: 20 } },
    });
    expect(request).toHaveBeenCalledWith("agent.thread.list", {
      actorSessionId: ACTOR,
      view: "full",
      limit: 10,
      cursor: 20,
    });
  });

  it("walks the visible thread list through MCP and the broker without gaps or duplicates", async () => {
    // Triples share a creation time, so ties span page boundaries. Names cannot identify a worker.
    const expected = Array.from({ length: 807 }, (_, i) => ({
      id: `10000000-0000-4000-8000-${String(i).padStart(12, "0")}`,
      createdAt: new Date(Date.UTC(2026, 11, 15) - Math.floor(i / 3)).toISOString(),
      name: "worker", provider: "codex", executionState: "active",
    }));
    const scope = { kind: "fleet" };
    const binding = { scope, grant: { subjectSessionId: ACTOR, capabilities: ["thread.list"], scope } };
    const agentControl = new AgentControlService(
      { list: () => expected.toReversed(), workerTruth: () => undefined } as never,
      { findBySessionId: async (id: string) => id === ACTOR ? binding : undefined } as never,
      {} as never,
    );
    const ctx = context({
      request: async <T,>(method: string, params: unknown) => {
        expect(method).toBe("agent.thread.list");
        const result = await agentMethods[method]!(
          { options: { agentControl } } as never, {} as never, { params } as never,
        );
        return result as T;
      },
    });
    const seen: string[] = [];
    let cursor: number | undefined = 0;
    do {
      const response = await handleMcpRequest(ctx, {
        jsonrpc: "2.0", id: cursor, method: "tools/call",
        params: { name: "cyberdeck_threads_list", arguments: { cursor, limit: 200 } },
      });
      const page = payload(response) as unknown as ThreadListPage;
      expect(page).toMatchObject({ view: "status", cursor, total: 807, returned: Math.min(200, 807 - cursor) });
      expect(page.threads).toHaveLength(page.returned);
      seen.push(...page.threads.map(t => t.id));
      expect(page.nextCursor).toBe(seen.length < 807 ? seen.length : undefined);
      cursor = page.nextCursor;
    } while (cursor !== undefined);
    expect(seen).toEqual(expected.map(t => t.id));
  });

  it("routes missing post-restart reporting credentials to the authorized controller", async () => {
    const request = vi.fn(async () => {
      throw Object.assign(new Error("No current reporting credential"), { code: "OWNERSHIP_LOST" });
    });
    const result = await handleMcpRequest(context({ request: request as never }), {
      jsonrpc: "2.0", id: "after-restart", method: "tools/call",
      params: { name: "cyberdeck_report_progress", arguments: { summary: "Synthetic checkpoint" } },
    });
    expect(payload(result)).toMatchObject({
      error: { code: "OWNERSHIP_LOST", remedy: expect.stringMatching(/authorized controller.*preview.*cyberdeck_lease/u) },
    });
    expect(request).toHaveBeenCalledTimes(1);
  });

  it("reports a control-plane failure as its own class, not as a worker outcome", async () => {
    const response = await handleMcpRequest(context({
      request: vi.fn(async () => {
        throw Object.assign(new Error("Broker connection closed"), { code: "BROKER_DISCONNECTED" });
      }) as never,
    }), {
      jsonrpc: "2.0",
      id: "failure",
      method: "tools/call",
      params: {
        name: "cyberdeck_workers_wait",
        arguments: { targets: [{ sessionId: "22222222-2222-4222-8222-222222222222", completionTarget: 1 }] },
      },
    });
    const result = response?.result as { isError: boolean; content: Array<{ text: string }> };
    expect(result.isError).toBe(true);
    expect(JSON.parse(result.content[0]!.text)).toMatchObject({
      failure: { kind: "control-plane", code: "BROKER_DISCONNECTED" },
      workerStateKnown: false,
      guidance: expect.stringContaining("cyberdeck_threads_list"),
      // The identity contract rides along on the same payload: the raw broker code says what the
      // control plane reported, the mapped code and remedy say what this agent should do next.
      error: {
        code: "CYBERDECK_BROKER_UNREACHABLE",
        actorSessionId: ACTOR,
        remedy: expect.any(String),
      },
    });
  });

  it("answers a thread listing while a worker wait is still blocking the same stdio pipe", async () => {
    let releaseWait = () => {};
    const request = vi.fn(async (method: string) => {
      if (method !== "agent.worker.wait") return { view: "status", threads: [], total: 0 };
      await new Promise<void>((resolve) => { releaseWait = resolve; });
      return { timedOut: false, results: [] };
    });
    const input = new PassThrough();
    const output = new PassThrough();
    const responses: Array<Record<string, unknown>> = [];
    output.on("data", (chunk: Buffer) => {
      for (const line of chunk.toString("utf8").split("\n")) {
        if (line.trim() !== "") responses.push(JSON.parse(line) as Record<string, unknown>);
      }
    });
    const served = runMcpServer(context({ request: request as never }), input, output);

    input.write(`${JSON.stringify({
      jsonrpc: "2.0",
      id: "wait",
      method: "tools/call",
      params: {
        name: "cyberdeck_workers_wait",
        arguments: { targets: [{ sessionId: "22222222-2222-4222-8222-222222222222", completionTarget: 1 }] },
      },
    })}\n`);
    input.write(`${JSON.stringify({
      jsonrpc: "2.0",
      id: "list",
      method: "tools/call",
      params: { name: "cyberdeck_threads_list", arguments: {} },
    })}\n`);

    await vi.waitFor(() => expect(responses.map(({ id }) => id)).toContain("list"));
    expect(responses.map(({ id }) => id)).not.toContain("wait");

    releaseWait();
    await vi.waitFor(() => expect(responses.map(({ id }) => id)).toContain("wait"));
    input.end();
    await served;
  });

  it("routes one compact batch-start request without dropping its budget", async () => {
    const request = vi.fn(async () => []);
    const workers = [{
      provider: "codex",
      model: "gpt-5.6-sol",
      effort: "low",
      cwd: "/repo",
      prompt: "Ping",
      name: "sol-ping",
      budget: {
        resource: "weekly",
        allocation: { unit: "percent", amount: 20 },
      },
    }];
    await handleMcpRequest(context({ request: request as never }), {
      jsonrpc: "2.0",
      id: 4,
      method: "tools/call",
      params: { name: "cyberdeck_workers_start", arguments: { workers } },
    });
    expect(request).toHaveBeenCalledWith("agent.worker.startMany", { actorSessionId: ACTOR, workers });
  });

  it("reads the live conversation identity Claude Code exports to the subprocess", () => {
    expect(resolveLaunchConversationId({ CLAUDE_CODE_SESSION_ID: CONVERSATION })).toBe(CONVERSATION);
    expect(resolveLaunchConversationId({ CLAUDE_CODE_SESSION_ID: "  " })).toBeUndefined();
    expect(resolveLaunchConversationId({})).toBeUndefined();
  });

  it("names the unreachable broker on every tool call instead of vanishing", async () => {
    const response = await handleMcpRequest(
      context(undefined, {}, `Cyberdeck broker is unreachable at ${SOCKET}: connect ENOENT`),
      {
        jsonrpc: "2.0",
        id: "unreachable",
        method: "tools/call",
        params: { name: "cyberdeck_threads_list", arguments: {} },
      },
    );
    expect(response).toMatchObject({ result: { isError: true } });
    expect(payload(response)).toMatchObject({
      error: {
        code: "CYBERDECK_BROKER_UNREACHABLE",
        message: expect.stringContaining("connect ENOENT"),
        remedy: expect.stringContaining("cyberdeck up"),
        actorSessionId: ACTOR,
        brokerSocketPath: SOCKET,
      },
    });
  });

  it("still advertises every tool while the broker is unreachable", async () => {
    const response = await handleMcpRequest(context(undefined, {}, "broker down"), {
      jsonrpc: "2.0",
      id: "list",
      method: "tools/list",
    });
    const tools = (response?.result as { tools: Array<{ name: string }> }).tools;
    expect(tools.map(({ name }) => name)).toContain("cyberdeck_diagnose");
    expect(tools.map(({ name }) => name)).toContain("cyberdeck_scout_read");
    expect(tools).toHaveLength(38);
  });

  it("distinguishes an orphaned scope from an unbound actor by code and remedy", async () => {
    const request = vi.fn(async () => {
      throw Object.assign(new Error("Scope fleet is now bound to session other"), {
        code: "ACTOR_BINDING_ORPHANED",
      });
    });
    const response = await handleMcpRequest(context({ request: request as never }), {
      jsonrpc: "2.0",
      id: "orphaned",
      method: "tools/call",
      params: { name: "cyberdeck_threads_list", arguments: {} },
    });
    expect(response).toMatchObject({ result: { isError: true } });
    expect(payload(response)).toMatchObject({
      error: {
        code: "ACTOR_BINDING_ORPHANED",
        remedy: expect.stringContaining("widen this session's authority"),
      },
    });
  });

  it("maps a dropped broker connection to a named unreachable-broker failure", async () => {
    const request = vi.fn(async () => {
      throw Object.assign(new Error("Broker connection closed"), { code: "BROKER_DISCONNECTED" });
    });
    const response = await handleMcpRequest(context({ request: request as never }), {
      jsonrpc: "2.0",
      id: "dropped",
      method: "tools/call",
      params: { name: "cyberdeck_threads_list", arguments: {} },
    });
    expect(payload(response)).toMatchObject({
      error: { code: "CYBERDECK_BROKER_UNREACHABLE" },
    });
  });

  it("reports conversation drift beside a successful result rather than swallowing it", async () => {
    const request = vi.fn(async () => []);
    const response = await handleMcpRequest(
      context({ request: request as never }, { launchConversationId: CONVERSATION }),
      {
        jsonrpc: "2.0",
        id: "drift",
        method: "tools/call",
        params: { name: "cyberdeck_threads_list", arguments: {} },
      },
    );
    // The grant is session-bound, so the call still runs; the drift is reported, not enforced.
    expect(request).toHaveBeenCalledWith("agent.thread.list", { actorSessionId: ACTOR });
    expect(response).not.toMatchObject({ result: { isError: true } });
    expect(payload(response, 1)).toMatchObject({
      cyberdeckWarning: {
        code: "CYBERDECK_CONVERSATION_DRIFTED",
        actorSessionId: ACTOR,
        liveConversationId: CONVERSATION,
      },
    });
  });

  it("omits the drift warning when the conversation still matches the bound session", async () => {
    const request = vi.fn(async () => []);
    const response = await handleMcpRequest(
      context({ request: request as never }, { launchConversationId: ACTOR }),
      {
        jsonrpc: "2.0",
        id: "no-drift",
        method: "tools/call",
        params: { name: "cyberdeck_threads_list", arguments: {} },
      },
    );
    expect((response?.result as { content: unknown[] }).content).toHaveLength(1);
  });

  it("diagnoses a healthy server against the live binding", async () => {
    const request = vi.fn(async () => ({
      actorSessionId: ACTOR,
      status: "bound",
      bound: true,
      familyKey: "fleet",
      familyHolderSessionId: ACTOR,
      capabilities: ["thread.list"],
      remedy: "No action required; this actor holds a live Cyberdeck orchestrator binding.",
    }));
    const response = await handleMcpRequest(context({ request: request as never }), {
      jsonrpc: "2.0",
      id: "diagnose",
      method: "tools/call",
      params: { name: "cyberdeck_diagnose", arguments: {} },
    });
    expect(request).toHaveBeenCalledWith("agent.actor.describe", { actorSessionId: ACTOR });
    expect(payload(response)).toMatchObject({
      status: "healthy",
      actorSessionId: ACTOR,
      broker: { socketPath: SOCKET, reachable: true },
      actor: { status: "bound", familyKey: "fleet" },
      conversation: { matchesActorSession: true },
    });
  });

  it.each(["controlled","detached"])("reports a frozen %s resident without publishing the recovery archive", async attachmentState => {
    const request = vi.fn(async (method: string) => method === "agent.actor.describe" ?
      { actorSessionId: ACTOR, status: "bound", bound: true, familyKey: "resident:strigoi", familyHolderSessionId: ACTOR,
        capabilities: ["worker.start"], remedy: "No action required" } :
      { state: { revision: 369, desired: "enabled", incarnation: 28, activeGeneration: 1,
        activeBinding: { sessionId: ACTOR, resident: { incarnation: 28 } }, continuityReceipts: [{ account: "private proof" }],
        transition: { phase: "adopting", reason: "runtime-recovery", packet: { artifactId: "packet", coverageId: "exact", sha256: "hash" } } },
        runtime: { id: ACTOR, generation: 1, attachmentState, providerInstructions: "private instructions" },
        ownership: "owned", readiness: "held", adoption: "acknowledged" });
    const result = payload(await handleMcpRequest(context({ request: request as never }), {
      jsonrpc:"2.0", id:"held", method:"tools/call", params:{name:"cyberdeck_diagnose", arguments:{}},
    }));
    expect(result).toMatchObject({ status: "resident-held", resident: { phase:"adopting", reason:attachmentState === "controlled" ? "human-controller" : "foreground-receipt-required",
      adoption: "acknowledged", packet: { coverageId:"exact" } } });
    expect(result).toMatchObject({ remedy: expect.stringContaining("new mutation ID") });
    expect(JSON.stringify(result)).not.toMatch(/private|No action required/);
  });

  it("diagnoses an orphaned scope and names the session that now holds it", async () => {
    const request = vi.fn(async () => ({
      actorSessionId: ACTOR,
      status: "orphaned",
      bound: false,
      familyKey: "fleet",
      familyHolderSessionId: "44444444-4444-4444-8444-444444444444",
      remedy: "Scope fleet is now bound to session 44444444-4444-4444-8444-444444444444",
    }));
    const response = await handleMcpRequest(
      context({ request: request as never }, { launchConversationId: CONVERSATION }),
      {
        jsonrpc: "2.0",
        id: "diagnose-orphaned",
        method: "tools/call",
        params: { name: "cyberdeck_diagnose", arguments: {} },
      },
    );
    expect(payload(response)).toMatchObject({
      status: "orphaned",
      conversation: { matchesActorSession: false, launchConversationId: CONVERSATION },
      actor: { familyHolderSessionId: "44444444-4444-4444-8444-444444444444" },
      remedy: expect.stringContaining("44444444-4444-4444-8444-444444444444"),
    });
  });

  it("tells a broker running an older build apart from a broker that is down", async () => {
    const request = vi.fn(async () => {
      throw Object.assign(new Error("Unknown method agent.actor.describe"), {
        code: "METHOD_NOT_FOUND",
      });
    });
    const response = await handleMcpRequest(context({ request: request as never }), {
      jsonrpc: "2.0",
      id: "diagnose-outdated",
      method: "tools/call",
      params: { name: "cyberdeck_diagnose", arguments: {} },
    });
    expect(payload(response)).toMatchObject({
      status: "broker-outdated",
      broker: { reachable: true, outdated: true },
      remedy: expect.stringContaining("restart without a rebuild"),
    });
  });

  it("answers cyberdeck_diagnose even when the broker cannot be reached", async () => {
    const response = await handleMcpRequest(
      context(undefined, {}, `Cyberdeck broker is unreachable at ${SOCKET}: connect ENOENT`),
      {
        jsonrpc: "2.0",
        id: "diagnose-down",
        method: "tools/call",
        params: { name: "cyberdeck_diagnose", arguments: {} },
      },
    );
    expect(response).not.toMatchObject({ result: { isError: true } });
    expect(payload(response)).toMatchObject({
      status: "broker-unreachable",
      broker: { reachable: false, error: expect.stringContaining("connect ENOENT") },
      actor: null,
      remedy: expect.stringContaining("cyberdeck up"),
    });
  });
});
