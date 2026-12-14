import { useEffect, useRef, useState, type KeyboardEvent } from "react";
import { useQuery, useQueryClient } from "@tanstack/react-query";

import {
  fetchA2aPeers,
  fetchExternalMcpTools,
  fetchLocalA2aAgents,
  fetchMcpInterop,
} from "../../api/interopApi";
import {
  A2A_LOCAL_AGENTS_QUERY_KEY,
  A2A_PEERS_QUERY_KEY,
  EXTERNAL_MCP_TOOLS_QUERY_KEY,
  MCP_INTEROP_QUERY_KEY,
} from "../../app/queryKeys";
import { useOverlay } from "../../contexts/OverlayContext";
import { Icon } from "../../shared/ui/Icon";
import { A2aDelegateTab } from "./A2aDelegateTab";
import { A2aFederationTab } from "./A2aFederationTab";
import { McpInteropTab } from "./McpInteropTab";

type InteropTab = "mcp" | "a2a" | "delegate";

const TABS: ReadonlyArray<{ id: InteropTab; label: string }> = [
  { id: "mcp", label: "MCP 协议栈" },
  { id: "a2a", label: "A2A 联邦节点" },
  { id: "delegate", label: "任务委派测试" },
];

export function InteropDrawer() {
  const overlay = useOverlay();
  const queryClient = useQueryClient();
  const isOpen = overlay.activeOverlay === "interop";
  const [activeTab, setActiveTab] = useState<InteropTab>("mcp");
  const [selectedPeer, setSelectedPeer] = useState<string>("");
  const closeButtonRef = useRef<HTMLButtonElement | null>(null);
  const tabRefs = useRef<Array<HTMLButtonElement | null>>([]);

  useEffect(() => {
    if (!isOpen) return;
    closeButtonRef.current?.focus();
    const onKeyDown = (event: globalThis.KeyboardEvent) => {
      if (event.key === "Escape") {
        event.preventDefault();
        overlay.closeOverlay();
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [isOpen, overlay]);

  const interopQuery = useQuery({
    queryKey: MCP_INTEROP_QUERY_KEY,
    queryFn: () => fetchMcpInterop(),
    enabled: isOpen,
    staleTime: 15_000,
  });

  const externalToolsQuery = useQuery({
    queryKey: EXTERNAL_MCP_TOOLS_QUERY_KEY,
    queryFn: () => fetchExternalMcpTools(),
    enabled: isOpen,
    staleTime: 15_000,
  });

  const peersQuery = useQuery({
    queryKey: A2A_PEERS_QUERY_KEY,
    queryFn: () => fetchA2aPeers(),
    enabled: isOpen,
    staleTime: 15_000,
  });

  const localAgentsQuery = useQuery({
    queryKey: A2A_LOCAL_AGENTS_QUERY_KEY,
    queryFn: () => fetchLocalA2aAgents(),
    enabled: isOpen && interopQuery.data?.a2a.enabled !== false,
    staleTime: 30_000,
    retry: false,
  });

  if (!isOpen) return null;

  const isRefreshing =
    interopQuery.isFetching ||
    externalToolsQuery.isFetching ||
    peersQuery.isFetching ||
    localAgentsQuery.isFetching;

  const handleRefresh = () => {
    void Promise.all([
      queryClient.invalidateQueries({ queryKey: MCP_INTEROP_QUERY_KEY }),
      queryClient.invalidateQueries({ queryKey: EXTERNAL_MCP_TOOLS_QUERY_KEY }),
      queryClient.invalidateQueries({ queryKey: A2A_PEERS_QUERY_KEY }),
      queryClient.invalidateQueries({ queryKey: A2A_LOCAL_AGENTS_QUERY_KEY }),
    ]);
  };

  const handleSelectPeerForDelegate = (peerName: string) => {
    setSelectedPeer(peerName);
    setActiveTab("delegate");
  };

  const handleTabKeyDown = (index: number, event: KeyboardEvent<HTMLButtonElement>) => {
    if (event.key !== "ArrowRight" && event.key !== "ArrowLeft" && event.key !== "Home" && event.key !== "End") {
      return;
    }
    event.preventDefault();
    const nextIndex =
      event.key === "Home"
        ? 0
        : event.key === "End"
          ? TABS.length - 1
          : (index + (event.key === "ArrowRight" ? 1 : -1) + TABS.length) % TABS.length;
    setActiveTab(TABS[nextIndex].id);
    tabRefs.current[nextIndex]?.focus();
  };

  const peers = peersQuery.data?.peers ?? [];
  const availablePeers = peers.filter((peer) => peer.available).length;
  const oauth = interopQuery.data?.mcp.oauth;
  const stateless = interopQuery.data?.mcp.stateless;

  const oauthSummary = !oauth
    ? "检测中"
    : !oauth.enabled
      ? "本地开放"
      : oauth.configured
        ? "已启用"
        : "配置异常";

  return (
    <section
      className="settings-drawer workspace-drawer interop-drawer"
      role="dialog"
      aria-modal="true"
      aria-labelledby="interop-drawer-title"
    >
      <div className="drawer-heading">
        <div>
          <p className="eyebrow">PROTOCOL &amp; FEDERATION</p>
          <h2 id="interop-drawer-title">MCP / A2A 协议互联</h2>
        </div>
        <div className="interop-heading-actions">
          <button
            type="button"
            aria-label="刷新协议与联邦状态"
            disabled={isRefreshing}
            onClick={handleRefresh}
          >
            <Icon name="refresh" />
          </button>
          <button
            ref={closeButtonRef}
            type="button"
            aria-label="关闭协议互联面板"
            onClick={overlay.closeOverlay}
          >
            <Icon name="close" />
          </button>
        </div>
      </div>

      <div className="interop-kpi-strip" aria-label="协议互联状态摘要">
        <div className="interop-kpi">
          <span>OAuth 2.1</span>
          <strong>
            <i className={oauth?.configured ? "status-ok" : oauth?.enabled ? "status-err" : "status-warn"} />
            {oauthSummary}
          </strong>
        </div>
        <div className="interop-kpi">
          <span>Stateless 任务面</span>
          <strong>
            <i className={stateless?.configured ? "status-ok" : "status-warn"} />
            {stateless ? (stateless.configured ? "已桥接" : "未配置") : "检测中"}
          </strong>
        </div>
        <div className="interop-kpi">
          <span>外部 A2A 节点</span>
          <strong>
            <i className={availablePeers > 0 ? "status-ok" : "status-warn"} />
            {peersQuery.isLoading ? "…" : `${availablePeers}/${peers.length}`}
          </strong>
        </div>
      </div>

      <div className="interop-tabs" role="tablist" aria-label="协议互联控制视图">
        {TABS.map((tab, index) => (
          <button
            key={tab.id}
            ref={(el) => {
              tabRefs.current[index] = el;
            }}
            id={`interop-tab-${tab.id}`}
            role="tab"
            type="button"
            aria-selected={activeTab === tab.id}
            aria-controls={`interop-panel-${tab.id}`}
            tabIndex={activeTab === tab.id ? 0 : -1}
            className={activeTab === tab.id ? "active" : undefined}
            onKeyDown={(event) => handleTabKeyDown(index, event)}
            onClick={() => setActiveTab(tab.id)}
          >
            {tab.label}
          </button>
        ))}
      </div>

      {activeTab === "mcp" && (
        <div id="interop-panel-mcp" role="tabpanel" aria-labelledby="interop-tab-mcp">
          <McpInteropTab
            interop={interopQuery.data}
            interopLoading={interopQuery.isLoading}
            interopError={interopQuery.error instanceof Error ? interopQuery.error.message : ""}
            externalTools={externalToolsQuery.data}
            externalLoading={externalToolsQuery.isLoading}
            externalError={externalToolsQuery.error instanceof Error ? externalToolsQuery.error.message : ""}
            onRetry={handleRefresh}
          />
        </div>
      )}

      {activeTab === "a2a" && (
        <div id="interop-panel-a2a" role="tabpanel" aria-labelledby="interop-tab-a2a">
          <A2aFederationTab
            a2a={interopQuery.data?.a2a}
            localAgents={localAgentsQuery.data?.agents ?? []}
            localAgentsError={localAgentsQuery.error instanceof Error ? localAgentsQuery.error.message : ""}
            peers={peers}
            peersLoading={peersQuery.isLoading}
            peersError={peersQuery.error instanceof Error ? peersQuery.error.message : ""}
            onRetry={handleRefresh}
            onDelegatePeer={handleSelectPeerForDelegate}
          />
        </div>
      )}

      {activeTab === "delegate" && (
        <div id="interop-panel-delegate" role="tabpanel" aria-labelledby="interop-tab-delegate">
          <A2aDelegateTab
            peers={peers}
            selectedPeer={selectedPeer}
            onSelectPeer={setSelectedPeer}
          />
        </div>
      )}
    </section>
  );
}
