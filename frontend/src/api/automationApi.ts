import { httpClient, type HttpClient } from "./httpClient";
import type { JsonRecord } from "../domain/chat/types";

export const AUTOMATION_TRIGGER_TYPES = ["manual", "schedule", "interval", "event"] as const;
export const AUTOMATION_CONDITION_TYPES = [
  "always",
  "project_changed",
  "media_ready",
  "new_saved_items",
  "url_changed",
  "artifact_created",
] as const;
export const AUTOMATION_ACTION_TYPES = [
  "run_skill",
  "browser_snapshot",
  "browser_check",
  "project_summary",
  "media_process",
  "create_artifact",
  "save_item",
  "export_conversation",
  "export_project",
] as const;

export interface AutomationTrigger {
  type: string;
  cron?: string;
  intervalMinutes?: number;
  event?: string;
}

export interface AutomationCondition {
  type: string;
  target?: string;
}

export interface AutomationAction {
  type: string;
  skillId?: string;
  url?: string;
  artifactType?: string;
}

export interface AutomationRule {
  automationId: string;
  name: string;
  description: string;
  projectId: string;
  enabled: boolean;
  trigger: AutomationTrigger;
  condition: AutomationCondition;
  action: AutomationAction;
  updatedAt?: string;
  lastRunStatus?: string;
}

export interface AutomationTemplate {
  templateId: string;
  name: string;
  description: string;
  automation: Partial<AutomationRule>;
}

export interface AutomationRunRecord {
  runId: string;
  automationId: string;
  automationName?: string;
  status: string;
  startedAt?: string;
  finishedAt?: string;
  durationMs?: number;
  summary?: string;
  error?: string;
}

export interface AutomationSimulationResult {
  ok: boolean;
  wouldRun?: boolean;
  triggerMatched?: boolean;
  conditionMatched?: boolean;
  reason?: string;
  summary?: string;
}

function isRecord(value: unknown): value is JsonRecord {
  return Boolean(value) && typeof value === "object" && !Array.isArray(value);
}

function asString(value: unknown, fallback = ""): string {
  return typeof value === "string" ? value : fallback;
}

export function normalizeAutomationRule(raw: unknown): AutomationRule | null {
  if (!isRecord(raw)) return null;
  const automationId = asString(raw.automationId) || asString(raw.id);
  const name = asString(raw.name);
  if (!automationId || !name) return null;
  const triggerRaw = isRecord(raw.trigger) ? raw.trigger : {};
  const condRaw = isRecord(raw.condition) ? raw.condition : {};
  const actRaw = isRecord(raw.action) ? raw.action : {};
  return {
    automationId,
    name,
    description: asString(raw.description),
    projectId: asString(raw.projectId),
    enabled: raw.enabled !== false,
    trigger: {
      type: asString(triggerRaw.type, "manual"),
      cron: asString(triggerRaw.cron) || undefined,
      intervalMinutes: typeof triggerRaw.intervalMinutes === "number" ? triggerRaw.intervalMinutes : undefined,
      event: asString(triggerRaw.event) || undefined,
    },
    condition: {
      type: asString(condRaw.type, "always"),
      target: asString(condRaw.target) || undefined,
    },
    action: {
      type: asString(actRaw.type, "project_summary"),
      skillId: asString(actRaw.skillId) || undefined,
      url: asString(actRaw.url) || undefined,
      artifactType: asString(actRaw.artifactType) || undefined,
    },
    updatedAt: asString(raw.updatedAt) || undefined,
    lastRunStatus: asString(raw.lastRunStatus) || undefined,
  };
}

export async function listAutomations(client: HttpClient = httpClient): Promise<AutomationRule[]> {
  const body = await client.json<{ automations?: unknown }>("/api/automation");
  if (!Array.isArray(body.automations)) return [];
  return body.automations.flatMap((item) => {
    const norm = normalizeAutomationRule(item);
    return norm ? [norm] : [];
  });
}

export async function listAutomationTemplates(client: HttpClient = httpClient): Promise<AutomationTemplate[]> {
  const body = await client.json<{ templates?: unknown }>("/api/automation/templates");
  if (!Array.isArray(body.templates)) return [];
  return body.templates.flatMap((raw) => {
    if (!isRecord(raw)) return [];
    const templateId = asString(raw.templateId);
    const name = asString(raw.name);
    if (!templateId || !name) return [];
    return [{
      templateId,
      name,
      description: asString(raw.description),
      automation: isRecord(raw.automation) ? (raw.automation as Partial<AutomationRule>) : {},
    }];
  });
}

export async function listAutomationRuns(
  automationId?: string,
  client: HttpClient = httpClient,
): Promise<AutomationRunRecord[]> {
  const body = await client.postJson<{ runs?: unknown }>("/api/automation", {
    action: "list_runs",
    ...(automationId ? { automationId } : {}),
    limit: 30,
  });
  if (!Array.isArray(body.runs)) return [];
  return body.runs.flatMap((raw) => {
    if (!isRecord(raw)) return [];
    const runId = asString(raw.runId) || asString(raw.id);
    if (!runId) return [];
    return [{
      runId,
      automationId: asString(raw.automationId),
      automationName: asString(raw.automationName) || undefined,
      status: asString(raw.status, "unknown"),
      startedAt: asString(raw.startedAt) || undefined,
      finishedAt: asString(raw.finishedAt) || undefined,
      durationMs: typeof raw.durationMs === "number" ? raw.durationMs : undefined,
      summary: asString(raw.summary) || undefined,
      error: asString(raw.error) || undefined,
    }];
  });
}

export async function createAutomationRule(
  input: {
    name: string;
    description?: string;
    projectId?: string;
    trigger: AutomationTrigger;
    condition: AutomationCondition;
    action: AutomationAction;
  },
  client: HttpClient = httpClient,
): Promise<AutomationRule> {
  const body = await client.postJson<{ automation?: unknown }>("/api/automation", {
    action: "create",
    automation: {
      name: input.name,
      description: input.description ?? "",
      projectId: input.projectId ?? "",
      enabled: true,
      trigger: input.trigger,
      condition: input.condition,
      action: input.action,
    },
  });
  const norm = normalizeAutomationRule(body.automation);
  if (!norm) throw new Error("自动化规则创建失败");
  return norm;
}

export async function createAutomationFromTemplate(
  templateId: string,
  projectId = "",
  client: HttpClient = httpClient,
): Promise<AutomationRule> {
  const body = await client.postJson<{ automation?: unknown }>(
    `/api/automation/templates/${encodeURIComponent(templateId)}`,
    { projectId },
  );
  const norm = normalizeAutomationRule(body.automation);
  if (!norm) throw new Error("模板实例化失败");
  return norm;
}

export async function toggleAutomationEnabled(
  automationId: string,
  enabled: boolean,
  client: HttpClient = httpClient,
): Promise<void> {
  await client.postJson("/api/automation", {
    action: enabled ? "enable" : "disable",
    automationId,
  });
}

export async function deleteAutomationRule(
  automationId: string,
  client: HttpClient = httpClient,
): Promise<void> {
  await client.postJson("/api/automation", { action: "delete", automationId });
}

export async function runAutomationNow(
  automationId: string,
  client: HttpClient = httpClient,
): Promise<JsonRecord> {
  return client.postJson<JsonRecord>("/api/automation", { action: "run", automationId });
}

export async function simulateAutomationRule(
  automationId: string,
  client: HttpClient = httpClient,
): Promise<AutomationSimulationResult> {
  return client.postJson<AutomationSimulationResult>("/api/automation", { action: "simulate", automationId });
}

export async function rerunAutomationExecution(
  runId: string,
  client: HttpClient = httpClient,
): Promise<JsonRecord> {
  return client.postJson<JsonRecord>("/api/automation", { action: "rerun", runId });
}
