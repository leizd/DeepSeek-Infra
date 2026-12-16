import { useEffect, useRef, useState, type FormEvent, type KeyboardEvent } from "react";
import { useQuery, useQueryClient } from "@tanstack/react-query";

import {
  AUTOMATION_ACTION_TYPES,
  AUTOMATION_CONDITION_TYPES,
  AUTOMATION_TRIGGER_TYPES,
  createAutomationFromTemplate,
  createAutomationRule,
  deleteAutomationRule,
  listAutomationRuns,
  listAutomations,
  listAutomationTemplates,
  rerunAutomationExecution,
  runAutomationNow,
  simulateAutomationRule,
  toggleAutomationEnabled,
  type AutomationSimulationResult,
} from "../../api/automationApi";
import {
  AUTOMATION_RUNS_QUERY_KEY,
  AUTOMATION_TEMPLATES_QUERY_KEY,
  AUTOMATIONS_QUERY_KEY,
} from "../../app/queryKeys";
import { useOverlay } from "../../contexts/OverlayContext";
import { Icon } from "../../shared/ui/Icon";
import { AutomationFlowDiagram } from "./AutomationFlowDiagram";

type AutoTab = "flows" | "templates" | "runs";

const TABS: ReadonlyArray<{ id: AutoTab; label: string }> = [
  { id: "flows", label: "触发流编排" },
  { id: "templates", label: "内置模板库" },
  { id: "runs", label: "执行记录" },
];

export function AutomationDrawer() {
  const overlay = useOverlay();
  const queryClient = useQueryClient();
  const isOpen = overlay.activeOverlay === "automation";

  const [activeTab, setActiveTab] = useState<AutoTab>("flows");
  const [name, setName] = useState("");
  const [triggerType, setTriggerType] = useState<string>("schedule");
  const [triggerCron, setTriggerCron] = useState("0 22 * * *");
  const [triggerEvent, setTriggerEvent] = useState("project.updated");
  const [conditionType, setConditionType] = useState<string>("always");
  const [actionType, setActionType] = useState<string>("project_summary");
  const [busyId, setBusyId] = useState("");
  const [notice, setNotice] = useState("");
  const [error, setError] = useState("");
  const [simulations, setSimulations] = useState<Record<string, AutomationSimulationResult>>({});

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

  const rulesQuery = useQuery({
    queryKey: AUTOMATIONS_QUERY_KEY,
    queryFn: () => listAutomations(),
    enabled: isOpen,
    staleTime: 10_000,
  });

  const templatesQuery = useQuery({
    queryKey: AUTOMATION_TEMPLATES_QUERY_KEY,
    queryFn: () => listAutomationTemplates(),
    enabled: isOpen,
    staleTime: 60_000,
  });

  const runsQuery = useQuery({
    queryKey: AUTOMATION_RUNS_QUERY_KEY,
    queryFn: () => listAutomationRuns(),
    enabled: isOpen,
    staleTime: 10_000,
  });

  if (!isOpen) return null;

  const rules = rulesQuery.data ?? [];
  const templates = templatesQuery.data ?? [];
  const runs = runsQuery.data ?? [];
  const enabledCount = rules.filter((r) => r.enabled).length;

  async function refreshAll() {
    await Promise.all([
      queryClient.invalidateQueries({ queryKey: AUTOMATIONS_QUERY_KEY }),
      queryClient.invalidateQueries({ queryKey: AUTOMATION_RUNS_QUERY_KEY }),
    ]);
  }

  async function handleCreate(event: FormEvent) {
    event.preventDefault();
    if (!name.trim()) return;
    setBusyId("create");
    setError("");
    setNotice("");
    try {
      await createAutomationRule({
        name: name.trim(),
        trigger: {
          type: triggerType,
          ...(triggerType === "schedule" ? { cron: triggerCron } : {}),
          ...(triggerType === "event" ? { event: triggerEvent } : {}),
          ...(triggerType === "interval" ? { intervalMinutes: 60 } : {}),
        },
        condition: { type: conditionType },
        action: { type: actionType },
      });
      setName("");
      setNotice("自动化触发流已创建");
      await refreshAll();
    } catch (reason) {
      setError(reason instanceof Error ? reason.message : "创建失败");
    } finally {
      setBusyId("");
    }
  }

  async function handleSimulate(automationId: string) {
    setBusyId(`sim:${automationId}`);
    setError("");
    try {
      const result = await simulateAutomationRule(automationId);
      setSimulations((prev) => ({ ...prev, [automationId]: result }));
    } catch (reason) {
      setError(reason instanceof Error ? reason.message : "干跑仿真失败");
    } finally {
      setBusyId("");
    }
  }

  async function handleRun(automationId: string) {
    setBusyId(`run:${automationId}`);
    setError("");
    setNotice("");
    try {
      await runAutomationNow(automationId);
      setNotice("已触发一次自动化执行");
      await refreshAll();
    } catch (reason) {
      setError(reason instanceof Error ? reason.message : "执行失败");
    } finally {
      setBusyId("");
    }
  }

  async function handleToggle(automationId: string, nextEnabled: boolean) {
    setBusyId(`toggle:${automationId}`);
    setError("");
    try {
      await toggleAutomationEnabled(automationId, nextEnabled);
      await refreshAll();
    } catch (reason) {
      setError(reason instanceof Error ? reason.message : "状态切换失败");
    } finally {
      setBusyId("");
    }
  }

  async function handleDelete(automationId: string) {
    setBusyId(`del:${automationId}`);
    setError("");
    try {
      await deleteAutomationRule(automationId);
      await refreshAll();
    } catch (reason) {
      setError(reason instanceof Error ? reason.message : "删除失败");
    } finally {
      setBusyId("");
    }
  }

  async function handleInstallTemplate(templateId: string) {
    setBusyId(`tpl:${templateId}`);
    setError("");
    setNotice("");
    try {
      await createAutomationFromTemplate(templateId);
      setNotice(`已从模板 ${templateId} 创建触发流`);
      setActiveTab("flows");
      await refreshAll();
    } catch (reason) {
      setError(reason instanceof Error ? reason.message : "模板创建失败");
    } finally {
      setBusyId("");
    }
  }

  async function handleRerun(runId: string) {
    setBusyId(`rerun:${runId}`);
    setError("");
    setNotice("");
    try {
      await rerunAutomationExecution(runId);
      setNotice(`已重跑记录 ${runId}`);
      await refreshAll();
    } catch (reason) {
      setError(reason instanceof Error ? reason.message : "重跑失败");
    } finally {
      setBusyId("");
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

  const previewTrigger = {
    type: triggerType,
    ...(triggerType === "schedule" ? { cron: triggerCron } : {}),
    ...(triggerType === "event" ? { event: triggerEvent } : {}),
    ...(triggerType === "interval" ? { intervalMinutes: 60 } : {}),
  };

  return (
    <section className="settings-drawer workspace-drawer auto-drawer" role="dialog" aria-modal="true" aria-label="自动化触发流工作台">
      <div className="drawer-heading">
        <div>
          <p className="eyebrow">AUTOMATION STUDIO</p>
          <h2>自动化触发流</h2>
        </div>
        <button ref={closeRef} type="button" aria-label="关闭自动化面板" onClick={overlay.closeOverlay}>
          <Icon name="close" />
        </button>
      </div>

      <div className="auto-kpi-strip">
        <div className="auto-kpi">
          <span>触发流总数</span>
          <strong className="num">{rules.length}</strong>
        </div>
        <div className="auto-kpi">
          <span>运行中</span>
          <strong className="num">{enabledCount}</strong>
        </div>
        <div className="auto-kpi">
          <span>模板库</span>
          <strong className="num">{templates.length}</strong>
        </div>
        <div className="auto-kpi">
          <span>历史执行</span>
          <strong className="num">{runs.length}</strong>
        </div>
      </div>

      <div className="auto-tabs" role="tablist" aria-label="自动化工作台视图">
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
      {notice && <div className="auto-notice" role="status">{notice}</div>}

      {activeTab === "flows" && (
        <div className="auto-stack" role="tabpanel" aria-label="触发流编排">
          <form className="auto-card" onSubmit={(e) => void handleCreate(e)}>
            <div className="auto-card-head">
              <h3>新建触发流（实时流程图预览）</h3>
              <span className="auto-badge">Trigger → Condition → Action</span>
            </div>
            <AutomationFlowDiagram
              trigger={previewTrigger}
              condition={{ type: conditionType }}
              action={{ type: actionType }}
            />
            <div className="auto-form-grid">
              <input
                type="text"
                aria-label="触发流名称"
                placeholder="例如：每日项目变更摘要"
                value={name}
                onChange={(e) => setName(e.target.value)}
              />
              <select aria-label="触发器类型" value={triggerType} onChange={(e) => setTriggerType(e.target.value)}>
                {AUTOMATION_TRIGGER_TYPES.map((t) => <option key={t} value={t}>触发器: {t}</option>)}
              </select>
              {triggerType === "schedule" && (
                <input
                  type="text"
                  aria-label="Cron 表达式"
                  value={triggerCron}
                  onChange={(e) => setTriggerCron(e.target.value)}
                  placeholder="0 22 * * *"
                />
              )}
              {triggerType === "event" && (
                <input
                  type="text"
                  aria-label="事件类型"
                  value={triggerEvent}
                  onChange={(e) => setTriggerEvent(e.target.value)}
                />
              )}
              <select aria-label="条件闸门" value={conditionType} onChange={(e) => setConditionType(e.target.value)}>
                {AUTOMATION_CONDITION_TYPES.map((c) => <option key={c} value={c}>条件: {c}</option>)}
              </select>
              <select aria-label="执行动作" value={actionType} onChange={(e) => setActionType(e.target.value)}>
                {AUTOMATION_ACTION_TYPES.map((a) => <option key={a} value={a}>动作: {a}</option>)}
              </select>
            </div>
            <div className="auto-actions-row">
              <button type="submit" className="auto-primary-btn" disabled={!name.trim() || busyId === "create"}>
                {busyId === "create" ? "创建中…" : "创建并启用触发流"}
              </button>
            </div>
          </form>

          {!rules.length && (
            <div className="auto-card" role="status">
              <p className="auto-muted">{rulesQuery.isLoading ? "加载触发流中…" : "暂无自动化触发流，可上方新建或从内置模板一键创建。"}</p>
            </div>
          )}

          {rules.map((rule) => {
            const sim = simulations[rule.automationId];
            return (
              <article className="auto-card" key={rule.automationId}>
                <div className="auto-card-head">
                  <div>
                    <h3>{rule.name}</h3>
                    {rule.description && <p className="auto-muted">{rule.description}</p>}
                  </div>
                  <span className={`auto-badge ${rule.enabled ? "is-ok" : ""}`}>
                    {rule.enabled ? "已启用" : "已暂停"}
                  </span>
                </div>
                <AutomationFlowDiagram
                  trigger={rule.trigger}
                  condition={rule.condition}
                  action={rule.action}
                  enabled={rule.enabled}
                />
                {sim && (
                  <div className="auto-sim-box" role="status">
                    仿真结果：{sim.wouldRun ? "将执行动作" : "未满足执行条件"}
                    {sim.reason ? `（${sim.reason}）` : ""}
                  </div>
                )}
                <div className="auto-actions-row">
                  <button
                    type="button"
                    className="auto-secondary-btn"
                    disabled={busyId === `sim:${rule.automationId}`}
                    onClick={() => void handleSimulate(rule.automationId)}
                  >
                    干跑仿真
                  </button>
                  <button
                    type="button"
                    className="auto-primary-btn"
                    disabled={busyId === `run:${rule.automationId}`}
                    onClick={() => void handleRun(rule.automationId)}
                  >
                    立即执行
                  </button>
                  <button
                    type="button"
                    className="auto-secondary-btn"
                    disabled={busyId === `toggle:${rule.automationId}`}
                    onClick={() => void handleToggle(rule.automationId, !rule.enabled)}
                  >
                    {rule.enabled ? "暂停" : "启用"}
                  </button>
                  <button
                    type="button"
                    className="auto-danger-btn"
                    disabled={busyId === `del:${rule.automationId}`}
                    onClick={() => void handleDelete(rule.automationId)}
                  >
                    删除
                  </button>
                </div>
              </article>
            );
          })}
        </div>
      )}

      {activeTab === "templates" && (
        <div className="auto-stack" role="tabpanel" aria-label="内置自动化模板">
          {!templates.length && <p className="auto-muted">{templatesQuery.isLoading ? "加载模板中…" : "暂无可用模板"}</p>}
          {templates.map((tpl) => (
            <article className="auto-card" key={tpl.templateId}>
              <div className="auto-card-head">
                <div>
                  <h3>{tpl.name}</h3>
                  <p className="auto-muted">{tpl.description}</p>
                </div>
                <button
                  type="button"
                  className="auto-primary-btn"
                  disabled={busyId === `tpl:${tpl.templateId}`}
                  onClick={() => void handleInstallTemplate(tpl.templateId)}
                >
                  {busyId === `tpl:${tpl.templateId}` ? "安装中…" : "一键创建"}
                </button>
              </div>
              {tpl.automation.trigger && tpl.automation.condition && tpl.automation.action && (
                <AutomationFlowDiagram
                  trigger={tpl.automation.trigger}
                  condition={tpl.automation.condition}
                  action={tpl.automation.action}
                />
              )}
            </article>
          ))}
        </div>
      )}

      {activeTab === "runs" && (
        <div className="auto-stack" role="tabpanel" aria-label="自动化执行历史">
          {!runs.length && <p className="auto-muted">{runsQuery.isLoading ? "加载运行记录…" : "暂无自动化执行记录"}</p>}
          {runs.map((run) => (
            <article className="auto-card" key={run.runId}>
              <div className="auto-card-head">
                <div>
                  <strong>{run.automationName || run.automationId}</strong>
                  <small className="auto-muted num"> · {run.runId}</small>
                </div>
                <span className={`auto-badge ${run.status === "ok" || run.status === "succeeded" ? "is-ok" : "is-warn"}`}>
                  {run.status}
                </span>
              </div>
              {run.summary && <p className="auto-muted">{run.summary}</p>}
              {run.error && <p className="workspace-error">{run.error}</p>}
              <div className="auto-actions-row">
                <small className="auto-muted num">{run.startedAt || ""}</small>
                <button
                  type="button"
                  className="auto-secondary-btn"
                  disabled={busyId === `rerun:${run.runId}`}
                  onClick={() => void handleRerun(run.runId)}
                >
                  重跑此次执行
                </button>
              </div>
            </article>
          ))}
        </div>
      )}
    </section>
  );
}
