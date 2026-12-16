import { httpClient, type HttpClient } from "./httpClient";

export interface EvalBaselineCheck {
  metric: string;
  label: string;
  baseline: number;
  current: number;
  delta: number;
  allowed: string;
  status: string;
}

export interface EvalTrendPoint {
  version: string;
  status: string;
  score: number;
  generatedAt: string;
  file: string;
}

export interface EvalDashboardResponse {
  ok: boolean;
  schemaVersion: string;
  generatedAt: string;
  overallStatus: "PASS" | "WARNING" | "FAIL" | "UNAVAILABLE" | string;
  summary: {
    ragRecallAt5: number | null;
    ragMrr: number | null;
    ragLatencyP95Ms: number | null;
    toolPolicyPassRate: number | null;
    injectionBlockRate: number | null;
    injectionBypassRate: number | null;
    agentSuccessRate: number | null;
    reportCount: number;
  };
  baselineCompare: {
    status?: string;
    baseline?: { version?: string; gitSha?: string };
    current?: { version?: string; gitSha?: string };
    checks?: EvalBaselineCheck[];
  } | null;
  suites: {
    offline?: Record<string, unknown> | null;
    agent?: Record<string, unknown> | null;
    security?: Record<string, unknown> | null;
    skill?: Record<string, unknown> | null;
  };
  trends: Record<string, EvalTrendPoint[]>;
  availableReports: string[];
}

export interface LiveRagEvalResult {
  ok: boolean;
  eval: {
    k?: number;
    cases: number;
    hits?: number;
    recallAtK?: number;
    mrr?: number;
  };
}

export async function fetchEvalDashboard(
  client: HttpClient = httpClient,
): Promise<EvalDashboardResponse> {
  return client.json<EvalDashboardResponse>("/api/eval/dashboard");
}

export async function runLiveRagEval(
  cases: Array<{ query: string; expectedKeywords: string[] }>,
  k = 5,
  client: HttpClient = httpClient,
): Promise<LiveRagEvalResult> {
  return client.postJson<LiveRagEvalResult>("/api/rag/eval", { k, cases });
}
