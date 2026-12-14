import { httpClient, type HttpClient } from "./httpClient";
import { DEFAULT_UPLOAD_LIMITS, type UploadLimits } from "./fileUploadApi";

export interface ProviderModelPricing {
  inputPer1M: number;
  outputPer1M: number;
}

export interface ProviderModelStatus {
  id: string;
  protocol: string;
  local: boolean;
  ready: boolean;
  errorCode?: string | null;
  circuit: "closed" | "open" | "half_open" | string;
  consecutiveFailures: number;
  retryAfterSeconds: number;
  latencyMs?: number | null;
  pricing?: ProviderModelPricing | null;
}

export interface ProviderGatewayStatus {
  autoEnabled: boolean;
  customOriginsAllowed: boolean;
  allowedCustomHosts: readonly string[];
  models: readonly ProviderModelStatus[];
}

export interface ChatRuntimeConfig {
  version: string;
  hasServerKey: boolean;
  hasSearch: boolean;
  defaultModel: string;
  models: readonly string[];
  modelRoutes: Readonly<Record<string, string>>;
  uploadLimits: UploadLimits;
  providers?: ProviderGatewayStatus;
}

function normalizeProviderStatus(value: unknown): ProviderGatewayStatus | undefined {
  if (!value || typeof value !== "object") return undefined;
  const record = value as Record<string, unknown>;
  const rawModels = Array.isArray(record.models) ? record.models : [];
  const models: ProviderModelStatus[] = rawModels
    .filter((item): item is Record<string, unknown> => Boolean(item && typeof item === "object"))
    .filter((item) => typeof item.id === "string" && item.id.length > 0)
    .map((item) => {
      const pricingRaw =
        item.pricing && typeof item.pricing === "object" ? (item.pricing as Record<string, unknown>) : null;
      const pricing =
        pricingRaw && typeof pricingRaw.inputPer1M === "number" && typeof pricingRaw.outputPer1M === "number"
          ? { inputPer1M: pricingRaw.inputPer1M, outputPer1M: pricingRaw.outputPer1M }
          : null;
      return {
        id: String(item.id),
        protocol: typeof item.protocol === "string" ? item.protocol : "unknown",
        local: Boolean(item.local),
        ready: Boolean(item.ready),
        errorCode: typeof item.errorCode === "string" ? item.errorCode : null,
        circuit: typeof item.circuit === "string" ? item.circuit : "closed",
        consecutiveFailures: typeof item.consecutiveFailures === "number" ? item.consecutiveFailures : 0,
        retryAfterSeconds: typeof item.retryAfterSeconds === "number" ? item.retryAfterSeconds : 0,
        latencyMs: typeof item.latencyMs === "number" && Number.isFinite(item.latencyMs) ? item.latencyMs : null,
        pricing,
      };
    });
  return {
    autoEnabled: Boolean(record.autoEnabled),
    customOriginsAllowed: Boolean(record.customOriginsAllowed),
    allowedCustomHosts: Array.isArray(record.allowedCustomHosts)
      ? record.allowedCustomHosts.filter((host): host is string => typeof host === "string")
      : [],
    models,
  };
}

function normalizeUploadLimits(value: unknown): UploadLimits {
  const record = value && typeof value === "object" ? (value as Record<string, unknown>) : {};
  const positive = (input: unknown, fallback: number) =>
    typeof input === "number" && Number.isFinite(input) && input > 0 ? input : fallback;
  return {
    fileMaxBytes: positive(record.fileMaxBytes, DEFAULT_UPLOAD_LIMITS.fileMaxBytes),
    requestMaxBytes: positive(record.requestMaxBytes, DEFAULT_UPLOAD_LIMITS.requestMaxBytes),
    maxFiles: positive(record.maxFiles, DEFAULT_UPLOAD_LIMITS.maxFiles),
  };
}

export async function loadChatRuntimeConfig(client: HttpClient = httpClient): Promise<ChatRuntimeConfig> {
  const value = await client.json<Partial<ChatRuntimeConfig>>("/api/config");
  const models = Array.isArray(value.models) ? value.models.filter((model): model is string => typeof model === "string") : [];
  const providers = normalizeProviderStatus(value.providers);
  return {
    version: typeof value.version === "string" ? value.version : "5.0.0",
    hasServerKey: Boolean(value.hasServerKey),
    hasSearch: Boolean(value.hasSearch),
    defaultModel: typeof value.defaultModel === "string" ? value.defaultModel : models[0] ?? "deepseek-v4-pro",
    models: models.length ? models : ["deepseek-v4-flash", "deepseek-v4-pro"],
    modelRoutes: value.modelRoutes && typeof value.modelRoutes === "object" ? value.modelRoutes : {},
    uploadLimits: normalizeUploadLimits(value.uploadLimits),
    ...(providers ? { providers } : {}),
  };
}
