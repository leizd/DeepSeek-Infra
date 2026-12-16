import { useCallback, useEffect, useMemo, useRef, useState, type FormEvent, type KeyboardEvent } from "react";

import {
  buildLocalFallbackGraph,
  fetchMemoryGraph,
  fetchMemoryTraceback,
  rebuildMemoryGraph,
  resolveMemoryConflict,
  type MemoryGraphSnapshot,
  type MemoryTraceback,
  type ResolveConflictInput,
} from "../../api/memoryGraphApi";
import { MEMORY_CATEGORIES } from "../../api/memoryApi";
import { useOverlay } from "../../contexts/OverlayContext";
import { useMemoryList } from "../../contexts/MemoryListContext";
import { Icon } from "../../shared/ui/Icon";
import { runUiAction } from "../../shared/runUiAction";
import { MemoryConflictCenter } from "./MemoryConflictCenter";
import { MemoryKnowledgeGraph } from "./MemoryKnowledgeGraph";
import { MemoryTracebackPanel } from "./MemoryTracebackPanel";

type MemoryTab = "list" | "graph" | "conflicts";

const CATEGORY_LABELS: Record<string, string> = {
  preference: "偏好",
  project: "项目",
  todo: "待办",
  fact: "事实",
  instruction: "指令",
  summary: "摘要",
  artifact_ref: "产物引用",
};

const TIER_LABELS: Record<string, string> = {
  pinned: "已固定",
  fresh: "新鲜",
  active: "活跃",
  fading: "衰减中",
  stale: "陈旧",
  expired: "已过期",
};

export function MemoryDrawer() {
  const overlay = useOverlay();
  const memory = useMemoryList();
  const open = overlay.activeOverlay === "memory";

  const [activeTab, setActiveTab] = useState<MemoryTab>("list");
  const [searchQuery, setSearchQuery] = useState("");
  const [tierFilter, setTierFilter] = useState("all");
  const [newContent, setNewContent] = useState("");
  const [newCategory, setNewCategory] = useState("fact");
  const [newScope, setNewScope] = useState("global");

  const [remoteGraph, setRemoteGraph] = useState<MemoryGraphSnapshot | null>(null);
  const [graphError, setGraphError] = useState("");
  const [rebuilding, setRebuilding] = useState(false);
  const [resolvingId, setResolvingId] = useState("");
  const [selectedTracebackId, setSelectedTracebackId] = useState("");
  const [traceback, setTraceback] = useState<MemoryTraceback | null>(null);
  const [tracebackLoading, setTracebackLoading] = useState(false);
  const [tracebackError, setTracebackError] = useState("");

  const closeButtonRef = useRef<HTMLButtonElement | null>(null);
  const tabRefs = useRef<Array<HTMLButtonElement | null>>([]);

  const fallbackGraph = useMemo(() => buildLocalFallbackGraph(memory.memories), [memory.memories]);
  const graph = remoteGraph ?? fallbackGraph;

  const loadGraph = useCallback(async (signal?: AbortSignal) => {
    try {
      const snapshot = await fetchMemoryGraph({ includeDecayed: true }, { signal });
      if (!signal?.aborted) {
        setRemoteGraph(snapshot);
        setGraphError("");
      }
    } catch {
      if (!signal?.aborted) {
        setRemoteGraph(null);
      }
    }
  }, []);

  useEffect(() => {
    if (!open) return;
    closeButtonRef.current?.focus();
    const controller = new AbortController();
    void loadGraph(controller.signal);
    const onKeyDown = (event: globalThis.KeyboardEvent) => {
      if (event.key === "Escape") {
        event.preventDefault();
        overlay.closeOverlay();
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => {
      controller.abort();
      window.removeEventListener("keydown", onKeyDown);
    };
  }, [open, loadGraph, memory.memories.length, overlay]);

  const handleInspectMemory = useCallback(async (memoryId: string) => {
    setSelectedTracebackId(memoryId);
    setTracebackLoading(true);
    setTracebackError("");
    try {
      const detail = await fetchMemoryTraceback(memoryId);
      setTraceback(detail);
    } catch {
      const localMem = graph.memories.find((m) => m.id === memoryId);
      if (localMem) {
        setTraceback({
          ok: true,
          memoryId: localMem.id,
          memory: localMem,
          decay: localMem.decay,
          entities: graph.nodes.filter((n) => localMem.entityIds.includes(n.id)),
          triples: graph.triples.filter((t) => t.memoryId === memoryId),
          conflicts: graph.conflicts.filter((c) => c.memoryIds.includes(memoryId)),
          supersedes: graph.supersedes.filter((s) => s.fromMemoryId === memoryId),
          supersededBy: graph.supersedes.filter((s) => s.toMemoryId === memoryId),
          linkedMemories: [],
          sourceProvenance: localMem.source,
          explanation: `本地回溯投影：有效强度 ${Math.round(localMem.decay.effectiveStrength * 100)}%（半衰期 ${localMem.decay.halfLifeDays} 天）。`,
        });
      } else {
        setTraceback(null);
        setTracebackError("无法加载该条记忆的回溯详情");
      }
    } finally {
      setTracebackLoading(false);
    }
  }, [graph]);

  const handleRebuildGraph = useCallback(async () => {
    setRebuilding(true);
    setGraphError("");
    try {
      const rebuilt = await rebuildMemoryGraph();
      setRemoteGraph(rebuilt);
    } catch (reason) {
      setGraphError(reason instanceof Error ? reason.message : "图谱重建失败");
    } finally {
      setRebuilding(false);
    }
  }, []);

  const handleResolveConflict = useCallback(async (input: ResolveConflictInput) => {
    setResolvingId(input.conflictId);
    setGraphError("");
    try {
      const updated = await resolveMemoryConflict(input);
      setRemoteGraph(updated);
      await memory.refresh();
    } catch (reason) {
      setGraphError(reason instanceof Error ? reason.message : "冲突消解失败");
    } finally {
      setResolvingId("");
    }
  }, [memory]);

  const handleAddMemory = async (event: FormEvent) => {
    event.preventDefault();
    const content = newContent.trim();
    if (!content) return;
    await runUiAction(
      (async () => {
        await memory.save({ content, category: newCategory, scope: newScope });
        setNewContent("");
        await loadGraph();
      })(),
    );
  };

  const tabs: ReadonlyArray<{ id: MemoryTab; label: string }> = [
    { id: "list", label: `记忆与衰减 (${graph.summary.totalMemories})` },
    { id: "graph", label: `知识图谱 (${graph.summary.entityCount})` },
    { id: "conflicts", label: `冲突消解 (${graph.summary.openConflictCount})` },
  ];

  const handleTabKeyDown = (index: number, event: KeyboardEvent<HTMLButtonElement>) => {
    if (!["ArrowRight", "ArrowLeft", "Home", "End"].includes(event.key)) return;
    event.preventDefault();
    const next = event.key === "Home"
      ? 0
      : event.key === "End"
        ? tabs.length - 1
        : (index + (event.key === "ArrowRight" ? 1 : -1) + tabs.length) % tabs.length;
    setActiveTab(tabs[next].id);
    tabRefs.current[next]?.focus();
  };

  const filteredMemories = useMemo(() => {
    const q = searchQuery.trim().toLowerCase();
    return graph.memories.filter((entry) => {
      if (tierFilter !== "all" && entry.decay.tier !== tierFilter) return false;
      if (!q) return true;
      return (
        entry.content.toLowerCase().includes(q) ||
        entry.scope.toLowerCase().includes(q) ||
        entry.category.toLowerCase().includes(q)
      );
    });
  }, [graph.memories, searchQuery, tierFilter]);

  if (!open) return null;

  return (
    <section className="settings-drawer workspace-drawer memory-studio-drawer" role="dialog" aria-modal="true" aria-label="长期记忆与知识图谱">
      <div className="drawer-heading">
        <div>
          <p className="eyebrow">MEMORY 2.0 · KNOWLEDGE GRAPH</p>
          <h2>长期记忆与知识图谱</h2>
        </div>
        <button ref={closeButtonRef} type="button" aria-label="关闭记忆面板" onClick={overlay.closeOverlay}>
          <Icon name="close" />
        </button>
      </div>

      <div className="memory-kpi-strip" aria-label="记忆健康度概览">
        <div className="memory-kpi">
          <span>记忆总数</span>
          <strong className="num">{graph.summary.totalMemories}</strong>
        </div>
        <div className="memory-kpi">
          <span>实体 / 三元组</span>
          <strong className="num">{graph.summary.entityCount} / {graph.summary.tripleCount}</strong>
        </div>
        <div className="memory-kpi">
          <span>平均强度</span>
          <strong className="num">{Math.round(graph.summary.averageStrength * 100)}%</strong>
        </div>
        <div className="memory-kpi">
          <span>待消解冲突</span>
          <strong className={`num ${graph.summary.openConflictCount > 0 ? "is-alert" : ""}`}>
            {graph.summary.openConflictCount}
          </strong>
        </div>
      </div>

      <div className="memory-tabs" role="tablist" aria-label="记忆工作台视图">
        {tabs.map((tab, index) => (
          <button
            key={tab.id}
            ref={(el) => { tabRefs.current[index] = el; }}
            type="button"
            role="tab"
            aria-selected={activeTab === tab.id}
            tabIndex={activeTab === tab.id ? 0 : -1}
            className={activeTab === tab.id ? "active" : ""}
            onClick={() => setActiveTab(tab.id)}
            onKeyDown={(e) => handleTabKeyDown(index, e)}
          >
            {tab.label}
          </button>
        ))}
      </div>

      {(memory.error || graphError) && (
        <div className="workspace-error" role="alert">
          <span>{memory.error || graphError}</span>
          <button type="button" onClick={() => runUiAction(memory.recover())}>重新同步</button>
        </div>
      )}

      {selectedTracebackId && (
        <MemoryTracebackPanel
          traceback={traceback}
          loading={tracebackLoading}
          error={tracebackError}
          onClose={() => {
            setSelectedTracebackId("");
            setTraceback(null);
          }}
          onSelectMemory={(id) => void handleInspectMemory(id)}
        />
      )}

      {activeTab === "list" && (
        <div role="tabpanel" aria-label="记忆列表与时间衰减">
          <form className="memory-add-form" onSubmit={(e) => void handleAddMemory(e)}>
            <input
              type="text"
              aria-label="新增长期记忆内容"
              placeholder="记录一条长期偏好、项目事实或待办（自动抽取实体与冲突检测）…"
              value={newContent}
              onChange={(e) => setNewContent(e.target.value)}
              maxLength={1200}
            />
            <div className="memory-add-controls">
              <select aria-label="记忆类别" value={newCategory} onChange={(e) => setNewCategory(e.target.value)}>
                {MEMORY_CATEGORIES.map((cat) => (
                  <option key={cat} value={cat}>{CATEGORY_LABELS[cat] ?? cat}</option>
                ))}
              </select>
              <input
                type="text"
                aria-label="记忆作用域"
                value={newScope}
                onChange={(e) => setNewScope(e.target.value)}
                placeholder="global 或 project:id"
              />
              <button type="submit" className="memory-primary-btn" disabled={!newContent.trim() || memory.saving}>
                {memory.saving ? "保存中…" : "写入记忆"}
              </button>
            </div>
          </form>

          <div className="workspace-toolbar memory-filter-toolbar">
            <input
              type="search"
              aria-label="筛选记忆"
              placeholder="搜索记忆内容或作用域…"
              value={searchQuery}
              onChange={(e) => setSearchQuery(e.target.value)}
            />
            <select aria-label="按衰减层级筛选" value={tierFilter} onChange={(e) => setTierFilter(e.target.value)}>
              <option value="all">全部状态</option>
              <option value="pinned">已固定</option>
              <option value="fresh">新鲜 (&ge;75%)</option>
              <option value="active">活跃 (45–74%)</option>
              <option value="fading">衰减中 (20–44%)</option>
              <option value="stale">陈旧 (&lt;20%)</option>
              <option value="expired">已过期</option>
            </select>
            <button
              className="message-action danger"
              type="button"
              disabled={!memory.memories.length || memory.clearing}
              onClick={() => {
                if (window.confirm("确定清空全部长期记忆？")) runUiAction(memory.clear());
              }}
            >
              {memory.clearing ? "清空中…" : "全部清空"}
            </button>
          </div>

          <div className="workspace-list">
            {!filteredMemories.length && (
              <p className="history-empty">
                {memory.loading ? "加载中…" : memory.memories.length ? "没有匹配的记忆条目" : "还没有长期记忆"}
              </p>
            )}
            {filteredMemories.map((entry) => {
              const strengthPct = Math.round(entry.decay.effectiveStrength * 100);
              return (
                <div className={`workspace-item memory-item ${entry.conflictIds.length ? "has-conflict" : ""}`} key={entry.id}>
                  <div className="memory-entry">
                    <div className="memory-entry-meta">
                      <small>[{CATEGORY_LABELS[entry.category] ?? entry.category}] {entry.scope}</small>
                      <span className={`memory-tier-badge tier-${entry.decay.tier}`}>
                        {TIER_LABELS[entry.decay.tier] ?? entry.decay.tier} · {strengthPct}%
                      </span>
                      {entry.conflictIds.length > 0 && (
                        <button
                          type="button"
                          className="memory-badge is-conflict"
                          onClick={() => setActiveTab("conflicts")}
                        >
                          冲突 ({entry.conflictIds.length})
                        </button>
                      )}
                    </div>
                    <p>{entry.content}</p>
                    <div className="memory-decay-mini" title={`半衰期 ${entry.decay.halfLifeDays} 天 · 距今 ${entry.decay.ageDays.toFixed(1)} 天`}>
                      <div className="memory-decay-bar-track" aria-hidden="true">
                        <div className={`memory-decay-bar-fill tier-${entry.decay.tier}`} style={{ width: `${strengthPct}%` }} />
                      </div>
                      <small className="num">半衰期 {entry.decay.halfLifeDays}d · {entry.entityIds.length} 实体</small>
                    </div>
                  </div>
                  <div className="conversation-item-actions memory-item-actions">
                    <button
                      type="button"
                      className="memory-link-btn"
                      onClick={() => void handleInspectMemory(entry.id)}
                    >
                      回溯
                    </button>
                    <button
                      className="conversation-tool danger"
                      type="button"
                      title="删除"
                      aria-label="删除这条记忆"
                      disabled={memory.clearing || memory.isRemovingMemory(entry.id)}
                      onClick={() => runUiAction(memory.remove(entry.id))}
                    >
                      <Icon name="close" />
                    </button>
                  </div>
                </div>
              );
            })}
          </div>
        </div>
      )}

      {activeTab === "graph" && (
        <div role="tabpanel" aria-label="记忆知识图谱">
          <MemoryKnowledgeGraph
            graph={graph}
            rebuilding={rebuilding}
            onRebuild={() => void handleRebuildGraph()}
            onInspectMemory={(id) => void handleInspectMemory(id)}
          />
        </div>
      )}

      {activeTab === "conflicts" && (
        <div role="tabpanel" aria-label="记忆冲突消解中心">
          <MemoryConflictCenter
            conflicts={graph.conflicts}
            memories={graph.memories}
            resolvingId={resolvingId}
            onResolve={(input) => void handleResolveConflict(input)}
            onInspectMemory={(id) => void handleInspectMemory(id)}
          />
        </div>
      )}
    </section>
  );
}
