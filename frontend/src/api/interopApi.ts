import { HttpClient, httpClient } from "./httpClient";

export interface McpInteropOAuthSummary {
  enabled: boolean;
  configured: boolean;
  resource?: string;
  issuer?: string;
  metadataPaths: string[];
  requiredScopes?: string[];
  writeScope?: string | null;
  statelessScope?: string | null;
  scopesSupported?: string[];
  cacheTtlSeconds?: number;
  cacheEntries?: number;
  error?: string;
}

export interface McpInteropStatelessSummary {
  configured: boolean;
  url?: string | null;
  resourceTemplates: string[];
  cachedTools: string[];
}

export interface McpInteropElicitationSummary {
  continuationKeyConfigured: boolean;
  interactiveToolApproval: boolean;
  guidedTools: string[];
}

export interface McpInteropSamplingSummary {
  logSummaryEnabled: boolean;
}

export interface A2aExternalPeersSummary {
  enabled: boolean;
  peerCount: number;
  peers: string[];
  bridgedTools: string[];
}

export interface McpInteropResponse {
  ok: boolean;
  mcp: {
    endpoint: string;
    methods: string[];
    protocolVersions: string[];
    oauth: McpInteropOAuthSummary;
    stateless: McpInteropStatelessSummary;
    elicitation: McpInteropElicitationSummary;
    sampling: McpInteropSamplingSummary;
  };
  a2a: {
    enabled: boolean;
    protocolVersions: string[];
    discoveryPaths: string[];
    v1Methods: string[];
    externalPeers: A2aExternalPeersSummary;
  };
}

export interface ExternalMcpServerHealth {
  name: string;
  url: string;
  available: boolean;
  status: string;
  timeoutSeconds: number;
  consecutiveFailures: number;
  failureCount: number;
  timeoutCount: number;
  callCount: number;
  lastError: string;
  lastErrorType: string;
  lastRefreshAt: string;
  lastSuccessAt: string;
  lastCallAt: string;
  lastLatencyMs: number;
  lastRetryCount: number;
  circuitOpenSeconds: number;
}

export interface ExternalMcpToolItem {
  server: string;
  tool: string;
  bridgedName: string;
  risk: string;
  network: boolean;
  filesystem: boolean;
  requiresApproval: boolean;
}

export interface ExternalMcpToolsResponse {
  ok: boolean;
  servers: ExternalMcpServerHealth[];
  tools: ExternalMcpToolItem[];
}

export interface A2aSkillSummary {
  id?: string;
  name?: string;
  description?: string;
  tags?: string[];
}

export interface A2aPeerSummary {
  name: string;
  bridgedTool: string;
  url: string;
  rpcUrl: string;
  protocolVersion: string;
  streaming: boolean;
  available: boolean;
  status: string;
  skills: A2aSkillSummary[];
  card?: Record<string, unknown> | null;
  lastError: string;
  lastLatencyMs: number;
  lastRefreshAt: string;
  circuitOpenSeconds: number;
}

export interface A2aPeersResponse {
  ok: boolean;
  peers: A2aPeerSummary[];
}

export interface LocalA2aAgentCard {
  name: string;
  description?: string;
  url?: string;
  version?: string;
  protocolVersion?: string;
  capabilities?: {
    streaming?: boolean;
    pushNotifications?: boolean;
    stateTransitionHistory?: boolean;
  };
  skills?: A2aSkillSummary[];
}

export interface LocalA2aAgentsResponse {
  ok: boolean;
  agents: LocalA2aAgentCard[];
}

export interface A2aDelegateRequest {
  text: string;
  contextId?: string;
  data?: Record<string, unknown> | unknown[];
  stream?: boolean;
}

export interface A2aDelegateResponse {
  ok: boolean;
  peer: string;
  protocolVersion: string;
  taskId: string;
  contextId: string;
  state: string;
  answer: string;
  sanitized: boolean;
  redactionCount: number;
  artifacts: unknown[];
  eventsCount: number;
  latencyMs: number;
}

export interface A2aPeerTaskResponse {
  ok: boolean;
  peer: string;
  task: Record<string, unknown>;
}

export function fetchMcpInterop(client: HttpClient = httpClient): Promise<McpInteropResponse> {
  return client.json<McpInteropResponse>("/api/mcp/interop");
}

export function fetchExternalMcpTools(client: HttpClient = httpClient): Promise<ExternalMcpToolsResponse> {
  return client.json<ExternalMcpToolsResponse>("/api/mcp/external/tools");
}

export function fetchA2aPeers(client: HttpClient = httpClient): Promise<A2aPeersResponse> {
  return client.json<A2aPeersResponse>("/api/a2a/peers");
}

export function fetchLocalA2aAgents(client: HttpClient = httpClient): Promise<LocalA2aAgentsResponse> {
  return client.json<LocalA2aAgentsResponse>("/a2a/agents", {
    headers: { "A2A-Version": "1.0" },
  });
}

export function delegateA2aPeer(
  peerName: string,
  request: A2aDelegateRequest,
  client: HttpClient = httpClient,
): Promise<A2aDelegateResponse> {
  const payload: Record<string, unknown> = {
    text: request.text,
    stream: Boolean(request.stream),
  };
  const trimmedContext = request.contextId?.trim();
  if (trimmedContext) payload.contextId = trimmedContext;
  if (request.data !== undefined) payload.data = request.data;
  return client.postJson<A2aDelegateResponse>(
    `/api/a2a/peers/${encodeURIComponent(peerName)}/delegate`,
    payload,
  );
}

export function fetchA2aPeerTask(
  peerName: string,
  taskId: string,
  client: HttpClient = httpClient,
): Promise<A2aPeerTaskResponse> {
  return client.json<A2aPeerTaskResponse>(
    `/api/a2a/peers/${encodeURIComponent(peerName)}/tasks/${encodeURIComponent(taskId)}`,
  );
}

export function cancelA2aPeerTask(
  peerName: string,
  taskId: string,
  client: HttpClient = httpClient,
): Promise<A2aPeerTaskResponse> {
  return client.postJson<A2aPeerTaskResponse>(
    `/api/a2a/peers/${encodeURIComponent(peerName)}/tasks/${encodeURIComponent(taskId)}/cancel`,
    {},
  );
}
