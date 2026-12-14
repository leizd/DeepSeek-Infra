import type {
  A2aPeerSummary,
  LocalA2aAgentCard,
  McpInteropResponse,
} from "../../api/interopApi";

interface A2aFederationTabProps {
  a2a?: McpInteropResponse["a2a"];
  localAgents: LocalA2aAgentCard[];
  localAgentsError: string;
  peers: A2aPeerSummary[];
  peersLoading: boolean;
  peersError: string;
  onRetry(): void;
  onDelegatePeer(peerName: string): void;
}

function peerStatusBadge(peer: A2aPeerSummary): { label: string; className: string } {
  if (peer.status === "circuit_open") {
    return {
      label: `熔断 (${Math.ceil(peer.circuitOpenSeconds)}s)`,
      className: "interop-badge is-err",
    };
  }
  if (peer.available) {
    return {
      label: `在线 · ${peer.lastLatencyMs}ms`,
      className: "interop-badge is-ok",
    };
  }
  return { label: "不可达", className: "interop-badge is-warn" };
}

export function A2aFederationTab({
  a2a,
  localAgents,
  localAgentsError,
  peers,
  peersLoading,
  peersError,
  onRetry,
  onDelegatePeer,
}: A2aFederationTabProps) {
  return (
    <div className="interop-stack">
      <article className="interop-card">
        <div className="interop-card-head">
          <h3>外部 A2A Peer 联邦节点</h3>
          <span className="interop-muted">
            {peersLoading ? "发现中…" : `${peers.length} 个节点`}
          </span>
        </div>

        {peersError && (
          <div className="workspace-error" role="alert">
            <span>外部 A2A 节点读取失败：{peersError}</span>
            <button type="button" onClick={onRetry}>重试</button>
          </div>
        )}

        {!peersLoading && peers.length === 0 && !peersError && (
          <div className="interop-empty-box">
            <p>当前未配置外部 A2A 联邦节点。</p>
            <p className="interop-muted">
              设置 <code>A2A_CLIENT_ENABLED=true</code> 与 <code>A2A_EXTERNAL_PEERS</code> 后，可将外部 LangGraph / CrewAI / Claude Code 或远端 DeepSeek Infra 实例桥接为 <code>a2a__&lt;peer&gt;</code> 工具并在此直接测试委派。
            </p>
          </div>
        )}

        {peers.length > 0 && (
          <ul className="interop-list" aria-label="外部 A2A 节点列表">
            {peers.map((peer) => {
              const badge = peerStatusBadge(peer);
              return (
                <li key={peer.name} className="interop-list-item">
                  <div className="interop-item-top">
                    <div>
                      <strong>{peer.name}</strong>
                      <span className="interop-inline-code"> · {peer.bridgedTool}</span>
                    </div>
                    <span className={badge.className}>{badge.label}</span>
                  </div>
                  <div className="interop-chip-row">
                    <code className="interop-chip">A2A v{peer.protocolVersion || "1.0"}</code>
                    <span className="interop-chip">{peer.streaming ? "SSE 流式" : "同步 RPC"}</span>
                    {peer.skills.slice(0, 4).map((skill, idx) => (
                      <span key={skill.id ?? skill.name ?? String(idx)} className="interop-chip">
                        {skill.name || skill.id || "skill"}
                      </span>
                    ))}
                  </div>
                  <code className="interop-subline interop-break">{peer.rpcUrl || peer.url}</code>
                  {peer.lastError && (
                    <p className="interop-inline-alert" role="alert">{peer.lastError}</p>
                  )}
                  <div className="interop-item-actions">
                    <button
                      type="button"
                      className="interop-action-btn"
                      onClick={() => onDelegatePeer(peer.name)}
                    >
                      发起委派测试
                    </button>
                  </div>
                </li>
              );
            })}
          </ul>
        )}
      </article>

      <article className="interop-card">
        <div className="interop-card-head">
          <h3>本机 A2A 服务网格</h3>
          <span className={a2a?.enabled ? "interop-badge is-ok" : "interop-badge is-warn"}>
            {a2a ? (a2a.enabled ? "已启用" : "已禁用") : "检测中"}
          </span>
        </div>
        {a2a && (
          <dl className="interop-kv">
            <div>
              <dt>协商版本</dt>
              <dd className="interop-chip-row">
                {a2a.protocolVersions.map((ver) => (
                  <code key={ver} className="interop-chip">v{ver}</code>
                ))}
              </dd>
            </div>
            <div>
              <dt>v1.0 方法</dt>
              <dd className="interop-chip-row">
                {a2a.v1Methods.map((method) => (
                  <code key={method} className="interop-chip">{method}</code>
                ))}
              </dd>
            </div>
            <div>
              <dt>发现端点</dt>
              <dd className="interop-chip-row">
                {a2a.discoveryPaths.map((path) => (
                  <code key={path} className="interop-chip">{path}</code>
                ))}
              </dd>
            </div>
          </dl>
        )}

        {localAgentsError && (
          <p className="interop-inline-alert" role="alert">
            本机 Agent 卡片读取受限：{localAgentsError}
          </p>
        )}

        {localAgents.length > 0 && (
          <ul className="interop-list" aria-label="本机 A2A Agent 列表">
            {localAgents.map((agent) => (
              <li key={agent.name} className="interop-list-item">
                <div className="interop-item-top">
                  <strong>{agent.name}</strong>
                  <span className="interop-badge is-ok">
                    {agent.capabilities?.streaming ? "Streaming" : "RPC"}
                  </span>
                </div>
                {agent.description && <p className="interop-desc">{agent.description}</p>}
                {agent.url && <code className="interop-subline interop-break">{agent.url}</code>}
              </li>
            ))}
          </ul>
        )}
      </article>
    </div>
  );
}
