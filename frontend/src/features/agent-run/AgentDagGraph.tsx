import { useMemo } from "react";

export interface AgentDagNode {
  id: string;
  label: string;
  dependsOn: string[];
  status?: "pending" | "running" | "done" | "error";
  durationMs?: number;
  canRerun?: boolean;
}

const PHASE_LABELS: Record<string, string> = {
  researcher: "资料检索",
  coder: "代码分析",
  reasoner: "推理",
  critic: "反驳审查",
  leader: "综合汇总",
};

export function agentPhaseLabel(id: string): string {
  return PHASE_LABELS[id] ?? id;
}

export function wouldCreateCycle(
  nodes: ReadonlyArray<{ id: string; dependsOn: readonly string[] }>,
  nodeId: string,
  candidateDep: string,
): boolean {
  if (nodeId === candidateDep) return true;
  const depMap = new Map(nodes.map((n) => [n.id, new Set(n.dependsOn)]));
  const visited = new Set<string>();
  const stack = [candidateDep];
  while (stack.length) {
    const current = stack.pop()!;
    if (current === nodeId) return true;
    if (visited.has(current)) continue;
    visited.add(current);
    for (const next of depMap.get(current) ?? []) {
      stack.push(next);
    }
  }
  return false;
}

interface PlacedNode {
  node: AgentDagNode;
  layer: number;
  x: number;
  y: number;
}

function layoutDag(nodes: readonly AgentDagNode[]): { placed: PlacedNode[]; width: number; height: number } {
  const byId = new Map(nodes.map((n) => [n.id, n]));
  const layerMap = new Map<string, number>();

  function resolveLayer(id: string, trail = new Set<string>()): number {
    const cached = layerMap.get(id);
    if (cached !== undefined) return cached;
    if (trail.has(id)) return 0;
    trail.add(id);
    const node = byId.get(id);
    if (!node || !node.dependsOn.length) {
      layerMap.set(id, 0);
      return 0;
    }
    let maxParent = -1;
    for (const dep of node.dependsOn) {
      if (byId.has(dep)) {
        maxParent = Math.max(maxParent, resolveLayer(dep, new Set(trail)));
      }
    }
    const layer = maxParent + 1;
    layerMap.set(id, layer);
    return layer;
  }

  for (const node of nodes) resolveLayer(node.id);

  const columns = new Map<number, AgentDagNode[]>();
  let maxLayer = 0;
  for (const node of nodes) {
    const layer = layerMap.get(node.id) ?? 0;
    maxLayer = Math.max(maxLayer, layer);
    const list = columns.get(layer) ?? [];
    list.push(node);
    columns.set(layer, list);
  }

  const colW = 148;
  const rowH = 56;
  const maxRows = Math.max(1, ...[...columns.values()].map((c) => c.length));
  const width = Math.max(320, (maxLayer + 1) * colW + 24);
  const height = Math.max(92, maxRows * rowH + 24);

  const placed: PlacedNode[] = [];
  for (let layer = 0; layer <= maxLayer; layer++) {
    const col = columns.get(layer) ?? [];
    const totalH = col.length * rowH;
    const startY = (height - totalH) / 2 + rowH / 2;
    col.forEach((node, idx) => {
      placed.push({
        node,
        layer,
        x: 78 + layer * colW,
        y: startY + idx * rowH,
      });
    });
  }

  return { placed, width, height };
}

export function AgentDagGraph({
  nodes,
  busy = false,
  onRerunNode,
}: {
  nodes: readonly AgentDagNode[];
  busy?: boolean;
  onRerunNode?(phase: string): void;
}) {
  const { placed, width, height } = useMemo(() => layoutDag(nodes), [nodes]);
  const posById = useMemo(() => new Map(placed.map((p) => [p.node.id, p])), [placed]);

  if (!nodes.length) return null;

  return (
    <div style={{ margin: "0 0 10px", border: "1px solid var(--hairw)", background: "var(--paper)" }}>
      <svg
        style={{ display: "block", width: "100%", height: "auto", maxHeight: "180px" }}
        viewBox={`0 0 ${width} ${height}`}
        role="img"
        aria-label={`Agent DAG 拓扑图，共 ${nodes.length} 个执行节点`}
      >
        <defs>
          <marker id="agent-dag-arrow" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="5" markerHeight="5" orient="auto">
            <path d="M 0 1 L 10 5 L 0 9 z" fill="var(--ink)" />
          </marker>
        </defs>

        {placed.flatMap(({ node, x, y }) =>
          node.dependsOn.map((depId) => {
            const from = posById.get(depId);
            if (!from) return null;
            const x1 = from.x + 56;
            const y1 = from.y;
            const x2 = x - 56;
            const y2 = y;
            const midX = (x1 + x2) / 2;
            return (
              <path
                key={`${depId}->${node.id}`}
                d={`M ${x1} ${y1} C ${midX} ${y1}, ${midX} ${y2}, ${x2} ${y2}`}
                fill="none"
                stroke="var(--ink)"
                strokeWidth="1.25"
                markerEnd="url(#agent-dag-arrow)"
              />
            );
          }),
        )}

        {placed.map(({ node, x, y }) => {
          const fill = node.status === "done"
            ? "var(--quote)"
            : node.status === "running"
              ? "var(--hl)"
              : node.status === "error"
                ? "var(--pink)"
                : "var(--paper)";
          const stroke = node.status === "error"
            ? "var(--red)"
            : node.status === "done" || node.status === "running"
              ? "var(--green)"
              : "var(--ink)";
          const sub = node.status === "done" && typeof node.durationMs === "number"
            ? `${(node.durationMs / 1000).toFixed(1)}s`
            : node.status === "running"
              ? "运行中"
              : node.status === "error"
                ? "失败"
                : node.dependsOn.length
                  ? `依赖 ${node.dependsOn.length}`
                  : "入口";
          return (
            <g key={node.id}>
              <rect x={x - 56} y={y - 19} width={112} height={38} fill={fill} stroke={stroke} strokeWidth="1.2" />
              <text x={x} y={y - 3} textAnchor="middle" fontSize="11" fontWeight="700" fill="var(--ink)">{node.label}</text>
              <text x={x} y={y + 12} textAnchor="middle" fontSize="9" fontFamily="var(--mono)" fill="var(--weak)">{sub}</text>
            </g>
          );
        })}
      </svg>

      {onRerunNode && nodes.some((n) => n.canRerun) && (
        <div
          aria-label="单节点重跑快捷控制"
          style={{ display: "flex", flexWrap: "wrap", gap: "6px", alignItems: "center", padding: "6px 8px", borderTop: "1px solid var(--hairw)" }}
        >
          <span style={{ color: "var(--weak)", fontSize: "0.66rem" }}>单节点重跑</span>
          {nodes.filter((n) => n.canRerun).map((node) => (
            <button
              key={node.id}
              type="button"
              disabled={busy}
              style={{ padding: "3px 8px", border: "1px solid var(--hairw)", color: "var(--ink)", background: "var(--paper)", fontSize: "0.66rem" }}
              onClick={() => onRerunNode(node.id)}
            >
              重跑 {node.label}
            </button>
          ))}
        </div>
      )}
    </div>
  );
}
