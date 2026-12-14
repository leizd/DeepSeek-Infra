// @vitest-environment jsdom

import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type {
  A2aDelegateResponse,
  A2aPeersResponse,
  ExternalMcpToolsResponse,
  LocalA2aAgentsResponse,
  McpInteropResponse,
} from "../../api/interopApi";

const overlayMock = vi.hoisted(() => ({
  activeOverlay: "interop" as string | null,
  closeOverlay: vi.fn(),
  openOverlay: vi.fn(),
}));

const apiMocks = vi.hoisted(() => ({
  fetchMcpInterop: vi.fn<() => Promise<McpInteropResponse>>(),
  fetchExternalMcpTools: vi.fn<() => Promise<ExternalMcpToolsResponse>>(),
  fetchA2aPeers: vi.fn<() => Promise<A2aPeersResponse>>(),
  fetchLocalA2aAgents: vi.fn<() => Promise<LocalA2aAgentsResponse>>(),
  delegateA2aPeer: vi.fn(),
  fetchA2aPeerTask: vi.fn(),
  cancelA2aPeerTask: vi.fn(),
}));

vi.mock("../../contexts/OverlayContext", () => ({
  useOverlay: () => ({
    get activeOverlay() {
      return overlayMock.activeOverlay;
    },
    closeOverlay: overlayMock.closeOverlay,
    openOverlay: overlayMock.openOverlay,
  }),
}));

vi.mock("../../api/interopApi", () => ({
  fetchMcpInterop: () => apiMocks.fetchMcpInterop(),
  fetchExternalMcpTools: () => apiMocks.fetchExternalMcpTools(),
  fetchA2aPeers: () => apiMocks.fetchA2aPeers(),
  fetchLocalA2aAgents: () => apiMocks.fetchLocalA2aAgents(),
  delegateA2aPeer: (...args: unknown[]) => apiMocks.delegateA2aPeer(...args),
  fetchA2aPeerTask: (...args: unknown[]) => apiMocks.fetchA2aPeerTask(...args),
  cancelA2aPeerTask: (...args: unknown[]) => apiMocks.cancelA2aPeerTask(...args),
}));

import { InteropDrawer } from "./InteropDrawer";

const SAMPLE_INTEROP: McpInteropResponse = {
  ok: true,
  mcp: {
    endpoint: "/mcp",
    methods: ["POST", "DELETE"],
    protocolVersions: ["2024-11-05", "2025-06-18", "2026-07-28"],
    oauth: {
      enabled: true,
      configured: true,
      resource: "https://gateway.local/mcp",
      issuer: "https://idp.local",
      metadataPaths: ["/.well-known/oauth-protected-resource/mcp", "/.well-known/oauth-protected-resource"],
      requiredScopes: ["mcp:read"],
      writeScope: "mcp:write",
      statelessScope: "mcp:stateless",
      scopesSupported: ["mcp:read", "mcp:write", "mcp:stateless"],
      cacheTtlSeconds: 60,
      cacheEntries: 2,
    },
    stateless: {
      configured: true,
      url: "http://127.0.0.1:8787/mcp",
      resourceTemplates: ["stateless://tasks/{taskId}", "stateless://tasks/{taskId}/logs"],
      cachedTools: ["mcp__stateless__start_test_run"],
    },
    elicitation: {
      continuationKeyConfigured: true,
      interactiveToolApproval: true,
      guidedTools: ["mcp__stateless__summarize_task_logs", "mcp__stateless__run_guided_test"],
    },
    sampling: {
      logSummaryEnabled: true,
    },
  },
  a2a: {
    enabled: true,
    protocolVersions: ["0.3.0", "1.0"],
    discoveryPaths: ["/.well-known/agent-card.json", "/.well-known/agent.json", "/a2a/agents"],
    v1Methods: ["SendMessage", "SendStreamingMessage", "GetTask", "CancelTask", "ListTasks", "GetExtendedAgentCard"],
    externalPeers: {
      enabled: true,
      peerCount: 1,
      peers: ["langgraph"],
      bridgedTools: ["a2a__langgraph"],
    },
  },
};

const SAMPLE_EXTERNAL_TOOLS: ExternalMcpToolsResponse = {
  ok: true,
  servers: [
    {
      name: "stateless",
      url: "http://127.0.0.1:8787/mcp",
      available: true,
      status: "ok",
      timeoutSeconds: 30,
      consecutiveFailures: 0,
      failureCount: 0,
      timeoutCount: 0,
      callCount: 4,
      lastError: "",
      lastErrorType: "",
      lastRefreshAt: "2026-12-14T10:00:00Z",
      lastSuccessAt: "2026-12-14T10:00:00Z",
      lastCallAt: "",
      lastLatencyMs: 12,
      lastRetryCount: 0,
      circuitOpenSeconds: 0,
    },
  ],
  tools: [
    {
      server: "stateless",
      tool: "start_test_run",
      bridgedName: "mcp__stateless__start_test_run",
      risk: "medium",
      network: false,
      filesystem: true,
      requiresApproval: true,
    },
  ],
};

const SAMPLE_PEERS: A2aPeersResponse = {
  ok: true,
  peers: [
    {
      name: "langgraph",
      bridgedTool: "a2a__langgraph",
      url: "http://127.0.0.1:9101",
      rpcUrl: "http://127.0.0.1:9101/a2a",
      protocolVersion: "1.0",
      streaming: true,
      available: true,
      status: "ok",
      skills: [{ id: "graph.run", name: "Graph Runner" }],
      card: null,
      lastError: "",
      lastLatencyMs: 18,
      lastRefreshAt: "2026-12-14T10:00:00Z",
      circuitOpenSeconds: 0,
    },
  ],
};

const SAMPLE_LOCAL_AGENTS: LocalA2aAgentsResponse = {
  ok: true,
  agents: [
    {
      name: "DeepSeek Orchestrator",
      description: "Multi-agent coordinator",
      url: "http://127.0.0.1:8000/a2a/agents/orchestrator",
      capabilities: { streaming: true },
    },
  ],
};

function renderDrawer() {
  const queryClient = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  return render(
    <QueryClientProvider client={queryClient}>
      <InteropDrawer />
    </QueryClientProvider>,
  );
}

beforeEach(() => {
  overlayMock.activeOverlay = "interop";
  overlayMock.closeOverlay.mockReset();
  overlayMock.openOverlay.mockReset();
  apiMocks.fetchMcpInterop.mockResolvedValue(SAMPLE_INTEROP);
  apiMocks.fetchExternalMcpTools.mockResolvedValue(SAMPLE_EXTERNAL_TOOLS);
  apiMocks.fetchA2aPeers.mockResolvedValue(SAMPLE_PEERS);
  apiMocks.fetchLocalA2aAgents.mockResolvedValue(SAMPLE_LOCAL_AGENTS);
  apiMocks.delegateA2aPeer.mockReset();
  apiMocks.fetchA2aPeerTask.mockReset();
  apiMocks.cancelA2aPeerTask.mockReset();
});

afterEach(() => {
  cleanup();
  vi.clearAllMocks();
});

describe("InteropDrawer", () => {
  it("does not render or query backend when overlay is inactive", () => {
    overlayMock.activeOverlay = null;
    renderDrawer();
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(apiMocks.fetchMcpInterop).not.toHaveBeenCalled();
    expect(apiMocks.fetchA2aPeers).not.toHaveBeenCalled();
  });

  it("renders MCP OAuth 2.1, Stateless templates, Elicitation tools, and external bridged tools", async () => {
    renderDrawer();

    expect(await screen.findByText("https://idp.local")).toBeTruthy();
    expect(screen.getByText("mcp__stateless__run_guided_test")).toBeTruthy();
    expect(screen.getByText("stateless://tasks/{taskId}/logs")).toBeTruthy();
    expect(screen.getByText("mcp__stateless__start_test_run")).toBeTruthy();
    expect(screen.getByText("需审批")).toBeTruthy();
    expect(screen.getByText("1/1")).toBeTruthy();
  });

  it("supports keyboard tab navigation, closes on Escape, and launches peer delegation from A2A tab", async () => {
    renderDrawer();
    await screen.findByText("https://idp.local");

    const mcpTab = screen.getByRole("tab", { name: "MCP 协议栈" });
    fireEvent.keyDown(mcpTab, { key: "ArrowRight" });

    expect(await screen.findByText("DeepSeek Orchestrator")).toBeTruthy();
    expect(screen.getByText("Graph Runner")).toBeTruthy();
    expect(screen.getByText("ListTasks")).toBeTruthy();

    fireEvent.click(screen.getByRole("button", { name: "发起委派测试" }));
    expect(screen.getByRole("tab", { name: "任务委派测试" }).getAttribute("aria-selected")).toBe("true");

    fireEvent.keyDown(window, { key: "Escape" });
    expect(overlayMock.closeOverlay).toHaveBeenCalledTimes(1);
  });

  it("validates JSON data, delegates to external peer, shows sanitization notice, and inspects/cancels remote task", async () => {
    const delegateReply: A2aDelegateResponse = {
      ok: true,
      peer: "langgraph",
      protocolVersion: "1.0",
      taskId: "task-99",
      contextId: "ctx-alpha",
      state: "completed",
      answer: "Peer verification succeeded.",
      sanitized: true,
      redactionCount: 2,
      artifacts: [],
      eventsCount: 3,
      latencyMs: 42,
    };
    apiMocks.delegateA2aPeer.mockResolvedValue(delegateReply);
    apiMocks.fetchA2aPeerTask.mockResolvedValue({
      ok: true,
      peer: "langgraph",
      task: { id: "task-99", status: { state: "TASK_STATE_COMPLETED" } },
    });
    apiMocks.cancelA2aPeerTask.mockResolvedValue({
      ok: true,
      peer: "langgraph",
      task: { id: "task-99", status: { state: "TASK_STATE_CANCELED" } },
    });

    renderDrawer();
    await screen.findByText("https://idp.local");

    fireEvent.click(screen.getByRole("tab", { name: "任务委派测试" }));

    const promptInput = screen.getByLabelText("委派任务指令");
    const dataInput = screen.getByLabelText("结构化 JSON data 负载");

    fireEvent.change(promptInput, { target: { value: "Verify graph workflow" } });
    fireEvent.change(dataInput, { target: { value: "{invalid json" } });
    fireEvent.click(screen.getByRole("button", { name: "发起 A2A 委派" }));

    expect(await screen.findByRole("alert")).toBeTruthy();
    expect(apiMocks.delegateA2aPeer).not.toHaveBeenCalled();

    fireEvent.change(dataInput, { target: { value: '{"suite":"smoke"}' } });
    fireEvent.click(screen.getByRole("checkbox"));
    fireEvent.click(screen.getByRole("button", { name: "发起 A2A 委派" }));

    await waitFor(() => {
      expect(apiMocks.delegateA2aPeer).toHaveBeenCalledWith("langgraph", {
        text: "Verify graph workflow",
        contextId: undefined,
        data: { suite: "smoke" },
        stream: true,
      });
    });

    expect(await screen.findByText("Peer verification succeeded.")).toBeTruthy();
    expect(screen.getByText(/共净化 2 处/)).toBeTruthy();

    fireEvent.click(screen.getByRole("button", { name: "复用上次 contextId" }));
    expect((screen.getByLabelText(/会话上下文 ID/) as HTMLInputElement).value).toBe("ctx-alpha");

    fireEvent.click(screen.getByRole("button", { name: "查询远端状态" }));
    expect(await screen.findByText(/TASK_STATE_COMPLETED/)).toBeTruthy();

    fireEvent.click(screen.getByRole("button", { name: "取消远端任务" }));
    expect(await screen.findByText(/TASK_STATE_CANCELED/)).toBeTruthy();
  });

  it("renders helpful error and empty states when backend fails or no peers exist", async () => {
    apiMocks.fetchMcpInterop.mockRejectedValueOnce(new Error("Gateway unreachable"));
    apiMocks.fetchA2aPeers.mockResolvedValue({ ok: true, peers: [] });
    apiMocks.fetchExternalMcpTools.mockResolvedValue({ ok: true, servers: [], tools: [] });

    renderDrawer();
    expect(await screen.findByText(/Gateway unreachable/)).toBeTruthy();

    fireEvent.click(screen.getByRole("tab", { name: "A2A 联邦节点" }));
    expect(await screen.findByText("当前未配置外部 A2A 联邦节点。")).toBeTruthy();
  });
});
