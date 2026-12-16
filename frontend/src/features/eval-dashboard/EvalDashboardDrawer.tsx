import { useEffect, useRef, useState, type FormEvent, type KeyboardEvent } from "react";
import { useQuery } from "@tanstack/react-query";

import {
  fetchEvalDashboard,
  runLiveRagEval,
  type LiveRagEvalResult,
} from "../../api/evalDashboardApi";
import { EVAL_DASHBOARD_QUERY_KEY } from "../../app/queryKeys";
import { useOverlay } from "../../contexts/OverlayContext";
import { Icon } from "../../shared/ui/Icon";
import { EvalTrendChart } from "./EvalTrendChart";

type EvalTab = "baseline" | "trends" | "probe";

const TABS: ReadonlyArray<{ id: EvalTab; label: string }> = [
  { id: "baseline", label: "基线回归对比" },
  { id: "trends", label: "多版本趋势图" },
  { id: "probe", label: "实时 RAG 评测" },
];

function fmtPct(value: number | null | undefined): string {
  if (typeof value !== "number" || !Number.isFinite(value)) return "—";
  return `${(value * 100).toFixed(1)}%`;
}

function fmtDelta(delta: number): string {
  const sign = delta > 0 ? "+" : "";
  return `${sign}${(delta * 100).toFixed(2)}%`;
}

export function EvalDashboardDrawer() {
  const overlay = useOverlay();
  const isOpen = overlay.activeOverlay === "eval-dashboard";

  const [activeTab, setActiveTab] = useState<EvalTab>("baseline");
  const [probeQuery, setProbeQuery] = useState("Context Taint Firewall");
  const [probeKeywords, setProbeKeywords] = useState("taint, injection");
  const [probeK, setProbeK] = useState(5);
  const [probeBusy, setProbeBusy] = useState(false);
  const [probeError, setProbeError] = useState("");
  const [probeResult, setProbeResult] = useState<LiveRagEvalResult | null>(null);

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

  const dashboardQuery = useQuery({
    queryKey: EVAL_DASHBOARD_QUERY_KEY,
    queryFn: () => fetchEvalDashboard(),
    enabled: isOpen,
    staleTime: 30_000,
  });

  if (!isOpen) return null;

  const data = dashboardQuery.data;
  const checks = data?.baselineCompare?.checks ?? [];
  const trends = data?.trends ?? {};

  async function handleRunProbe(event: FormEvent) {
    event.preventDefault();
    const q = probeQuery.trim();
    const kws = probeKeywords.split(/[,，]/).map((s) => s.trim()).filter(Boolean);
    if (!q || !kws.length) return;
    setProbeBusy(true);
    setProbeError("");
    try {
      const result = await runLiveRagEval([{ query: q, expectedKeywords: kws }], probeK);
      setProbeResult(result);
    } catch (reason) {
      setProbeError(reason instanceof Error ? reason.message : "实时 RAG 评测失败");
    } finally {
      setProbeBusy(false);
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
    <section className="settings-drawer workspace-drawer eval-drawer" role="dialog" aria-modal="true" aria-label="Eval 与 Benchmark 对比看板">
      <div className="drawer-heading">
        <div>
          <p className="eyebrow">EVAL &amp; BENCHMARK · REGRESSION GATES</p>
          <h2>Eval 对比看板</h2>
        </div>
        <button ref={closeRef} type="button" aria-label="关闭评测看板" onClick={overlay.closeOverlay}>
          <Icon name="close" />
        </button>
      </div>

      <div className="eval-kpi-strip">
        <div className="eval-kpi">
          <span>门禁总状态</span>
          <strong className={data?.overallStatus === "PASS" ? "is-ok" : "is-warn"}>
            {data?.overallStatus ?? (dashboardQuery.isLoading ? "加载中" : "UNAVAILABLE")}
          </strong>
        </div>
        <div className="eval-kpi">
          <span>RAG Recall@5 / MRR</span>
          <strong className="num">
            {fmtPct(data?.summary.ragRecallAt5)} / {fmtPct(data?.summary.ragMrr)}
          </strong>
        </div>
        <div className="eval-kpi">
          <span>工具策略通过率</span>
          <strong className="num">{fmtPct(data?.summary.toolPolicyPassRate)}</strong>
        </div>
        <div className="eval-kpi">
          <span>注入拦截 / 绕过</span>
          <strong className="num">
            {fmtPct(data?.summary.injectionBlockRate)} / {fmtPct(data?.summary.injectionBypassRate)}
          </strong>
        </div>
      </div>

      <div className="eval-tabs" role="tablist" aria-label="评测看板视图">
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

      {dashboardQuery.error && (
        <div className="workspace-error" role="alert">
          <span>{dashboardQuery.error instanceof Error ? dashboardQuery.error.message : "评测数据加载失败"}</span>
        </div>
      )}

      {activeTab === "baseline" && (
        <div className="eval-stack" role="tabpanel" aria-label="基线回归对比表">
          <div className="eval-card">
            <div className="eval-card-head">
              <h3>
                当前版本 vs 冻结基线
                {data?.baselineCompare?.baseline?.version && (
                  <small className="eval-muted num"> (Baseline v{data.baselineCompare.baseline.version})</small>
                )}
              </h3>
              <span className="eval-badge num">{data?.summary.reportCount ?? 0} 份证据报告</span>
            </div>

            {!checks.length ? (
              <p className="eval-muted">
                {dashboardQuery.isLoading ? "加载基线对比中…" : "尚未生成 baseline-compare-latest.json 对比报告。"}
              </p>
            ) : (
              <table className="eval-table">
                <thead>
                  <tr>
                    <th>指标</th>
                    <th>基线</th>
                    <th>当前</th>
                    <th>变化</th>
                    <th>门禁</th>
                  </tr>
                </thead>
                <tbody>
                  {checks.map((check) => (
                    <tr key={check.metric}>
                      <td>
                        <strong>{check.label || check.metric}</strong>
                        <small className="eval-muted">{check.allowed}</small>
                      </td>
                      <td className="num">{fmtPct(check.baseline)}</td>
                      <td className="num">{fmtPct(check.current)}</td>
                      <td className={`num ${check.delta < 0 ? "is-neg" : "is-pos"}`}>{fmtDelta(check.delta)}</td>
                      <td>
                        <span className={`eval-badge ${check.status === "PASS" ? "is-ok" : "is-err"}`}>
                          {check.status}
                        </span>
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            )}
          </div>

          <div className="eval-card">
            <div className="eval-card-head">
              <h3>离线指标摘要</h3>
              <span className="eval-badge num">
                RAG P95: {data?.summary.ragLatencyP95Ms != null ? `${data.summary.ragLatencyP95Ms.toFixed(1)} ms` : "—"}
              </span>
            </div>
            <div className="eval-bar-list">
              {[
                { label: "RAG Recall@5", val: data?.summary.ragRecallAt5 },
                { label: "Tool Policy Pass Rate", val: data?.summary.toolPolicyPassRate },
                { label: "Injection Block Rate", val: data?.summary.injectionBlockRate },
                { label: "Agent Success Rate", val: data?.summary.agentSuccessRate },
              ].map((item) => (
                <div className="eval-bar-row" key={item.label}>
                  <div className="eval-bar-head">
                    <span>{item.label}</span>
                    <strong className="num">{fmtPct(item.val)}</strong>
                  </div>
                  <div className="eval-bar-track" aria-hidden="true">
                    <div className="eval-bar-fill" style={{ width: `${Math.round((item.val ?? 0) * 100)}%` }} />
                  </div>
                </div>
              ))}
            </div>
          </div>
        </div>
      )}

      {activeTab === "trends" && (
        <div className="eval-stack" role="tabpanel" aria-label="多版本评测趋势图">
          <EvalTrendChart title="Skills 评测套件演进" points={trends.skills ?? []} />
          <EvalTrendChart title="Multimodal Media 评测演进" points={trends.media ?? []} />
          <EvalTrendChart title="Browser Safety 评测演进" points={trends.browser ?? []} />
          <EvalTrendChart title="Automation 评测演进" points={trends.automation ?? []} />
        </div>
      )}

      {activeTab === "probe" && (
        <form className="eval-card eval-stack" role="tabpanel" aria-label="实时离线 RAG 召回探测" onSubmit={(e) => void handleRunProbe(e)}>
          <div className="eval-card-head">
            <h3>实时本地 RAG 召回评测 (POST /api/rag/eval)</h3>
            <span className="eval-badge is-ok">原生 Rust 执行</span>
          </div>
          <p className="eval-muted">直接查询本机 `.local-rag/rag.sqlite3` 验证 Recall@K 与 MRR，不消耗外部模型 Token。</p>
          <label className="eval-field">
            <span>评测查询 (Query)</span>
            <input value={probeQuery} onChange={(e) => setProbeQuery(e.target.value)} required />
          </label>
          <label className="eval-field">
            <span>期望命中关键词（逗号分隔）</span>
            <input value={probeKeywords} onChange={(e) => setProbeKeywords(e.target.value)} required />
          </label>
          <label className="eval-field">
            <span>Top-K</span>
            <input
              type="number"
              min={1}
              max={20}
              value={probeK}
              onChange={(e) => setProbeK(Number(e.target.value) || 5)}
            />
          </label>
          {probeError && <div className="workspace-error" role="alert"><span>{probeError}</span></div>}
          <div className="eval-actions-row">
            <button type="submit" className="eval-primary-btn" disabled={probeBusy}>
              {probeBusy ? "评测中…" : "运行实时召回测试"}
            </button>
          </div>
          {probeResult && (
            <div className="eval-probe-result" role="status">
              <strong>实时结果：</strong>
              <span className="num">
                Cases={probeResult.eval.cases} · Recall@{probeResult.eval.k ?? probeK}={fmtPct(probeResult.eval.recallAtK)} · MRR={fmtPct(probeResult.eval.mrr)}
              </span>
            </div>
          )}
        </form>
      )}
    </section>
  );
}
