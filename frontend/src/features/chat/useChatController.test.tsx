// @vitest-environment jsdom

import { act, cleanup, renderHook, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { ChatStreamEvent } from "../../domain/chat/types";
import { AUTO_EDGE_MODEL } from "../../domain/chat/models";
import { generateConversationTitle } from "../../api/titleApi";

const { streamChatMock, memorySaveMock, settingsStub } = vi.hoisted(() => ({
  streamChatMock: vi.fn(),
  memorySaveMock: vi.fn(),
  settingsStub: {
    apiKey: "sk-test",
    tavilyApiKey: "",
    model: "deepseek-chat",
    thinkingEnabled: false,
    searchEnabled: false,
    agentMode: false,
    agentPreset: "full",
    memoryEnabled: true,
    runtime: null as null | { hasServerKey: boolean; defaultModel: string },
  },
}));

vi.mock("../../api/chatStream", () => ({ streamChat: streamChatMock }));
vi.mock("../../api/titleApi", () => ({ generateConversationTitle: vi.fn(() => Promise.resolve("")) }));
vi.mock("../../api/remindersApi", () => ({ createReminder: vi.fn(() => Promise.resolve()) }));
vi.mock("../../contexts/SettingsContext", () => ({
  useSettings: () => settingsStub,
}));
vi.mock("../../contexts/ProjectsContext", () => ({
  useProjects: () => ({ chatContext: () => ({ projectAttachments: [] }) }),
}));
vi.mock("../../contexts/MemoryContext", () => ({
  useMemory: () => ({ save: memorySaveMock }),
}));
vi.mock("../agent-run/useAgentRun", () => ({
  useAgentRun: () => ({
    sendAgentMessage: vi.fn(() => Promise.resolve()),
    confirmPlan: vi.fn(() => Promise.resolve()),
    rerunPhase: vi.fn(() => Promise.resolve()),
  }),
}));
vi.mock("../reminders/useReminderPolling", () => ({
  ensureNotificationPermission: vi.fn(() => Promise.resolve()),
}));

import { useChatController, type MessageSubmissionResult } from "./useChatController";
import {
  getPersistenceHealthSnapshot,
  resetPersistenceHealthForTests,
} from "../../app/persistenceHealth";
import {
  conversationStorageKeys,
  resetConversationPersistenceForTests,
  sessionSnapshotKey,
} from "../../domain/conversation/persistence";

function suggestionStream(content: string): AsyncGenerator<ChatStreamEvent> {
  return (async function* stream() {
    yield {
      type: "memory_suggestion",
      payload: { content, category: "fact", scope: "global" },
    };
    yield { type: "done", content: "" };
  })();
}

beforeEach(() => {
  window.localStorage.clear();
  window.sessionStorage.clear();
  resetConversationPersistenceForTests();
  streamChatMock.mockReset();
  memorySaveMock.mockReset();
  settingsStub.apiKey = "sk-test";
  settingsStub.model = "deepseek-chat";
  settingsStub.runtime = null;
  settingsStub.agentMode = false;
});

afterEach(() => {
  cleanup();
  vi.clearAllMocks();
  resetPersistenceHealthForTests();
});

it("sends a local turn offline without a cloud key or a cloud title request", async () => {
  settingsStub.apiKey = "";
  settingsStub.model = "llama/local";
  settingsStub.agentMode = true;
  streamChatMock.mockImplementationOnce(async function* () {
    yield { type: "done", content: "local answer" };
  });
  const { result } = renderHook(() => useChatController());

  await act(async () => {
    expect(result.current.tryStartMessage("offline prompt", { online: false }).accepted).toBe(true);
  });
  await waitFor(() => expect(result.current.state.requestStatus).not.toBe("streaming"));
  expect(streamChatMock).toHaveBeenCalledWith(
    expect.objectContaining({ model: "llama/local", agentMode: false }),
    expect.anything(),
  );
  expect(generateConversationTitle).not.toHaveBeenCalled();
});

it.each([
  { online: true, apiKey: "sk-test", local: false },
  { online: false, apiKey: "sk-test", local: true },
  { online: true, apiKey: "", local: true },
])("routes automatic chat with online=$online and local=$local", async ({ online, apiKey, local }) => {
  settingsStub.apiKey = apiKey;
  settingsStub.model = AUTO_EDGE_MODEL;
  settingsStub.runtime = { hasServerKey: false, defaultModel: "deepseek-v4-flash" };
  streamChatMock.mockImplementationOnce(async function* () {
    yield { type: "done", content: "answer" };
  });
  const { result } = renderHook(() => useChatController());

  await act(async () => {
    expect(result.current.tryStartMessage("Translate hello to Japanese", { online }).accepted).toBe(true);
  });
  await waitFor(() => expect(result.current.state.requestStatus).not.toBe("streaming"));
  const [payload] = streamChatMock.mock.calls[0];
  expect(payload.model).toBe("deepseek-v4-flash");
  expect(payload.edgeMode).toBe(local ? undefined : "auto");
  expect(payload.privacy).toBe(local ? "local_only" : undefined);
  expect(payload.apiKey).toBe(local ? undefined : apiKey);
  expect(payload.memoryEnabled).toBe(!local);
  expect(generateConversationTitle).not.toHaveBeenCalled();
});

async function receiveSuggestion(
  result: { current: ReturnType<typeof useChatController> },
  content: string,
): Promise<void> {
  streamChatMock.mockImplementationOnce(() => suggestionStream(content));
  await act(async () => {
    await result.current.sendMessage(`触发 ${content}`);
  });
  await waitFor(() => expect(result.current.pendingMemorySuggestion?.content).toBe(content));
}

describe("useChatController memory suggestion reconciliation", () => {
  it("does not clear a newer suggestion when an older save succeeds", async () => {
    let resolveSave!: (value: { saved: boolean; conflicts: never[] }) => void;
    memorySaveMock.mockImplementationOnce(
      () => new Promise((resolve) => {
        resolveSave = resolve;
      }),
    );
    const { result } = renderHook(() => useChatController());
    await receiveSuggestion(result, "建议 A");

    let saveAction!: Promise<void>;
    act(() => {
      saveAction = result.current.saveMemorySuggestion();
    });
    await waitFor(() => expect(memorySaveMock).toHaveBeenCalledTimes(1));
    await receiveSuggestion(result, "建议 B");

    await act(async () => {
      resolveSave({ saved: true, conflicts: [] });
      await saveAction;
    });
    expect(result.current.pendingMemorySuggestion?.content).toBe("建议 B");
  });

  it("does not apply an older suggestion's conflicts to a newer suggestion", async () => {
    let resolveSave!: (value: {
      saved: boolean;
      conflicts: { id: string; content: string; reason: string }[];
    }) => void;
    memorySaveMock.mockImplementationOnce(
      () => new Promise((resolve) => {
        resolveSave = resolve;
      }),
    );
    const { result } = renderHook(() => useChatController());
    await receiveSuggestion(result, "建议 A");

    let saveAction!: Promise<void>;
    act(() => {
      saveAction = result.current.saveMemorySuggestion();
    });
    await waitFor(() => expect(memorySaveMock).toHaveBeenCalledTimes(1));
    await receiveSuggestion(result, "建议 B");

    await act(async () => {
      resolveSave({
        saved: false,
        conflicts: [{ id: "m1", content: "旧冲突", reason: "重复" }],
      });
      await saveAction;
    });
    expect(result.current.pendingMemorySuggestion?.content).toBe("建议 B");
    expect(result.current.pendingMemorySuggestion?.conflicts).toEqual([]);
  });
});

function pendingStream(): AsyncGenerator<ChatStreamEvent> {
  return (async function* stream() {
    await new Promise<void>(() => undefined);
  })();
}

function failingStream(): AsyncGenerator<ChatStreamEvent> {
  return (async function* stream() {
    throw new Error("网络中断");
  })();
}

function doneStream(): AsyncGenerator<ChatStreamEvent> {
  return (async function* stream() {
    yield { type: "done", content: "" };
  })();
}

describe("useChatController tryStartMessage atomic acceptance", () => {
  it("rejects with missing-key without creating a message when no backend key exists", () => {
    settingsStub.apiKey = "";
    const { result } = renderHook(() => useChatController());
    let submission: MessageSubmissionResult | undefined;
    act(() => {
      submission = result.current.tryStartMessage("你好");
    });
    expect(submission).toEqual({ accepted: false, reason: "missing-key" });
    expect(streamChatMock).not.toHaveBeenCalled();
    expect(result.current.messages).toHaveLength(0);
  });

  it("rejects empty and offline submissions before touching state", () => {
    const { result } = renderHook(() => useChatController());
    act(() => {
      expect(result.current.tryStartMessage("   ")).toEqual({ accepted: false, reason: "empty" });
      expect(result.current.tryStartMessage("你好", { online: false })).toEqual({ accepted: false, reason: "offline" });
    });
    expect(streamChatMock).not.toHaveBeenCalled();
    expect(result.current.messages).toHaveLength(0);
  });

  it("accepts a rapid double submit in the same tick only once", () => {
    streamChatMock.mockImplementation(() => pendingStream());
    const { result } = renderHook(() => useChatController());
    let first: MessageSubmissionResult | undefined;
    let second: MessageSubmissionResult | undefined;
    act(() => {
      const tryStart = result.current.tryStartMessage;
      first = tryStart("双击");
      second = tryStart("双击");
    });
    expect(first).toMatchObject({ accepted: true });
    expect(second).toEqual({ accepted: false, reason: "busy" });
    expect(streamChatMock).toHaveBeenCalledTimes(1);
    expect(result.current.messages.filter((message) => message.role === "user")).toHaveLength(1);
  });

  it("keeps the accepted user message when the stream later fails and allows a new submission", async () => {
    streamChatMock.mockImplementationOnce(() => failingStream());
    const { result } = renderHook(() => useChatController());
    let submission: MessageSubmissionResult | undefined;
    act(() => {
      submission = result.current.tryStartMessage("保留这条消息");
    });
    expect(submission).toMatchObject({ accepted: true });
    await waitFor(() => expect(result.current.state.requestStatus).not.toBe("streaming"));
    expect(
      result.current.messages.some((message) => message.role === "user" && message.content === "保留这条消息"),
    ).toBe(true);

    streamChatMock.mockImplementationOnce(() => doneStream());
    let retry: MessageSubmissionResult | undefined;
    act(() => {
      retry = result.current.tryStartMessage("第二次");
    });
    expect(retry).toMatchObject({ accepted: true });
    await waitFor(() => expect(result.current.state.requestStatus).not.toBe("streaming"));
    expect(result.current.messages.filter((message) => message.role === "user")).toHaveLength(2);
  });
});

/** 向 localStorage 播种一份 V2 journal，使 hook 初始 state 带出一个待分片的脏会话。 */
function seedV2Journal(): void {
  window.localStorage.setItem(sessionSnapshotKey(1), JSON.stringify({
    schemaVersion: 2,
    generation: 1,
    savedAt: 1000,
    currentConversationId: "c1",
    conversations: [{
      id: "c1",
      title: "旧会话",
      messages: [{ id: "m1", role: "user", content: "你好", createdAt: 100 }],
      createdAt: 100,
      updatedAt: 200,
    }],
  }));
  window.localStorage.setItem(conversationStorageKeys.sessionHead, "1");
}

describe("useChatController persistence flush reporting", () => {
  it("returns a failed result and records health instead of throwing from flushConversationPersistence", () => {
    seedV2Journal();
    const setItem = vi.spyOn(Storage.prototype, "setItem").mockImplementation(() => {
      throw new Error("quota exceeded");
    });
    const { result } = renderHook(() => useChatController());

    const flush = result.current.flushConversationPersistence();

    expect(flush).toMatchObject({ ok: false, code: "unknown" });
    if (flush.ok) throw new Error("expected flush to fail");
    expect(flush.message).toMatch(/^会话 c1：quota exceeded \(~\d+ bytes\)$/);
    expect(getPersistenceHealthSnapshot().failedIds).toEqual(["conversation"]);
    expect(getPersistenceHealthSnapshot().healthy).toBe(false);
    setItem.mockRestore();
  });

  it("captures debounced save failures into health without an uncaught error", async () => {
    seedV2Journal();
    const quotaError = new Error("quota exceeded");
    quotaError.name = "QuotaExceededError";
    const setItem = vi.spyOn(Storage.prototype, "setItem").mockImplementation(() => {
      throw quotaError;
    });
    renderHook(() => useChatController());

    // 防抖保存（120ms）在后台触发；异常若逃逸，vitest 会按未捕获错误失败。
    // 配额错误先走 level 1 / level 2 压缩重试（此 fixture 无可压缩内容），
    // 全部级别仍超限时按 storage-pressure 收束。
    await waitFor(() => expect(getPersistenceHealthSnapshot().failedIds).toEqual(["conversation"]));
    expect(getPersistenceHealthSnapshot().healthy).toBe(false);
    expect(getPersistenceHealthSnapshot().lastErrors.conversation?.code).toBe("storage-pressure");
    setItem.mockRestore();
  });
});
