import type { MemoryTraceback } from "../../api/memoryGraphApi";

const TIER_LABELS: Record<string, string> = {
  pinned: "已固定",
  fresh: "新鲜",
  active: "活跃",
  fading: "衰减中",
  stale: "陈旧",
  expired: "已过期",
};

export function MemoryTracebackPanel({
  traceback,
  loading,
  error,
  onClose,
  onSelectMemory,
}: {
  traceback: MemoryTraceback | null;
  loading: boolean;
  error: string;
  onClose(): void;
  onSelectMemory(memoryId: string): void;
}) {
  return (
    <section className="memory-traceback-panel" aria-label="记忆可解释回溯">
      <div className="memory-traceback-head">
        <div>
          <p className="eyebrow">EXPLAINABLE TRACEBACK</p>
          <h3>可解释回溯与时间衰减审计</h3>
        </div>
        <button type="button" className="memory-secondary-btn" onClick={onClose}>
          收起回溯
        </button>
      </div>

      {loading && <p className="memory-muted">正在加载溯源链路…</p>}
      {error && <p className="workspace-error" role="alert">{error}</p>}

      {traceback && !loading && (
        <div className="memory-traceback-body">
          <div className="memory-traceback-quote">
            <small>[{traceback.memory.type}] {traceback.memory.scope} · ID: {traceback.memoryId}</small>
            <p>{traceback.memory.content}</p>
          </div>

          <div className="memory-decay-audit">
            <div className="memory-decay-row">
              <span>综合强度</span>
              <strong className="num">
                {Math.round(traceback.decay.effectiveStrength * 100)}% ({TIER_LABELS[traceback.decay.tier] ?? traceback.decay.tier})
              </strong>
            </div>
            <div className="memory-decay-bar-track" aria-hidden="true">
              <div
                className={`memory-decay-bar-fill tier-${traceback.decay.tier}`}
                style={{ width: `${Math.round(traceback.decay.effectiveStrength * 100)}%` }}
              />
            </div>
            <p className="memory-formula num">
              {traceback.decay.baseConfidence.toFixed(2)} (置信度) × {traceback.decay.decayFactor.toFixed(2)} (半衰期 {traceback.decay.halfLifeDays}d, 距今 {traceback.decay.ageDays.toFixed(1)}d) + {traceback.decay.reinforcementBoost.toFixed(2)} (强化) = {traceback.decay.effectiveStrength.toFixed(2)}
            </p>
            <p className="memory-muted">{traceback.explanation}</p>
          </div>

          {traceback.triples.length > 0 && (
            <div className="memory-traceback-block">
              <h4>抽取的事实三元组 ({traceback.triples.length})</h4>
              <ul className="memory-triple-list">
                {traceback.triples.map((triple) => (
                  <li key={triple.id} className={triple.polarity === "negative" ? "is-neg" : ""}>
                    <span className="triple-expr">
                      <b>{triple.subjectLabel}</b>
                      <em>{triple.predicate}</em>
                      <b>{triple.objectLabel}</b>
                    </span>
                    <span className="memory-badge">{triple.polarity === "negative" ? "负向" : "正向"}</span>
                  </li>
                ))}
              </ul>
            </div>
          )}

          {traceback.supersedes.length > 0 && (
            <div className="memory-traceback-block">
              <h4>取代历史 ({traceback.supersedes.length})</h4>
              <ul className="memory-lineage-list">
                {traceback.supersedes.map((rec) => (
                  <li key={`${rec.fromMemoryId}-${rec.toMemoryId}`}>
                    取代 <code>{rec.toMemoryId}</code> — {rec.reason} ({rec.resolvedAt})
                  </li>
                ))}
              </ul>
            </div>
          )}

          {traceback.linkedMemories.length > 0 && (
            <div className="memory-traceback-block">
              <h4>关联记忆 ({traceback.linkedMemories.length})</h4>
              <ul className="memory-lineage-list">
                {traceback.linkedMemories.slice(0, 5).map((linked) => (
                  <li key={linked.id}>
                    <button
                      type="button"
                      className="memory-link-btn"
                      onClick={() => onSelectMemory(linked.id)}
                    >
                      {linked.content.slice(0, 64)}
                    </button>
                    <small className="num">强度 {Math.round(linked.effectiveStrength * 100)}%</small>
                  </li>
                ))}
              </ul>
            </div>
          )}
        </div>
      )}
    </section>
  );
}
