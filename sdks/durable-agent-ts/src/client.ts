import type {
  AgentPlanNode,
  AgentRunActionResponse,
  AgentRunSnapshot,
  CreateAgentRunInput,
  DurableAgentClientOptions,
  DurableStreamEvent,
} from "./types.ts";

export class DurableAgentApiError extends Error {
  readonly status: number;
  readonly code: string;
  readonly payload: unknown;

  constructor(status: number, code: string, message: string, payload?: unknown) {
    super(code ? `HTTP ${status} (${code}): ${message}` : `HTTP ${status}: ${message}`);
    this.name = "DurableAgentApiError";
    this.status = status;
    this.code = code;
    this.payload = payload;
  }
}

export function validatePlanDag(plan: readonly AgentPlanNode[]): void {
  if (!plan.length) {
    throw new Error("Agent plan must contain at least one node");
  }
  const byId = new Map<string, AgentPlanNode>();
  for (const node of plan) {
    if (!node.id.trim() || !node.task.trim()) {
      throw new Error("Every plan node requires non-empty id and task");
    }
    if (byId.has(node.id)) {
      throw new Error(`Duplicate plan node id: ${node.id}`);
    }
    byId.set(node.id, node);
  }
  for (const node of plan) {
    for (const dep of node.depends_on ?? []) {
      if (!byId.has(dep)) {
        throw new Error(`Node ${node.id} depends on unknown node ${dep}`);
      }
    }
  }
  const ready = new Set<string>();
  for (let i = 0; i < plan.length; i++) {
    let progressed = false;
    for (const node of plan) {
      if (ready.has(node.id)) continue;
      if ((node.depends_on ?? []).every((dep) => ready.has(dep))) {
        ready.add(node.id);
        progressed = true;
      }
    }
    if (ready.size === plan.length) return;
    if (!progressed) break;
  }
  throw new Error("Agent plan dependency cycle detected");
}

export class AgentDagBuilder {
  private readonly nodes: AgentPlanNode[] = [];

  node(id: AgentPlanNode["id"], task: string, dependsOn?: string[]): this {
    this.nodes.push({
      id,
      task,
      ...(dependsOn?.length ? { depends_on: [...dependsOn] } : {}),
    });
    return this;
  }

  build(): AgentPlanNode[] {
    validatePlanDag(this.nodes);
    return this.nodes.map((n) => ({
      ...n,
      ...(n.depends_on ? { depends_on: [...n.depends_on] } : {}),
    }));
  }
}

export class DurableAgentClient {
  private readonly baseUrl: string;
  private readonly bearerToken: string;
  private readonly fetchImpl: typeof fetch;

  constructor(options: DurableAgentClientOptions) {
    const trimmed = options.baseUrl.trim().replace(/\/+$/, "");
    let parsed: URL;
    try {
      parsed = new URL(trimmed);
    } catch {
      throw new Error("baseUrl must be a valid http(s) URL");
    }
    if (parsed.protocol !== "http:" && parsed.protocol !== "https:") {
      throw new Error("baseUrl must use http or https protocol");
    }
    this.baseUrl = trimmed;
    this.bearerToken = (options.bearerToken ?? "").trim();
    this.fetchImpl = options.fetchImpl ?? globalThis.fetch;
  }

  async createRun(input: CreateAgentRunInput): Promise<AgentRunActionResponse> {
    if (!input.messages.length) {
      throw new Error("At least one message is required");
    }
    return this.requestJson<AgentRunActionResponse>("POST", "/api/agent-runs", {
      payload: {
        messages: input.messages,
        agentMode: true,
        ...(input.model ? { model: input.model } : {}),
        ...(input.extraPayload ?? {}),
      },
      agentPreset: input.agentPreset ?? "full",
      confirmPlan: Boolean(input.confirmPlan),
      conversationId: input.conversationId ?? "",
      messageId: input.messageId ?? "",
    });
  }

  async getRun(runId: string): Promise<AgentRunSnapshot> {
    const body = await this.requestJson<{ run: AgentRunSnapshot }>(
      "GET",
      `/api/agent-runs/${encodeURIComponent(runId)}`,
    );
    return body.run;
  }

  async confirmPlan(runId: string, plan?: AgentPlanNode[]): Promise<AgentRunActionResponse> {
    if (plan) validatePlanDag(plan);
    return this.requestJson<AgentRunActionResponse>(
      "POST",
      `/api/agent-runs/${encodeURIComponent(runId)}/plan`,
      { payload: {}, ...(plan ? { plan } : {}) },
    );
  }

  async rerunNode(
    runId: string,
    agentId: string,
    options: { resynthesize?: boolean; executionEpoch?: number } = {},
  ): Promise<AgentRunActionResponse> {
    return this.requestJson<AgentRunActionResponse>(
      "POST",
      `/api/agent-runs/${encodeURIComponent(runId)}/rerun`,
      {
        payload: {},
        agentId,
        resynthesize: options.resynthesize !== false,
        ...(options.executionEpoch ? { executionEpoch: options.executionEpoch } : {}),
      },
    );
  }

  async resumeRun(runId: string, executionEpoch?: number): Promise<AgentRunActionResponse> {
    return this.requestJson<AgentRunActionResponse>(
      "POST",
      `/api/agent-runs/${encodeURIComponent(runId)}/resume`,
      {
        payload: {},
        ...(executionEpoch ? { executionEpoch } : {}),
      },
    );
  }

  async cancelRun(runId: string): Promise<AgentRunActionResponse> {
    return this.requestJson<AgentRunActionResponse>(
      "POST",
      `/api/agent-runs/${encodeURIComponent(runId)}/cancel`,
      {},
    );
  }

  async *streamEvents(
    runId: string,
    options: { after?: number; signal?: AbortSignal } = {},
  ): AsyncGenerator<DurableStreamEvent, void, void> {
    const after = Number.isFinite(options.after) ? Math.trunc(options.after!) : -1;
    const response = await this.fetchImpl(
      `${this.baseUrl}/api/agent-runs/${encodeURIComponent(runId)}/stream?after=${after}`,
      {
        method: "GET",
        headers: this.headers({ Accept: "text/event-stream" }),
        signal: options.signal,
      },
    );
    if (!response.ok) {
      throw await this.parseError(response);
    }
    if (!response.body) return;

    const reader = response.body.getReader();
    const decoder = new TextDecoder();
    let buffer = "";
    try {
      while (true) {
        const { done, value } = await reader.read();
        if (done) break;
        buffer += decoder.decode(value, { stream: true });
        const lines = buffer.split(/\r?\n/);
        buffer = lines.pop() ?? "";
        for (const rawLine of lines) {
          const line = rawLine.trim();
          if (!line.startsWith("data:")) continue;
          const payload = line.slice(5).trim();
          if (!payload || payload === "[DONE]") continue;
          try {
            yield JSON.parse(payload) as DurableStreamEvent;
          } catch {
            // Skip malformed heartbeat frames.
          }
        }
      }
    } finally {
      reader.releaseLock();
    }
  }

  async fetchMemoryGraph(scope = ""): Promise<Record<string, unknown>> {
    const qs = scope ? `?scope=${encodeURIComponent(scope)}` : "";
    return this.requestJson("GET", `/api/memory/graph${qs}`);
  }

  async fetchEvalDashboard(): Promise<Record<string, unknown>> {
    return this.requestJson("GET", "/api/eval/dashboard");
  }

  async fetchFederationTopology(): Promise<Record<string, unknown>> {
    return this.requestJson("GET", "/api/workspace/federation/topology");
  }

  private headers(extra: Record<string, string> = {}): Record<string, string> {
    return {
      Accept: "application/json",
      ...(this.bearerToken ? { Authorization: `Bearer ${this.bearerToken}` } : {}),
      ...extra,
    };
  }

  private async requestJson<T>(method: string, path: string, body?: unknown): Promise<T> {
    const response = await this.fetchImpl(`${this.baseUrl}${path}`, {
      method,
      headers: this.headers(body !== undefined ? { "Content-Type": "application/json" } : {}),
      body: body !== undefined ? JSON.stringify(body) : undefined,
    });
    if (!response.ok) {
      throw await this.parseError(response);
    }
    return (await response.json()) as T;
  }

  private async parseError(response: Response): Promise<DurableAgentApiError> {
    let payload: unknown = null;
    let code = "";
    let message = response.statusText || "Request failed";
    try {
      payload = await response.json();
      if (payload && typeof payload === "object") {
        const rec = payload as Record<string, unknown>;
        if (typeof rec.code === "string") code = rec.code;
        if (typeof rec.error === "string") message = rec.error;
      }
    } catch {
      // Non-JSON response body
    }
    return new DurableAgentApiError(response.status, code, message, payload);
  }
}
