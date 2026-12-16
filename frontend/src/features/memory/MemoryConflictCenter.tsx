import type {
  MemoryGraphConflict,
  MemoryWithDecay,
  ResolveConflictInput,
} from "../../api/memoryGraphApi";

const KIND_LABELS: Record<string, string> = {
  attribute_conflict: "属性值冲突",
  polarity_conflict: "正反向立场冲突",
  legacy_key: "同键偏好冲突",
};

export function MemoryConflictCenter({
  conflicts,
  memories,
  resolvingId,
  onResolve,
  onInspectMemory,
}: {
  conflicts: readonly MemoryGraphConflict[];
  memories: readonly MemoryWithDecay[];
  resolvingId: string;
  onResolve(input: ResolveConflictInput): void;
  onInspectMemory(memoryId: string): void;
}) {
  const memoryMap = new Map(memories.map((m) => [m.id, m]));
  const openConflicts = conflicts.filter((c) => !c.dismissed);

  if (!openConflicts.length) {
    return (
      <div className="memory-empty-card" role="status">
        <p>未检测到未解决的记忆冲突。知识图谱中的属性断言与极性立场当前保持一致。</p>
      </div>
    );
  }

  return (
    <div className="memory-conflict-list" aria-label="记忆冲突消解列表">
      {openConflicts.map((conflict) => {
        const busy = resolvingId === conflict.conflictId;
        return (
          <article className="memory-conflict-card" key={conflict.conflictId}>
            <header className="memory-conflict-head">
              <div>
                <span className="memory-badge is-conflict">
                  {KIND_LABELS[conflict.kind] ?? conflict.kind}
                </span>
                <strong>{conflict.subject} · {conflict.predicate}</strong>
              </div>
              <span className="memory-badge">{conflict.scope}</span>
            </header>
            <p className="memory-conflict-explain">{conflict.explanation}</p>

            <div className="memory-conflict-candidates">
              {conflict.memoryIds.map((memId) => {
                const mem = memoryMap.get(memId);
                return (
                  <div className="memory-conflict-candidate" key={memId}>
                    <div className="memory-conflict-candidate-text">
                      <small className="num">
                        ID: {memId}
                        {mem && ` · 强度 ${Math.round(mem.decay.effectiveStrength * 100)}% · ${mem.updatedAt.slice(0, 10)}`}
                      </small>
                      <p>{mem ? mem.content : "(记忆条目已移除)"}</p>
                    </div>
                    <div className="memory-conflict-candidate-actions">
                      <button
                        type="button"
                        className="memory-primary-btn"
                        disabled={busy || !mem}
                        onClick={() =>
                          onResolve({
                            conflictId: conflict.conflictId,
                            strategy: "supersede",
                            keepMemoryId: memId,
                          })
                        }
                      >
                        {busy ? "处理中…" : "保留此条并取代其余"}
                      </button>
                      {mem && (
                        <button
                          type="button"
                          className="memory-link-btn"
                          onClick={() => onInspectMemory(memId)}
                        >
                          回溯
                        </button>
                      )}
                    </div>
                  </div>
                );
              })}
            </div>

            <footer className="memory-conflict-footer">
              <button
                type="button"
                className="memory-secondary-btn"
                disabled={busy}
                onClick={() =>
                  onResolve({
                    conflictId: conflict.conflictId,
                    strategy: "dismiss",
                  })
                }
              >
                保留全部并忽略冲突
              </button>
            </footer>
          </article>
        );
      })}
    </div>
  );
}
