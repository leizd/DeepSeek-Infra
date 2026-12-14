import { describe, expect, it, vi } from "vitest";

import { loadChatRuntimeConfig } from "./chatApi";
import type { HttpClient } from "./httpClient";
import {
  AUTO_ROUTE_MODEL,
  formatModelLabel,
  isLoopbackProviderModel,
  isProviderGatewayModel,
  isServerManagedModel,
} from "../domain/chat/models";

describe("loadChatRuntimeConfig and provider model helpers", () => {
  it("normalizes runtime provider status alongside models", async () => {
    const client = {
      json: vi.fn().mockResolvedValue({
        version: "5.0.0",
        hasServerKey: false,
        hasSearch: false,
        defaultModel: "deepseek-v4-pro",
        models: ["deepseek-v4-pro", "deepseek-v4-flash", "llama/fast", "openai/gpt-5", "route/auto"],
        providers: {
          autoEnabled: true,
          customOriginsAllowed: false,
          allowedCustomHosts: ["proxy.example.com"],
          models: [
            {
              id: "openai/gpt-5",
              protocol: "openai_responses",
              local: false,
              ready: true,
              circuit: "closed",
              consecutiveFailures: 0,
              retryAfterSeconds: 0,
              latencyMs: 312.4,
              pricing: { inputPer1M: 2, outputPer1M: 6 },
            },
          ],
        },
      }),
    } as unknown as HttpClient;

    const config = await loadChatRuntimeConfig(client);
    expect(config.models).toContain("openai/gpt-5");
    expect(config.models).toContain(AUTO_ROUTE_MODEL);
    expect(config.providers?.autoEnabled).toBe(true);
    expect(config.providers?.models[0]).toMatchObject({
      id: "openai/gpt-5",
      ready: true,
      circuit: "closed",
      latencyMs: 312.4,
      pricing: { inputPer1M: 2, outputPer1M: 6 },
    });
  });

  it("classifies and formats local, loopback, and multi-provider models", () => {
    expect(isProviderGatewayModel("openai/gpt-5")).toBe(true);
    expect(isProviderGatewayModel("anthropic/claude-sonnet")).toBe(true);
    expect(isProviderGatewayModel("gemini/gemini-2.5-pro")).toBe(true);
    expect(isProviderGatewayModel("vllm/qwen")).toBe(true);
    expect(isProviderGatewayModel("ollama/qwen")).toBe(true);
    expect(isProviderGatewayModel(AUTO_ROUTE_MODEL)).toBe(true);
    expect(isProviderGatewayModel("deepseek-v4-pro")).toBe(false);

    expect(isLoopbackProviderModel("llama/fast")).toBe(true);
    expect(isLoopbackProviderModel("vllm/qwen")).toBe(true);
    expect(isLoopbackProviderModel("ollama/qwen")).toBe(true);
    expect(isLoopbackProviderModel("openai/gpt-5")).toBe(false);
    expect(isServerManagedModel("openai/gpt-5")).toBe(true);

    expect(formatModelLabel("openai/gpt-5")).toBe("OpenAI · gpt-5");
    expect(formatModelLabel("anthropic/claude-sonnet")).toBe("Anthropic · claude-sonnet");
    expect(formatModelLabel("gemini/gemini-2.5-pro")).toBe("Gemini · gemini-2.5-pro");
    expect(formatModelLabel("vllm/qwen")).toBe("vLLM · qwen");
    expect(formatModelLabel("ollama/qwen")).toBe("Ollama · qwen");
    expect(formatModelLabel(AUTO_ROUTE_MODEL)).toBe("智能路由 · 自动");
    expect(formatModelLabel("llama/fast")).toBe("本地 · fast");
  });
});
