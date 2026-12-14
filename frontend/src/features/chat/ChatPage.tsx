import { useEffect, useRef, useState } from "react";

import { getShareTarget, readShareIdFromLocation, stripShareIdFromLocation } from "../../api/shareTargetApi";
import { useAttachments } from "../../contexts/AttachmentsContext";
import { useChat } from "../../contexts/ChatContext";
import { useOverlay } from "../../contexts/OverlayContext";
import { useSettings } from "../../contexts/SettingsContext";
import {
  AUTO_EDGE_MODEL,
  AUTO_ROUTE_MODEL,
  isLoopbackProviderModel,
  isProviderGatewayModel,
  usesLocalChat,
} from "../../domain/chat/models";
import { useOnlineStatus } from "../../shared/useOnlineStatus";
import { buildUpdateStore } from "../../app/buildUpdateStore";
import { ReloadReadiness } from "../build-update/BuildUpdateBanner";
import { listenForRestoreEpoch, recoverInterruptedFrontendRestore } from "../backup-restore/frontendBackup";
import { onDurableHeadCommitted } from "../../domain/conversation/persistence";
import { readFrontendRestoreJournal } from "../../domain/conversation/restorePersistence";
import { Composer } from "../composer/Composer";
import { HistoryDrawer } from "../history/HistoryDrawer";
import { MemorySuggestionToast } from "../memory/MemorySuggestionToast";
import { useReminderPolling } from "../reminders/useReminderPolling";
import { ContextualFeatureHost, WorkspaceOverlayHost } from "../workspace/WorkspaceFeatureHosts";
import { preloadWorkspaceFeature } from "../workspace/workspaceFeatureRegistry";
import { MessageList } from "./MessageList";
import { Icon } from "../../shared/ui/Icon";

function transferHasFiles(event: DragEvent): boolean {
  return Array.from(event.dataTransfer?.types ?? []).includes("Files");
}

function ChatWorkspace() {
  const chat = useChat();
  const overlay = useOverlay();
  const settings = useSettings();
  const attachments = useAttachments();
  const online = useOnlineStatus();
  const [suggestedPrompt, setSuggestedPrompt] = useState("");
  const [dropActive, setDropActive] = useState(false);
  const [restoreEpochChanged, setRestoreEpochChanged] = useState(false);
  const dragDepthRef = useRef(0);
  const shareConsumedRef = useRef(false);
  const connected = Boolean(settings.runtime?.hasServerKey || settings.apiKey.trim());
  const privacyLocal = settings.privacyMode === "local_only";
  const externalProvider = isProviderGatewayModel(settings.model);
  const local = usesLocalChat(settings.model, connected && online) || (privacyLocal && !externalProvider);
  const loopbackProvider = isLoopbackProviderModel(settings.model);
  const conversationId = chat.state.currentConversationId;
  useReminderPolling(chat.notify);

  useEffect(() => listenForRestoreEpoch((fence) => {
    chat.freezeForWorkspaceRestore({
      previousEpoch: fence.previousEpoch,
      targetEpoch: fence.targetEpoch,
    });
    void import("../backup-restore/backupMirror").then((mirror) => {
      mirror.freezeBackupMirrorForRestore();
    });
    setRestoreEpochChanged(true);
  }), [chat.freezeForWorkspaceRestore]);

  useEffect(() => {
    void recoverInterruptedFrontendRestore().then((outcome) => {
      if (outcome === "none" || outcome === "complete") return;
      const journal = readFrontendRestoreJournal();
      chat.freezeForWorkspaceRestore({
        previousEpoch: journal?.previousEpoch ?? "",
        targetEpoch: journal?.targetEpoch ?? "",
      });
      void import("../backup-restore/backupMirror").then((mirror) => {
        mirror.freezeBackupMirrorForRestore();
      });
      setRestoreEpochChanged(true);
    });
  }, [chat.freezeForWorkspaceRestore]);

  useEffect(() => onDurableHeadCommitted(() => {
    const version = settings.runtime?.version;
    void import("../backup-restore/backupMirror").then((mirror) => {
      mirror.scheduleBackupMirrorUpload(version);
    });
  }), [settings.runtime?.version]);

  useEffect(() => {
    attachments.clear();
  }, [conversationId]);

  useEffect(() => {
    if (shareConsumedRef.current) return;
    shareConsumedRef.current = true;
    const shareId = readShareIdFromLocation(window.location.search);
    if (!shareId) return;
    window.history.replaceState(
      null,
      "",
      stripShareIdFromLocation(window.location.pathname, window.location.search, window.location.hash),
    );
    void getShareTarget(shareId)
      .then((share) => {
        if (!share.prompt && !share.attachments.length) return;
        const summary = `导入这次分享内容到当前草稿？${share.attachments.length ? `\n附件：${share.attachments.length} 个` : ""}${share.errors.length ? `\n未识别文件：${share.errors.length} 个` : ""}${share.prompt ? `\n\n${share.prompt.slice(0, 120)}${share.prompt.length > 120 ? "…" : ""}` : ""}`;
        if (!window.confirm(summary)) return;
        if (share.prompt) setSuggestedPrompt(share.prompt);
        if (share.attachments.length) attachments.addReadyAttachments(share.attachments);
      })
      .catch((reason: unknown) => {
        chat.notify(reason instanceof Error && reason.message ? reason.message : "读取分享内容失败");
      });
  }, [attachments, chat]);

  useEffect(() => {
    function onDragEnter(event: DragEvent) {
      if (!transferHasFiles(event)) return;
      event.preventDefault();
      dragDepthRef.current += 1;
      setDropActive(true);
    }
    function onDragOver(event: DragEvent) {
      if (!transferHasFiles(event)) return;
      event.preventDefault();
      if (event.dataTransfer) event.dataTransfer.dropEffect = "copy";
    }
    function onDragLeave(event: DragEvent) {
      if (!transferHasFiles(event)) return;
      dragDepthRef.current = Math.max(0, dragDepthRef.current - 1);
      if (!dragDepthRef.current) setDropActive(false);
    }
    function onDrop(event: DragEvent) {
      if (!transferHasFiles(event)) return;
      event.preventDefault();
      dragDepthRef.current = 0;
      setDropActive(false);
      const files = event.dataTransfer?.files;
      if (files?.length) attachments.addFiles(files);
    }
    document.addEventListener("dragenter", onDragEnter);
    document.addEventListener("dragover", onDragOver);
    document.addEventListener("dragleave", onDragLeave);
    document.addEventListener("drop", onDrop);
    return () => {
      document.removeEventListener("dragenter", onDragEnter);
      document.removeEventListener("dragover", onDragOver);
      document.removeEventListener("dragleave", onDragLeave);
      document.removeEventListener("drop", onDrop);
    };
  }, [attachments]);

  return (
    <>
      <section className="chat-workspace">
        <ReloadReadiness />
        <header className="chat-topbar">
          <button className="topbar-icon history-trigger" type="button" aria-label="打开历史" onClick={() => overlay.openOverlay("history")}><Icon name="menu" /></button>
          <div className="topbar-title">
            <strong>{chat.state.currentConversationId ? "当前对话" : "新对话"}</strong>
            <span>
              {!local && !loopbackProvider && (
                <i className={(externalProvider || connected) && online ? "status-ok" : "status-warn"} />
              )}
              {local
                ? "本地文本模型"
                : settings.model === AUTO_ROUTE_MODEL
                  ? "多模型智能路由"
                  : loopbackProvider
                    ? "本地多模型服务"
                    : externalProvider
                      ? (online ? "多模型网关可用" : "离线模式，稍后可重试")
                      : settings.model === AUTO_EDGE_MODEL
                        ? "端云自动"
                        : online
                          ? (connected ? "对话后端可用" : "需要 API Key")
                          : "离线模式，稍后可重试"}
            </span>
          </div>
          <div className="topbar-actions">
            <button
              className="topbar-icon"
              type="button"
              aria-label="检查更新"
              onClick={() => void buildUpdateStore.checkForUpdate()}
            ><Icon name="refresh" /></button>
            <button
              className="topbar-icon"
              type="button"
              aria-label="连接设置"
              onPointerEnter={() => void preloadWorkspaceFeature("settings")}
              onFocus={() => void preloadWorkspaceFeature("settings")}
              onTouchStart={() => void preloadWorkspaceFeature("settings")}
              onClick={() => overlay.openOverlay("settings")}
            ><Icon name="settings" /></button>
          </div>
        </header>
        <MessageList messages={chat.messages} onSuggestion={setSuggestedPrompt} />
        {chat.conflict ? (
          <div className="chat-notice">
            会话「{chat.conflict.title}」当前属于隔离冲突分支（共 {chat.conflictCount} 个待处理），继续编辑不会覆盖共享版本。
            <button className="message-action primary" type="button" disabled={chat.resolvingConflict} onClick={chat.resolveConflictByReload}>查看最新</button>
            <button className="message-action" type="button" disabled={chat.resolvingConflict} onClick={chat.resolveConflictByCopy}>保留副本</button>
          </div>
        ) : chat.state.notice && (
          <button className="chat-notice" type="button" onClick={chat.clearNotice}>{chat.state.notice}<span><Icon name="close" /></span></button>
        )}
        <div className="composer-zone">
          <Composer initialPrompt={suggestedPrompt} onInitialPromptUsed={() => setSuggestedPrompt("")} />
          <p className="composer-disclaimer">AI 可能会犯错，请核对重要信息。密钥不会被浏览器长期保存。</p>
        </div>
      </section>
      {dropActive && (
        <div className="drop-overlay" aria-hidden="true">
          <div>松开以上传附件</div>
        </div>
      )}
      {restoreEpochChanged && (
        <div className="drop-overlay workspace-restored-overlay" role="alertdialog" aria-modal="true" aria-labelledby="workspace-restored-title">
          <div>
            <strong id="workspace-restored-title">工作区已在其他标签页恢复</strong>
            <p>此标签页已停止继续编辑。重新载入后才能使用恢复后的数据。</p>
            <button className="drawer-done" type="button" onClick={() => window.location.reload()}>重新载入</button>
          </div>
        </div>
      )}
    </>
  );
}

export function ChatPage() {
  const overlay = useOverlay();
  return (
    <main className="chat-app-shell">
      <HistoryDrawer />
      <ChatWorkspace />
      {overlay.activeOverlay && (
        <button className="overlay-backdrop" type="button" aria-label="关闭浮层" onClick={overlay.closeOverlay} />
      )}
      <WorkspaceOverlayHost />
      <ContextualFeatureHost />
      <MemorySuggestionToast />
    </main>
  );
}
