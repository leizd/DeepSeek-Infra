export interface AgentMessage {
  role: "user" | "assistant" | "system";
  content: string;
  projectId?: string;
}

export interface AgentPlanNode {
  id: "researcher" | "coder" | "reasoner" | "critic" | string;
  task: string;
  depends_on?: string[];
}

export interface CreateAgentRunInput {
  messages: AgentMessage[];
  model?: string;
  agentPreset?: "full" | "auto" | "plan" | "code" | "research" | "reason" | "critic" | "leader";
  confirmPlan?: boolean;
  conversationId?: string;
  messageId?: string;
  extraPayload?: Record<string, unknown>;
}

export interface AgentRunSnapshot {
  runId: string;
  status: "created" | "planning" | "awaiting_plan" | "running" | "done" | "failed" | "cancelled" | "orphaned" | string;
  nextIndex: number;
  plan: AgentPlanNode[];
  finalAnswer: string;
  diagnostics: Record<string, unknown>;
}

export interface AgentRunActionResponse {
  runId?: string;
  started?: boolean;
  cancelled?: boolean;
  run: AgentRunSnapshot;
}

export interface DurableStreamEvent {
  index: number;
  type: string;
  phase?: string;
  status?: string;
  text?: string;
  [key: string]: unknown;
}

export interface DurableAgentClientOptions {
  baseUrl: string;
  bearerToken?: string;
  fetchImpl?: typeof fetch;
}
