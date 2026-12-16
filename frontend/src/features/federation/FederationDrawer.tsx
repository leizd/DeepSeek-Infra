import { useEffect, useRef, useState, type FormEvent, type KeyboardEvent } from "react";
import { useQuery, useQueryClient } from "@tanstack/react-query";

import {
  fetchFederationTopology,
  pinFederationPeer,
  transitionFederationPeer,
  type FederationPeerRecord,
} from "../../api/federationApi";
import { FEDERATION_TOPOLOGY_QUERY_KEY } from "../../app/queryKeys";
import { useOverlay } from "../../contexts/OverlayContext";
import { Icon } from "../../shared/ui/Icon";
import { FederationTopologyMap } from "./FederationTopologyMap";

type FedTab = "topology" | "pairing";

const TABS: ReadonlyArray<{ id: FedTab; label: string }> = [
  { id: "topology", label: "Fleet 拓扑与状态机" },
  { id: "pairing", label: "带外指纹配对（零 TOFU）" },
];

export function FederationDrawer() {
  const overlay = useOverlay();
  const queryClient = useQueryClient();
  const isOpen = overlay.activeOverlay === "federation";

  const [activeTab, setActiveTab] = useState<FedTab>("topology");
  const [selectedFleetId, setSelectedFleetId] = useState("");
  const [verifyFingerprints, setVerifyFingerprints] = useState<Record<string, string>>({});

  // Pin form state
  const [fleetId, setFleetId] = useState("");
  const [displayName, setDisplayName] = useState("");
  const [endpoint, setEndpoint] = useState("https://");
  const [expectedRootFingerprint, setExpectedRootFingerprint] = useState("");
  const [custodyMode, setCustodyMode] = useState<"COLD_CUSTODY" | "RECOVERY_CAPABLE">("COLD_CUSTODY");
  const [provider, setProvider] = useState("hetzner");
  const [region, setRegion] = useState("eu-central");
  const [jurisdiction, setJurisdiction] = useState("EU");
  const [siteClass, setSiteClass] = useState("offsite");

  const [busy, setBusy] = useState("");
  const [error, setError] = useState("");
  const [notice, setNotice] = useState("");

  const closeRef = useRef<HTMLButtonElement | null>(null);
  const tabRefs = useRef<Array<HTMLButtonElement | null>>([]);

  useEffect(() => {
    if (!isOpen) return;
    closeRef.current?.focus();
    const onKeyDown = (event: globalThis.KeyboardEvent) => {
      if (event.key === "Escape") {
        event.preventDefault();
        overlay.closeOverlay();
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [isOpen, overlay]);

  const topologyQuery = useQuery({
    queryKey: FEDERATION_TOPOLOGY_QUERY_KEY,
    queryFn: () => fetchFederationTopology(),
    enabled: isOpen,
    staleTime: 10_000,
  });

  if (!isOpen) return null;

  const data = topologyQuery.data;
  const peers = data?.peers ?? [];
  const selectedPeer: FederationPeerRecord | undefined =
    peers.find((p) => p.fleetId === selectedFleetId) ?? peers[0];

  async function handlePin(event: FormEvent) {
    event.preventDefault();
    setBusy("pin");
    setError("");
    setNotice("");
    try {
      const res = await pinFederationPeer({
        fleetId: fleetId.trim(),
        displayName: displayName.trim() || fleetId.trim(),
        endpoint: endpoint.trim(),
        expectedRootFingerprint: expectedRootFingerprint.trim(),
        custodyMode,
        failureDomainMetadata: {
          provider: provider.trim(),
          region: region.trim(),
          jurisdiction: jurisdiction.trim(),
          siteClass: siteClass.trim(),
        },
      });
      queryClient.setQueryData(FEDERATION_TOPOLOGY_QUERY_KEY, res.topology);
      setSelectedFleetId(res.peer.fleetId);
      setFleetId("");
      setDisplayName("");
      setExpectedRootFingerprint("");
      setNotice(`已固定节点 ${res.peer.fleetId}（PENDING），请执行带外指纹核验后激活。`);
      setActiveTab("topology");
    } catch (reason) {
      setError(reason instanceof Error ? reason.message : "节点配对固定失败");
    } finally {
      setBusy("");
    }
  }

  async function handleTransition(
    targetFleetId: string,
    action: "verify" | "activate" | "suspend" | "resume" | "revoke",
  ) {
    setBusy(`${action}:${targetFleetId}`);
    setError("");
    setNotice("");
    try {
      const res = await transitionFederationPeer(targetFleetId, {
        action,
        ...(action === "verify"
          ? { observedRootFingerprint: (verifyFingerprints[targetFleetId] ?? "").trim() }
          : {}),
      });
      queryClient.setQueryData(FEDERATION_TOPOLOGY_QUERY_KEY, res.topology);
      setNotice(`节点 ${targetFleetId} 状态已迁移至 ${res.peer.state}`);
    } catch (reason) {
      setError(reason instanceof Error ? reason.message : "状态迁移失败");
    } finally {
      setBusy("");
    }
  }

  function handleTabKeyDown(index: number, event: KeyboardEvent<HTMLButtonElement>) {
    if (!["ArrowRight", "ArrowLeft", "Home", "End"].includes(event.key)) return;
    event.preventDefault();
    const next = event.key === "Home"
      ? 0
      : event.key === "End"
        ? TABS.length - 1
        : (index + (event.key === "ArrowRight" ? 1 : -1) + TABS.length) % TABS.length;
    setActiveTab(TABS[next].id);
    tabRefs.current[next]?.focus();
  }

  return (
    <section className="settings-drawer workspace-drawer fed-drawer" role="dialog" aria-modal="true" aria-label="Fleet 与签名联邦拓扑">
      <div className="drawer-heading">
        <div>
          <p className="eyebrow">SIGNED FEDERATION · ADR-0048</p>
          <h2>Fleet 拓扑与配对</h2>
        </div>
        <button ref={closeRef} type="button" aria-label="关闭联邦拓扑面板" onClick={overlay.closeOverlay}>
          <Icon name="close" />
        </button>
      </div>

      <div className="fed-kpi-strip">
        <div className="fed-kpi">
          <span>联邦就绪度</span>
          <strong>{data?.summary.readiness ?? "LOCAL_ONLY"}</strong>
        </div>
        <div className="fed-kpi">
          <span>活跃 / 总节点</span>
          <strong className="num">{data?.summary.activePeers ?? 0} / {data?.summary.totalPeers ?? 0}</strong>
        </div>
        <div className="fed-kpi">
          <span>故障域数</span>
          <strong className="num">{data?.summary.distinctFailureDomains ?? 0}</strong>
        </div>
        <div className="fed-kpi">
          <span>私钥隔离</span>
          <strong>Rust 独占</strong>
        </div>
      </div>

      <div className="fed-tabs" role="tablist" aria-label="联邦视图切换">
        {TABS.map((tab, index) => (
          <button
            key={tab.id}
            ref={(el) => { tabRefs.current[index] = el; }}
            type="button"
            role="tab"
            aria-selected={activeTab === tab.id}
            tabIndex={activeTab === tab.id ? 0 : -1}
            className={activeTab === tab.id ? "active" : ""}
            onClick={() => setActiveTab(tab.id)}
            onKeyDown={(e) => handleTabKeyDown(index, e)}
          >
            {tab.label}
          </button>
        ))}
      </div>

      {error && <div className="workspace-error" role="alert"><span>{error}</span></div>}
      {notice && <div className="fed-notice" role="status">{notice}</div>}

      {activeTab === "topology" && (
        <div className="fed-stack" role="tabpanel" aria-label="Fleet 拓扑图">
          {data && (
            <FederationTopologyMap
              localNode={data.localNode}
              peers={peers}
              selectedFleetId={selectedPeer?.fleetId ?? ""}
              onSelectPeer={setSelectedFleetId}
            />
          )}

          <div className="fed-card">
            <div className="fed-card-head">
              <h3>线协议与安全边界</h3>
              <span className="fed-badge is-ok">零 TOFU · 仅公开身份</span>
            </div>
            <p className="fed-muted">
              Ed25519 根私钥与 Age 恢复密钥永久隔离在 Rust 进程托管内，永不进入 HTTP 载荷或浏览器状态。
            </p>
            <div className="fed-wire-list">
              {(data?.wireSnapshot.wireCompatibility ?? ["object-set-v1", "receipt-v4", "commit-v4", "fastcdc-v3"]).map((wire) => (
                <span className="fed-badge num" key={wire}>{wire}</span>
              ))}
            </div>
          </div>

          {!peers.length && (
            <div className="fed-card" role="status">
              <p className="fed-muted">
                {topologyQuery.isLoading ? "加载拓扑中…" : "尚未配对远端 Fleet 节点。请切换到「带外指纹配对」固定预期 Root 指纹。"}
              </p>
            </div>
          )}

          {peers.map((peer) => (
            <article className={`fed-card ${selectedPeer?.fleetId === peer.fleetId ? "is-selected" : ""}`} key={peer.fleetId}>
              <div className="fed-card-head">
                <div>
                  <h3>{peer.displayName} <small className="num">({peer.fleetId})</small></h3>
                  <p className="fed-muted num">
                    {peer.endpoint} · {peer.failureDomainMetadata.provider}/{peer.failureDomainMetadata.region} ({peer.failureDomainMetadata.jurisdiction})
                  </p>
                </div>
                <span className={`fed-badge ${peer.state === "ACTIVE" ? "is-ok" : peer.state === "REVOKED" ? "is-err" : "is-warn"}`}>
                  {peer.state}
                </span>
              </div>
              <p className="fed-fp num">Pinned Root: <code>{peer.expectedRootFingerprint}</code></p>

              {peer.state === "PENDING" && (
                <div className="fed-verify-row">
                  <input
                    type="text"
                    aria-label={`输入观测到的 ${peer.fleetId} Root 指纹`}
                    placeholder="粘贴带外核对到的 Root SHA-256 指纹…"
                    value={verifyFingerprints[peer.fleetId] ?? ""}
                    onChange={(e) =>
                      setVerifyFingerprints((prev) => ({ ...prev, [peer.fleetId]: e.target.value }))
                    }
                  />
                  <button
                    type="button"
                    className="fed-primary-btn"
                    disabled={busy === `verify:${peer.fleetId}`}
                    onClick={() => void handleTransition(peer.fleetId, "verify")}
                  >
                    核验指纹 (Verify)
                  </button>
                </div>
              )}

              <div className="fed-actions-row">
                {peer.state === "VERIFIED" && (
                  <button
                    type="button"
                    className="fed-primary-btn"
                    disabled={busy === `activate:${peer.fleetId}`}
                    onClick={() => void handleTransition(peer.fleetId, "activate")}
                  >
                    激活互信 (Activate)
                  </button>
                )}
                {(peer.state === "ACTIVE" || peer.state === "VERIFIED") && (
                  <button
                    type="button"
                    className="fed-secondary-btn"
                    disabled={busy === `suspend:${peer.fleetId}`}
                    onClick={() => void handleTransition(peer.fleetId, "suspend")}
                  >
                    暂停 (Suspend)
                  </button>
                )}
                {peer.state === "SUSPENDED" && (
                  <button
                    type="button"
                    className="fed-primary-btn"
                    disabled={busy === `resume:${peer.fleetId}`}
                    onClick={() => void handleTransition(peer.fleetId, "resume")}
                  >
                    恢复 (Resume)
                  </button>
                )}
                {peer.state !== "REVOKED" && (
                  <button
                    type="button"
                    className="fed-danger-btn"
                    disabled={busy === `revoke:${peer.fleetId}`}
                    onClick={() => void handleTransition(peer.fleetId, "revoke")}
                  >
                    吊销 (Revoke)
                  </button>
                )}
              </div>
            </article>
          ))}
        </div>
      )}

      {activeTab === "pairing" && (
        <form className="fed-card fed-stack" role="tabpanel" aria-label="带外指纹配对表单" onSubmit={(e) => void handlePin(e)}>
          <div className="fed-card-head">
            <h3>固定远端 Fleet 根指纹（Pin Peer）</h3>
            <span className="fed-badge">PENDING → VERIFIED → ACTIVE</span>
          </div>
          <p className="fed-muted">
            ADR-0048 禁止首次连接自动信任（TOFU）。必须通过独立安全渠道核对远端 Root 指纹与故障域元数据后再提交固定。
          </p>
          <div className="fed-form-grid">
            <label>
              <span>Fleet ID</span>
              <input value={fleetId} onChange={(e) => setFleetId(e.target.value)} placeholder="fleet-eu-west" required />
            </label>
            <label>
              <span>显示名称</span>
              <input value={displayName} onChange={(e) => setDisplayName(e.target.value)} placeholder="EU Offsite Vault" />
            </label>
            <label>
              <span>Peer HTTPS Endpoint</span>
              <input value={endpoint} onChange={(e) => setEndpoint(e.target.value)} placeholder="https://eu.example.com:8443" required />
            </label>
            <label>
              <span>保管模式 (Custody Mode)</span>
              <select value={custodyMode} onChange={(e) => setCustodyMode(e.target.value as "COLD_CUSTODY" | "RECOVERY_CAPABLE")}>
                <option value="COLD_CUSTODY">COLD_CUSTODY（仅密文保管）</option>
                <option value="RECOVERY_CAPABLE">RECOVERY_CAPABLE（具备独立恢复能力）</option>
              </select>
            </label>
          </div>
          <label className="fed-full-field">
            <span>预期 Root Fingerprint（必填 · 16–128 位十六进制）</span>
            <input
              value={expectedRootFingerprint}
              onChange={(e) => setExpectedRootFingerprint(e.target.value)}
              placeholder="sha256:0123456789abcdef..."
              required
            />
          </label>
          <div className="fed-form-grid">
            <label>
              <span>云商 / 基础设施 (Provider)</span>
              <input value={provider} onChange={(e) => setProvider(e.target.value)} required />
            </label>
            <label>
              <span>地域 (Region)</span>
              <input value={region} onChange={(e) => setRegion(e.target.value)} required />
            </label>
            <label>
              <span>法域 (Jurisdiction)</span>
              <input value={jurisdiction} onChange={(e) => setJurisdiction(e.target.value)} required />
            </label>
            <label>
              <span>站点级别 (Site Class)</span>
              <input value={siteClass} onChange={(e) => setSiteClass(e.target.value)} required />
            </label>
          </div>
          <div className="fed-actions-row">
            <button type="submit" className="fed-primary-btn" disabled={busy === "pin"}>
              {busy === "pin" ? "提交固定中…" : "固定远端 Fleet（Pin）"}
            </button>
          </div>
        </form>
      )}
    </section>
  );
}
