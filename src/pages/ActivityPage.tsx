import { PendingPackFiles } from "../components/PackError";
import { InstanceModsDialog } from "../components/InstanceModsDialog";
import { useViewState, type Navigate } from "../hooks/useWorkspace";
import { RecentCrash } from "../components/CrashDialog";
import { useMemo, useState } from "react";
import {
  STAGE_LABELS,
  type LauncherController,
} from "../hooks/useLauncherState";
import type { StageLevel, TaskSnapshot } from "../api";
import { formatBytes } from "../lib/format";
import {
  formatTaskDuration,
  formatTaskTime,
  isTerminalTask,
  taskErrorCodeLabel,
  taskDisplayTitle,
  taskPhaseLabel,
  taskProgress,
  taskSpeed,
  taskStatusDetail,
  taskStatusLabel,
  taskStatusTone,
} from "../lib/tasks";
import {
  ActivityIcon,
  DownloadIcon,
  TrashIcon,
} from "../components/Icons";
import {
  EmptyState,
  Notice,
  PageHeader,
  ProgressBar,
  SectionCard,
  StatusBadge,
  type Tone,
} from "../components/Primitives";

type TaskFilter = "all" | "active" | "completed" | "failed";
type LogFilter = "all" | "warnings" | "errors";

const LEVEL_TONE: Record<StageLevel, Tone> = {
  info: "info",
  success: "success",
  warning: "warning",
  error: "danger",
};

const LEVEL_LABEL: Record<StageLevel, string> = {
  info: "进行中",
  success: "成功",
  warning: "警告",
  error: "失败",
};

function taskMatchesFilter(task: TaskSnapshot, filter: TaskFilter): boolean {
  if (filter === "all") {
    return true;
  }
  if (filter === "active") {
    return !isTerminalTask(task);
  }
  if (filter === "completed") {
    return task.status === "completed";
  }
  return task.status === "failed" || task.status === "cancelled";
}

export function ActivityPage({ controller, onNavigate }: { controller: LauncherController; onNavigate: Navigate }) {
  const [downloads,setDownloads] = useState(false);
  const {
    activities,
    activeTask,
    activeTaskCount,
    tasks,
    cancelActiveTask,
    clearActivities,
    busy,
    phase,
    pid,
    javaInstallProgress,
    serverSync,
  } = controller;

  const [taskFilter, setTaskFilter] = useViewState<TaskFilter>("tasks.filter", "all");
  const [logFilter, setLogFilter] = useViewState<LogFilter>("tasks.logs", "all");
  const pending = controller.instanceList?.instances.filter(instance =>
    ["interrupted", "failed"].includes(instance.installState) && !instance.manifestError &&
    !tasks.some(t => t.kind === "game-install" && t.instanceId === instance.id && t.status !== "cancelled")) ?? [];
  const resume = (id: string) => {
    setTaskFilter("all");
    void controller.handleInstallInstance(id);
  };

  const filteredTasks = useMemo(
    () => tasks.filter((task) => taskMatchesFilter(task, taskFilter)),
    [taskFilter, tasks],
  );

  const filteredActivities = useMemo(() => {
    if (logFilter === "warnings") {
      return activities.filter((entry) => entry.level === "warning");
    }
    if (logFilter === "errors") {
      return activities.filter((entry) => entry.level === "error");
    }
    return activities;
  }, [activities, logFilter]);

  const currentTask = useMemo(() => {
    if (activeTask) {
      const progress = taskProgress(activeTask);
      return {
        title: taskDisplayTitle(
          activeTask,
          activeTask.kind === "java-install" &&
            javaInstallProgress?.taskId === activeTask.id
            ? javaInstallProgress?.major
            : null,
        ),
        stage: taskPhaseLabel(activeTask.phase),
        message:
          activeTask.error?.message ??
          (activeTask.status === "cancelling"
            ? "正在等待当前操作结束并清理临时文件"
            : activeTask.phase === "retrying"
              ? "正在重新检查失败的文件，已通过校验的文件会保留。"
            : activeTask.phase === "java-runtime"
              ? "正在准备加载器需要的便携 Java，不更改系统环境。"
            : activeTask.kind === "game-install"
              ? "正在下载并校验游戏文件。完成后可回到首页手动启动游戏。"
              : activeTask.kind === "game-launch"
                ? "正在校验运行环境，准备完成后会自动启动游戏。"
                : "任务正在执行，完成后会保留在任务历史中"),
        value: progress.value,
        detail: [progress.detail, progress.value === null ? null : Math.floor(progress.value) + "%", taskSpeed(activeTask)].filter(Boolean).join(" · "),
      };
    }
    if (busy === "installingJava") {
      const major = javaInstallProgress?.major;
      return {
        title: major != null ? `安装 Java ${major}` : "正在安装 Java",
        stage: "下载并校验 Temurin JRE",
        message: javaInstallProgress?.message ?? "正在准备安装",
        value:
          javaInstallProgress?.downloadedBytes &&
          javaInstallProgress?.totalBytes
            ? (javaInstallProgress.downloadedBytes /
                javaInstallProgress.totalBytes) *
              100
            : null,
        detail:
          javaInstallProgress?.downloadedBytes != null &&
          javaInstallProgress?.totalBytes != null
            ? `${formatBytes(javaInstallProgress.downloadedBytes)} / ${formatBytes(
                javaInstallProgress.totalBytes,
              )}`
            : null,
      };
    }
    if (busy === "syncing") {
      return {
        title: "更新客户端文件",
        stage: "正在下载并校验服务器文件",
        message: "更新完成后会自动重新检查同步状态",
        value: null,
        detail: null,
      };
    }
    if (busy === "launching" || phase === "checking" || phase === "launching") {
      return {
        title: "启动 Minecraft",
        stage: phase === "checking" ? "检查并准备客户端" : "正在启动进程",
        message: "首次启动会下载并安装运行库，可能需要几分钟",
        value: null,
        detail: pid ? `PID ${pid}` : null,
      };
    }
    if (phase === "running") {
      return {
        title: "Minecraft 运行中",
        stage: "游戏进程已启动",
        message: pid ? `进程 PID ${pid}` : "游戏正在运行",
        value: 100,
        detail: null,
      };
    }
    return null;
  }, [activeTask, busy, javaInstallProgress, phase, pid]);

  return (
    <div className="page page-activity">
      <PageHeader
        kicker="DOWNLOADS & TASKS"
        title="下载与任务"
        actions={<button type="button" className="button button-primary"
          disabled={!controller.activeInstance || controller.derived.instanceActionsLocked}
          onClick={() => setDownloads(true)}><DownloadIcon />下载资源</button>}
        description={controller.activeInstance ? "任务历史包含所有实例。新下载将添加到「" + controller.activeInstance.name + "」。" : "可在这里查看下载、安装和启动记录。"}
      />

      {downloads && controller.activeInstance && <InstanceModsDialog downloads instance={controller.activeInstance} open onClose={()=>setDownloads(false)}/>}
      {controller.activeInstance && controller.tauriRuntime && <RecentCrash key={controller.activeInstance.id} instance={controller.activeInstance}
        onDiagnose={!busy && !controller.instanceBusy && phase === "idle" ? controller.inspectMods : undefined} />}
      <SectionCard
        title="当前任务"
        description={currentTask ? currentTask.stage : "没有正在进行的任务"}
        icon={<ActivityIcon />}
        actions={
          currentTask ? (
            <div className="section-actions">
              {activeTask && !(activeTask.kind === "game-launch" && activeTask.phase === "launching") ? (
                <button
                  className="button button-secondary"
                  type="button"
                  disabled={activeTask.status === "cancelling"}
                  onClick={() => void cancelActiveTask()}
                >
                  {activeTask.status === "cancelling" ? "正在取消" : "取消任务"}
                </button>
              ) : null}
              <StatusBadge tone="info" label="进行中" pulse />
            </div>
          ) : (
            <StatusBadge tone="neutral" label="空闲" />
          )
        }
      >
        <PendingPackFiles task={activeTask} />
        {currentTask ? (
          <div className="task-card">
            <div className="task-card-head">
              <strong>{currentTask.title}</strong>
              {currentTask.detail ? <span>{currentTask.detail}</span> : null}
            </div>
            <ProgressBar
              value={currentTask.value}
              label={currentTask.title}
              indeterminate={currentTask.value === null}
            />
            <p className="task-card-message">{currentTask.message}</p>
          </div>
        ) : (
          <div className="task-idle">
            <span>启动、安装或同步时，这里会显示实时进度。</span>
            <button className="text-button" type="button" onClick={() => onNavigate(controller.activeInstance ? "overview" : "instances")}>
              {controller.activeInstance ? "返回首页" : "选择实例"}
            </button>
          </div>
        )}
      </SectionCard>

      {pending.length > 0 && (
        <SectionCard title="待恢复的安装" icon={<DownloadIcon />}
          description="继续安装会复用已校验的文件。Forge 和 NeoForge 缺少运行环境时会尝试准备便携 Java。">
          {pending.map(instance => (
            <div key={instance.id} className="task-idle task-resume">
              <strong>{instance.name}</strong>
              <span>{instance.installState === "failed" ? "上次安装失败" : "已中断"}</span>
              <button className="text-button" type="button" onClick={() => resume(instance.id)}
                disabled={!controller.tauriRuntime || !!busy || controller.instanceBusy || phase !== "idle"}>
                继续安装
              </button>
            </div>
          ))}
        </SectionCard>
      )}

      <SectionCard
        title="任务历史"
        description={
          tasks.length === 0
            ? "还没有任务记录"
            : `${activeTaskCount} 个进行中 · 共 ${tasks.length} 条`
        }
        icon={<DownloadIcon />}
        actions={
          <div className="filter-tabs" role="tablist" aria-label="任务筛选">
            {(
              [
                { id: "all", label: "全部" },
                { id: "active", label: "进行中" },
                { id: "completed", label: "已完成" },
                { id: "failed", label: "失败/取消" },
              ] as const
            ).map((tab) => (
              <button
                className={`filter-tab${taskFilter === tab.id ? " is-active" : ""}`}
                type="button"
                role="tab"
                aria-selected={taskFilter === tab.id}
                key={tab.id}
                onClick={() => setTaskFilter(tab.id)}
              >
                {tab.label}
              </button>
            ))}
          </div>
        }
      >
        {filteredTasks.length === 0 ? (
          <EmptyState
            title={taskFilter === "all" ? "还没有任务记录" : "没有匹配的任务"}
            description={
              taskFilter === "all"
                ? "安装、同步和准备任务结束后，最终状态会保留在这里。"
                : "切换筛选条件查看其他任务。"
            }
          />
        ) : (
          <ol className="task-history-list" aria-live="polite">
            {filteredTasks.map((task) => (
              <TaskHistoryItem
                task={task}
                onRetry={resume}
                controller={controller}
                onNavigate={onNavigate}
                onCancel={task.id === activeTask?.id ? undefined : () => void cancelActiveTask(task.id)}
                javaMajor={
                  task.kind === "java-install" &&
                  javaInstallProgress?.taskId === task.id
                    ? javaInstallProgress?.major
                    : null
                }
                key={task.id}
              />
            ))}
          </ol>
        )}
      </SectionCard>

      <SectionCard
        title="阶段日志"
        description={`共 ${activities.length} 条阶段事件`}
        icon={<ActivityIcon />}
        actions={
          <div className="section-actions">
            <div className="filter-tabs" role="tablist" aria-label="日志筛选">
              {(
                [
                  { id: "all", label: "全部" },
                  { id: "warnings", label: "警告" },
                  { id: "errors", label: "失败" },
                ] as const
              ).map((tab) => (
                <button
                  className={`filter-tab${logFilter === tab.id ? " is-active" : ""}`}
                  type="button"
                  role="tab"
                  aria-selected={logFilter === tab.id}
                  key={tab.id}
                  onClick={() => setLogFilter(tab.id)}
                >
                  {tab.label}
                </button>
              ))}
            </div>
            <button
              className="button button-secondary"
              type="button"
              disabled={activities.length === 0}
              onClick={clearActivities}
            >
              <TrashIcon />
              清空日志
            </button>
          </div>
        }
      >
        {filteredActivities.length === 0 ? (
          <EmptyState
            title={logFilter === "all" ? "还没有阶段日志" : "没有匹配的日志"}
            description={
              logFilter === "all"
                ? "启动游戏、检查同步或安装任务后，这里会记录每一步。"
                : "切换筛选条件查看其他阶段事件。"
            }
          />
        ) : (
          <ol className="activity-timeline" aria-live="polite">
            {filteredActivities.map((entry) => (
              <li
                className={`activity-entry is-${entry.level}`}
                key={entry.id}
              >
                <span className="activity-entry-dot" aria-hidden="true" />
                <div className="activity-entry-body">
                  <div className="activity-entry-head">
                    <StatusBadge
                      tone={LEVEL_TONE[entry.level]}
                      label={LEVEL_LABEL[entry.level]}
                    />
                    <span className="activity-entry-stage">
                      {STAGE_LABELS[entry.stage]}
                    </span>
                    <time>{entry.time}</time>
                  </div>
                  <p className="activity-entry-message">{entry.message}</p>
                </div>
              </li>
            ))}
          </ol>
        )}
      </SectionCard>

      {serverSync.phase === "error" ? (
        <Notice tone="danger" title="同步检查失败" action={
          <button type="button" className="text-button" onClick={() => void controller.refreshServerSync()}>重新检查</button>
        }>
          {serverSync.error}
        </Notice>
      ) : null}
    </div>
  );
}

const installStepLabels: Record<string, string> = {
  detect: "环境检查", metadata: "版本信息", base: "原版文件", loader: "加载器",
};
const stepStatusLabels = {
  pending: "等待中", running: "进行中", completed: "已完成",
  failed: "失败", skipped: "已跳过", cancelled: "已取消",
};

function InstallSteps({ steps }: { steps: TaskSnapshot["runtimeSteps"] }) {
  if (!steps?.length) return null;
  const current = steps.find(step => step.status === "failed" || step.status === "running");
  const done = steps.filter(step => step.status === "completed").length;
  return (
    <details className="runtime-steps">
      <summary>
        安装步骤 {done}/{steps.length}
        {current && <span className={current.status}> · {installStepLabels[current.id] ?? taskPhaseLabel(current.id)}{stepStatusLabels[current.status]}</span>}
      </summary>
      <ol>
        {steps.map(step => (
          <li key={step.id} className={step.status}>
            <span>{installStepLabels[step.id] ?? taskPhaseLabel(step.id)}</span>
            <span>{stepStatusLabels[step.status]}</span>
            <span>{step.status === "completed" || step.status === "failed" || step.elapsedMs > 0
              ? step.elapsedMs < 1000 ? step.elapsedMs + " 毫秒" : (step.elapsedMs / 1000).toFixed(1) + " 秒"
              : "—"}</span>
          </li>
        ))}
      </ol>
    </details>
  );
}

function TaskHistoryItem({
  onRetry,
  task,
  controller,
  onNavigate,
  onCancel,
  javaMajor,
}: {
  task: TaskSnapshot;
  onRetry: (id: string) => void;
  controller: LauncherController;
  onNavigate: Navigate;
  onCancel?: () => void;
  javaMajor?: number | null;
}) {
  const progress = taskProgress(task);
  const terminal = isTerminalTask(task);
  const title = taskDisplayTitle(task, javaMajor);
  const target = task.kind === "game-install" && task.instanceId
    ? controller.instanceList?.instances.find(i => i.id === task.instanceId) : undefined;
  const newer = target && controller.tasks.some(t => t.kind === task.kind &&
    t.instanceId === target.id && t.startedAtMs > task.startedAtMs);
  const blocked = !!controller.busy || controller.instanceBusy || controller.phase !== "idle";
  const downloadIssue = task.error && ["network", "timeout", "hash_mismatch", "size_mismatch", "not_found"].includes(task.error.code);
  const javaIssue = task.phase === "java-runtime" || /便携 Java|配置的 Java|运行环境中配置 Java/.test(task.error?.message ?? "");
  const recovery = task.recovery;
  const recovered = recovery && [
    (recovery.cachedFiles ?? 0) > 0 && "复用校验 " + recovery.cachedFiles + " 个文件",
    recovery.switches > 0 && "自动换源 " + recovery.switches + " 次",
    recovery.resumedBytes > 0 && "续传节省 " + formatBytes(recovery.resumedBytes),
    recovery.repairedFiles > 0 && "已修复 " + recovery.repairedFiles + " 个文件",
  ].filter(Boolean).join(" · ");
  return (
    <li className={`task-history-item is-${taskStatusTone(task.status)}`}>
      <div className="task-history-head">
        <strong>{title}{target && " · " + target.name}</strong>
        <StatusBadge
          tone={taskStatusTone(task.status)}
          label={taskStatusLabel(task.status)}
          pulse={!terminal}
        />
        <time dateTime={new Date(task.startedAtMs).toISOString()}>
          {formatTaskTime(task.startedAtMs)}
        </time>
      </div>
      <div className="task-history-meta">
        <span>{taskPhaseLabel(task.phase)}</span>
        {!terminal && onCancel && (
          <button className="text-button" type="button" disabled={task.status === "cancelling"} onClick={onCancel}>
            {task.status === "cancelling" ? "正在取消" : "取消任务"}
          </button>
        )}
        <span>{formatTaskDuration(task)}</span>
        {!terminal && task.speedBps > 0 ? (
          <span>{formatBytes(task.speedBps)}/s</span>
        ) : null}
        {progress.detail ? <span>{progress.detail}</span> : null}
      </div>
      {!terminal || progress.value !== null ? (
        <ProgressBar
          value={progress.value}
          label={title}
          indeterminate={!terminal && progress.value === null}
        />
      ) : null}
      <InstallSteps steps={task.runtimeSteps} />
      {recovered && <p className="task-history-message">{recovered}</p>}
      {task.error ? (
        <p className="task-history-message is-error">
          <code>{taskErrorCodeLabel(task.error.code)}</code>
          <span>{task.error.message}</span>
        </p>
      ) : (
        <p className="task-history-message">{taskStatusDetail(task)}</p>
      )}
      {task.status === "failed" && <div className="task-recovery">
        {target ? (
          newer ? <span>已有更新的安装任务，请查看最新记录。</span> : <>
            <span>{javaIssue ? "请检查 Java 版本及实例指定的路径。" :
              task.error?.code === "io" ? "请确认磁盘空间和目录写入权限，关闭占用游戏文件的程序后重试。" :
              downloadIssue ? "请检查网络或下载源。重试会复用校验通过的文件。" : "重试会继续安装到原实例，无需重新创建。"}</span>
            <button type="button" className="text-button" disabled={blocked}
              onClick={() => onRetry(target.id)}>重试安装</button>
            {javaIssue ? <button type="button" className="text-button" onClick={() => onNavigate("settings", "environment")}>检查 Java 环境</button>
              : downloadIssue && <button type="button" className="text-button" onClick={() => onNavigate("settings", "curseforge")}>下载设置</button>}
          </>
        ) : task.kind === "java-install" ? (
          <button type="button" className="text-button" onClick={() => onNavigate("settings", "environment")}>检查 Java 环境</button>
        ) : task.kind === "game-launch" || task.kind === "server-sync" ? (
          <button type="button" className="text-button" onClick={() => onNavigate("overview")}>回首页检查启动条件</button>
        ) : (
          <button type="button" className="text-button" onClick={() => onNavigate("instances")}>前往实例列表检查</button>
        )}
      </div>}
    </li>
  );
}
