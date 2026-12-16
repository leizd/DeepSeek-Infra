import type { AutomationAction, AutomationCondition, AutomationTrigger } from "../../api/automationApi";

const TRIGGER_LABELS: Record<string, string> = {
  manual: "手动触发",
  schedule: "定时 Cron",
  interval: "周期轮询",
  event: "事件监听",
};

const CONDITION_LABELS: Record<string, string> = {
  always: "始终满足",
  project_changed: "项目有变更",
  media_ready: "媒体就绪",
  new_saved_items: "新增收藏项",
  url_changed: "网页内容变化",
  artifact_created: "新产物生成",
};

const ACTION_LABELS: Record<string, string> = {
  run_skill: "执行 Skill",
  browser_snapshot: "浏览器快照",
  browser_check: "网页变更巡检",
  project_summary: "项目摘要报告",
  media_process: "媒体处理流水线",
  create_artifact: "生成工作区产物",
  save_item: "写入收藏项",
  export_conversation: "导出对话",
  export_project: "导出项目",
};

function triggerDetail(trigger: AutomationTrigger): string {
  if (trigger.type === "schedule" && trigger.cron) return trigger.cron;
  if (trigger.type === "interval" && trigger.intervalMinutes) return `每 ${trigger.intervalMinutes} 分钟`;
  if (trigger.type === "event" && trigger.event) return trigger.event;
  return "按需触发";
}

function actionDetail(action: AutomationAction): string {
  if (action.skillId) return `skill:${action.skillId}`;
  if (action.url) return action.url.slice(0, 22);
  if (action.artifactType) return `type:${action.artifactType}`;
  return "原生执行";
}

export function AutomationFlowDiagram({
  trigger,
  condition,
  action,
  enabled = true,
}: {
  trigger: AutomationTrigger;
  condition: AutomationCondition;
  action: AutomationAction;
  enabled?: boolean;
}) {
  const stroke = enabled ? "var(--ink)" : "var(--weak)";
  const accentFill = enabled ? "var(--quote)" : "var(--paper)";

  return (
    <svg
      className="auto-flow-svg"
      viewBox="0 0 600 94"
      role="img"
      aria-label={`自动化触发流：${TRIGGER_LABELS[trigger.type] ?? trigger.type} 到 ${CONDITION_LABELS[condition.type] ?? condition.type} 到 ${ACTION_LABELS[action.type] ?? action.type}`}
    >
      <defs>
        <marker id="auto-flow-arrow" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="5" markerHeight="5" orient="auto">
          <path d="M 0 1 L 10 5 L 0 9 z" fill={stroke} />
        </marker>
      </defs>

      {/* Node 1: Trigger */}
      <rect x="8" y="16" width="132" height="62" fill={enabled ? "var(--hl)" : "var(--paper)"} stroke={stroke} strokeWidth="1.2" />
      <text x="74" y="34" textAnchor="middle" className="auto-node-eyebrow">TRIGGER</text>
      <text x="74" y="51" textAnchor="middle" className="auto-node-title">{TRIGGER_LABELS[trigger.type] ?? trigger.type}</text>
      <text x="74" y="67" textAnchor="middle" className="auto-node-sub">{triggerDetail(trigger)}</text>

      <line x1="140" y1="47" x2="178" y2="47" stroke={stroke} strokeWidth="1.25" markerEnd="url(#auto-flow-arrow)" />

      {/* Node 2: Condition Gate */}
      <rect x="180" y="16" width="132" height="62" fill="var(--paper)" stroke={stroke} strokeWidth="1.2" strokeDasharray="3 2" />
      <text x="246" y="34" textAnchor="middle" className="auto-node-eyebrow">CONDITION</text>
      <text x="246" y="51" textAnchor="middle" className="auto-node-title">{CONDITION_LABELS[condition.type] ?? condition.type}</text>
      <text x="246" y="67" textAnchor="middle" className="auto-node-sub">{condition.target || "策略闸门"}</text>

      <line x1="312" y1="47" x2="350" y2="47" stroke={stroke} strokeWidth="1.25" markerEnd="url(#auto-flow-arrow)" />

      {/* Node 3: Action */}
      <rect x="352" y="16" width="132" height="62" fill={accentFill} stroke={enabled ? "var(--green)" : "var(--weak)"} strokeWidth="1.2" />
      <text x="418" y="34" textAnchor="middle" className="auto-node-eyebrow">ACTION</text>
      <text x="418" y="51" textAnchor="middle" className="auto-node-title">{ACTION_LABELS[action.type] ?? action.type}</text>
      <text x="418" y="67" textAnchor="middle" className="auto-node-sub">{actionDetail(action)}</text>

      <line x1="484" y1="47" x2="516" y2="47" stroke={stroke} strokeWidth="1.25" markerEnd="url(#auto-flow-arrow)" />

      {/* Node 4: Audit & Output */}
      <rect x="518" y="24" width="74" height="46" fill="var(--paper)" stroke={stroke} strokeWidth="1" />
      <text x="555" y="44" textAnchor="middle" className="auto-node-eyebrow">AUDIT</text>
      <text x="555" y="59" textAnchor="middle" className="auto-node-sub">{enabled ? "已启用" : "已暂停"}</text>
    </svg>
  );
}
