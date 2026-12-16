// @vitest-environment jsdom

import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import type { MemoryGraphSnapshot, MemoryTraceback } from "../../api/memoryGraphApi";

const mockSnapshot: MemoryGraphSnapshot = {
  ok: true,
  schemaVersion: "memory-graph-v2",
  generatedAt: "2026-12-16T08:00:00Z",
  summary: {
    totalMemories: 2,
    activeMemories: 2,
    fadingMemories: 0,
    staleOrExpiredMemories: 0,
    pinnedMemories: 0,
    entityCount: 3,
    tripleCount: 2,
    edgeCount: 3,
    openConflictCount: 1,
    averageStrength: 0.88,
  },
  nodes: [
    {
      id: "ent:person:user",
      label: "User",
      entityType: "person",
      scope: "global",
      mentionCount: 2,
      memoryIds: ["m1", "m2"],
      effectiveStrength: 0.9,
      firstSeenAt: "2026-12-10T00:00:00Z",
      lastSeenAt: "2026-12-16T00:00:00Z",
      hasConflict: true,
    },
    {
      id: "ent:technology:react",
      label: "React",
      entityType: "technology",
      scope: "global",
      mentionCount: 1,
      memoryIds: ["m1"],
      effectiveStrength: 0.9,
      firstSeenAt: "2026-12-10T00:00:00Z",
      lastSeenAt: "2026-12-10T00:00:00Z",
      hasConflict: true,
    },
    {
      id: "ent:technology:vue",
      label: "Vue",
      entityType: "technology",
      scope: "global",
      mentionCount: 1,
      memoryIds: ["m2"],
      effectiveStrength: 0.86,
      firstSeenAt: "2026-12-15T00:00:00Z",
      lastSeenAt: "2026-12-15T00:00:00Z",
      hasConflict: true,
    },
  ],
  edges: [
    {
      id: "edge_1",
      source: "ent:person:user",
      target: "ent:technology:react",
      relation: "prefers_framework",
      kind: "fact",
      weight: 0.9,
      memoryIds: ["m1"],
      explanation: "User prefers_framework React",
    },
    {
      id: "edge_2",
      source: "ent:technology:react",
      target: "ent:technology:vue",
      relation: "contradicts:prefers_framework",
      kind: "contradicts",
      weight: 1.0,
      memoryIds: ["m1", "m2"],
      explanation: "React vs Vue",
    },
  ],
  triples: [
    {
      id: "trp_1",
      memoryId: "m1",
      scope: "global",
      subjectId: "ent:person:user",
      subjectLabel: "User",
      predicate: "prefers_framework",
      objectId: "ent:technology:react",
      objectLabel: "React",
      polarity: "positive",
      confidence: 0.9,
      effectiveStrength: 0.9,
      extractedBy: "deterministic_rules",
      evidenceSnippet: "前端框架偏好 React",
    },
  ],
  conflicts: [
    {
      conflictId: "cnf_fw",
      kind: "attribute_conflict",
      scope: "global",
      subject: "User",
      predicate: "prefers_framework",
      memoryIds: ["m1", "m2"],
      values: ["React", "Vue"],
      severity: "high",
      explanation: "User has conflicting values for prefers_framework: React vs Vue",
      dismissed: false,
    },
  ],
  memories: [
    {
      id: "m1",
      content: "前端框架偏好 React",
      category: "preference",
      type: "preference",
      scope: "global",
      pinned: false,
      confidence: 0.9,
      source: { kind: "manual" },
      createdAt: "2026-12-10T00:00:00Z",
      updatedAt: "2026-12-10T00:00:00Z",
      decay: {
        baseConfidence: 0.9,
        halfLifeDays: 180,
        ageDays: 6,
        decayFactor: 0.977,
        reinforcementBoost: 0,
        effectiveStrength: 0.88,
        tier: "fresh",
        expired: false,
        pinned: false,
        referenceTimestamp: "2026-12-10T00:00:00Z",
      },
      entityIds: ["ent:person:user", "ent:technology:react"],
      tripleIds: ["trp_1"],
      conflictIds: ["cnf_fw"],
    },
    {
      id: "m2",
      content: "前端框架改用 Vue",
      category: "preference",
      type: "preference",
      scope: "global",
      pinned: false,
      confidence: 0.9,
      source: { kind: "manual" },
      createdAt: "2026-12-15T00:00:00Z",
      updatedAt: "2026-12-15T00:00:00Z",
      decay: {
        baseConfidence: 0.9,
        halfLifeDays: 180,
        ageDays: 1,
        decayFactor: 0.996,
        reinforcementBoost: 0,
        effectiveStrength: 0.896,
        tier: "fresh",
        expired: false,
        pinned: false,
        referenceTimestamp: "2026-12-15T00:00:00Z",
      },
      entityIds: ["ent:person:user", "ent:technology:vue"],
      tripleIds: [],
      conflictIds: ["cnf_fw"],
    },
  ],
  supersedes: [],
};

const mockTraceback: MemoryTraceback = {
  ok: true,
  memoryId: "m1",
  memory: mockSnapshot.memories[0],
  decay: mockSnapshot.memories[0].decay,
  entities: [mockSnapshot.nodes[0], mockSnapshot.nodes[1]],
  triples: mockSnapshot.triples,
  conflicts: mockSnapshot.conflicts,
  supersedes: [],
  supersededBy: [],
  linkedMemories: [],
  sourceProvenance: { kind: "manual" },
  explanation: "Strength 0.88 (fresh)",
};

const resolveMock = vi.fn(async () => ({ ...mockSnapshot, conflicts: [], summary: { ...mockSnapshot.summary, openConflictCount: 0 } }));
const refreshMock = vi.fn(async () => undefined);

vi.mock("../../api/memoryGraphApi", async (importOriginal) => {
  const original = await importOriginal<typeof import("../../api/memoryGraphApi")>();
  return {
    ...original,
    fetchMemoryGraph: vi.fn(async () => mockSnapshot),
    fetchMemoryTraceback: vi.fn(async () => mockTraceback),
    rebuildMemoryGraph: vi.fn(async () => mockSnapshot),
    resolveMemoryConflict: (...args: Parameters<typeof resolveMock>) => resolveMock(...args),
  };
});

vi.mock("../../contexts/OverlayContext", () => ({
  useOverlay: () => ({
    activeOverlay: "memory",
    closeOverlay: vi.fn(),
    openOverlay: vi.fn(),
  }),
}));

vi.mock("../../contexts/MemoryListContext", () => ({
  useMemoryList: () => ({
    memories: mockSnapshot.memories,
    loading: false,
    refreshing: false,
    clearing: false,
    saving: false,
    hasPendingWrites: false,
    error: "",
    refresh: refreshMock,
    remove: vi.fn(),
    clear: vi.fn(),
    recover: vi.fn(),
    isRemovingMemory: vi.fn(() => false),
    save: vi.fn(),
  }),
}));

import { MemoryDrawer } from "./MemoryDrawer";

afterEach(() => {
  cleanup();
  vi.clearAllMocks();
});

describe("Memory 2.0 Studio", () => {
  it("renders decay bars, interactive knowledge graph, traceback, and conflict resolution", async () => {
    render(<MemoryDrawer />);

    await waitFor(() => expect(screen.getByText("前端框架偏好 React")).toBeTruthy());

    // Inspect traceback
    fireEvent.click(screen.getAllByRole("button", { name: "回溯" })[0]);
    await waitFor(() => expect(screen.getByText("可解释回溯与时间衰减审计")).toBeTruthy());

    // Switch to knowledge graph tab
    fireEvent.click(screen.getByRole("tab", { name: /知识图谱/ }));
    expect(screen.getByRole("img", { name: /记忆知识图谱/ })).toBeTruthy();

    // Switch to conflicts tab and resolve
    fireEvent.click(screen.getByRole("tab", { name: /冲突消解/ }));
    expect(screen.getAllByText(/prefers_framework/).length).toBeGreaterThan(0);
    fireEvent.click(screen.getAllByRole("button", { name: "保留此条并取代其余" })[0]);
    await waitFor(() =>
      expect(resolveMock).toHaveBeenCalledWith({
        conflictId: "cnf_fw",
        strategy: "supersede",
        keepMemoryId: "m1",
      }),
    );
  });
});
