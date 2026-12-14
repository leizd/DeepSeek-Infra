import { createContext, useContext, useEffect, useMemo, useState, type PropsWithChildren } from "react";

import { loadChatRuntimeConfig, type ChatRuntimeConfig } from "../api/chatApi";
import { AUTO_EDGE_MODEL, AUTO_ROUTE_MODEL, isLocalChatModel } from "../domain/chat/models";
import type { PrivacyMode, RoutingPriority } from "../domain/chat/types";
import { DEFAULT_MODEL } from "../domain/conversation/migration";

const preferenceKeys = {
  model: "deepseek-infra.model",
  thinking: "deepseek-infra.thinking-enabled",
  search: "deepseek-infra.search-enabled",
  localRag: "deepseek-infra.local-rag-enabled",
  agentMode: "deepseek-infra.agent-mode",
  agentPreset: "deepseek-infra.agent-preset",
  memory: "deepseek-infra.memory-enabled",
  routingPriority: "deepseek-infra.routing-priority",
  privacyMode: "deepseek-infra.privacy-mode",
} as const;

export interface SettingsContextValue {
  apiKey: string;
  tavilyApiKey: string;
  model: string;
  thinkingEnabled: boolean;
  searchEnabled: boolean;
  localRagEnabled: boolean;
  agentMode: boolean;
  agentPreset: string;
  memoryEnabled: boolean;
  routingPriority: RoutingPriority;
  privacyMode: PrivacyMode;
  runtime: ChatRuntimeConfig | null;
  loading: boolean;
  error: string;
  setApiKey(value: string): void;
  setTavilyApiKey(value: string): void;
  setModel(value: string): void;
  setThinkingEnabled(value: boolean): void;
  setSearchEnabled(value: boolean): void;
  setLocalRagEnabled(value: boolean): void;
  setAgentMode(value: boolean): void;
  setAgentPreset(value: string): void;
  setMemoryEnabled(value: boolean): void;
  setRoutingPriority(value: RoutingPriority): void;
  setPrivacyMode(value: PrivacyMode): void;
  reloadRuntime(): Promise<void>;
}

const SettingsContext = createContext<SettingsContextValue | null>(null);

function storedPreference(key: string, fallback: string): string {
  if (typeof window === "undefined") return fallback;
  return window.localStorage.getItem(key) ?? fallback;
}

export function SettingsProvider({ children }: PropsWithChildren) {
  const [apiKey, setApiKey] = useState("");
  const [tavilyApiKey, setTavilyApiKey] = useState("");
  const [model, setModelState] = useState(() => storedPreference(preferenceKeys.model, DEFAULT_MODEL));
  const [thinkingEnabled, setThinkingState] = useState(() => storedPreference(preferenceKeys.thinking, "1") !== "0");
  const [searchEnabled, setSearchState] = useState(() => storedPreference(preferenceKeys.search, "0") === "1");
  const [localRagEnabled, setLocalRagState] = useState(() => storedPreference(preferenceKeys.localRag, "0") === "1");
  const [agentMode, setAgentModeState] = useState(() => storedPreference(preferenceKeys.agentMode, "0") === "1");
  const [agentPreset, setAgentPresetState] = useState(() => storedPreference(preferenceKeys.agentPreset, "full"));
  const [memoryEnabled, setMemoryState] = useState(() => storedPreference(preferenceKeys.memory, "1") !== "0");
  const [routingPriority, setRoutingPriorityState] = useState<RoutingPriority>(() =>
    storedPreference(preferenceKeys.routingPriority, "cost") === "latency" ? "latency" : "cost",
  );
  const [privacyMode, setPrivacyModeState] = useState<PrivacyMode>(() =>
    storedPreference(preferenceKeys.privacyMode, "cloud_allowed") === "local_only" ? "local_only" : "cloud_allowed",
  );
  const [runtime, setRuntime] = useState<ChatRuntimeConfig | null>(null);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState("");

  async function reloadRuntime() {
    setLoading(true);
    setError("");
    try {
      const config = await loadChatRuntimeConfig();
      setRuntime(config);
      setModelState((selected) =>
        config.models.includes(selected) ||
        isLocalChatModel(selected) ||
        selected === AUTO_EDGE_MODEL ||
        selected === AUTO_ROUTE_MODEL
          ? selected : config.defaultModel,
      );
    } catch (reason) {
      setError(reason instanceof Error ? reason.message : "无法读取服务端配置");
    } finally {
      setLoading(false);
    }
  }

  useEffect(() => {
    void reloadRuntime();
  }, []);

  function setModel(value: string) {
    setModelState(value);
    window.localStorage.setItem(preferenceKeys.model, value);
  }

  function setThinkingEnabled(value: boolean) {
    setThinkingState(value);
    window.localStorage.setItem(preferenceKeys.thinking, value ? "1" : "0");
  }

  function setSearchEnabled(value: boolean) {
    setSearchState(value);
    window.localStorage.setItem(preferenceKeys.search, value ? "1" : "0");
  }

  function setLocalRagEnabled(value: boolean) {
    setLocalRagState(value);
    window.localStorage.setItem(preferenceKeys.localRag, value ? "1" : "0");
  }

  function setAgentMode(value: boolean) {
    setAgentModeState(value);
    window.localStorage.setItem(preferenceKeys.agentMode, value ? "1" : "0");
  }

  function setAgentPreset(value: string) {
    setAgentPresetState(value);
    window.localStorage.setItem(preferenceKeys.agentPreset, value);
  }

  function setMemoryEnabled(value: boolean) {
    setMemoryState(value);
    window.localStorage.setItem(preferenceKeys.memory, value ? "1" : "0");
  }

  function setRoutingPriority(value: RoutingPriority) {
    setRoutingPriorityState(value);
    window.localStorage.setItem(preferenceKeys.routingPriority, value);
  }

  function setPrivacyMode(value: PrivacyMode) {
    setPrivacyModeState(value);
    window.localStorage.setItem(preferenceKeys.privacyMode, value);
  }

  const value = useMemo<SettingsContextValue>(
    () => ({
      apiKey,
      tavilyApiKey,
      model,
      thinkingEnabled,
      searchEnabled,
      localRagEnabled,
      agentMode,
      agentPreset,
      memoryEnabled,
      routingPriority,
      privacyMode,
      runtime,
      loading,
      error,
      setApiKey,
      setTavilyApiKey,
      setModel,
      setThinkingEnabled,
      setSearchEnabled,
      setLocalRagEnabled,
      setAgentMode,
      setAgentPreset,
      setMemoryEnabled,
      setRoutingPriority,
      setPrivacyMode,
      reloadRuntime,
    }),
    [
      apiKey,
      tavilyApiKey,
      model,
      thinkingEnabled,
      searchEnabled,
      localRagEnabled,
      agentMode,
      agentPreset,
      memoryEnabled,
      routingPriority,
      privacyMode,
      runtime,
      loading,
      error,
    ],
  );

  return <SettingsContext.Provider value={value}>{children}</SettingsContext.Provider>;
}

export function useSettings(): SettingsContextValue {
  const value = useContext(SettingsContext);
  if (!value) throw new Error("useSettings must be used inside SettingsProvider");
  return value;
}
