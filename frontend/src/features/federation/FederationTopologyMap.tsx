import type { FederationLocalNode, FederationPeerRecord } from "../../api/federationApi";

const STATE_LABELS: Record<string, string> = {
  PENDING: "待核验",
  VERIFIED: "已核验",
  ACTIVE: "已激活",
  SUSPENDED: "已暂停",
  REVOKED: "已吊销",
};

export function FederationTopologyMap({
  localNode,
  peers,
  selectedFleetId,
  onSelectPeer,
}: {
  localNode: FederationLocalNode;
  peers: readonly FederationPeerRecord[];
  selectedFleetId: string;
  onSelectPeer(fleetId: string): void;
}) {
  const cx = 300;
  const cy = 148;
  const rx = 205;
  const ry = 102;

  return (
    <div className="fed-map-wrap">
      <svg
        className="fed-map-svg"
        viewBox="0 0 600 296"
        role="img"
        aria-label={`Fleet 联邦拓扑图：本地节点 ${localNode.fleetId}，连接 ${peers.length} 个远端 Fleet`}
      >
        <defs>
          <marker id="fed-arrow-active" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="5" markerHeight="5" orient="auto">
            <path d="M 0 1 L 10 5 L 0 9 z" fill="var(--green)" />
          </marker>
          <marker id="fed-arrow-muted" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="5" markerHeight="5" orient="auto">
            <path d="M 0 1 L 10 5 L 0 9 z" fill="var(--weak)" />
          </marker>
        </defs>

        {peers.map((peer, idx) => {
          const angle = (idx / Math.max(1, peers.length)) * Math.PI * 2 - Math.PI / 2;
          const x = cx + Math.cos(angle) * rx;
          const y = cy + Math.sin(angle) * ry;
          const active = peer.state === "ACTIVE";
          const revoked = peer.state === "REVOKED";
          const stroke = active ? "var(--green)" : revoked ? "var(--red)" : "var(--weak)";
          return (
            <g key={`edge-${peer.fleetId}`}>
              <line
                x1={cx}
                y1={cy}
                x2={x}
                y2={y}
                stroke={stroke}
                strokeWidth={active ? 1.8 : 1.2}
                strokeDasharray={active ? undefined : "4 3"}
                markerEnd={active ? "url(#fed-arrow-active)" : "url(#fed-arrow-muted)"}
              />
              <text
                x={(cx + x) / 2}
                y={(cy + y) / 2 - 4}
                textAnchor="middle"
                className="fed-edge-label"
              >
                {peer.failureDomainMetadata.region}
              </text>
            </g>
          );
        })}

        {/* Local Hub */}
        <g>
          <rect x={cx - 72} y={cy - 26} width={144} height={52} fill="var(--ink)" stroke="var(--ink)" strokeWidth="1.5" />
          <text x={cx} y={cy - 7} textAnchor="middle" className="fed-hub-eyebrow">LOCAL FLEET</text>
          <text x={cx} y={cy + 9} textAnchor="middle" className="fed-hub-title">{localNode.fleetId}</text>
          <text x={cx} y={cy + 21} textAnchor="middle" className="fed-hub-sub">Rust Ed25519 Custody</text>
        </g>

        {/* Remote Peers */}
        {peers.map((peer, idx) => {
          const angle = (idx / Math.max(1, peers.length)) * Math.PI * 2 - Math.PI / 2;
          const x = cx + Math.cos(angle) * rx;
          const y = cy + Math.sin(angle) * ry;
          const selected = selectedFleetId === peer.fleetId;
          const fill = peer.state === "ACTIVE"
            ? "var(--quote)"
            : peer.state === "REVOKED"
              ? "var(--pink)"
              : selected
                ? "var(--hl)"
                : "var(--paper)";
          const border = peer.state === "ACTIVE"
            ? "var(--green)"
            : peer.state === "REVOKED"
              ? "var(--red)"
              : "var(--ink)";
          return (
            <g
              key={peer.fleetId}
              className="fed-peer-node"
              role="button"
              tabIndex={0}
              aria-label={`远端 Fleet ${peer.displayName}，状态 ${STATE_LABELS[peer.state] ?? peer.state}`}
              onClick={() => onSelectPeer(peer.fleetId)}
              onKeyDown={(e) => {
                if (e.key === "Enter" || e.key === " ") {
                  e.preventDefault();
                  onSelectPeer(peer.fleetId);
                }
              }}
            >
              <rect
                x={x - 68}
                y={y - 22}
                width={136}
                height={44}
                fill={fill}
                stroke={border}
                strokeWidth={selected ? 2.2 : 1.2}
              />
              <text x={x} y={y - 4} textAnchor="middle" className="fed-node-title">
                {peer.displayName.slice(0, 16)}
              </text>
              <text x={x} y={y + 12} textAnchor="middle" className="fed-node-sub">
                {STATE_LABELS[peer.state] ?? peer.state} · {peer.custodyMode === "RECOVERY_CAPABLE" ? "可恢复" : "冷保管"}
              </text>
            </g>
          );
        })}
      </svg>
      <div className="fed-map-legend">
        <span><i className="fed-swatch is-local" />本地主控 Fleet</span>
        <span><i className="fed-swatch is-active" />ACTIVE 已签名互信</span>
        <span><i className="fed-swatch is-pending" />PENDING / VERIFIED</span>
        <span><i className="fed-swatch is-revoked" />REVOKED 已吊销</span>
      </div>
    </div>
  );
}
