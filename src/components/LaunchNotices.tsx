import { useState } from "react";
import type { LauncherController } from "../hooks/useLauncherState";
import { planServerSync, type ServerSyncChange, type ServerSyncPlan } from "../api";
import { errorMessage, formatBytes } from "../lib/format";
import { ChevronRightIcon, DownloadIcon, Spinner, WarningIcon } from "./Icons";
import { EmptyState, KeyValueList, Modal, Notice, Skeleton, StatusBadge, type Tone } from "./Primitives";
import { JavaInstallProgressView } from "./JavaInstallProgress";
import type { PageId } from "../types";

const SYNC_CHANGE_LABELS: Record<ServerSyncChange, string> = {
  added: "新增",
  changed: "更新",
  deleted: "删除",
  userModified: "用户修改",
  extra: "额外文件",
  conflict: "冲突",
  unchanged: "未变化",
};

const SYNC_CHANGE_TONES: Record<ServerSyncChange, Tone> = {
  added: "success",
  changed: "info",
  deleted: "warning",
  userModified: "warning",
  extra: "neutral",
  conflict: "danger",
  unchanged: "neutral",
};

export function HttpSourceNotice() {
  return (
    <Notice tone="warning" title="更新源使用 HTTP">
      清单和文件通过未加密的 HTTP 传输，请仅在可信网络中更新。
    </Notice>
  );
}

export function LaunchNotices({ controller, onNavigate }: {
  controller: LauncherController;
  onNavigate: (page: PageId) => void;
}) {
  const {
    activeInstance, serverSync, busy, phase, error, clearError, status, derived,
    tauriRuntime, handleInstallJava, javaInstallProgress, javaInstallError, handleSync,
    activeServerAddress, serverAddressPending, instanceError, clearInstanceError,
  } = controller;
  const activeRecoveryIssue = controller.instanceList?.recoveryIssues?.find(
    (issue) => issue.id === activeInstance?.id,
  );
  const [syncPlanOpen, setSyncPlanOpen] = useState(false);
  const [syncPlanBusy, setSyncPlanBusy] = useState(false);
  const [syncPlan, setSyncPlan] = useState<ServerSyncPlan | null>(null);
  const [syncPlanError, setSyncPlanError] = useState<string | null>(null);
  const update = activeServerAddress && !serverAddressPending && serverSync.phase === "update"
    ? serverSync.data : null;

  const loadSyncPlan = async () => {
    setSyncPlanOpen(true);
    setSyncPlan(null);
    setSyncPlanBusy(true);
    setSyncPlanError(null);
    try {
      setSyncPlan(await planServerSync(activeServerAddress));
    } catch (reason) {
      setSyncPlanError(errorMessage(reason));
    } finally {
      setSyncPlanBusy(false);
    }
  };

  return (
    <div className="launch-notices">
      {instanceError && (
        <Notice tone="danger" title="实例操作失败"
          action={<button type="button" className="text-button" onClick={clearInstanceError}>知道了</button>}>
          {instanceError}
        </Notice>
      )}
      {update ? (
        <div className="sync-strip">
          <div className="sync-strip-summary" role="status">
            <DownloadIcon />
            <strong title={update.packVersion ?? undefined}>
              {busy === "syncing" ? "正在更新" : "客户端更新"} {update.packVersion}
            </strong>
            <span>{update.missingFiles + update.mismatchedFiles} 个文件 · {formatBytes(update.updateBytes)}</span>
          </div>
          {update.insecureTransport && (
            <span className="sync-http" title="请仅在可信网络中更新"><WarningIcon />HTTP 未加密</span>
          )}
          <button
            className="text-button"
            type="button"
            aria-haspopup="dialog"
            disabled={syncPlanBusy || !!busy || controller.instanceBusy}
            onClick={() => void loadSyncPlan()}
          >
            查看变更<ChevronRightIcon />
          </button>
        </div>
      ) : null}

      {activeInstance?.isolation === "shared" && serverSync.phase === "update" ? (
        <Notice tone="info" title="共享根不允许直接写入">
          当前实例使用共享游戏根。服务器同步只进行只读检查，写更新会被后端拒绝；请切换到
          modded 或 full 隔离实例后再应用服务器文件。
        </Notice>
      ) : null}

      {activeInstance?.manifestError || activeRecoveryIssue ? (
        <Notice
          tone="warning"
          title="当前实例需要检查"
          action={
            <button
              className="text-button"
              type="button"
              onClick={() => onNavigate("instances")}
            >
              查看实例
            </button>
          }
        >
          {activeInstance?.manifestError ??
            activeRecoveryIssue?.message ??
            "实例清单存在诊断信息。"}
        </Notice>
      ) : null}

      {serverSync.phase === "error" ? (
        <Notice tone="danger" title="无法完成客户端同步检查">
          {serverSync.error}
        </Notice>
      ) : null}

      {!status && !controller.statusSettled ? (
        <div className="boot-skeleton" aria-busy="true">
          <Skeleton rows={2} />
          <span className="visually-hidden">正在读取启动器状态</span>
        </div>
      ) : null}

      {tauriRuntime && status && !derived.javaAvailable ? (
        <Notice
          tone="warning"
          title={
            status.javaRequiredMajor
              ? `未检测到 Java ${status.javaRequiredMajor}`
              : "Java 要求未确认"
          }
          action={
            status.javaInstallSupported && status.javaRequiredMajor ? (
              <button
                className="button button-secondary"
                type="button"
                disabled={
                  !tauriRuntime ||
                  busy !== null ||
                  phase !== "idle" ||
                  controller.instanceBusy
                }
                onClick={() =>
                  void handleInstallJava(status.javaRequiredMajor ?? undefined)
                }
              >
                {busy === "installingJava" ? (
                  <>
                    <Spinner />
                    正在安装
                  </>
                ) : (
                  `下载便携 Java ${status.javaRequiredMajor}`
                )}
              </button>
            ) : null
          }
        >
          {status.javaRequiredMajor
            ? status.javaInstallSupported
              ? "仅下载与目标 Minecraft 主版本匹配的 Temurin JRE，下载后自动校验。"
              : "请手动配置匹配的 JAVA_HOME 或 MOSSBRIDGE_JAVA。"
            : "无法读取目标 Java 要求；请检查版本元数据或在设置中手动配置 Java。"}
          {status.javaError ? (
            <span className="notice-detail">{status.javaError}</span>
          ) : null}
          <JavaInstallProgressView progress={javaInstallProgress} />
          {javaInstallError ? (
            <span className="notice-detail" role="alert">
              {javaInstallError}
            </span>
          ) : null}
        </Notice>
      ) : null}

      {error ? (
        <Notice
          tone="danger"
          title="操作失败"
          role="alert"
          action={
            <button
              className="text-button"
              type="button"
              onClick={clearError}
            >
              知道了
            </button>
          }
        >
          {error}
        </Notice>
      ) : null}
      <Modal
        open={syncPlanOpen}
        onClose={() => setSyncPlanOpen(false)}
        title="同步变更"
        description={[serverSync.data?.name ?? activeInstance?.name, serverSync.data?.packVersion].filter(Boolean).join(" · ")}
        size="large"
        footer={
          <>
            <button
              className="button button-secondary"
              type="button"
              onClick={() => setSyncPlanOpen(false)}
            >
              关闭
            </button>
            {update &&
            activeInstance?.isolation !== "shared" ? (
              <button
                className="button button-primary"
                type="button"
                disabled={!syncPlan?.supported || syncPlanBusy || derived.instanceActionsLocked}
                onClick={() => {
                  setSyncPlanOpen(false);
                  void handleSync();
                }}
              >
                应用更新
              </button>
            ) : null}
          </>
        }
      >
        {serverSync.data?.insecureTransport && <HttpSourceNotice />}
        {syncPlanBusy ? (
          <div className="sync-plan-loading" aria-live="polite">
            <Spinner />
            <div>
              <strong>正在生成变更计划</strong>
              <p>需要校验受管文件摘要，文件较多时可能需要一点时间。</p>
            </div>
          </div>
        ) : syncPlanError ? (
          <Notice
            tone="danger"
            title="无法生成同步计划"
            action={
              <button
                className="text-button"
                type="button"
                onClick={() => void loadSyncPlan()}
              >
                重试
              </button>
            }
          >
            {syncPlanError}
          </Notice>
        ) : syncPlan ? (
          <div className="sync-plan">
            {!syncPlan.supported ? (
              <Notice tone="info" title="常规服务器">
                该服务器没有提供 Mossbridge 客户端清单，不会执行文件同步。
              </Notice>
            ) : (
              <>
                <div className="sync-plan-summary">
                  <div>
                    <span>新增</span>
                    <strong>{syncPlan.additions}</strong>
                  </div>
                  <div>
                    <span>更新</span>
                    <strong>{syncPlan.changes}</strong>
                  </div>
                  <div>
                    <span>删除</span>
                    <strong>{syncPlan.deletions}</strong>
                  </div>
                  <div>
                    <span>保护</span>
                    <strong>{syncPlan.protectedFiles}</strong>
                  </div>
                  <div className={syncPlan.conflictFiles > 0 ? "is-danger" : ""}>
                    <span>冲突</span>
                    <strong>{syncPlan.conflictFiles}</strong>
                  </div>
                </div>

                <KeyValueList
                  items={[
                    {
                      label: "下载量",
                      value: formatBytes(syncPlan.downloadBytes),
                    },
                    {
                      label: "清单版本",
                      value: syncPlan.revision ?? "未知",
                    },
                    {
                      label: "安装目录",
                      value: syncPlan.gameRoot,
                      title: syncPlan.gameRoot,
                    },
                    {
                      label: "额外文件",
                      value: `${syncPlan.extraFiles} 个，不会被删除`,
                    },
                  ]}
                />

                <div className="sync-plan-heading">
                  <h3>文件明细</h3>
                  <span>{syncPlan.operations.length} 项</span>
                </div>
                {syncPlan.operations.length === 0 ? (
                  <EmptyState
                    title="没有待处理变更"
                    description="当前受管文件与服务器清单一致。"
                  />
                ) : (
                  <ol className="sync-plan-list">
                    {syncPlan.operations.map((operation) => (
                      <li key={`${operation.change}:${operation.relativePath}`}>
                        <StatusBadge
                          tone={SYNC_CHANGE_TONES[operation.change]}
                          label={SYNC_CHANGE_LABELS[operation.change]}
                        />
                        <div>
                          <code title={operation.relativePath}>
                            {operation.relativePath}
                          </code>
                          <span>{operation.reason}</span>
                        </div>
                      </li>
                    ))}
                  </ol>
                )}
              </>
            )}
          </div>
        ) : null}
      </Modal>
    </div>
  );
}
