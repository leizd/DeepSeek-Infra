import type { EvalTrendPoint } from "../../api/evalDashboardApi";

export function EvalTrendChart({
  title,
  points,
}: {
  title: string;
  points: readonly EvalTrendPoint[];
}) {
  if (!points.length) {
    return (
      <div className="eval-card">
        <h3>{title}</h3>
        <p className="eval-muted">暂无该套件的历史版本报告数据。</p>
      </div>
    );
  }

  const width = 560;
  const height = 152;
  const padL = 38;
  const padR = 16;
  const padT = 18;
  const padB = 30;
  const plotW = width - padL - padR;
  const plotH = height - padT - padB;

  const coords = points.map((pt, idx) => {
    const x = points.length === 1
      ? padL + plotW / 2
      : padL + (idx / (points.length - 1)) * plotW;
    const clamped = Math.max(0, Math.min(1, pt.score));
    const y = padT + (1 - clamped) * plotH;
    return { pt, x, y };
  });

  const polyline = coords.map((c) => `${c.x.toFixed(1)},${c.y.toFixed(1)}`).join(" ");
  const latest = points[points.length - 1];

  return (
    <div className="eval-card">
      <div className="eval-card-head">
        <h3>{title}</h3>
        <span className={`eval-badge ${latest.status === "PASS" ? "is-ok" : "is-warn"} num`}>
          v{latest.version} · {(latest.score * 100).toFixed(1)}%
        </span>
      </div>
      <svg
        className="eval-trend-svg"
        viewBox={`0 0 ${width} ${height}`}
        role="img"
        aria-label={`${title} 趋势图，共 ${points.length} 个版本，最新得分 ${(latest.score * 100).toFixed(1)}%`}
      >
        {[0, 0.5, 1].map((tick) => {
          const y = padT + (1 - tick) * plotH;
          return (
            <g key={tick}>
              <line x1={padL} y1={y} x2={width - padR} y2={y} stroke="var(--hairw)" strokeDasharray="3 3" />
              <text x={padL - 6} y={y + 3} textAnchor="end" className="eval-axis-text">
                {Math.round(tick * 100)}%
              </text>
            </g>
          );
        })}

        {coords.length > 1 && (
          <polyline
            fill="none"
            stroke="var(--green)"
            strokeWidth="2"
            points={polyline}
          />
        )}

        {coords.map(({ pt, x, y }, index) => {
          const showLabel = index === 0 || index === coords.length - 1 || index % Math.max(1, Math.floor(coords.length / 4)) === 0;
          return (
            <g key={`${pt.version}-${index}`}>
              <rect
                x={x - 3.5}
                y={y - 3.5}
                width={7}
                height={7}
                fill={pt.status === "PASS" ? "var(--green)" : "var(--red)"}
                stroke="var(--paper)"
                strokeWidth="1"
              />
              {showLabel && (
                <text x={x} y={height - 10} textAnchor="middle" className="eval-axis-text">
                  v{pt.version}
                </text>
              )}
            </g>
          );
        })}
      </svg>
    </div>
  );
}
