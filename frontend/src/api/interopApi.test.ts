import { describe, expect, it, vi } from "vitest";

import { HttpClient } from "./httpClient";
import {
  cancelA2aPeerTask,
  delegateA2aPeer,
  fetchA2aPeers,
  fetchA2aPeerTask,
  fetchExternalMcpTools,
  fetchLocalA2aAgents,
  fetchMcpInterop,
} from "./interopApi";

function mockJsonResponse(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "Content-Type": "application/json" },
  });
}

describe("interopApi", () => {
  it("fetches MCP interop diagnostics, external MCP tools, and A2A peers", async () => {
    const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = String(input);
      if (url === "/api/mcp/interop") {
        return mockJsonResponse({ ok: true, mcp: { endpoint: "/mcp" }, a2a: { enabled: true } });
      }
      if (url === "/api/mcp/external/tools") {
        return mockJsonResponse({ ok: true, servers: [], tools: [] });
      }
      if (url === "/api/a2a/peers") {
        return mockJsonResponse({ ok: true, peers: [] });
      }
      if (url === "/a2a/agents") {
        const headers = new Headers(init?.headers);
        expect(headers.get("A2A-Version")).toBe("1.0");
        return mockJsonResponse({ ok: true, agents: [] });
      }
      return mockJsonResponse({ error: "unexpected" }, 404);
    });
    const client = new HttpClient({ fetchImpl: fetchMock });

    await expect(fetchMcpInterop(client)).resolves.toMatchObject({ ok: true });
    await expect(fetchExternalMcpTools(client)).resolves.toMatchObject({ ok: true, servers: [] });
    await expect(fetchA2aPeers(client)).resolves.toMatchObject({ ok: true, peers: [] });
    await expect(fetchLocalA2aAgents(client)).resolves.toMatchObject({ ok: true, agents: [] });
  });

  it("encodes peer/task segments and serializes optional delegate fields cleanly", async () => {
    const requests: Array<{ url: string; method?: string; body?: string }> = [];
    const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      requests.push({
        url: String(input),
        method: init?.method,
        body: typeof init?.body === "string" ? init.body : undefined,
      });
      return mockJsonResponse({
        ok: true,
        peer: "langgraph/prod",
        taskId: "task/1",
        task: { id: "task/1", status: { state: "TASK_STATE_COMPLETED" } },
      });
    });
    const client = new HttpClient({ fetchImpl: fetchMock });

    await delegateA2aPeer(
      "langgraph/prod",
      {
        text: "Run audit",
        contextId: "  ctx-42  ",
        data: { suite: "smoke" },
        stream: true,
      },
      client,
    );
    await fetchA2aPeerTask("langgraph/prod", "task/1", client);
    await cancelA2aPeerTask("langgraph/prod", "task/1", client);

    expect(requests[0].url).toBe("/api/a2a/peers/langgraph%2Fprod/delegate");
    expect(requests[0].method).toBe("POST");
    expect(JSON.parse(requests[0].body ?? "{}")).toEqual({
      text: "Run audit",
      contextId: "ctx-42",
      data: { suite: "smoke" },
      stream: true,
    });
    expect(requests[1].url).toBe("/api/a2a/peers/langgraph%2Fprod/tasks/task%2F1");
    expect(requests[2].url).toBe("/api/a2a/peers/langgraph%2Fprod/tasks/task%2F1/cancel");
    expect(requests[2].method).toBe("POST");
  });
});
