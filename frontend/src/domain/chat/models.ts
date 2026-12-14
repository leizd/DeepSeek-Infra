export const AUTO_EDGE_MODEL = "edge/auto";
export const AUTO_ROUTE_MODEL = "route/auto";

const PROVIDER_PREFIXES = ["openai/", "anthropic/", "gemini/", "deepseek/", "vllm/", "ollama/"] as const;

export function isLocalChatModel(model: string | undefined): boolean {
  return model?.startsWith("llama/") ?? false;
}

export function isLoopbackProviderModel(model: string | undefined): boolean {
  if (!model) return false;
  return model.startsWith("llama/") || model.startsWith("vllm/") || model.startsWith("ollama/");
}

export function isProviderGatewayModel(model: string | undefined): boolean {
  if (!model) return false;
  return model === AUTO_ROUTE_MODEL || PROVIDER_PREFIXES.some((prefix) => model.startsWith(prefix));
}

export function isServerManagedModel(model: string | undefined): boolean {
  return isLocalChatModel(model) || isProviderGatewayModel(model);
}

export function usesLocalChat(model: string, cloudAvailable: boolean): boolean {
  return isLocalChatModel(model) || (model === AUTO_EDGE_MODEL && !cloudAvailable);
}

export function formatModelLabel(model: string): string {
  if (model === AUTO_EDGE_MODEL) return "端云自动";
  if (model === AUTO_ROUTE_MODEL) return "智能路由 · 自动";
  if (isLocalChatModel(model)) return "本地 · " + model.slice("llama/".length);
  if (model.startsWith("openai/")) return "OpenAI · " + model.slice("openai/".length);
  if (model.startsWith("anthropic/")) return "Anthropic · " + model.slice("anthropic/".length);
  if (model.startsWith("gemini/")) return "Gemini · " + model.slice("gemini/".length);
  if (model.startsWith("vllm/")) return "vLLM · " + model.slice("vllm/".length);
  if (model.startsWith("ollama/")) return "Ollama · " + model.slice("ollama/".length);
  if (model.startsWith("deepseek/")) return "DeepSeek · " + model.slice("deepseek/".length);
  if (model.includes("flash")) return "DeepSeek V4 Flash";
  if (model.includes("pro")) return "DeepSeek V4 Pro";
  return model;
}
