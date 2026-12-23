import type {
  GameInstance,
  TaskErrorCode,
  TaskSnapshot,
  TaskStatus,
} from "../api";
import { formatBytes } from "./format";

export type TaskTone = "neutral" | "info" | "success" | "warning" | "danger";

export function gameInstallLabel(state: GameInstance["installState"]): string | null {
  switch (state) {
    case "ready": return null;
    case "missing": return "下载游戏";
    case "interrupted": return "继续下载";
    case "failed": return "重新下载";
    case "needsRepair": return "修复游戏";
    case "installing": return "正在安装";
    default: return "检查并修复";
  }
}

export const TASK_TITLES: Record<string, string> = {
  "runtime-preview": "检查目标版本兼容性",
  "content-download": "下载游戏资源",
  "mod-batch-plan": "检查模组下载计划",
  "mod-batch-install": "批量安装模组",
  "modrinth-install": "安装模组",
  "mod-identify": "识别模组",
  "mod-update-check": "检查模组更新",
  "mod-version-list": "查询模组版本",
  "mod-install-resolve": "解析模组依赖",
  "mod-recommendation-preview": "预览模组兼容性",
  "mod-recommendation": "检查推荐版本",
  "local-mod-import": "导入本地模组",
  "game-install": "安装游戏",
  "game-launch": "启动 Minecraft",
  "java-install": "安装 Java",
  "server-sync": "更新客户端文件",
  "pack-install": "安装整合包",
  "instance-files": "实例维护",
  "pack-export": "导出整合包",
  "loader-install": "安装加载器",
  "prepare-game": "准备客户端",
  "server-pack-download": "下载服务器整合包",
};

const TASK_STATUS_LABELS: Record<TaskStatus, string> = {
  pending: "等待开始",
  running: "进行中",
  cancelling: "正在取消",
  completed: "已完成",
  failed: "失败",
  cancelled: "已取消",
};

const TASK_PHASE_LABELS: Record<string, string> = {
  migrating: "迁移实例文件",
  "java-runtime": "准备便携 Java",
  retrying: "正在自动重试",
  backup: "正在备份",
  restoring: "正在恢复",
  copying: "正在复制",
  "waiting-pack-files": "等待补齐整合包文件",
  "pack-upgrade": "更新整合包",
  "pack-inspect": "检查整合包",
  "pack-resolve": "解析文件引用",
  "pack-compare": "比对本地文件",
  "pack-backup": "检查并保留更新前快照",
  "pack-download": "安装引用文件",
  "pack-extract": "解压覆盖文件",
  "pack-verify": "校验安装结果",
  "pack-commit": "提交整合包",
  "creating-instance": "创建实例",
  pending: "等待开始",
  metadata: "读取版本信息",
  client: "下载游戏本体",
  "asset-index": "读取资源索引",
  assets: "下载与校验资源",
  libraries: "准备运行库",
  checking: "检查环境",
  authenticating: "验证游戏账户",
  preferences: "同步游戏偏好",
  arguments: "生成启动参数",
  detect: "检测服务器文件",
  planning: "生成安装计划",
  downloading: "下载文件",
  verifying: "校验文件",
  preparing: "准备客户端",
  applying: "应用文件变更",
  committing: "提交安装结果",
  installing: "安装加载器",
  launching: "启动游戏",
  running: "任务运行中",
  completed: "任务完成",
  cancelling: "正在取消",
  cancelled: "任务已取消",
  failed: "任务失败",
};

const TASK_ERROR_LABELS: Record<TaskErrorCode, string> = {
  cancelled: "已取消",
  interrupted: "意外中断",
  invalid_plan: "安装计划无效",
  dependency_failed: "依赖步骤失败",
  network: "网络错误",
  timeout: "连接超时",
  hash_mismatch: "文件校验失败",
  size_mismatch: "文件大小不匹配",
  io: "读写失败",
  security: "安全检查失败",
  authentication: "身份验证失败",
  not_found: "资源不存在",
  unsupported: "暂不支持",
  other: "其他错误",
};

export function isTerminalTask(task: TaskSnapshot): boolean {
  return (
    task.status === "completed" ||
    task.status === "failed" ||
    task.status === "cancelled"
  );
}

export function sortTasks(tasks: TaskSnapshot[]): TaskSnapshot[] {
  return [...tasks].sort((left, right) => right.startedAtMs - left.startedAtMs);
}

export function taskTitle(kind: string): string {
  return TASK_TITLES[kind] ?? kind;
}

export function taskDisplayTitle(
  task: TaskSnapshot,
  javaMajor?: number | null,
): string {
  if (task.kind === "java-install" && javaMajor != null) {
    return `安装 Java ${javaMajor}`;
  }
  return taskTitle(task.kind);
}

export function taskStatusLabel(status: TaskStatus): string {
  return TASK_STATUS_LABELS[status];
}

export function taskStatusTone(status: TaskStatus): TaskTone {
  switch (status) {
    case "completed":
      return "success";
    case "failed":
      return "danger";
    case "cancelled":
      return "neutral";
    case "cancelling":
      return "warning";
    case "running":
      return "info";
    case "pending":
      return "neutral";
  }
}

export function taskPhaseLabel(phase: string): string {
  return TASK_PHASE_LABELS[phase.trim().toLowerCase()] ?? phase;
}

export function taskErrorCodeLabel(code: TaskErrorCode): string {
  return TASK_ERROR_LABELS[code];
}

export function taskSpeed(task: TaskSnapshot): string {
  if (task.status === "cancelling") return "等待清理";
  if (task.phase === "installing") return "安装器运行中";
  const transferring = ["client", "assets", "libraries", "downloading", "asset-index"].includes(task.phase);
  if (task.kind === "game-launch" && !transferring) return "";
  if (task.speedBps > 0) return formatBytes(task.speedBps) + "/s";
  return transferring ? "0 B/s" : "";
}

export function taskProgress(task: TaskSnapshot): {
  value: number | null;
  detail: string | null;
} {
  if (task.totalBytes > 0) {
    return {
      value: Math.min(100, (task.completedBytes / task.totalBytes) * 100),
      detail: `${formatBytes(task.completedBytes)} / ${formatBytes(task.totalBytes)}`,
    };
  }
  if (task.totalSteps > 0) {
    return {
      value: Math.min(100, (task.completedSteps / task.totalSteps) * 100),
      detail: ["pack-download", "pack-extract"].includes(task.phase)
        ? task.completedSteps + " / " + task.totalSteps + " 个文件"
        : ["assets", "libraries"].includes(task.phase)
        ? `${task.completedSteps} / ${task.totalSteps} 项 · 已下载 ${formatBytes(task.completedBytes)}`
        : `${task.completedSteps} / ${task.totalSteps} 步`,
    };
  }
  return {
    value: task.status === "completed" ? 100 : null,
    detail: null,
  };
}

export function formatTaskTime(timestampMs: number): string {
  return new Intl.DateTimeFormat("zh-CN", {
    month: "2-digit",
    day: "2-digit",
    hour: "2-digit",
    minute: "2-digit",
    hour12: false,
  }).format(new Date(timestampMs));
}

export function formatTaskDuration(
  task: TaskSnapshot,
  nowMs = Date.now(),
): string {
  const finishedAt = task.finishedAtMs ?? nowMs;
  const totalSeconds = Math.max(
    0,
    Math.round((finishedAt - task.startedAtMs) / 1_000),
  );
  if (totalSeconds < 60) {
    return `${totalSeconds} 秒`;
  }
  const minutes = Math.floor(totalSeconds / 60);
  const seconds = totalSeconds % 60;
  if (minutes < 60) {
    return `${minutes} 分 ${seconds.toString().padStart(2, "0")} 秒`;
  }
  const hours = Math.floor(minutes / 60);
  return `${hours} 小时 ${(minutes % 60).toString().padStart(2, "0")} 分`;
}

export function taskStatusDetail(task: TaskSnapshot): string {
  if (task.status === "failed" && task.error) {
    return task.error.message;
  }
  if (task.status === "cancelled") {
    return "任务已由用户取消，未完成的文件不会提交。";
  }
  if (task.status === "completed") {
    return "任务已完成，结果已经写入当前实例。";
  }
  if (task.status === "cancelling") {
    return "正在停止任务并回滚未完成的变更。";
  }
  return taskPhaseLabel(task.phase);
}
