import type { ExternalMcpToolsResponse, McpInteropResponse } from "../../api/interopApi";

interface McpInteropTabProps {
  interop?: McpInteropResponse;
  interopLoading: boolean;
  interopError: string;
  externalTools?: ExternalMcpToolsResponse;
  externalLoading: boolean;
  externalError: string;
  onRetry(): void;
}

function statusBadgeClass(status: string, available: boolean): string {
  if (status === "circuit_open") return "interop-badge is-err";
  if (available || status === "ok") return "interop-badge is-ok";
  return "interop-badge is-warn";
}

function riskBadgeClass(risk: string): string {
  if (risk === "high") return "interop-badge is-err";
  if (risk === "medium") return "interop-badge is-warn";
  return "interop-badge is-ok";
}

export function McpInteropTab({
  interop,
  interopLoading,
  interopError,
  externalTools,
  externalLoading,
  externalError,
  onRetry,
}: McpInteropTabProps) {
  if (interopLoading && !interop) {
    return <p className="interop-empty" role="status">正在读取 MCP 协议栈诊断信息…</p>;
  }

  if (interopError && !interop) {
    return (
      <div className="workspace-error" role="alert">
        <span>MCP 协议状态读取失败：{interopError}</span>
        <button type="button" onClick={onRetry}>重试</button>
      </div>
    );
  }

  const mcp = interop?.mcp;
  const oauth = mcp?.oauth;
  const stateless = mcp?.stateless;
  const elicitation = mcp?.elicitation;
  const servers = externalTools?.servers ?? [];
  const tools = externalTools?.tools ?? [];

  return (
    <div className="interop-stack">
      {mcp && (
        <>
          <article className="interop-card">
            <div className="interop-card-head">
              <h3>Streamable HTTP 传输层</h3>
              <span className="interop-badge is-ok">{mcp.endpoint}</span>
            </div>
            <dl className="interop-kv">
              <div>
                <dt>支持动词</dt>
                <dd><code>{mcp.methods.join(" / ")}</code></dd>
              </div>
              <div>
                <dt>协议版本</dt>
                <dd className="interop-chip-row">
                  {mcp.protocolVersions.map((ver) => (
                    <code key={ver} className="interop-chip">{ver}</code>
                  ))}
                </dd>
              </div>
            </dl>
          </article>

          <article className="interop-card">
            <div className="interop-card-head">
              <h3>OAuth 2.1 受保护资源 (RFC 9728)</h3>
              <span
                className={
                  oauth?.configured
                    ? "interop-badge is-ok"
                    : oauth?.enabled
                      ? "interop-badge is-err"
                      : "interop-badge is-warn"
                }
              >
                {oauth?.configured ? "受保护" : oauth?.enabled ? "配置异常" : "未启用"}
              </span>
            </div>
            {oauth?.error && (
              <p className="interop-inline-alert" role="alert">配置错误：{oauth.error}</p>
            )}
            <dl className="interop-kv">
              <div>
                <dt>发现路径</dt>
                <dd className="interop-chip-row">
                  {(oauth?.metadataPaths ?? []).map((path) => (
                    <code key={path} className="interop-chip">{path}</code>
                  ))}
                </dd>
              </div>
              {oauth?.issuer && (
                <div>
                  <dt>授权签发方</dt>
                  <dd><code className="interop-break">{oauth.issuer}</code></dd>
                </div>
              )}
              {oauth?.resource && (
                <div>
                  <dt>资源标识</dt>
                  <dd><code className="interop-break">{oauth.resource}</code></dd>
                </div>
              )}
              {oauth?.scopesSupported && oauth.scopesSupported.length > 0 && (
                <div>
                  <dt>权限 Scope</dt>
                  <dd className="interop-chip-row">
                    {oauth.scopesSupported.map((scope) => (
                      <code key={scope} className="interop-chip">{scope}</code>
                    ))}
                  </dd>
                </div>
              )}
              {oauth?.configured && (
                <div>
                  <dt>自省缓存</dt>
                  <dd>
                    TTL <code>{oauth.cacheTtlSeconds ?? 0}s</code> · 当前缓存 <code>{oauth.cacheEntries ?? 0}</code> 项
                  </dd>
                </div>
              )}
            </dl>
          </article>

          <article className="interop-card">
            <div className="interop-card-head">
              <h3>Elicitation / Sampling &amp; Stateless 任务面</h3>
              <span className={elicitation?.interactiveToolApproval ? "interop-badge is-ok" : "interop-badge is-warn"}>
                {elicitation?.interactiveToolApproval ? "交互审批就绪" : "未设延续密钥"}
              </span>
            </div>
            <dl className="interop-kv">
              <div>
                <dt>Sampling 日志摘要</dt>
                <dd>{mcp.sampling.logSummaryEnabled ? "已启用" : "未启用"}</dd>
              </div>
              <div>
                <dt>引导式工具</dt>
                <dd className="interop-chip-row">
                  {elicitation && elicitation.guidedTools.length > 0 ? (
                    elicitation.guidedTools.map((tool) => (
                      <code key={tool} className="interop-chip">{tool}</code>
                    ))
                  ) : (
                    <span className="interop-muted">无（需配置延续密钥与 Stateless 服务）</span>
                  )}
                </dd>
              </div>
              <div>
                <dt>Stateless 服务</dt>
                <dd>
                  {stateless?.configured && stateless.url
                    ? <code className="interop-break">{stateless.url}</code>
                    : <span className="interop-muted">未配置 MCP_STATELESS_SERVICE_URL</span>}
                </dd>
              </div>
              {stateless && stateless.resourceTemplates.length > 0 && (
                <div>
                  <dt>资源模板</dt>
                  <dd className="interop-chip-row">
                    {stateless.resourceTemplates.map((tpl) => (
                      <code key={tpl} className="interop-chip">{tpl}</code>
                    ))}
                  </dd>
                </div>
              )}
            </dl>
          </article>
        </>
      )}

      <article className="interop-card">
        <div className="interop-card-head">
          <h3>桥接外部 MCP 服务与工具</h3>
          <span className="interop-muted">
            {externalLoading ? "探测中…" : `${servers.length} 服务 · ${tools.length} 工具`}
          </span>
        </div>
        {externalError && (
          <div className="workspace-error" role="alert">
            <span>外部 MCP 探测失败：{externalError}</span>
            <button type="button" onClick={onRetry}>重试</button>
          </div>
        )}
        {!externalLoading && servers.length === 0 && !externalError && (
          <p className="interop-empty">
            尚未配置外部 MCP 服务。设置 <code>MCP_CLIENT_ENABLED=true</code> 与 <code>MCP_CLIENT_SERVERS</code> 后将自动发现工具并纳入策略审批。
          </p>
        )}
        {servers.length > 0 && (
          <ul className="interop-list">
            {servers.map((server) => (
              <li key={server.name} className="interop-list-item">
                <div className="interop-item-top">
                  <strong>{server.name}</strong>
                  <span className={statusBadgeClass(server.status, server.available)}>
                    {server.status === "circuit_open"
                      ? `熔断 (${Math.ceil(server.circuitOpenSeconds)}s)`
                      : server.available
                        ? `可用 · ${server.lastLatencyMs}ms`
                        : "不可用"}
                  </span>
                </div>
                <code className="interop-subline interop-break">{server.url}</code>
                {server.lastError && <p className="interop-inline-alert">{server.lastError}</p>}
              </li>
            ))}
          </ul>
        )}
        {tools.length > 0 && (
          <ul className="interop-list interop-tool-list" aria-label="外部桥接 MCP 工具列表">
            {tools.map((item) => (
              <li key={item.bridgedName} className="interop-list-item">
                <div className="interop-item-top">
                  <code className="interop-break">{item.bridgedName}</code>
                  <span className={riskBadgeClass(item.risk)}>{item.risk}</span>
                </div>
                <div className="interop-chip-row">
                  <span className="interop-meta">来源：{item.server}</span>
                  {item.network && <span className="interop-chip">网络</span>}
                  {item.filesystem && <span className="interop-chip">文件系统</span>}
                  {item.requiresApproval && <span className="interop-chip is-accent">需审批</span>}
                </div>
              </li>
            ))}
          </ul>
        )}
      </article>
    </div>
  );
}
