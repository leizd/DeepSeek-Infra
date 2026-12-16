import { useMemo, useState } from "react";

import type {
  MemoryEntityNode,
  MemoryGraphEdge,
  MemoryGraphSnapshot,
} from "../../api/memoryGraphApi";

const ENTITY_TYPE_LABELS: Record<string, string> = {
  person: "主体",
  project: "项目",
  technology: "技术",
  tool: "工具",
  preference: "偏好",
  task: "待办",
  location: "位置/时区",
  concept: "概念",
};

interface PositionedNode {
  node: MemoryEntityNode;
  x: number;
  y: number;
  radius: number;
  isHub: boolean;
}

function layoutGraphNodes(nodes: readonly MemoryEntityNode[]): PositionedNode[] {
  const cx = 310;
  const cy = 165;
  const hubs = nodes.filter((n) => n.entityType === "person" || n.entityType === "project");
  const leaves = nodes.filter((n) => n.entityType !== "person" && n.entityType !== "project");
  const positioned: PositionedNode[] = [];

  if (hubs.length === 1) {
    positioned.push({ node: hubs[0], x: cx, y: cy, radius: 22, isHub: true });
  } else {
    hubs.forEach((node, index) => {
      const angle = (index / Math.max(1, hubs.length)) * Math.PI * 2 - Math.PI / 2;
      positioned.push({
        node,
        x: cx + Math.cos(angle) * 68,
        y: cy + Math.sin(angle) * 46,
        radius: 18,
        isHub: true,
      });
    });
  }

  const ringCount = leaves.length;
  leaves.forEach((node, index) => {
    const angle = (index / Math.max(1, ringCount)) * Math.PI * 2 - Math.PI / 2;
    const rx = ringCount > 10 ? (index % 2 === 0 ? 235 : 165) : 210;
    const ry = ringCount > 10 ? (index % 2 === 0 ? 132 : 95) : 122;
    positioned.push({
      node,
      x: cx + Math.cos(angle) * rx,
      y: cy + Math.sin(angle) * ry,
      radius: Math.min(18, 10 + Math.min(4, node.mentionCount) * 2),
      isHub: false,
    });
  });

  return positioned;
}

export function MemoryKnowledgeGraph({
  graph,
  rebuilding,
  onRebuild,
  onInspectMemory,
}: {
  graph: MemoryGraphSnapshot;
  rebuilding: boolean;
  onRebuild(): void;
  onInspectMemory(memoryId: string): void;
}) {
  const [selectedNodeId, setSelectedNodeId] = useState<string>("");
  const [entityFilter, setEntityFilter] = useState<string>("all");

  const visibleNodes = useMemo(
    () =>
      entityFilter === "all"
        ? graph.nodes
        : graph.nodes.filter((n) => n.entityType === entityFilter || n.entityType === "person"),
    [entityFilter, graph.nodes],
  );

  const positioned = useMemo(() => layoutGraphNodes(visibleNodes), [visibleNodes]);
  const posById = useMemo(() => new Map(positioned.map((item) => [item.node.id, item])), [positioned]);

  const visibleEdges = useMemo(
    () => graph.edges.filter((edge) => posById.has(edge.source) && posById.has(edge.target)),
    [graph.edges, posById],
  );

  const selectedNode = visibleNodes.find((n) => n.id === selectedNodeId) ?? visibleNodes[0] ?? null;
  const connectedIds = useMemo(() => {
    const set = new Set<string>();
    if (!selectedNode) return set;
    set.add(selectedNode.id);
    for (const edge of visibleEdges) {
      if (edge.source === selectedNode.id) set.add(edge.target);
      if (edge.target === selectedNode.id) set.add(edge.source);
    }
    return set;
  }, [selectedNode, visibleEdges]);

  const relatedTriples = useMemo(
    () =>
      selectedNode
        ? graph.triples.filter((t) => t.subjectId === selectedNode.id || t.objectId === selectedNode.id)
        : [],
    [graph.triples, selectedNode],
  );

  const entityTypes = useMemo(() => {
    const types = new Set(graph.nodes.map((n) => n.entityType));
    return ["all", ...types];
  }, [graph.nodes]);

  if (!graph.nodes.length) {
    return (
      <div className="memory-empty-card" role="status">
        <p>当前暂无可绘制的实体与事实三元组。添加记忆后将自动抽取实体关系与衰减权重。</p>
      </div>
    );
  }

  return (
    <div className="memory-graph-section">
      <div className="memory-graph-toolbar">
        <div className="memory-filter-pills" role="group" aria-label="按实体类型筛选">
          {entityTypes.map((type) => (
            <button
              key={type}
              type="button"
              className={entityFilter === type ? "active" : ""}
              onClick={() => setEntityFilter(type)}
            >
              {type === "all" ? "全部实体" : (ENTITY_TYPE_LABELS[type] ?? type)}
            </button>
          ))}
        </div>
        <button type="button" className="memory-secondary-btn" disabled={rebuilding} onClick={onRebuild}>
          {rebuilding ? "重建中…" : "重建图谱"}
        </button>
      </div>

      <div className="memory-graph-canvas-wrap">
        <svg
          className="memory-graph-svg"
          viewBox="0 0 620 330"
          role="img"
          aria-label={`记忆知识图谱，包含 ${visibleNodes.length} 个实体与 ${visibleEdges.length} 条关系边`}
        >
          <defs>
            <marker id="mem-arrow-fact" viewBox="0 0 10 10" refX="10" refY="5" markerWidth="5" markerHeight="5" orient="auto-start-reverse">
              <path d="M 0 1 L 10 5 L 0 9 z" fill="var(--ink)" />
            </marker>
            <marker id="mem-arrow-conflict" viewBox="0 0 10 10" refX="10" refY="5" markerWidth="5" markerHeight="5" orient="auto-start-reverse">
              <path d="M 0 1 L 10 5 L 0 9 z" fill="var(--red)" />
            </marker>
          </defs>

          {visibleEdges.map((edge: MemoryGraphEdge) => {
            const from = posById.get(edge.source);
            const to = posById.get(edge.target);
            if (!from || !to) return null;
            const isActive = !selectedNode || (connectedIds.has(edge.source) && connectedIds.has(edge.target));
            const isConflict = edge.kind === "contradicts";
            const midX = (from.x + to.x) / 2;
            const midY = (from.y + to.y) / 2;
            return (
              <g key={edge.id} opacity={isActive ? 1 : 0.22}>
                <line
                  x1={from.x}
                  y1={from.y}
                  x2={to.x}
                  y2={to.y}
                  stroke={isConflict ? "var(--red)" : "var(--ink)"}
                  strokeWidth={isConflict ? 1.8 : Math.max(1, edge.weight * 1.8)}
                  strokeDasharray={isConflict ? "4 3" : undefined}
                  markerEnd={isConflict ? "url(#mem-arrow-conflict)" : "url(#mem-arrow-fact)"}
                />
                {isActive && (
                  <text
                    x={midX}
                    y={midY - 4}
                    textAnchor="middle"
                    className={`memory-edge-label ${isConflict ? "is-conflict" : ""}`}
                  >
                    {edge.relation}
                  </text>
                )}
              </g>
            );
          })}

          {positioned.map(({ node, x, y, radius, isHub }) => {
            const selected = selectedNode?.id === node.id;
            const active = !selectedNode || connectedIds.has(node.id);
            const fill = node.hasConflict
              ? "var(--pink)"
              : selected
                ? "var(--hl)"
                : isHub
                  ? "var(--ink)"
                  : "var(--quote)";
            const textColor = isHub && !selected && !node.hasConflict ? "var(--paper)" : "var(--ink)";
            const shortLabel = node.label.length > 14 ? `${node.label.slice(0, 13)}…` : node.label;
            return (
              <g
                key={node.id}
                className="memory-graph-node"
                opacity={active ? 1 : 0.28}
                role="button"
                tabIndex={0}
                aria-label={`实体 ${node.label}，类型 ${node.entityType}，强度 ${Math.round(node.effectiveStrength * 100)}%`}
                onClick={() => setSelectedNodeId(node.id)}
                onKeyDown={(e) => {
                  if (e.key === "Enter" || e.key === " ") {
                    e.preventDefault();
                    setSelectedNodeId(node.id);
                  }
                }}
              >
                <rect
                  x={x - Math.max(radius * 2.1, shortLabel.length * 4.2 + 12)}
                  y={y - 13}
                  width={Math.max(radius * 4.2, shortLabel.length * 8.4 + 24)}
                  height={26}
                  fill={fill}
                  stroke={node.hasConflict ? "var(--red)" : selected ? "var(--green)" : "var(--ink)"}
                  strokeWidth={selected ? 2 : 1}
                />
                <text x={x} y={y + 4} textAnchor="middle" fill={textColor} className="memory-node-label">
                  {shortLabel}
                </text>
              </g>
            );
          })}
        </svg>

        <div className="memory-graph-legend">
          <span><i className="legend-swatch is-hub" />主体/项目</span>
          <span><i className="legend-swatch is-entity" />技术/偏好/概念</span>
          <span><i className="legend-swatch is-conflict" />存在冲突</span>
          <span className="num">实线=事实三元组 · 虚线=冲突边</span>
        </div>
      </div>

      {selectedNode && (
        <div className="memory-node-inspector" aria-label="选中实体详情">
          <div className="memory-inspector-head">
            <div>
              <strong>{selectedNode.label}</strong>
              <small>
                {ENTITY_TYPE_LABELS[selectedNode.entityType] ?? selectedNode.entityType} · {selectedNode.scope} · 提及 {selectedNode.mentionCount} 次
              </small>
            </div>
            <span className="memory-strength-pill num">
              强度 {Math.round(selectedNode.effectiveStrength * 100)}%
            </span>
          </div>

          {relatedTriples.length > 0 && (
            <ul className="memory-triple-list">
              {relatedTriples.slice(0, 8).map((triple) => (
                <li key={triple.id} className={triple.polarity === "negative" ? "is-neg" : ""}>
                  <span className="triple-expr">
                    <b>{triple.subjectLabel}</b>
                    <em>{triple.predicate}</em>
                    <b>{triple.objectLabel}</b>
                  </span>
                  <button
                    type="button"
                    className="memory-link-btn"
                    onClick={() => onInspectMemory(triple.memoryId)}
                  >
                    回溯来源
                  </button>
                </li>
              ))}
            </ul>
          )}
        </div>
      )}
    </div>
  );
}
