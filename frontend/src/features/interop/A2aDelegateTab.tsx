import { useEffect, useState, type FormEvent } from "react";

import {
  cancelA2aPeerTask,
  delegateA2aPeer,
  fetchA2aPeerTask,
  type A2aDelegateResponse,
  type A2aPeerSummary,
} from "../../api/interopApi";

interface A2aDelegateTabProps {
  peers: A2aPeerSummary[];
  selectedPeer: string;
  onSelectPeer(peerName: string): void;
}

export function A2aDelegateTab({ peers, selectedPeer, onSelectPeer }: A2aDelegateTabProps) {
  const effectivePeer = selectedPeer || peers[0]?.name || "";
  const activePeerInfo = peers.find((peer) => peer.name === effectivePeer);

  const [prompt, setPrompt] = useState("");
  const [contextId, setContextId] = useState("");
  const [dataInput, setDataInput] = useState("");
  const [stream, setStream] = useState(false);
  const [submitting, setSubmitting] = useState(false);
  const [taskActionPending, setTaskActionPending] = useState(false);
  const [error, setError] = useState("");
  const [result, setResult] = useState<A2aDelegateResponse | null>(null);
  const [taskDetail, setTaskDetail] = useState<Record<string, unknown> | null>(null);

  useEffect(() => {
    if (!selectedPeer && peers.length > 0) {
      onSelectPeer(peers[0].name);
    }
  }, [selectedPeer, peers, onSelectPeer]);

  const handleSubmit = async (event: FormEvent) => {
    event.preventDefault();
    setError("");
    setTaskDetail(null);

    if (!effectivePeer) {
      setError("请先配置并选择一个外部 A2A Peer。");
      return;
    }

    let parsedData: Record<string, unknown> | unknown[] | undefined;
    const trimmedData = dataInput.trim();
    if (trimmedData) {
      try {
        const value: unknown = JSON.parse(trimmedData);
        if (value === null || typeof value !== "object") {
          setError("结构化 data 负载必须是 JSON 对象或数组。");
          return;
        }
        parsedData = value as Record<string, unknown> | unknown[];
      } catch {
        setError("结构化 data 不是合法的 JSON 格式，请检查后重试。");
        return;
      }
    }

    if (!prompt.trim() && parsedData === undefined) {
      setError("请输入委派指令文本，或提供结构化 JSON data 负载。");
      return;
    }

    setSubmitting(true);
    try {
      const response = await delegateA2aPeer(effectivePeer, {
        text: prompt,
        contextId: contextId.trim() || undefined,
        data: parsedData,
        stream,
      });
      setResult(response);
    } catch (err) {
      setError(err instanceof Error ? err.message : "A2A 委派请求失败");
    } finally {
      setSubmitting(false);
    }
  };

  const handleInspectTask = async () => {
    if (!result?.peer || !result.taskId) return;
    setError("");
    setTaskActionPending(true);
    try {
      const resp = await fetchA2aPeerTask(result.peer, result.taskId);
      setTaskDetail(resp.task);
    } catch (err) {
      setError(err instanceof Error ? err.message : "查询远端任务状态失败");
    } finally {
      setTaskActionPending(false);
    }
  };

  const handleCancelTask = async () => {
    if (!result?.peer || !result.taskId) return;
    setError("");
    setTaskActionPending(true);
    try {
      const resp = await cancelA2aPeerTask(result.peer, result.taskId);
      setTaskDetail(resp.task);
    } catch (err) {
      setError(err instanceof Error ? err.message : "取消远端任务失败");
    } finally {
      setTaskActionPending(false);
    }
  };

  if (peers.length === 0) {
    return (
      <div className="interop-empty-box">
        <p>暂无可委派的外部 A2A Peer。</p>
        <p className="interop-muted">
          配置 <code>A2A_CLIENT_ENABLED=true</code> 与 <code>A2A_EXTERNAL_PEERS</code> 并刷新后，可在此发送多轮 <code>contextId</code> 任务、结构化 <code>data</code> 负载与 SSE 流式委派。
        </p>
      </div>
    );
  }

  return (
    <div className="interop-stack">
      <form className="interop-card interop-form" onSubmit={handleSubmit}>
        <label className="interop-field">
          <span>目标外部 Peer</span>
          <select
            aria-label="目标外部 Peer"
            value={effectivePeer}
            onChange={(event) => onSelectPeer(event.target.value)}
          >
            {peers.map((peer) => (
              <option key={peer.name} value={peer.name}>
                {peer.name}（v{peer.protocolVersion || "1.0"} · {peer.available ? "在线" : peer.status}）
              </option>
            ))}
          </select>
        </label>

        <label className="interop-field">
          <span>委派任务指令（text）</span>
          <textarea
            aria-label="委派任务指令"
            rows={3}
            value={prompt}
            placeholder="输入要委派给外部 A2A Agent 的问题或任务…"
            onChange={(event) => setPrompt(event.target.value)}
          />
        </label>

        <div className="interop-field">
          <div className="interop-label-row">
            <label htmlFor="interop-context-id">会话上下文 ID（可选，多轮连续性）</label>
            {result?.contextId && result.contextId !== contextId && (
              <button
                type="button"
                className="interop-link-btn"
                onClick={() => setContextId(result.contextId)}
              >
                复用上次 contextId
              </button>
            )}
          </div>
          <input
            id="interop-context-id"
            type="text"
            value={contextId}
            placeholder="留空则由远端 Peer 生成新会话"
            onChange={(event) => setContextId(event.target.value)}
          />
        </div>

        <label className="interop-field">
          <span>结构化 JSON data 负载（可选，A2A v1.0 data part）</span>
          <textarea
            aria-label="结构化 JSON data 负载"
            className="interop-mono-input"
            rows={3}
            value={dataInput}
            placeholder='例如：{"suite": "smoke", "priority": "high"}'
            onChange={(event) => setDataInput(event.target.value)}
          />
        </label>

        <label className="interop-checkbox">
          <input
            type="checkbox"
            checked={stream}
            onChange={(event) => setStream(event.target.checked)}
          />
          <span>
            使用 SSE 流式委派（{activePeerInfo?.streaming ? "该节点支持 Streaming" : "节点未宣告 Streaming，将按支持情况协商"}）
          </span>
        </label>

        {error && (
          <p className="interop-inline-alert" role="alert">{error}</p>
        )}

        <button className="interop-submit-btn" type="submit" disabled={submitting}>
          {submitting ? "正在委派至远端 Peer…" : "发起 A2A 委派"}
        </button>
      </form>

      {result && (
        <article className="interop-card" aria-label="委派响应结果">
          <div className="interop-card-head">
            <h3>委派响应 · {result.peer}</h3>
            <span className={result.ok ? "interop-badge is-ok" : "interop-badge is-err"}>
              {result.state}
            </span>
          </div>

          <dl className="interop-kv">
            <div>
              <dt>协议 / 耗时</dt>
              <dd>
                <code>v{result.protocolVersion}</code> · <code>{result.latencyMs}ms</code>
                {result.eventsCount > 0 ? ` · ${result.eventsCount} SSE 帧` : ""}
              </dd>
            </div>
            {result.taskId && (
              <div>
                <dt>Task ID</dt>
                <dd><code className="interop-break">{result.taskId}</code></dd>
              </div>
            )}
            {result.contextId && (
              <div>
                <dt>Context ID</dt>
                <dd><code className="interop-break">{result.contextId}</code></dd>
              </div>
            )}
          </dl>

          {result.sanitized && (
            <p className="interop-sanitized-note" role="status">
              安全策略已对远端返回内容执行提示注入脱敏（共净化 {result.redactionCount} 处）。
            </p>
          )}

          <pre className="interop-answer">{result.answer || "（远端返回内容为空）"}</pre>

          {result.taskId && (
            <div className="interop-item-actions">
              <button
                type="button"
                className="interop-action-btn"
                disabled={taskActionPending}
                onClick={() => void handleInspectTask()}
              >
                查询远端状态
              </button>
              <button
                type="button"
                className="interop-action-btn is-danger"
                disabled={taskActionPending}
                onClick={() => void handleCancelTask()}
              >
                取消远端任务
              </button>
            </div>
          )}

          {taskDetail && (
            <pre className="interop-task-json" aria-label="远端任务详情">
              {JSON.stringify(taskDetail, null, 2)}
            </pre>
          )}
        </article>
      )}
    </div>
  );
}
