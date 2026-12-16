import { httpClient, type HttpClient } from "./httpClient";
import type { MemoryEntry } from "./memoryApi";

export interface MemoryDecayInfo {
  baseConfidence: number;
  halfLifeDays: number;
  ageDays: number;
  decayFactor: number;
  reinforcementBoost: number;
  effectiveStrength: number;
  tier: "pinned" | "fresh" | "active" | "fading" | "stale" | "expired" | string;
  expired: boolean;
  pinned: boolean;
  referenceTimestamp: string;
  expiresAt?: string;
}

export interface MemoryEntityNode {
  id: string;
  label: string;
  entityType: string;
  scope: string;
  mentionCount: number;
  memoryIds: string[];
  effectiveStrength: number;
  firstSeenAt: string;
  lastSeenAt: string;
  hasConflict: boolean;
}

export interface MemoryFactTriple {
  id: string;
  memoryId: string;
  scope: string;
  subjectId: string;
  subjectLabel: string;
  predicate: string;
  objectId: string;
  objectLabel: string;
  polarity: "positive" | "negative" | string;
  confidence: number;
  effectiveStrength: number;
  extractedBy: string;
  evidenceSnippet: string;
}

export interface MemoryGraphEdge {
  id: string;
  source: string;
  target: string;
  relation: string;
  kind: "fact" | "contradicts" | "supersedes" | string;
  weight: number;
  memoryIds: string[];
  explanation: string;
}

export interface MemoryGraphConflict {
  conflictId: string;
  kind: string;
  scope: string;
  subject: string;
  predicate: string;
  memoryIds: string[];
  values: string[];
  severity: string;
  explanation: string;
  dismissed: boolean;
}

export interface SupersedeRecord {
  fromMemoryId: string;
  toMemoryId: string;
  conflictId: string;
  reason: string;
  resolvedAt: string;
}

export interface MemoryWithDecay extends MemoryEntry {
  type: string;
  confidence: number;
  source: unknown;
  expiresAt?: string;
  decay: MemoryDecayInfo;
  entityIds: string[];
  tripleIds: string[];
  conflictIds: string[];
}

export interface MemoryGraphSummary {
  totalMemories: number;
  activeMemories: number;
  fadingMemories: number;
  staleOrExpiredMemories: number;
  pinnedMemories: number;
  entityCount: number;
  tripleCount: number;
  edgeCount: number;
  openConflictCount: number;
  averageStrength: number;
}

export interface MemoryGraphSnapshot {
  ok: boolean;
  schemaVersion: string;
  generatedAt: string;
  summary: MemoryGraphSummary;
  nodes: MemoryEntityNode[];
  edges: MemoryGraphEdge[];
  triples: MemoryFactTriple[];
  conflicts: MemoryGraphConflict[];
  memories: MemoryWithDecay[];
  supersedes: SupersedeRecord[];
}

export interface LinkedMemorySummary {
  id: string;
  content: string;
  scope: string;
  effectiveStrength: number;
  sharedEntities: string[];
}

export interface MemoryTraceback {
  ok: boolean;
  memoryId: string;
  memory: MemoryWithDecay;
  decay: MemoryDecayInfo;
  entities: MemoryEntityNode[];
  triples: MemoryFactTriple[];
  conflicts: MemoryGraphConflict[];
  supersedes: SupersedeRecord[];
  supersededBy: SupersedeRecord[];
  linkedMemories: LinkedMemorySummary[];
  sourceProvenance: unknown;
  explanation: string;
}

export interface ResolveConflictInput {
  conflictId: string;
  strategy: "supersede" | "dismiss" | "merge";
  keepMemoryId?: string;
  replaceIds?: string[];
  mergedContent?: string;
}

export async function fetchMemoryGraph(
  options: { scope?: string; includeDecayed?: boolean; halfLifeScale?: number } = {},
  init: RequestInit = {},
  client: HttpClient = httpClient,
): Promise<MemoryGraphSnapshot> {
  const params = new URLSearchParams();
  if (options.scope && options.scope !== "all") params.set("scope", options.scope);
  if (options.includeDecayed === false) params.set("includeDecayed", "false");
  if (typeof options.halfLifeScale === "number" && Number.isFinite(options.halfLifeScale)) {
    params.set("halfLifeScale", String(options.halfLifeScale));
  }
  const qs = params.toString();
  return client.json<MemoryGraphSnapshot>(qs ? `/api/memory/graph?${qs}` : "/api/memory/graph", init);
}

export async function rebuildMemoryGraph(client: HttpClient = httpClient): Promise<MemoryGraphSnapshot> {
  return client.postJson<MemoryGraphSnapshot>("/api/memory/graph/rebuild", {});
}

export async function resolveMemoryConflict(
  input: ResolveConflictInput,
  client: HttpClient = httpClient,
): Promise<MemoryGraphSnapshot> {
  return client.postJson<MemoryGraphSnapshot>("/api/memory/graph/conflicts/resolve", input);
}

export async function fetchMemoryTraceback(
  memoryId: string,
  init: RequestInit = {},
  client: HttpClient = httpClient,
): Promise<MemoryTraceback> {
  return client.json<MemoryTraceback>(`/api/memory/${encodeURIComponent(memoryId)}/traceback`, init);
}

const HALF_LIFE_BY_CATEGORY: Record<string, number> = {
  todo: 14,
  summary: 45,
  project: 60,
  fact: 90,
  artifact_ref: 120,
  preference: 180,
  instruction: 365,
};

export function computeLocalDecay(entry: MemoryEntry, nowMs = Date.now()): MemoryDecayInfo {
  const halfLifeDays = HALF_LIFE_BY_CATEGORY[entry.category] ?? 90;
  const ref = entry.updatedAt || entry.createdAt;
  const parsed = ref ? Date.parse(ref) : Number.NaN;
  const ageDays = Number.isFinite(parsed) ? Math.max(0, (nowMs - parsed) / 86_400_000) : 0;
  const roundedAge = Math.round(ageDays * 100) / 100;
  if (entry.pinned) {
    return {
      baseConfidence: 0.9,
      halfLifeDays,
      ageDays: roundedAge,
      decayFactor: 1,
      reinforcementBoost: 0,
      effectiveStrength: 0.95,
      tier: "pinned",
      expired: false,
      pinned: true,
      referenceTimestamp: ref,
    };
  }
  const decayFactor = Math.round(Math.pow(0.5, ageDays / halfLifeDays) * 10_000) / 10_000;
  const effectiveStrength = Math.round(0.9 * decayFactor * 10_000) / 10_000;
  const tier = effectiveStrength >= 0.75
    ? "fresh"
    : effectiveStrength >= 0.45
      ? "active"
      : effectiveStrength >= 0.2
        ? "fading"
        : "stale";
  return {
    baseConfidence: 0.9,
    halfLifeDays,
    ageDays: roundedAge,
    decayFactor,
    reinforcementBoost: 0,
    effectiveStrength,
    tier,
    expired: false,
    pinned: false,
    referenceTimestamp: ref,
  };
}

/** Deterministic offline fallback projection when /api/memory/graph is unreachable. */
export function buildLocalFallbackGraph(entries: readonly MemoryEntry[]): MemoryGraphSnapshot {
  const nowMs = Date.now();
  const nodes = new Map<string, MemoryEntityNode>();
  const edges: MemoryGraphEdge[] = [];
  const triples: MemoryFactTriple[] = [];
  const memories: MemoryWithDecay[] = [];

  for (const entry of entries) {
    const decay = computeLocalDecay(entry, nowMs);
    const subjId = entry.scope.startsWith("project:") ? `ent:project:${entry.scope.slice(8)}` : "ent:person:user";
    const subjLabel = entry.scope.startsWith("project:") ? entry.scope : "User";
    const subjType = entry.scope.startsWith("project:") ? "project" : "person";

    const objLabel = entry.content.slice(0, 28);
    const objType = entry.category === "preference" ? "preference" : entry.category === "todo" ? "task" : "concept";
    const objId = `ent:${objType}:${entry.id}`;

    for (const [id, label, entityType] of [
      [subjId, subjLabel, subjType],
      [objId, objLabel, objType],
    ] as const) {
      const existing = nodes.get(id);
      if (existing) {
        existing.mentionCount += 1;
        if (!existing.memoryIds.includes(entry.id)) existing.memoryIds.push(entry.id);
        existing.effectiveStrength = Math.max(existing.effectiveStrength, decay.effectiveStrength);
      } else {
        nodes.set(id, {
          id,
          label,
          entityType,
          scope: entry.scope,
          mentionCount: 1,
          memoryIds: [entry.id],
          effectiveStrength: decay.effectiveStrength,
          firstSeenAt: entry.createdAt,
          lastSeenAt: entry.updatedAt || entry.createdAt,
          hasConflict: false,
        });
      }
    }

    const predicate = entry.category === "preference" ? "prefers" : entry.category === "todo" ? "tracks_task" : "records_fact";
    const tripleId = `trp_${entry.id}`;
    triples.push({
      id: tripleId,
      memoryId: entry.id,
      scope: entry.scope,
      subjectId: subjId,
      subjectLabel: subjLabel,
      predicate,
      objectId: objId,
      objectLabel: objLabel,
      polarity: "positive",
      confidence: decay.baseConfidence,
      effectiveStrength: decay.effectiveStrength,
      extractedBy: "local_projection",
      evidenceSnippet: entry.content.slice(0, 120),
    });
    edges.push({
      id: `edge_${entry.id}`,
      source: subjId,
      target: objId,
      relation: predicate,
      kind: "fact",
      weight: decay.effectiveStrength,
      memoryIds: [entry.id],
      explanation: `${subjLabel} ${predicate} ${objLabel}`,
    });
    memories.push({
      ...entry,
      type: entry.category,
      confidence: decay.baseConfidence,
      source: { kind: "manual" },
      decay,
      entityIds: [subjId, objId],
      tripleIds: [tripleId],
      conflictIds: [],
    });
  }

  const nodeList = [...nodes.values()];
  const total = memories.length;
  const avg = total ? Math.round((memories.reduce((s, m) => s + m.decay.effectiveStrength, 0) / total) * 10_000) / 10_000 : 0;

  return {
    ok: true,
    schemaVersion: "memory-graph-v2",
    generatedAt: new Date(nowMs).toISOString(),
    summary: {
      totalMemories: total,
      activeMemories: memories.filter((m) => m.decay.tier !== "stale" && m.decay.tier !== "expired").length,
      fadingMemories: memories.filter((m) => m.decay.tier === "fading").length,
      staleOrExpiredMemories: memories.filter((m) => m.decay.tier === "stale" || m.decay.tier === "expired").length,
      pinnedMemories: memories.filter((m) => m.pinned).length,
      entityCount: nodeList.length,
      tripleCount: triples.length,
      edgeCount: edges.length,
      openConflictCount: 0,
      averageStrength: avg,
    },
    nodes: nodeList,
    edges,
    triples,
    conflicts: [],
    memories,
    supersedes: [],
  };
}
