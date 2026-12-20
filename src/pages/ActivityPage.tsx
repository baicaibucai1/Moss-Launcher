import { InstanceModsDialog } from "../components/InstanceModsDialog";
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
  RefreshIcon,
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

export function ActivityPage({ controller }: { controller: LauncherController }) {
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
    refreshServerSync,
    refreshServerStatus,
    tauriRuntime,
  } = controller;

  const [taskFilter, setTaskFilter] = useState<TaskFilter>("all");
  const [logFilter, setLogFilter] = useState<LogFilter>("all");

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
        actions={<button type="button" className="button button-primary" disabled={!controller.activeInstance} onClick={()=>setDownloads(true)}><DownloadIcon />下载模组与资源</button>}
        description="查看正在执行的下载、安装与准备任务，以及保留在后台的完成、失败和取消记录。"
      />

      {downloads && controller.activeInstance && <InstanceModsDialog downloads instance={controller.activeInstance} open onClose={()=>setDownloads(false)}/>}
      {controller.activeInstance && controller.tauriRuntime && <RecentCrash key={controller.activeInstance.id} instance={controller.activeInstance} />}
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
          <EmptyState
            title="当前没有任务"
            description="启动游戏、更新客户端或安装 Java 时，这里会显示实时进度。"
            icon={<DownloadIcon />}
            action={
              <div className="section-actions">
                <button
                  className="button button-secondary"
                  type="button"
                  disabled={!tauriRuntime || serverSync.phase === "probing"}
                  onClick={() => {
                    void refreshServerStatus();
                    void refreshServerSync();
                  }}
                >
                  <RefreshIcon />
                  重新检查服务器
                </button>
              </div>
            }
          />
        )}
      </SectionCard>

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
        <Notice tone="danger" title="同步检查失败">
          {serverSync.error}
        </Notice>
      ) : null}
    </div>
  );
}

function TaskHistoryItem({
  task,
  onCancel,
  javaMajor,
}: {
  task: TaskSnapshot;
  onCancel?: () => void;
  javaMajor?: number | null;
}) {
  const progress = taskProgress(task);
  const terminal = isTerminalTask(task);
  const title = taskDisplayTitle(task, javaMajor);
  return (
    <li className={`task-history-item is-${taskStatusTone(task.status)}`}>
      <div className="task-history-head">
        <strong>{title}</strong>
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
      {task.error ? (
        <p className="task-history-message is-error">
          <code>{taskErrorCodeLabel(task.error.code)}</code>
          <span>{task.error.message}</span>
        </p>
      ) : (
        <p className="task-history-message">{taskStatusDetail(task)}</p>
      )}
    </li>
  );
}
