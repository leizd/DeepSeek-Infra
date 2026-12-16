import { useState } from "react";

import { useOverlay } from "../../contexts/OverlayContext";
import { useSettings } from "../../contexts/SettingsContext";
import { formatModelLabel } from "../../domain/chat/models";
import type { PrivacyMode, RoutingPriority } from "../../domain/chat/types";
import { Icon } from "../../shared/ui/Icon";

export function ConnectionSettingsDrawer() {
  const overlay = useOverlay();
  const settings = useSettings();
  const [showKeys, setShowKeys] = useState(false);
  if (overlay.activeOverlay !== "settings") return null;
  const hasGeneration = Boolean(settings.apiKey.trim() || settings.runtime?.hasServerKey);
  const hasSearch = Boolean(settings.tavilyApiKey.trim() || settings.runtime?.hasSearch);
  const configuredProviders = settings.runtime?.providers?.models ?? [];

  return (
    <section className="settings-drawer" role="dialog" aria-modal="true" aria-labelledby="connection-settings-title">
      <div className="drawer-heading">
        <div>
          <p className="eyebrow">SESSION CREDENTIALS</p>
          <h2 id="connection-settings-title">连接设置</h2>
        </div>
        <button type="button" aria-label="关闭连接设置" onClick={overlay.closeOverlay}><Icon name="close" /></button>
      </div>
      <p className="credential-note">页面内输入的密钥只保存在当前 React 内存中；刷新或关闭后会清空，不写入 localStorage。</p>
      <label className="credential-field">
        <span>DeepSeek API Key</span>
        <input
          id="reactApiKeyInput"
          type={showKeys ? "text" : "password"}
          autoComplete="off"
          spellCheck={false}
          value={settings.apiKey}
          placeholder={settings.runtime?.hasServerKey ? "服务端已配置，可留空" : "输入本次会话使用的 Key"}
          onChange={(event) => settings.setApiKey(event.target.value)}
        />
      </label>
      <label className="credential-field">
        <span>Tavily API Key（联网搜索可选）</span>
        <input
          id="reactTavilyKeyInput"
          type={showKeys ? "text" : "password"}
          autoComplete="off"
          spellCheck={false}
          value={settings.tavilyApiKey}
          placeholder={settings.runtime?.hasSearch ? "服务端已配置，可留空" : "仅开启联网时使用"}
          onChange={(event) => settings.setTavilyApiKey(event.target.value)}
        />
      </label>
      <label className="show-key-toggle">
        <input type="checkbox" checked={showKeys} onChange={(event) => setShowKeys(event.target.checked)} />
        临时显示密钥
      </label>
      <label className="credential-field">
        <span>智能路由策略（route/auto）</span>
        <select
          id="reactRoutingPrioritySelect"
          value={settings.routingPriority}
          onChange={(event) => settings.setRoutingPriority(event.target.value as RoutingPriority)}
        >
          <option value="cost">成本优先</option>
          <option value="latency">延迟优先</option>
        </select>
      </label>
      <label className="credential-field">
        <span>隐私与路由边界</span>
        <select
          id="reactPrivacyModeSelect"
          value={settings.privacyMode}
          onChange={(event) => settings.setPrivacyMode(event.target.value as PrivacyMode)}
        >
          <option value="cloud_allowed">允许云端模型</option>
          <option value="local_only">仅限本地推理</option>
        </select>
      </label>
      <label className="credential-field">
        <span>多 Agent 执行方式</span>
        <select
          id="reactAgentPresetSelect"
          value={settings.agentPreset}
          onChange={(event) => settings.setAgentPreset(event.target.value)}
        >
          <option value="full">完整直跑（4-Agent）</option>
          <option value="auto">自动选择</option>
          <option value="plan">先确认计划</option>
        </select>
      </label>
      <label className="show-key-toggle">
        <input
          type="checkbox"
          checked={settings.memoryEnabled}
          onChange={(event) => settings.setMemoryEnabled(event.target.checked)}
        />
        启用长期记忆
      </label>
      <button className="message-action" type="button" onClick={() => overlay.openOverlay("memory")}>查看记忆</button>
      <button className="message-action" type="button" onClick={() => overlay.openOverlay("backup-restore")}>数据备份与恢复</button>
      <button className="message-action" type="button" onClick={() => overlay.openOverlay("interop")}>MCP / A2A 协议互联</button>
      <button className="message-action" type="button" onClick={() => overlay.openOverlay("automation")}>自动化触发流</button>
      <button className="message-action" type="button" onClick={() => overlay.openOverlay("federation")}>Fleet 拓扑与配对</button>
      <button className="message-action" type="button" onClick={() => overlay.openOverlay("eval-dashboard")}>Eval 对比看板</button>
      <div className="connection-status-grid">
        <div><span className={hasGeneration ? "status-ok" : "status-warn"} />普通对话：{hasGeneration ? "可用" : "待配置"}</div>
        <div><span className={hasSearch ? "status-ok" : "status-warn"} />联网搜索：{hasSearch ? "可用" : "未配置"}</div>
        {configuredProviders.map((provider) => {
          const healthy = provider.ready && provider.circuit === "closed";
          const label = !provider.ready
            ? "待配置"
            : provider.circuit === "open"
              ? "熔断中"
              : provider.latencyMs != null
                ? `可用 (${Math.round(provider.latencyMs)}ms)`
                : "可用";
          return (
            <div key={provider.id}>
              <span className={healthy ? "status-ok" : "status-warn"} />
              {formatModelLabel(provider.id)}：{label}
            </div>
          );
        })}
      </div>
      {settings.error && <p className="message-error" role="alert">服务端配置读取失败：{settings.error}</p>}
      <button className="drawer-done" type="button" onClick={overlay.closeOverlay}>完成</button>
    </section>
  );
}
