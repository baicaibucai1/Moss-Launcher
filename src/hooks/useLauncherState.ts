import { visiblePoll } from "../lib/visiblePoll";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { getVersion } from "@tauri-apps/api/app";
import { relaunch } from "@tauri-apps/plugin-process";
import { check as checkForUpdate, type Update } from "@tauri-apps/plugin-updater";
import {
  applyServerSync,
  cancelTask,
  checkServerSync,
  copyInstance,
  createGameInstance,
  createInstance,
  deleteInstance,
  getAccountStatus,
  getInstances,
  getLaunchStatus,
  inspectLaunchMods,
  type ModDiagnosis,
  type CrashReport,
  getLauncherStatus,
  getServerStatus,
  getSystemMemory,
  installJava,
  installInstance,
  installPackInstance,
  isTauriRuntime,
  launchGame,
  listTasks,
  listServerAccounts,
  renameInstance,
  selectJavaRuntime,
  signInMicrosoft,
  signOutMicrosoft,
  subscribeToLauncherEvents,
  switchInstance,
  updateInstanceServer,
  updateInstanceIsolation,
  type AccountStatus,
  type ActiveLaunch,
  type CreateInstanceRequest,
  type DeviceCodePrompt,
  type ExitedPayload,
  pendingGameCrash,
  dismissGameCrash,
  type GameInstance,
  type InstallPackInstanceRequest,
  type InstanceList,
  type LauncherStatus,
  type LoaderKind,
  type ServerAccountList,
  type ServerAccountView,
  type StageKind,
  type StageLevel,
  type StagePayload,
  type SystemMemory,
  type TaskSnapshot,
} from "../api";
import {
  DEFAULT_SERVER_ADDRESS,
  SERVER_ADDRESS_DEBOUNCE_MS,
  SERVER_REFRESH_INTERVAL_MS,
  SERVER_SYNC_REFRESH_INTERVAL_MS,
} from "../launcher-config";
import { currentTime, errorMessage, formatBytes } from "../lib/format";
import {
  loadSettings,
  persistSettings,
  resolveMemoryMb,
} from "../lib/settings";
import {
  effectivePreferences,
  isolationLabels,
  normalizePreferences,
  preferencesEqual,
  preferencesSnapshot,
  readPreferences,
  readPreferencesSnapshot,
  writePreferences,
  writePreferencesSnapshot,
  type InstancePreferencePart,
  type InstancePreferences,
  type InstancePreferencesSaveResult,
  type InstanceStateRefreshResult,
  type StoredPreferencesSnapshot,
} from "../lib/instancePreferences";
import { isTerminalTask, sortTasks } from "../lib/tasks";
import type {
  ActivityEntry,
  BusyState,
  GamePhase,
  JavaInstallProgress,
  ServerStatusState,
  ServerSyncState,
  Settings,
  UpdateStatus,
} from "../types";

export const STAGE_LABELS: Record<StageKind, string> = {
  migrating: "迁移实例文件",
  "java-runtime": "准备便携 Java",
  retrying: "自动重试",
  metadata: "获取运行时信息",
  checking: "环境检查",
  downloading: "下载依赖",
  installing: "安装加载器",
  preparing: "准备客户端",
  ready: "任务完成",
  launching: "启动进程",
  running: "游戏运行",
  exited: "进程退出",
  error: "发生错误",
};

function launchKey(pid: number, startedAt: number): string {
  return `${pid}:${startedAt}`;
}

function rememberExitedLaunch(
  exited: Set<string>,
  pid: number,
  startedAt: number,
) {
  exited.add(launchKey(pid, startedAt));
  while (exited.size > 32) {
    const oldest = exited.values().next().value;
    if (oldest === undefined) {
      break;
    }
    exited.delete(oldest);
  }
}

function matchesLaunch(
  payload: ExitedPayload | undefined,
  pid: number,
  startedAt: number,
): payload is ExitedPayload {
  return (
    payload !== undefined &&
    payload.pid === pid &&
    payload.startedAt === startedAt
  );
}

const MAX_ACTIVITY_ENTRIES = 60;
const MAX_TASK_HISTORY = 256;

function withActiveInstance(
  list: InstanceList,
  next: GameInstance,
): InstanceList {
  const exists = list.instances.some((instance) => instance.id === next.id);
  return {
    ...list,
    activeId: next.id,
    instances: exists
      ? list.instances.map((instance) =>
          instance.id === next.id
            ? { ...instance, ...next, active: true }
            : { ...instance, active: false },
        )
      : [
          ...list.instances.map((instance) => ({ ...instance, active: false })),
          { ...next, active: true },
        ],
  };
}

function withUpdatedInstance(
  list: InstanceList,
  next: GameInstance,
): InstanceList {
  const exists = list.instances.some((instance) => instance.id === next.id);
  return {
    ...list,
    instances: exists
      ? list.instances.map((instance) =>
          instance.id === next.id ? { ...instance, ...next } : instance,
        )
      : [...list.instances, next],
  };
}

function errorDetail(error: unknown): string {
  const message = errorMessage(error);
  if (error && typeof error === "object" && "name" in error) {
    const name = String((error as { name?: unknown }).name ?? "");
    if (name && name !== "Error" && !message.includes(name)) {
      return `${name}：${message}`;
    }
  }
  return message;
}

interface BackendRefreshResult {
  listRefreshed: boolean;
  statusRefreshed: boolean;
  errors: string[];
  instance?: GameInstance;
}

function phaseFromStage(stage: StageKind): GamePhase | null {
  if (stage === "running") {
    return "running";
  }
  if (stage === "ready" || stage === "exited" || stage === "error") {
    return "idle";
  }
  if (
    stage === "checking" ||
    stage === "migrating" ||
    stage === "java-runtime" ||
    stage === "retrying" ||
    stage === "downloading" ||
    stage === "installing" ||
    stage === "preparing"
  ) {
    return "checking";
  }
  if (stage === "launching") {
    return "launching";
  }
  return null;
}

const backgroundQueries = new Set([
  "mod-recommendation", "mod-install-resolve", "mod-recommendation-preview",
  "mod-batch-plan", "mod-identify", "mod-update-check", "mod-version-list",
]);

function updateFailure(reason: unknown): string {
  const detail = errorMessage(reason);
  if (/signature|signed version|minisign|pubkey|public key|签名/i.test(detail))
    return "更新包签名或版本校验失败，已停止安装。请稍后重新检查更新。";
  if (/disk full|no space left|os error 112\b|磁盘空间/i.test(detail))
    return "磁盘空间不足。请清理系统盘和安装盘后重试。";
  if (/access is denied|permission denied|os error (5|32)\b|拒绝访问/i.test(detail))
    return "无法写入更新文件。请检查安装目录权限，并关闭占用文件的程序。";
  if (/timeout|timed out|network|connect|request|dns|超时/i.test(detail))
    return "连接更新服务失败。请检查网络和 GitHub 访问情况后重试。";
  return "更新未完成。请稍后重试，或从 GitHub Releases 下载正式安装包。";
}

function taskBusyState(kind: string): BusyState {
  if (kind === "game-launch") return "launching";
  if (kind === "java-install") {
    return "installingJava";
  }
  if (kind === "server-sync") {
    return "syncing";
  }
  if (kind === "pack-install" || kind === "instance-files" || kind === "runtime-preview") {
    return "preparing";
  }
  if (
    kind === "game-install" ||
    kind === "prepare-game" ||
    kind === "loader-install" ||
    kind === "pack-export" ||
    kind === "server-pack-download"
  ) {
    return "preparing";
  }
  return null;
}

export interface DiagnosisSession {
  instanceId: string;
  world?: string;
  report?: ModDiagnosis;
  error?: string;
  crash?: CrashReport | null;
  friendRoomId?: number;
  beforeLaunch?: boolean;
  running?: boolean;
  result?: ExitedPayload;
}

export interface LauncherController {
  diagnosis: DiagnosisSession | null;
  inspectMods: (crash?: CrashReport | null) => Promise<void>;
  closeDiagnosis: () => void;
  clearTrialResult: () => void;
  runChecked: (disabled?: string[]) => Promise<void>;
  tauriRuntime: boolean;
  status: LauncherStatus | null;
  statusSettled: boolean;
  accountStatus: AccountStatus;
  accountBusy: boolean;
  accountError: string | null;
  devicePrompt: DeviceCodePrompt | null;
  dismissDevicePrompt: () => void;
  gameCrash: ExitedPayload | null;
  dismissCrash: () => void;
  settings: Settings;
  settingsSaved: boolean;
  updateSettings: (patch: Partial<Settings>) => void;
  appVersion: string;
  updateInfo: Update | null;
  updateStatus: UpdateStatus;
  updateMessage: string | null;
  updateDismissed: boolean;
  dismissUpdate: () => void;
  checkUpdates: (manual: boolean) => Promise<void>;
  installUpdate: () => Promise<void>;
  activities: ActivityEntry[];
  clearActivities: () => void;
  busy: BusyState;
  activeTask: TaskSnapshot | null;
  tasks: TaskSnapshot[];
  activeTaskCount: number;
  cancelActiveTask: (id?: string) => Promise<void>;
  phase: GamePhase;
  error: string | null;
  clearError: () => void;
  setError: (message: string | null) => void;
  pid: number | null;
  serverStatus: ServerStatusState;
  serverSync: ServerSyncState;
  instanceList: InstanceList | null;
  activeInstance: GameInstance | null;
  instancePreferences: InstancePreferences;
  launchPreferences: ReturnType<typeof effectivePreferences>;
  saveInstancePreferences: (
    id: string,
    prefs: InstancePreferences,
    isolation: GameInstance["isolation"],
  ) => Promise<InstancePreferencesSaveResult>;
  refreshInstanceState: (id: string) => Promise<InstanceStateRefreshResult>;
  setInstanceJava: (instance: GameInstance, runtimeId: string | null) => Promise<void>;
  instanceBusy: boolean;
  instanceError: string | null;
  clearInstanceError: () => void;
  serverAccounts: ServerAccountList;
  serverAccount: ServerAccountView | null;
  refreshServerAccounts: () => Promise<void>;
  javaInstallProgress: JavaInstallProgress | null;
  javaInstallError: string | null;
  systemMemory: SystemMemory | null;
  activeServerAddress: string;
  serverAddressPending: boolean;
  refreshServerStatus: (addressOverride?: string) => Promise<void>;
  refreshServerSync: (addressOverride?: string) => Promise<void>;
  handleSync: () => Promise<void>;
  handleLaunch: (friendRoomId?: number) => Promise<void>;
  launchWorld: (world: string) => Promise<void>;
  handleInstallJava: (major?: number) => Promise<boolean>;
  handleMicrosoftSignIn: () => Promise<void>;
  handleMicrosoftSignOut: () => Promise<void>;
  handleSwitchInstance: (id: string) => Promise<boolean>;
  handleCreateInstance: (name: string, server: string) => Promise<boolean>;
  handleCreateGameInstance: (
    request: CreateInstanceRequest,
  ) => Promise<GameInstance | null>;
  handleInstallInstance: (id: string) => Promise<boolean>;
  handleUpdateInstanceServer: (
    id: string,
    server: string,
    autoJoin?: boolean,
  ) => Promise<boolean>;
  handleRenameInstance: (id: string, name: string) => Promise<boolean>;
  handleCopyInstance: (id: string, name: string) => Promise<boolean>;
  handleDeleteInstance: (id: string) => Promise<boolean>;
  handleInstallPackInstance: (
    request: InstallPackInstanceRequest,
    loaderKind: LoaderKind | null,
  ) => Promise<boolean>;
  setCurseForgeConfigured: (configured: boolean) => void;
  derived: {
    javaAvailable: boolean;
    isRunning: boolean;
    instanceActionsLocked: boolean;
    canRenameDuringInstall: boolean;
    syncBlocked: boolean;
    launchDisabled: boolean;
    microsoftConfigured: boolean;
  };
}

export function useLauncherState(): LauncherController {
  const tauriRuntime = isTauriRuntime();
  const nextActivityId = useRef(1);
  const [status, setStatus] = useState<LauncherStatus | null>(null);
  const [statusSettled, setStatusSettled] = useState(false);
  const [accountStatus, setAccountStatus] = useState<AccountStatus>({
    configured: false,
    profile: null,
  });
  const [accountBusy, setAccountBusy] = useState(false);
  const [accountError, setAccountError] = useState<string | null>(null);
  const [devicePrompt, setDevicePrompt] = useState<DeviceCodePrompt | null>(
    null,
  );
  const [settings, setSettings] = useState<Settings>(loadSettings);
  const [settingsSaved, setSettingsSaved] = useState(true);
  const [appVersion, setAppVersion] = useState("0.1.4");
  const [updateInfo, setUpdateInfo] = useState<Update | null>(null);
  const [updateStatus, setUpdateStatus] = useState<UpdateStatus>("idle");
  const [updateMessage, setUpdateMessage] = useState<string | null>(null);
  const [updateDismissed, setUpdateDismissed] = useState(false);
  const [activities, setActivities] = useState<ActivityEntry[]>([]);
  const [taskBusy, setBusy] = useState<BusyState>(null);
  const busy = updateStatus === "installing" ? "updating" : taskBusy;
  const [activeTask, setActiveTask] = useState<TaskSnapshot | null>(null);
  const [tasks, setTasks] = useState<TaskSnapshot[]>([]);
  const [phase, setPhase] = useState<GamePhase>("idle");
  const lightweight = phase === "running" && settings.lightweight;
  const [gameCrash, setGameCrash] = useState<ExitedPayload | null>(null);
  const [diagnosis, setDiagnosis] = useState<DiagnosisSession | null>(null);
  const trialRef = useRef(false);
  const [error, setError] = useState<string | null>(null);
  const [pid, setPid] = useState<number | null>(null);
  const activePidRef = useRef<number | null>(null);
  const activeStartedAtRef = useRef<number | null>(null);
  const launchInFlightRef = useRef(false);
  const pendingExitedRef = useRef<ExitedPayload | undefined>(undefined);
  const exitedLaunchesRef = useRef<Set<string>>(new Set());
  const [serverStatus, setServerStatus] = useState<ServerStatusState>({
    phase: "idle",
    data: null,
    error: null,
    checkedAt: null,
  });
  const [serverSync, setServerSync] = useState<ServerSyncState>({
    phase: "probing",
    data: null,
    error: null,
  });
  const [instanceList, setInstanceList] = useState<InstanceList | null>(null);
  const [instanceBusy, setInstanceBusy] = useState(false);
  const [instanceError, setInstanceError] = useState<string | null>(null);
  const [serverAccounts, setServerAccounts] = useState<ServerAccountList>({
    activeCliUrl: null,
    accounts: [],
  });
  const [javaInstallProgress, setJavaInstallProgress] =
    useState<JavaInstallProgress | null>(null);
  const [javaInstallError, setJavaInstallError] = useState<string | null>(null);
  const [systemMemory, setSystemMemory] = useState<SystemMemory | null>(null);

  const initialSettings = useRef(settings);
  const serverRequestId = useRef(0);
  const syncRequestId = useRef(0);
  const statusAddress = useRef("");
  const syncAddress = useRef("");
  const instanceOperationActive = useRef(false);
  const saveInFlightRef = useRef(false);
  const javaInstallActive = useRef(false);
  const activeTaskIdRef = useRef<string | null>(null);
  const terminalTaskIdsRef = useRef<Set<string>>(new Set());

  const accountProfile = accountStatus.profile;
  const microsoftConfigured =
    accountStatus.configured || Boolean(settings.oauthClientId.trim());
  const activeInstance =
    instanceList?.instances.find(
      (instance) => instance.id === instanceList.activeId,
    ) ?? null;
  const activeServerAddress = activeInstance ? settings.server.trim() : "";
  const [debouncedServerAddress, setDebouncedServerAddress] = useState(
    activeServerAddress,
  );
  const serverAddressPending = activeServerAddress !== debouncedServerAddress;
  const [preferenceRevision, setPreferenceRevision] = useState(0);
  const activeId = activeInstance?.id;
  const instancePreferences = useMemo(() => activeId ? readPreferences(activeId) : {}, [activeId, preferenceRevision]);
  const launchPreferences = useMemo(() => effectivePreferences(settings, instancePreferences), [settings, instancePreferences]);
  const matchingAccounts = activeServerAddress
    ? serverAccounts.accounts.filter(
        (account) =>
          account.server?.trim().toLowerCase() ===
          activeServerAddress.toLowerCase(),
      )
    : [];
  const serverAccount =
    serverAccounts.accounts.find((account) => account.cliUrl === activeInstance?.account?.replace(/\/+$/, "")) ??
    matchingAccounts.find((account) => account.cliUrl === serverAccounts.activeCliUrl) ??
    matchingAccounts[0] ?? null;

  const pushActivity = useCallback(
    (stage: StageKind, message: string, level: StageLevel = "info") => {
      const entry: ActivityEntry = {
        id: nextActivityId.current++,
        time: currentTime(),
        stage,
        message,
        level,
      };
      setActivities((current) =>
        [entry, ...current].slice(0, MAX_ACTIVITY_ENTRIES),
      );
    },
    [],
  );

  const clearActivities = useCallback(() => setActivities([]), []);
  const clearError = useCallback(() => setError(null), []);
  const clearInstanceError = useCallback(() => setInstanceError(null), []);
  const dismissDevicePrompt = useCallback(() => setDevicePrompt(null), []);
  const dismissUpdate = useCallback(() => setUpdateDismissed(true), []);
  const updateSettings = useCallback((patch: Partial<Settings>) => {
    setSettings((current) => ({ ...current, ...patch }));
  }, []);
  const setCurseForgeConfigured = useCallback((configured: boolean) => {
    setStatus((current) =>
      current ? { ...current, curseforgeKeyConfigured: configured } : current,
    );
  }, []);

  const upsertTasks = useCallback((incoming: TaskSnapshot[]) => {
    if (incoming.length === 0) {
      return;
    }
    for (const snapshot of incoming) {
      if (isTerminalTask(snapshot)) {
        const finished = terminalTaskIdsRef.current;
        finished.add(snapshot.id);
        if (finished.size > 2 * MAX_TASK_HISTORY) {
          const oldest = finished.values().next().value;
          if (oldest !== undefined) finished.delete(oldest);
        }
      }
    }
    setTasks((current) => {
      let changed = false;
      const byId = new Map(current.map((task) => [task.id, task]));
      for (const snapshot of incoming) {
        const existing = byId.get(snapshot.id);
        if (existing && isTerminalTask(existing)) {
          continue;
        }
        changed = true;
        byId.set(snapshot.id, snapshot);
      }
      if (!changed) return current;
      return sortTasks([...byId.values()]).slice(0, MAX_TASK_HISTORY);
    });
  }, []);

  const applyTaskSnapshot = useCallback(
    (snapshot: TaskSnapshot) => {
      if (
        !isTerminalTask(snapshot) &&
        terminalTaskIdsRef.current.has(snapshot.id)
      ) {
        return;
      }
      upsertTasks([snapshot]);
      if (backgroundQueries.has(snapshot.kind)) return;

      const taskBusy = taskBusyState(snapshot.kind);
      if (!isTerminalTask(snapshot)) {
        activeTaskIdRef.current = snapshot.id;
        setActiveTask(snapshot);
        if (taskBusy) {
          setBusy((current) => current ?? taskBusy);
          setPhase((current) => (current === "idle" ? "checking" : current));
        }
        return;
      }

      if (activeTaskIdRef.current !== snapshot.id) {
        return;
      }
      activeTaskIdRef.current = null;
      setActiveTask(null);
      // The command result owns the PID and the transition out of launch.
      // Its final snapshot can arrive first, including on cancellation.
      if (snapshot.kind === "game-launch" && launchInFlightRef.current) return;
      if (taskBusy) {
        setBusy((current) => (current === taskBusy ? null : current));
        setPhase((current) => current === "checking" ||
          (snapshot.kind === "game-launch" && current === "launching") ? "idle" : current);
      }
      if (snapshot.status === "failed" && snapshot.error) {
        setError(snapshot.error.message);
      }
    },
    [upsertTasks],
  );

  const applyTaskList = useCallback(
    (snapshots: TaskSnapshot[]) => {
      upsertTasks(snapshots);
      const active = snapshots.find((task) => !isTerminalTask(task) && !backgroundQueries.has(task.kind));
      const currentId = activeTaskIdRef.current;
      const current = currentId
        ? snapshots.find((task) => task.id === currentId)
        : undefined;
      const selected = active ?? current;
      if (selected) {
        applyTaskSnapshot(selected);
      }
    },
    [applyTaskSnapshot, upsertTasks],
  );

  const applyExited = useCallback(
    (payload: ExitedPayload) => {
      rememberExitedLaunch(
        exitedLaunchesRef.current,
        payload.pid,
        payload.startedAt,
      );
      activePidRef.current = null;
      activeStartedAtRef.current = null;
      setPhase("idle");
      setBusy(null);
      setPid(null);
      if (trialRef.current) {
        trialRef.current = false;
        setDiagnosis(value => value && ({ ...value, running: false, result: payload }));
        if (!payload.success) void dismissGameCrash(payload).catch(() => undefined);
      } else if (!payload.success) setGameCrash(payload);
      pushActivity(
        "exited",
        payload.success
          ? "Minecraft 已正常退出"
          : `Minecraft 异常退出，代码 ${payload.code ?? "未知"} · ${payload.crash?.cause ?? "未找到本次崩溃报告"}`,
        payload.success ? "success" : "warning",
      );
    },
    [pushActivity],
  );

  const applyLaunchStatus = useCallback(
    (launch: ActiveLaunch | null) => {
      if (launch) {
        if (
          exitedLaunchesRef.current.has(
            launchKey(launch.pid, launch.startedAt),
          )
        ) {
          return;
        }
        activePidRef.current = launch.pid;
        activeStartedAtRef.current = launch.startedAt;
        setPid(launch.pid);
        setPhase("running");
        return;
      }

      const hadActiveLaunch = activePidRef.current !== null;
      activePidRef.current = null;
      activeStartedAtRef.current = null;
      if (!hadActiveLaunch) {
        return;
      }
      if (trialRef.current) {
        trialRef.current = false;
        setDiagnosis(value => value && ({ ...value, running: false,
          error: "副本进程已结束，但没有收到退出报告。请重新测试或结束排查。" }));
      }
      setPid(null);
      setBusy((current) => (current === "launching" ? null : current));
      setPhase((current) =>
        current === "running" || current === "launching" || current === "checking"
          ? "idle"
          : current,
      );
      pushActivity("exited", "Minecraft 进程已结束", "warning");
    },
    [pushActivity],
  );

  const cancelActiveTask = useCallback(async (id?: string) => {
    const taskId = id ?? activeTaskIdRef.current;
    if (!taskId) {
      return;
    }
    try {
      applyTaskSnapshot(await cancelTask(taskId));
    } catch (reason) {
      setError(errorMessage(reason));
    }
  }, [applyTaskSnapshot]);

  // --- updater -------------------------------------------------------------
  const updatePending = useRef(false);
  const checkedManually = useRef(false);
  useEffect(() => () => {
    void updateInfo?.close().catch(() => undefined);
  }, [updateInfo]);

  const checkUpdates = useCallback(
    async (manual: boolean) => {
      if (!tauriRuntime) {
        if (manual) {
          setUpdateStatus("error");
          setUpdateMessage("更新检查需要在桌面应用中使用");
        }
        return;
      }
      if (updatePending.current || (!manual && checkedManually.current)) return;
      if (manual) checkedManually.current = true;
      updatePending.current = true;
      setUpdateStatus("checking");
      setUpdateMessage(null);
      try {
        const update = await checkForUpdate({ timeout: 15_000 });
        if (update) {
          setUpdateInfo(update);
          setUpdateStatus("available");
          setUpdateDismissed(false);
          setUpdateMessage(null);
          pushActivity(
            "checking",
            `发现 Moss 启动器 ${update.version} 更新`,
            "warning",
          );
        } else {
          setUpdateInfo(null);
          setUpdateStatus(manual ? "current" : "idle");
          if (manual) {
            setUpdateMessage("当前已是最新版本");
          }
        }
      } catch (reason) {
        if (manual) {
          setUpdateStatus("error");
          setUpdateMessage(updateFailure(reason));
        } else {
          setUpdateStatus("idle");
        }
      } finally {
        updatePending.current = false;
      }
    },
    [pushActivity, tauriRuntime],
  );

  const installUpdate = useCallback(async () => {
    if (!updateInfo || updatePending.current || updateStatus === "installing") {
      return;
    }
    if (busy || instanceBusy || accountBusy || phase !== "idle" ||
        tasks.some(task => !isTerminalTask(task) && !backgroundQueries.has(task.kind))) {
      setUpdateMessage("请先等待当前任务结束或退出游戏，再安装更新。");
      return;
    }
    updatePending.current = true;
    setUpdateStatus("installing");
    setUpdateMessage("正在下载并安装更新，完成后启动器会自动重启…");
    pushActivity("downloading", `正在安装 Moss 启动器 ${updateInfo.version}`);
    try {
      let total = 0;
      let received = 0;
      let lastPaint = 0;
      await updateInfo.downloadAndInstall(event => {
        if (event.event === "Started") {
          total = event.data.contentLength ?? 0;
        } else if (event.event === "Progress") {
          received += event.data.chunkLength;
          const now = performance.now();
          if (now - lastPaint < 180) return;
          lastPaint = now;
          const progress = total ? `${formatBytes(received)} / ${formatBytes(total)}` : formatBytes(received);
          setUpdateMessage(`正在下载更新 · ${progress}`);
        } else {
          setUpdateMessage("正在校验并安装更新，完成后启动器会自动重启…");
        }
      }, { timeout: 180_000 });
      await relaunch();
    } catch (reason) {
      const message = updateFailure(reason);
      setUpdateStatus("error");
      setUpdateMessage(message);
      pushActivity("error", message, "error");
    } finally {
      updatePending.current = false;
    }
  }, [
    accountBusy,
    tasks,
    busy,
    instanceBusy,
    phase,
    pushActivity,
    updateInfo,
    updateStatus,
  ]);

  useEffect(() => {
    if (!tauriRuntime) {
      return;
    }
    void getVersion()
      .then(setAppVersion)
      .catch(() => undefined);
    const timer = window.setTimeout(() => {
      void checkUpdates(false);
    }, 2500);
    return () => window.clearTimeout(timer);
  }, [checkUpdates, tauriRuntime]);

  // --- initial loads -------------------------------------------------------
  useEffect(() => {
    let cancelled = false;

    getLauncherStatus()
      .then((nextStatus) => {
        if (cancelled) {
          return;
        }
        setStatus(nextStatus);
        if (!tauriRuntime) {
          pushActivity(
            "checking",
            "当前为浏览器预览模式，桌面启动功能不可用",
            "warning",
          );
        }
      })
      .catch((reason) => {
        if (!cancelled) {
          setError(errorMessage(reason));
        }
      })
      .finally(() => {
        if (!cancelled) {
          setStatusSettled(true);
        }
      });

    return () => {
      cancelled = true;
    };
  }, [pushActivity, tauriRuntime]);

  useEffect(() => {
    let cancelled = false;

    if (lightweight) return;
    const stop = visiblePoll(async () => {
      try {
        const next = await getSystemMemory();
        if (!cancelled) {
          setSystemMemory(current => current?.availableMb === next.availableMb &&
            current.totalMb === next.totalMb && current.installedMb === next.installedMb ? current : next);
        }
      } catch {
        // Keep the last measurement when the OS cannot provide a sample.
      }
    }, 5_000, { refreshOnShow: true });
    return () => { cancelled = true; stop(); };
  }, [lightweight]);

  useEffect(() => {
    let cancelled = false;

    getAccountStatus()
      .then((next) => {
        if (!cancelled) {
          setAccountStatus(next);
        }
      })
      .catch((reason) => {
        if (!cancelled) {
          setAccountError(errorMessage(reason));
        }
      });

    return () => {
      cancelled = true;
    };
  }, []);

  const refreshServerAccounts = useCallback(async () => {
    try {
      setServerAccounts(await listServerAccounts());
    } catch (reason) {
      setError(errorMessage(reason));
    }
  }, []);

  useEffect(() => {
    void refreshServerAccounts();
  }, [refreshServerAccounts]);

  useEffect(() => {
    let cancelled = false;

    const loadInstances = async () => {
      try {
        let list = await getInstances();
        if (cancelled) {
          return;
        }

        let active =
          list.instances.find((instance) => instance.id === list.activeId) ??
          null;
        const savedServer = initialSettings.current.server.trim();
        if (
          active &&
          list.instances.length === 1 &&
          active.id === "default" &&
          active.server === DEFAULT_SERVER_ADDRESS &&
          savedServer &&
          savedServer !== active.server
        ) {
          try {
            const migrated = await updateInstanceServer(active.id, savedServer);
            if (cancelled) {
              return;
            }
            active = migrated;
            list = {
              ...list,
              activeId: migrated.id,
              instances: list.instances.map((instance) =>
                instance.id === migrated.id ? migrated : instance,
              ),
            };
          } catch {
            // Keep the backend default; the user can edit the address again.
          }
        }

        setInstanceList(list);
        const server = active?.server ?? "";
        setSettings((current) => ({ ...current, server }));
        setDebouncedServerAddress(server);
      } catch (reason) {
        if (!cancelled) {
          setError(errorMessage(reason));
        }
      }
    };

    void loadInstances();
    return () => {
      cancelled = true;
    };
  }, []);

  useEffect(() => {
    const timer = window.setTimeout(() => {
      setDebouncedServerAddress(activeServerAddress);
    }, SERVER_ADDRESS_DEBOUNCE_MS);
    return () => window.clearTimeout(timer);
  }, [activeServerAddress]);

  // --- server status / sync ------------------------------------------------
  const refreshServerStatus = useCallback(
    async (addressOverride?: string) => {
      if (!tauriRuntime) {
        setServerStatus({
          phase: "unsupported",
          data: null,
          error: null,
          checkedAt: null,
        });
        return;
      }

      const address = addressOverride?.trim() || debouncedServerAddress;
      if (!address) {
        serverRequestId.current += 1;
        setServerStatus({
          phase: "idle",
          data: null,
          error: null,
          checkedAt: null,
        });
        return;
      }

      const requestId = ++serverRequestId.current;
      const sameServer = statusAddress.current === address;
      statusAddress.current = address;
      setServerStatus((current) => ({
        ...current,
        data: sameServer ? current.data : null,
        checkedAt: sameServer ? current.checkedAt : null,
        phase: "loading",
        error: null,
      }));

      try {
        const data = await getServerStatus(address);
        if (requestId !== serverRequestId.current) {
          return;
        }
        setServerStatus({
          phase: "online",
          data,
          error: null,
          checkedAt: Date.now(),
        });
      } catch (reason) {
        if (requestId !== serverRequestId.current) {
          return;
        }
        setServerStatus((current) => ({
          phase: "offline",
          data: current.data,
          error: errorMessage(reason),
          checkedAt: Date.now(),
        }));
      }
    },
    [debouncedServerAddress, tauriRuntime],
  );

  useEffect(() => {
    if (lightweight) return;
    if (!tauriRuntime || !debouncedServerAddress) {
      void refreshServerStatus();
      return;
    }
    return visiblePoll(refreshServerStatus, SERVER_REFRESH_INTERVAL_MS);
  }, [debouncedServerAddress, refreshServerStatus, tauriRuntime, lightweight]);

  const refreshServerSync = useCallback(
    async (addressOverride?: string) => {
      if (!tauriRuntime) {
        setServerSync({ phase: "unsupported", data: null, error: null });
        return;
      }

      const address = addressOverride?.trim() || debouncedServerAddress;
      if (!address) {
        syncRequestId.current += 1;
        setServerSync({ phase: "unsupported", data: null, error: null });
        return;
      }

      const requestId = ++syncRequestId.current;
      const sameServer = syncAddress.current === address;
      syncAddress.current = address;
      setServerSync((current) => ({
        ...current,
        data: sameServer ? current.data : null,
        phase: "probing",
        error: null,
      }));

      try {
        const data = await checkServerSync(address);
        if (requestId !== syncRequestId.current) {
          return;
        }
        // check_server_sync can change the active Minecraft version and loader.
        // Re-read the corresponding local installation before enabling launch.
        if (data.supported) {
          const list = await getInstances();
          if (requestId !== syncRequestId.current) return;
          const refreshed = list.instances.find(item => item.id === list.activeId);
          if (refreshed?.server.trim() === address) {
            setInstanceList(current => current?.activeId === refreshed.id
              ? withUpdatedInstance(current, refreshed) : current);
          }
        }
        setServerSync({
          phase: !data.supported
            ? "unsupported"
            : data.missingFiles + data.mismatchedFiles > 0
              ? "update"
              : "current",
          data,
          error: null,
        });
      } catch (reason) {
        if (requestId !== syncRequestId.current) {
          return;
        }
        setServerSync((current) => ({
          phase: "error",
          data: current.data,
          error: errorMessage(reason),
        }));
      }
    },
    [debouncedServerAddress, tauriRuntime],
  );

  const gameRunning = phase === "running";
  useEffect(() => {
    if (!tauriRuntime || !debouncedServerAddress) {
      void refreshServerSync();
      return;
    }
    if (gameRunning) return;
    return visiblePoll(refreshServerSync, SERVER_SYNC_REFRESH_INTERVAL_MS);
  }, [debouncedServerAddress, gameRunning, refreshServerSync, tauriRuntime]);

  useEffect(() => {
    setSettingsSaved(persistSettings(settings));
  }, [settings]);

  // --- backend events ------------------------------------------------------
  useEffect(() => {
    let disposed = false;
    let unsubscribe: (() => void) | undefined;

    subscribeToLauncherEvents({
      onStage: (payload: StagePayload) => {
        if (
          payload.taskId &&
          (terminalTaskIdsRef.current.has(payload.taskId) ||
            (activeTaskIdRef.current !== null &&
              activeTaskIdRef.current !== payload.taskId))
        ) {
          return;
        }
        pushActivity(payload.stage, payload.message, payload.level);
        const nextPhase = instanceOperationActive.current
          ? null
          : phaseFromStage(payload.stage);
        if (nextPhase) {
          setPhase(nextPhase);
        }
        if (payload.stage === "error") {
          setError(payload.message);
        }
      },
      onTask: (payload: TaskSnapshot) => {
        applyTaskSnapshot(payload);
      },
      onExited: (payload) => {
        const activePid = activePidRef.current;
        if (activePid !== null) {
          if (
            payload.pid !== activePid ||
            payload.startedAt !== activeStartedAtRef.current
          ) {
            return;
          }
          applyExited(payload);
          return;
        }
        if (launchInFlightRef.current) {
          pendingExitedRef.current = payload;
        } else if (!payload.success && !exitedLaunchesRef.current.has(launchKey(payload.pid, payload.startedAt))) {
          applyExited(payload);
        }
      },
      onJavaInstall: (payload) => {
        setJavaInstallProgress(payload);
        if (payload.phase === "complete") {
          setJavaInstallError(null);
        }
        pushActivity(
          payload.phase === "complete" ? "preparing" : "downloading",
          payload.message,
          payload.phase === "complete" ? "success" : "info",
        );
      },
      onAuthDeviceCode: (payload) => {
        setDevicePrompt(payload);
        setAccountError(null);
        pushActivity("checking", "请在浏览器中完成微软账号登录");
      },
      onAccountChanged: (profile) => {
        setAccountStatus({ configured: true, profile });
        setDevicePrompt(null);
        setAccountError(null);
        pushActivity("preparing", `已登录微软账号 ${profile.name}`, "success");
      },
    })
      .then((cleanup) => {
        if (disposed) {
          cleanup();
        } else {
          unsubscribe = cleanup;
          void pendingGameCrash().then(payload => {
            if (!disposed && payload && !exitedLaunchesRef.current.has(launchKey(payload.pid, payload.startedAt))) {
              setGameCrash(payload);
            }
          }).catch(() => undefined);
          void Promise.all([listTasks(), getLaunchStatus()])
            .then(([tasks, launch]) => {
              if (disposed) {
                return;
              }
              applyTaskList(tasks);
              applyLaunchStatus(launch);
            })
            .catch(() => undefined);
        }
      })
      .catch((reason) => {
        if (!disposed) {
          setError(errorMessage(reason));
        }
      });

    return () => {
      disposed = true;
      unsubscribe?.();
    };
  }, [
    applyExited,
    applyLaunchStatus,
    applyTaskList,
    applyTaskSnapshot,
    pushActivity,
  ]);

  useEffect(() => {
    if (!tauriRuntime) {
      return;
    }

    let disposed = false;
    const reconcile = async () => {
      if (disposed) {
        return;
      }
      try {
        const [tasks, launch] = await Promise.all([
          listTasks(),
          getLaunchStatus(),
        ]);
        if (disposed) {
          return;
        }
        applyTaskList(tasks);
        applyLaunchStatus(launch);
      } catch {
        // The event stream remains the primary path; retry on the next tick.
      }
    };
    // Events drive normal updates. Poll quickly only for active tasks; retain
    // a slower fallback for missed launch/exit events and an immediate tray restore.
    const delay = activeTask ? 500 : phase === "checking" || phase === "launching" ? 2_000 : 15_000;
    const stop = visiblePoll(reconcile, delay, { initialDelay: delay, refreshOnShow: true });
    return () => { disposed = true; stop(); };
  }, [activeTask?.id, phase, applyLaunchStatus, applyTaskList, tauriRuntime]);

  // --- instance operations -------------------------------------------------
  const adoptInstance = useCallback(
    async (next: GameInstance | null) => {
      const server = next?.server ?? "";
      serverRequestId.current += 1;
      syncRequestId.current += 1;
      setSettings((current) => ({ ...current, server }));
      setDebouncedServerAddress(server);
      setServerStatus({
        phase: "idle",
        data: null,
        error: null,
        checkedAt: null,
      });
      setServerSync({ phase: server ? "probing" : "unsupported", data: null, error: null });
      setActivities([]);
      activePidRef.current = null;
      activeStartedAtRef.current = null;
      launchInFlightRef.current = false;
      pendingExitedRef.current = undefined;
      exitedLaunchesRef.current.clear();
      setPid(null);
      setPhase("idle");
      setError(null);
      // A changed address already triggers both polling effects.
      if (server && server === debouncedServerAddress) {
        void refreshServerStatus(server);
        void refreshServerSync(server);
      }
      if (next) pushActivity("preparing", `已切换到实例「${next.name}」`, "success");

      try {
        setStatus(await getLauncherStatus());
      } catch (reason) {
        setError(errorMessage(reason));
      }
    },
    [debouncedServerAddress, pushActivity, refreshServerStatus, refreshServerSync],
  );

  const handleSwitchInstance = useCallback(
    async (id: string): Promise<boolean> => {
      if (instanceBusy || instanceOperationActive.current || serverAddressPending) {
        return false;
      }
      if (id === activeInstance?.id) {
        return true;
      }
      if (busy || phase !== "idle") {
        setInstanceError("游戏运行或任务进行中时不能切换实例");
        return false;
      }

      setInstanceBusy(true);
      instanceOperationActive.current = true;
      setInstanceError(null);
      try {
        const next = await switchInstance(id);
        setInstanceList((current) =>
          current ? withActiveInstance(current, next) : current,
        );
        await adoptInstance(next);
        return true;
      } catch (reason) {
        const message = errorMessage(reason);
        try {
          const list = await getInstances();
          setInstanceList(list);
          const active =
            list.instances.find((instance) => instance.id === list.activeId) ??
            null;
          if (active) {
            setSettings((current) => ({ ...current, server: active.server }));
            setDebouncedServerAddress(active.server);
          }
        } catch (reconcileError) {
          setInstanceError(
            `${message}；实例列表刷新失败：${errorMessage(reconcileError)}`,
          );
          return false;
        }
        setInstanceError(message);
        return false;
      } finally {
        instanceOperationActive.current = false;
        setPhase("idle");
        setInstanceBusy(false);
      }
    },
    [
      activeInstance?.id,
      adoptInstance,
      busy,
      instanceBusy,
      phase,
      serverAddressPending,
    ],
  );

  const handleCreateInstance = useCallback(
    async (name: string, server: string): Promise<boolean> => {
      if (!tauriRuntime || instanceBusy) {
        return false;
      }
      if (busy || phase !== "idle") {
        setInstanceError("游戏运行或任务进行中时不能创建实例");
        return false;
      }

      setInstanceBusy(true);
      instanceOperationActive.current = true;
      setInstanceError(null);
      try {
        const next = await createInstance({
          name,
          server,
          autoJoin: Boolean(server.trim()),
        });
        setInstanceList((current) =>
          current ? withActiveInstance(current, next) : current,
        );
        await adoptInstance(next);
        pushActivity("preparing", `已创建实例「${next.name}」`, "success");
        return true;
      } catch (reason) {
        const message = errorMessage(reason);
        try {
          const list = await getInstances();
          setInstanceList(list);
          const active =
            list.instances.find((instance) => instance.id === list.activeId) ??
            null;
          if (active) {
            setSettings((current) => ({ ...current, server: active.server }));
            setDebouncedServerAddress(active.server);
          }
        } catch (reconcileError) {
          setInstanceError(
            `${message}；实例列表刷新失败：${errorMessage(reconcileError)}`,
          );
          return false;
        }
        setInstanceError(message);
        return false;
      } finally {
        instanceOperationActive.current = false;
        setPhase("idle");
        setInstanceBusy(false);
      }
    },
    [adoptInstance, busy, instanceBusy, phase, pushActivity, tauriRuntime],
  );

  // Launch reads the per-instance preference, not the manifest's memory hint.
  const applyInitialMemory = useCallback((id: string, prefs: InstancePreferences) => {
    if (!prefs.memoryMode) return;
    try {
      writePreferences(id, { memoryMode: prefs.memoryMode, memoryMb: prefs.memoryMb });
      setPreferenceRevision(value => value + 1);
    } catch {
      setError("实例已创建，但未能保存独立内存设置。请在实例管理中重新设置。");
    }
  }, []);

  const handleCreateGameInstance = useCallback(
    async (
      request: CreateInstanceRequest,
    ): Promise<GameInstance | null> => {
      if (!tauriRuntime || instanceBusy) {
        return null;
      }
      if (busy || phase !== "idle") {
        setInstanceError("游戏运行或任务进行中时不能创建实例");
        return null;
      }

      setInstanceBusy(true);
      instanceOperationActive.current = true;
      setInstanceError(null);
      pushActivity(
        "preparing",
        `正在创建实例「${request.name}」并安装游戏文件`,
      );
      try {
        const next = await createGameInstance(request, true);
        setInstanceList((current) =>
          current ? withActiveInstance(current, next) : current,
        );
        await adoptInstance(next);
        if (request.migration) applyInitialMemory(next.id, readPreferences(request.migration.selection.sourceId));
        pushActivity(
          "preparing",
          `实例「${next.name}」已创建并完成游戏文件安装`,
          "success",
        );
        return next;
      } catch (reason) {
        const message = errorMessage(reason);
        try {
          const list = await getInstances();
          setInstanceList(list);
          const active =
            list.instances.find(
              (instance) => instance.id === list.activeId,
            ) ?? null;
          if (active) {
            setSettings((current) => ({
              ...current,
              server: active.server,
            }));
            setDebouncedServerAddress(active.server);
          }
        } catch (reconcileError) {
          setInstanceError(
            `${message}；实例列表刷新失败：${errorMessage(reconcileError)}`,
          );
          return null;
        }
        setInstanceError(message);
        return null;
      } finally {
        instanceOperationActive.current = false;
        setBusy((current) => (current === "preparing" ? null : current));
        setPhase("idle");
        setInstanceBusy(false);
      }
    },
    [adoptInstance, applyInitialMemory, busy, instanceBusy, phase, pushActivity, tauriRuntime],
  );

  const handleInstallInstance = useCallback(
    async (id: string): Promise<boolean> => {
      if (!tauriRuntime || instanceBusy || instanceOperationActive.current) {
        return false;
      }
      if (busy || phase !== "idle") {
        setInstanceError("游戏运行或任务进行中时不能安装实例");
        return false;
      }

      setInstanceBusy(true);
      instanceOperationActive.current = true;
      setInstanceError(null);
      setError(null);
      setBusy("preparing");
      try {
        const next = await installInstance(id);
        setInstanceList(current => current && withUpdatedInstance(current, next));
        if (next.installState !== "ready") {
          setInstanceError("游戏文件尚未就绪，请重新检查或修复。");
          return false;
        }
        if (!status?.javaPath && (next.loader?.kind === "forge" || next.loader?.kind === "neoForge")) {
          try {
            const refreshed = await getLauncherStatus();
            setStatus(current => !current || current.instanceId === refreshed.instanceId ? refreshed : current);
          } catch {
            pushActivity("checking", "安装已完成，请在运行环境中重新检查 Java。", "warning");
          }
        }
        pushActivity(
          "preparing",
          `实例「${next.name}」的游戏文件已准备完成`,
          "success",
        );
        return true;
      } catch (reason) {
        const message = errorMessage(reason);
        setError(null);
        if (message !== "实例安装已取消") setInstanceError(message);
        return false;
      } finally {
        // Also refresh after cancellation or failure. Other instances may use
        // the same runtime, and the installer records interrupted downloads.
        try {
          setInstanceList(await getInstances());
        } catch (reason) {
          setInstanceError(current => current ?? `无法刷新安装状态：${errorMessage(reason)}`);
        }
        instanceOperationActive.current = false;
        setBusy((current) => (current === "preparing" ? null : current));
        setPhase("idle");
        setInstanceBusy(false);
      }
    },
    [busy, instanceBusy, phase, pushActivity, tauriRuntime, status?.javaPath],
  );

  const handleUpdateInstanceServer = useCallback(
    async (
      id: string,
      server: string,
      autoJoin?: boolean,
    ): Promise<boolean> => {
      if (instanceBusy || instanceOperationActive.current || activeInstance?.id !== id) {
        return false;
      }
      if (busy || phase !== "idle") {
        setInstanceError("游戏运行或任务进行中时不能修改实例服务器设置");
        return false;
      }
      setInstanceBusy(true);
      instanceOperationActive.current = true;
      setInstanceError(null);
      try {
        const updated = await updateInstanceServer(id, server, autoJoin);
        setInstanceList((current) =>
          current
            ? {
                ...current,
                instances: current.instances.map((instance) =>
                  instance.id === updated.id ? updated : instance,
                ),
              }
            : current,
        );
        if (activeInstance?.id === updated.id) {
          await adoptInstance(updated);
        }
        return true;
      } catch (reason) {
        setInstanceError(errorMessage(reason));
        return false;
      } finally {
        instanceOperationActive.current = false;
        setBusy((current) => (current === "preparing" ? null : current));
        setPhase("idle");
        setInstanceBusy(false);
      }
    },
    [
      activeInstance?.id,
      adoptInstance,
      busy,
      instanceBusy,
      phase,
    ],
  );

  const canRenameDuringInstall =
    activeTask?.kind === "game-install" &&
    activeTask.status === "running" &&
    activeTask.phase === "assets" &&
    !serverAddressPending &&
    (phase === "idle" || phase === "checking");

  const handleRenameInstance = useCallback(
    async (id: string, name: string): Promise<boolean> => {
      if (!tauriRuntime) {
        return false;
      }
      if (!canRenameDuringInstall && (instanceBusy || busy || phase !== "idle" || serverAddressPending)) {
        setInstanceError("游戏运行或任务进行中时不能重命名实例");
        return false;
      }

      // The install owns both flags until its own finally block runs.
      if (!canRenameDuringInstall) {
        setInstanceBusy(true);
        instanceOperationActive.current = true;
      }
      setInstanceError(null);
      try {
        const next = await renameInstance(id, name);
        setInstanceList((current) => {
          if (!current) {
            return current;
          }
          return {
            ...current,
            instances: current.instances.map((instance) =>
              instance.id === next.id ? { ...instance, ...next } : instance,
            ),
          };
        });
        setStatus((current) => current?.instanceId === next.id
          ? { ...current, instanceName: next.name } : current);
        pushActivity("preparing", `已重命名实例「${next.name}」`, "success");
        return true;
      } catch (reason) {
        setInstanceError(errorMessage(reason));
        return false;
      } finally {
        if (!canRenameDuringInstall) {
          instanceOperationActive.current = false;
          setInstanceBusy(false);
        }
      }
    },
    [canRenameDuringInstall, serverAddressPending, busy, instanceBusy, phase, pushActivity, tauriRuntime],
  );

  const handleCopyInstance = useCallback(
    async (id: string, name: string): Promise<boolean> => {
      if (!tauriRuntime || instanceBusy) {
        return false;
      }
      if (busy || phase !== "idle") {
        setInstanceError("游戏运行或任务进行中时不能复制实例");
        return false;
      }

      setInstanceBusy(true);
      instanceOperationActive.current = true;
      setInstanceError(null);
      try {
        const next = await copyInstance(id, name);
        setInstanceList((current) => {
          if (!current) {
            return current;
          }
          return {
            ...current,
            instances: [...current.instances, { ...next, active: false }],
          };
        });
        pushActivity("preparing", `已复制实例「${next.name}」`, "success");
        return true;
      } catch (reason) {
        setInstanceError(errorMessage(reason));
        return false;
      } finally {
        instanceOperationActive.current = false;
        setInstanceBusy(false);
      }
    },
    [busy, instanceBusy, phase, pushActivity, tauriRuntime],
  );

  const handleDeleteInstance = useCallback(
    async (id: string): Promise<boolean> => {
      if (!tauriRuntime || instanceBusy) {
        return false;
      }
      if (busy || phase !== "idle") {
        setInstanceError("游戏运行或任务进行中时不能删除实例");
        return false;
      }

      setInstanceBusy(true);
      instanceOperationActive.current = true;
      setInstanceError(null);
      const wasActive = activeInstance?.id === id;
      try {
        await deleteInstance(id);
        try { writePreferences(id, {}); } catch { /* Local storage may be unavailable. */ }
        const list = await getInstances();
        setInstanceList(list);
        if (wasActive) {
          const next =
            list.instances.find((instance) => instance.id === list.activeId) ??
            null;
          await adoptInstance(next);
        }
        pushActivity("preparing", "已删除实例", "success");
        return true;
      } catch (reason) {
        setInstanceError(errorMessage(reason));
        return false;
      } finally {
        instanceOperationActive.current = false;
        setInstanceBusy(false);
      }
    },
    [
      activeInstance?.id,
      adoptInstance,
      busy,
      instanceBusy,
      phase,
      pushActivity,
      tauriRuntime,
    ],
  );

  const handleInstallPackInstance = useCallback(
    async (
      request: InstallPackInstanceRequest,
      loaderKind: LoaderKind | null,
    ): Promise<boolean> => {
      if (!tauriRuntime || instanceBusy) {
        return false;
      }
      if (busy || phase !== "idle") {
        setInstanceError("游戏运行或任务进行中时不能安装整合包");
        return false;
      }

      setInstanceBusy(true);
      instanceOperationActive.current = true;
      setInstanceError(null);
      pushActivity(
        "preparing",
        `正在创建实例「${request.name}」并安装整合包`,
      );
      try {
        const next = await installPackInstance(request);
        setInstanceList((current) =>
          current ? withActiveInstance(current, next) : current,
        );
        await adoptInstance(next);
        if (request.memoryMb != null) applyInitialMemory(next.id, { memoryMode: "manual", memoryMb: request.memoryMb });
        pushActivity(
          "preparing",
          loaderKind && loaderKind !== "vanilla"
            ? `实例「${next.name}」的客户端文件已安装；首次启动将自动安装 ${loaderKind} 运行时`
            : `实例「${next.name}」已创建，整合包安装完成`,
          "success",
        );
        return true;
      } catch (reason) {
        const message = errorMessage(reason);
        try {
          const list = await getInstances();
          setInstanceList(list);
          const active =
            list.instances.find((instance) => instance.id === list.activeId) ??
            null;
          if (active) {
            setSettings((current) => ({ ...current, server: active.server }));
            setDebouncedServerAddress(active.server);
          }
        } catch (reconcileError) {
          setInstanceError(
            `${message}；实例列表刷新失败：${errorMessage(reconcileError)}`,
          );
          return false;
        }
        setInstanceError(message);
        return false;
      } finally {
        instanceOperationActive.current = false;
        setBusy((current) => (current === "preparing" ? null : current));
        setPhase("idle");
        setInstanceBusy(false);
      }
    },
    [adoptInstance, applyInitialMemory, busy, instanceBusy, phase, pushActivity, tauriRuntime],
  );

  // --- launch / sync / java / account --------------------------------------
  const inspectMods = useCallback(async (crash?: CrashReport | null) => {
    if (!tauriRuntime || !activeInstance || instanceBusy || busy || phase !== "idle") return;
    const instanceId = activeInstance.id;
    setBusy("preparing");
    try {
      const report = await inspectLaunchMods(instanceId, true);
      setDiagnosis({ instanceId, report, crash });
    } catch (reason) {
      setDiagnosis({ instanceId, error: errorMessage(reason), crash });
    } finally {
      setBusy(null);
    }
  }, [activeInstance, busy, phase, instanceBusy, tauriRuntime]);

  const handleLaunch = useCallback(async (friendRoomId?: number, reviewed?: DiagnosisSession, disabled?: string[], world?: string) => {
    const useInstanceServer = friendRoomId === undefined && !disabled && world === undefined;
    if (
      activeInstance?.installState !== "ready" ||
      !tauriRuntime ||
      busy ||
      instanceBusy ||
      phase !== "idle" ||
      (useInstanceServer && (
        serverAddressPending ||
        serverSync.phase === "probing" ||
        serverSync.phase === "update" ||
        serverSync.phase === "error"
      ))
    ) {
      return;
    }

    const username = (
      (useInstanceServer ? serverAccount?.account.playerName : undefined) ??
      accountProfile?.name ??
      settings.username
    ).trim();
    if (!username) {
      setError("请输入游戏用户名");
      if (reviewed) setDiagnosis({ ...reviewed, error: "请先在账户页选择游戏身份。" });
      return;
    }

    setBusy("launching");
    setPhase("checking");
    setError(null);
    if (reviewed && reviewed.instanceId !== activeInstance.id) {
      setDiagnosis(null);
      setPhase("idle");
      setBusy(null);
      setError("实例已切换，请重新检查模组。");
      return;
    }
    let inspection = reviewed?.report;
    if (!reviewed) {
      pushActivity("checking", "正在检查模组、依赖和运行环境");
      let warning: string | undefined;
      try {
        inspection = await inspectLaunchMods(activeInstance.id);
      } catch (reason) {
        warning = errorMessage(reason);
      }
      const unchanged = inspection?.baseline && !inspection.added.length && !inspection.changed.length && !inspection.removed.length;
      if (!inspection || inspection.incomplete || inspection.issues.some(issue => issue.blocking) ||
          (!unchanged && (inspection.issues.length || inspection.rendering.length))) {
        setDiagnosis({ instanceId: activeInstance.id, report: inspection, error: warning, friendRoomId, world, beforeLaunch: true });
        setPhase("idle");
        setBusy(null);
        return;
      }
    }
    trialRef.current = !!disabled;
    setDiagnosis(disabled && reviewed ? { ...reviewed, running: true, result: undefined, error: undefined } : null);
    launchInFlightRef.current = true;
    pendingExitedRef.current = undefined;
    pushActivity(
      "checking",
      `正在为 ${username} 准备游戏环境`,
    );

    try {
      const result = await launchGame({
        instanceId: activeInstance.id,
        world,
        fullscreen: launchPreferences.fullscreen,
        priority: launchPreferences.priority,
        launcherVisibility: launchPreferences.launcherVisibility,
        username,
        memoryMb: resolveMemoryMb(
          launchPreferences,
          systemMemory?.totalMb,
          systemMemory?.availableMb,
        ),
        modSelection: inspection ? { key: inspection.key, disabled } : undefined,
        server: useInstanceServer ? activeServerAddress || null : null,
        friendRoomId,
        friendInstanceId: friendRoomId === undefined ? undefined : activeInstance.id,
        width: launchPreferences.width,
        height: launchPreferences.height,
        language: launchPreferences.language,
        mouseSensitivity: launchPreferences.mouseSensitivity,
        masterVolume: launchPreferences.masterVolume,
        clientId: settings.oauthClientId.trim() || null,
      });
      launchInFlightRef.current = false;
      const pendingExited: ExitedPayload | undefined =
        pendingExitedRef.current;
      pendingExitedRef.current = undefined;
      if (exitedLaunchesRef.current.has(launchKey(result.pid, result.startedAt))) {
        return;
      }
      if (matchesLaunch(pendingExited, result.pid, result.startedAt)) {
        applyExited(pendingExited);
        return;
      }
      activePidRef.current = result.pid;
      activeStartedAtRef.current = result.startedAt;
      setPid(result.pid);
      setPhase("running");
      pushActivity(
        "launching",
        `Minecraft 进程已创建，PID ${result.pid}`,
        "success",
      );
    } catch (reason) {
      launchInFlightRef.current = false;
      trialRef.current = false;
      if (disabled && reviewed) setDiagnosis({ ...reviewed, running: false, result: undefined, error: errorMessage(reason) });
      pendingExitedRef.current = undefined;
      const message = errorMessage(reason);
      setPhase("idle");
      if (message === "已取消启动游戏") {
        pushActivity("ready", message, "info");
      } else {
        setError(message);
        pushActivity("error", message, "error");
      }
    } finally {
      setBusy(null);
    }
  }, [
    accountProfile?.name,
    activeInstance,
    activeServerAddress,
    applyExited,
    busy,
    instanceBusy,
    phase,
    pushActivity,
    serverAddressPending,
    serverSync.phase,
    serverAccount?.account.playerName,
    settings,
    launchPreferences,
    systemMemory,
    tauriRuntime,
  ]);

  const handleSync = useCallback(async () => {
    if (!tauriRuntime || busy || instanceBusy || phase !== "idle") {
      return;
    }
    if (!activeServerAddress) {
      setError("当前实例未绑定服务器，无需同步客户端文件");
      return;
    }

    setBusy("syncing");
    setError(null);
    pushActivity("downloading", "正在更新服务器客户端文件");

    try {
      const result = await applyServerSync(debouncedServerAddress);
      const details = [
        `已更新 ${result.updatedFiles} 个文件（${formatBytes(result.downloadedBytes)}）`,
        `未改动 ${result.skippedFiles} 个`,
      ];
      if (result.repairedFiles > 0) details.push(`已修复 ${result.repairedFiles} 个截断的模组`);
      if (result.recoveredTransactions > 0) details.push(`已恢复 ${result.recoveredTransactions} 项中断的操作`);
      if (result.deletedFiles > 0) {
        details.push(`删除 ${result.deletedFiles} 个旧文件`);
      }
      if (result.protectedFiles > 0) {
        details.push(`保护 ${result.protectedFiles} 个用户修改文件`);
      }
      if (result.conflictFiles > 0) {
        details.push(`${result.conflictFiles} 个冲突未覆盖`);
      }
      pushActivity(
        "preparing",
        details.join("，"),
        result.conflictFiles > 0 ? "warning" : "success",
      );
      await refreshServerSync();
    } catch (reason) {
      const message = errorMessage(reason);
      setError(message);
      pushActivity("error", message, "error");
    } finally {
      setPhase("idle");
      setBusy(null);
    }
  }, [
    busy,
    activeServerAddress,
    debouncedServerAddress,
    instanceBusy,
    phase,
    pushActivity,
    refreshServerSync,
    tauriRuntime,
  ]);

  const handleInstallJava = useCallback(async (major = 21): Promise<boolean> => {
    if (
      !tauriRuntime ||
      busy ||
      instanceBusy ||
      phase !== "idle" ||
      javaInstallActive.current
    ) {
      return false;
    }

    javaInstallActive.current = true;
    setBusy("installingJava");
    setJavaInstallError(null);
    setJavaInstallProgress({
      major,
      phase: "metadata",
      message: `正在获取 Temurin Java ${major} 运行时信息`,
      downloadedBytes: null,
      totalBytes: null,
    });
    setError(null);
    pushActivity("downloading", `正在安装 Temurin Java ${major}`);

    try {
      const result = await installJava(major);
      let refreshed: LauncherStatus | null = null;
      try {
        refreshed = await getLauncherStatus();
      } catch {
        // The installed path is enough to unblock the launch button even if
        // the status refresh races with the filesystem.
      }
      setStatus((current) => {
        if (refreshed) {
          return refreshed;
        }
        if (
          current?.javaRequiredMajor != null &&
          current.javaRequiredMajor !== result.major
        ) {
          return current;
        }
        return current
          ? {
              ...current,
              javaPath: result.path,
              javaVersion: result.version,
              javaError: null,
            }
          : current;
      });
      setJavaInstallProgress({
        major: result.major,
        phase: "complete",
        message: `Java ${result.version} 已安装并完成校验`,
        downloadedBytes: null,
        totalBytes: null,
      });
      pushActivity(
        "preparing",
        `Java ${result.version} 已就绪，可以启动游戏`,
        "success",
      );
      return true;
    } catch (reason) {
      const message = errorMessage(reason);
      setJavaInstallError(message);
      setError(message);
      setJavaInstallProgress(null);
      pushActivity("error", message, "error");
      return false;
    } finally {
      javaInstallActive.current = false;
      setJavaInstallProgress(null);
      setPhase("idle");
      setBusy(null);
    }
  }, [busy, instanceBusy, phase, pushActivity, tauriRuntime]);

  const handleMicrosoftSignIn = useCallback(async () => {
    if (!tauriRuntime || accountBusy || busy !== null || instanceBusy) {
      return;
    }

    setAccountBusy(true);
    setAccountError(null);
    setDevicePrompt(null);
    pushActivity("checking", "正在申请微软设备码");
    try {
      const profile = await signInMicrosoft(
        settings.oauthClientId.trim() || null,
      );
      setAccountStatus({ configured: true, profile });
    } catch (reason) {
      const message = errorMessage(reason);
      setAccountError(message);
      setDevicePrompt(null);
      pushActivity("error", message, "error");
    } finally {
      setAccountBusy(false);
    }
  }, [
    accountBusy,
    busy,
    instanceBusy,
    pushActivity,
    settings.oauthClientId,
    tauriRuntime,
  ]);

  const handleMicrosoftSignOut = useCallback(async () => {
    if (!tauriRuntime || accountBusy || busy !== null) {
      return;
    }

    setAccountBusy(true);
    setAccountError(null);
    try {
      await signOutMicrosoft();
      setAccountStatus((current) => ({ ...current, profile: null }));
      setDevicePrompt(null);
      pushActivity(
        "preparing",
        "已退出微软账号，将使用离线用户名",
        "warning",
      );
    } catch (reason) {
      const message = errorMessage(reason);
      setAccountError(message);
      pushActivity("error", message, "error");
    } finally {
      setAccountBusy(false);
    }
  }, [accountBusy, busy, pushActivity, tauriRuntime]);

  const javaAvailable = Boolean(status?.javaPath);
  const isRunning = phase === "running";
  const instanceActionsLocked =
    instanceBusy ||
    busy !== null ||
    phase !== "idle" ||
    serverAddressPending;
  async function refreshBackendStateUnlocked(
    id: string,
    fallback?: GameInstance,
  ): Promise<BackendRefreshResult> {
    const errors: string[] = [];
    let listRefreshed = false;
    let statusRefreshed = false;
    let instance: GameInstance | undefined = fallback;
    const [listResult, statusResult] = await Promise.allSettled([
      getInstances(),
      getLauncherStatus(),
    ]);

    if (listResult.status === "fulfilled") {
      setInstanceList(listResult.value);
      listRefreshed = true;
      instance = listResult.value.instances.find((item) => item.id === id);
      if (!instance) {
        errors.push("刷新后的实例列表中未找到当前实例");
      }
    } else {
      errors.push(`实例列表刷新失败：${errorDetail(listResult.reason)}`);
    }

    if (statusResult.status === "fulfilled") {
      setStatus(statusResult.value);
      statusRefreshed = true;
    } else {
      errors.push(`启动器状态刷新失败：${errorDetail(statusResult.reason)}`);
    }

    return { listRefreshed, statusRefreshed, errors, instance };
  }

  async function reconcileInstanceListUnlocked(
    id: string,
  ): Promise<
    | { ok: true; instance: GameInstance }
    | { ok: false; error: string }
  > {
    try {
      const list = await getInstances();
      setInstanceList(list);
      const instance = list.instances.find((item) => item.id === id);
      if (!instance) {
        return { ok: false, error: "刷新后的实例列表中未找到当前实例" };
      }
      return { ok: true, instance };
    } catch (reason) {
      return { ok: false, error: errorDetail(reason) };
    }
  }

  async function refreshLauncherStatusUnlocked(): Promise<
    { ok: true } | { ok: false; error: string }
  > {
    try {
      setStatus(await getLauncherStatus());
      return { ok: true };
    } catch (reason) {
      return { ok: false, error: errorDetail(reason) };
    }
  }

  async function setInstanceJava(instance: GameInstance, runtimeId: string | null) {
    if (activeInstance?.id !== instance.id || !tauriRuntime || busy || phase !== "idle" ||
        serverAddressPending || saveInFlightRef.current || instanceOperationActive.current) {
      throw Error("实例已切换或有任务正在进行，请稍后重试。");
    }
    instanceOperationActive.current = true;
    setInstanceBusy(true);
    try {
      await selectJavaRuntime(instance, runtimeId);
      const refreshed = await refreshBackendStateUnlocked(instance.id, instance);
      if (refreshed.errors.length) {
        throw Error("Java 已保存，刷新状态失败。" + refreshed.errors.join("，"));
      }
    } finally {
      instanceOperationActive.current = false;
      setInstanceBusy(false);
    }
  }

  async function refreshInstanceState(
    id: string,
  ): Promise<InstanceStateRefreshResult> {
    if (saveInFlightRef.current || instanceOperationActive.current) {
      return { ok: false, error: "当前有实例操作正在进行，请稍后重试。" };
    }
    if (activeInstance?.id !== id) {
      return { ok: false, error: "当前实例已切换，请重新打开实例管理。" };
    }
    if (busy || phase !== "idle" || serverAddressPending) {
      return { ok: false, error: "游戏运行或任务进行中时无法刷新实例状态。" };
    }

    instanceOperationActive.current = true;
    setInstanceBusy(true);
    try {
      const refreshed = await refreshBackendStateUnlocked(id, activeInstance);
      let preferences: InstancePreferences | undefined;
      try {
        preferences = readPreferencesSnapshot(id).preferences;
        setPreferenceRevision((value) => value + 1);
      } catch {}
      if (refreshed.errors.length > 0) {
        return {
          ok: false,
          error: refreshed.errors.join("；"),
          instance: refreshed.instance,
          preferences,
        };
      }
      return {
        ok: true,
        instance: refreshed.instance,
        preferences,
      };
    } finally {
      instanceOperationActive.current = false;
      setInstanceBusy(false);
    }
  }

  async function saveInstancePreferences(
    id: string,
    prefs: InstancePreferences,
    isolation: GameInstance["isolation"],
  ): Promise<InstancePreferencesSaveResult> {
    if (saveInFlightRef.current) {
      return {
        status: "failed",
        title: "正在保存实例设置",
        message: "当前保存尚未结束，请勿重复提交。",
        saved: [],
        pending: [],
      };
    }
    if (activeInstance?.id !== id) {
      return {
        status: "failed",
        title: "无法保存实例设置",
        message: "当前实例已切换，请重新打开实例管理后再保存。",
        saved: [],
        pending: [],
      };
    }
    if (instanceActionsLocked || instanceOperationActive.current) {
      return {
        status: "failed",
        title: "无法保存实例设置",
        message: "实例操作或游戏任务正在进行，请稍后重试。",
        saved: [],
        pending: [],
      };
    }

    const target = activeInstance;
    const requestedPrefs = normalizePreferences(prefs);
    const isolationChanged = isolation !== target.isolation;
    if (
      isolation !== "shared" &&
      isolation !== "modded" &&
      isolation !== "full"
    ) {
      return {
        status: "rejected",
        title: "实例隔离修改被拒绝",
        message: "当前实例不支持该隔离模式。",
        saved: [],
        pending: ["isolation"],
      };
    }
    if (
      isolationChanged &&
      tauriRuntime &&
      !target.isolationOptions?.includes(isolation)
    ) {
      return {
        status: "rejected",
        title: "实例隔离修改被拒绝",
        message: "当前实例不支持切换到该隔离模式。",
        saved: [],
        pending: ["isolation"],
      };
    }
    if (
      isolationChanged &&
      !tauriRuntime &&
      isolation === "shared"
    ) {
      return {
        status: "rejected",
        title: "实例隔离修改被拒绝",
        message: "网页预览仅支持在标准隔离与完全隔离之间切换。",
        saved: [],
        pending: ["isolation"],
      };
    }

    let baselineSnapshot: StoredPreferencesSnapshot | null = null;
    let baselineReadError: unknown;
    try {
      baselineSnapshot = readPreferencesSnapshot(id);
    } catch (reason) {
      baselineReadError = reason;
    }
    const baselinePrefs =
      baselineSnapshot?.preferences ?? normalizePreferences(instancePreferences);
    const prefsChanged = !preferencesEqual(requestedPrefs, baselinePrefs);
    if (!prefsChanged && !isolationChanged) {
      return { status: "saved", saved: [], pending: [] };
    }

    const requestedParts: InstancePreferencePart[] = [];
    if (prefsChanged) requestedParts.push("preferences");
    if (isolationChanged) requestedParts.push("isolation");

    saveInFlightRef.current = true;
    instanceOperationActive.current = true;
    setInstanceBusy(true);

    try {
      const savedParts = (): InstancePreferencePart[] => [
        ...(prefsChanged ? (["preferences"] as const) : []),
        ...(isolationChanged ? (["isolation"] as const) : []),
      ];
      const saveFailure = (
        message: string,
        pending: InstancePreferencePart[] = requestedParts,
        overrides: Partial<InstancePreferencesSaveResult> = {},
      ): InstancePreferencesSaveResult => ({
        status: "failed",
        title: "无法保存实例设置",
        message,
        saved: [],
        pending,
        ...overrides,
      });
      const readActualPreferences = ():
        | { ok: true; snapshot: StoredPreferencesSnapshot }
        | { ok: false; error: unknown } => {
        try {
          return { ok: true, snapshot: readPreferencesSnapshot(id) };
        } catch (reason) {
          return { ok: false, error: reason };
        }
      };
      const restoreBaselinePreferences = ():
        | { restored: true }
        | {
            restored: false;
            error: unknown;
            actual?: InstancePreferences;
            actualError?: unknown;
          } => {
        if (!baselineSnapshot) {
          return {
            restored: false,
            error: baselineReadError ?? new Error("缺少原偏好快照"),
          };
        }
        try {
          writePreferencesSnapshot(id, baselineSnapshot);
        } catch (reason) {
          const actual = readActualPreferences();
          if (actual.ok) {
            setPreferenceRevision((value) => value + 1);
            return {
              restored: false,
              error: reason,
              actual: actual.snapshot.preferences,
            };
          }
          return {
            restored: false,
            error: reason,
            actualError: actual.error,
          };
        }
        setPreferenceRevision((value) => value + 1);
        return { restored: true };
      };
      const rollbackFailure = (
        context: "rejected" | "unconfirmed" | "contradiction",
        cause: string,
        rollback: Extract<
          ReturnType<typeof restoreBaselinePreferences>,
          { restored: false }
        >,
      ): InstancePreferencesSaveResult => {
        const actualKnown = rollback.actual !== undefined;
        const actualRequested =
          actualKnown &&
          preferencesEqual(rollback.actual as InstancePreferences, requestedPrefs);
        const actualBaseline =
          actualKnown &&
          preferencesEqual(
            rollback.actual as InstancePreferences,
            baselinePrefs,
          );
        const rollbackMessage = `恢复原启动偏好失败：${errorDetail(rollback.error)}${
          rollback.actualError !== undefined
            ? `；重新读取偏好也失败：${errorDetail(rollback.actualError)}`
            : actualKnown
              ? `；重新读取到的偏好为${
                  actualRequested
                    ? "本次目标值"
                    : actualBaseline
                      ? "原值"
                      : "其他状态"
                }`
              : ""
        }`;

        if (actualRequested) {
          const isolationDescription =
            context === "rejected"
              ? "实例隔离修改被拒绝，仍保持原模式"
              : context === "contradiction"
                ? "重新读取实例后发现隔离模式未改变"
                : "实例隔离修改结果尚未确认";
          return {
            status: "partial",
            title: "设置仅部分保存",
            message: `启动偏好已保存，但${isolationDescription}，需要重试保存实例隔离。原因：${cause}；${rollbackMessage}。`,
            saved: ["preferences"],
            pending: ["isolation"],
            canRetryRefresh: context === "unconfirmed",
          };
        }

        if (actualBaseline) {
          if (context === "unconfirmed") {
            return saveFailure(
              `实例隔离修改结果尚未确认，且重新读取实例状态失败；启动偏好已恢复为原值。保存错误：${cause}；刷新错误：${rollbackMessage}。请重试刷新后再保存。`,
              ["isolation"],
              {
                title: "无法确认实例隔离是否保存",
                canRetryRefresh: true,
              },
            );
          }
          return {
            status: context === "rejected" ? "rejected" : "failed",
            title:
              context === "rejected"
                ? "实例隔离修改被拒绝"
                : "实例隔离修改未生效",
            message: `${context === "rejected" ? "隔离命令被拒绝" : "重新读取实例后发现隔离模式未改变"}，启动偏好经重新读取确认仍为原值。原因：${cause}；${rollbackMessage}。`,
            saved: [],
            pending: requestedParts,
          };
        }

        return {
          status: "partial",
          title: "设置状态需要重试",
          message: `启动偏好未恢复为原值，且实际偏好${
            actualKnown ? "与本次目标不一致" : "无法重新读取"
          }。实例隔离${
            context === "rejected"
              ? "被拒绝"
              : context === "contradiction"
                ? "未生效"
                : "结果尚未确认"
          }。原因：${cause}；${rollbackMessage}。请重试刷新并保存。`,
          saved: [],
          pending: requestedParts,
          canRetryRefresh: true,
        };
      };

      if (prefsChanged) {
        if (!baselineSnapshot) {
          return saveFailure(
            `读取现有启动偏好失败，未修改实例隔离：${errorDetail(baselineReadError)}`,
          );
        }
        const desiredSnapshot = preferencesSnapshot(requestedPrefs);
        const storageAction =
          desiredSnapshot.raw === null ? "删除实例偏好" : "写入实例偏好";
        try {
          writePreferencesSnapshot(id, desiredSnapshot);
        } catch (reason) {
          const actual = readActualPreferences();
          const actualKnown = actual.ok;
          const actualRequested =
            actual.ok &&
            preferencesEqual(actual.snapshot.preferences, requestedPrefs);
          if (actualKnown) {
            setPreferenceRevision((value) => value + 1);
          }
          if (actualRequested) {
            if (isolationChanged) {
              return {
                status: "partial",
                title: "设置仅部分保存",
                message: `重新读取确认启动偏好已写入，但保存操作返回异常；实例隔离尚未修改，需要重试保存。原因：${errorDetail(reason)}。`,
                saved: ["preferences"],
                pending: ["isolation"],
              };
            }
            return {
              status: "saved_with_warning",
              title: "设置已保存，但偏好回执异常",
              message: `重新读取确认启动偏好已写入，但保存操作返回异常：${errorDetail(reason)}。`,
              saved: ["preferences"],
              pending: [],
            };
          }
          return saveFailure(
            `${storageAction}失败，实例隔离未修改。原因：${errorDetail(reason)}${
              actual.ok
                ? ""
                : `；重新读取启动偏好也失败：${errorDetail(actual.error)}`
            }`,
          );
        }
      }

      if (!isolationChanged) {
        setPreferenceRevision((value) => value + 1);
        return { status: "saved", saved: ["preferences"], pending: [] };
      }

      let updated: GameInstance | null = null;
      let commandError: unknown;
      try {
        updated = await updateInstanceIsolation(target, isolation);
      } catch (reason) {
        commandError = reason;
      }

      if (!updated) {
        const reason = errorDetail(commandError);
        const reconciled = await reconcileInstanceListUnlocked(id);
        if (reconciled.ok) {
          const actualIsolation = reconciled.instance.isolation;
          if (actualIsolation === isolation) {
            if (prefsChanged) {
              setPreferenceRevision((value) => value + 1);
            }
            const statusRefresh = await refreshLauncherStatusUnlocked();
            if (!statusRefresh.ok) {
              return {
                status: "refresh_failed",
                title: "设置已保存，但状态刷新失败",
                message: `已通过重新读取实例列表确认实例隔离已切换为「${isolationLabels[isolation].label}」${
                  prefsChanged ? "，启动偏好也已保存" : ""
                }。隔离命令返回异常：${reason}；启动器状态刷新失败：${statusRefresh.error}。可重试刷新或重新打开实例管理。`,
                saved: savedParts(),
                pending: [],
                canRetryRefresh: true,
              };
            }
            return {
              status: "saved_with_warning",
              title: "设置已保存，但隔离命令回执异常",
              message: `已重新读取实例列表，确认实例隔离已切换为「${isolationLabels[isolation].label}」${
                prefsChanged ? "，启动偏好也已保存" : ""
              }。隔离命令返回异常：${reason}。`,
              saved: savedParts(),
              pending: [],
            };
          }

          if (!prefsChanged) {
            return {
              status: "rejected",
              title: "实例隔离修改被拒绝",
              message: `实例隔离修改被拒绝，当前仍为「${isolationLabels[actualIsolation].label}」。原因：${reason}。`,
              saved: [],
              pending: ["isolation"],
            };
          }
          const rollback = restoreBaselinePreferences();
          if (rollback.restored) {
            return {
              status: "rejected",
              title: "实例隔离修改被拒绝",
              message: `实例隔离修改被拒绝，当前仍为「${isolationLabels[actualIsolation].label}」；启动偏好已恢复为原值。原因：${reason}。`,
              saved: [],
              pending: requestedParts,
            };
          }
          return rollbackFailure("rejected", reason, rollback);
        }

        if (!prefsChanged) {
          return {
            status: "failed",
            title: "无法确认实例隔离是否保存",
            message: `实例隔离修改失败，且重新读取实例状态失败：${reason}；${reconciled.error}。请重试刷新后再保存。`,
            saved: [],
            pending: ["isolation"],
            canRetryRefresh: true,
          };
        }
        const rollback = restoreBaselinePreferences();
        if (rollback.restored) {
          return {
            status: "failed",
            title: "无法确认实例隔离是否保存",
            message: `隔离命令返回异常（${reason}），且重新读取实例状态失败（${reconciled.error}）；启动偏好已恢复为原值。请重试刷新后再保存。`,
            saved: [],
            pending: requestedParts,
            canRetryRefresh: true,
          };
        }
        return rollbackFailure(
          "unconfirmed",
          `${reason}；实例列表刷新失败：${reconciled.error}`,
          rollback,
        );
      }

      setInstanceList((current) =>
        current ? withUpdatedInstance(current, updated) : current,
      );
      const refreshed = await refreshBackendStateUnlocked(id, updated);
      const authoritativeInstance = refreshed.listRefreshed
        ? refreshed.instance
        : undefined;
      if (
        authoritativeInstance &&
        authoritativeInstance.isolation !== isolation
      ) {
        const reason = `重新读取后隔离仍为「${isolationLabels[authoritativeInstance.isolation].label}」`;
        if (!prefsChanged) {
          return {
            status: "failed",
            title: "实例隔离修改未生效",
            message: `${reason}，实例隔离修改未生效。`,
            saved: [],
            pending: ["isolation"],
          };
        }
        const rollback = restoreBaselinePreferences();
        if (rollback.restored) {
          return {
            status: "failed",
            title: "实例隔离修改未生效",
            message: `${reason}，实例隔离修改未生效；启动偏好已恢复为原值。`,
            saved: [],
            pending: requestedParts,
          };
        }
        return rollbackFailure("contradiction", reason, rollback);
      }

      if (refreshed.errors.length > 0) {
        if (prefsChanged) {
          setPreferenceRevision((value) => value + 1);
        }
        return {
          status: "refresh_failed",
          title: "设置已保存，但状态刷新失败",
          message: `已保存：${savedParts()
            .map((part) => (part === "preferences" ? "启动偏好" : "实例隔离"))
            .join("、")}。刷新状态失败：${refreshed.errors.join("；")}。设置本身已提交，可重试刷新或重新打开实例管理。`,
          saved: savedParts(),
          pending: [],
          canRetryRefresh: true,
        };
      }

      if (prefsChanged) {
        setPreferenceRevision((value) => value + 1);
      }
      return { status: "saved", saved: savedParts(), pending: [] };
    } finally {
      saveInFlightRef.current = false;
      instanceOperationActive.current = false;
      setInstanceBusy(false);
    }
  }

  const syncBlocked =
    activeServerAddress.length > 0 &&
    (serverAddressPending ||
      serverSync.phase === "probing" ||
      serverSync.phase === "update" ||
      serverSync.phase === "error");
  const launchDisabled =
    activeInstance?.installState !== "ready" ||
    !tauriRuntime ||
    !status ||
    !javaAvailable ||
    busy !== null ||
    instanceBusy ||
    phase !== "idle" ||
    syncBlocked ||
    (!serverAccount && !accountProfile && !settings.username.trim());
  const activeTaskCount = tasks.filter(
    (task) => !isTerminalTask(task),
  ).length;

  return {
    tauriRuntime,
    status,
    statusSettled,
    accountStatus,
    accountBusy,
    accountError,
    devicePrompt,
    dismissDevicePrompt,
    gameCrash,
    diagnosis,
    inspectMods,
    closeDiagnosis: () => setDiagnosis(null),
    clearTrialResult: () => setDiagnosis(value => value && ({ ...value, result: undefined, error: undefined })),
    runChecked: async (disabled) => {
      if (diagnosis) await handleLaunch(disabled ? undefined : diagnosis.friendRoomId, diagnosis, disabled, disabled ? undefined : diagnosis.world);
    },
    dismissCrash: () => {
      if (gameCrash) void dismissGameCrash(gameCrash).catch(() => undefined);
      setGameCrash(null);
    },
    settings,
    settingsSaved,
    updateSettings,
    appVersion,
    updateInfo,
    updateStatus,
    updateMessage,
    updateDismissed,
    dismissUpdate,
    checkUpdates,
    installUpdate,
    activities,
    clearActivities,
    busy,
    activeTask,
    tasks,
    activeTaskCount,
    cancelActiveTask,
    phase,
    error,
    clearError,
    setError,
    pid,
    serverStatus,
    serverSync,
    instanceList,
    activeInstance,
    instancePreferences,
    launchPreferences,
    saveInstancePreferences,
    refreshInstanceState,
    setInstanceJava,
    instanceBusy,
    instanceError,
    clearInstanceError,
    serverAccounts,
    serverAccount,
    refreshServerAccounts,
    javaInstallProgress,
    javaInstallError,
    systemMemory,
    activeServerAddress,
    serverAddressPending,
    refreshServerStatus,
    refreshServerSync,
    handleSync,
    handleLaunch,
    launchWorld: (world) => handleLaunch(undefined, undefined, undefined, world),
    handleInstallJava,
    handleMicrosoftSignIn,
    handleMicrosoftSignOut,
    handleSwitchInstance,
    handleCreateInstance,
    handleCreateGameInstance,
    handleInstallInstance,
    handleUpdateInstanceServer,
    handleRenameInstance,
    handleCopyInstance,
    handleDeleteInstance,
    handleInstallPackInstance,
    setCurseForgeConfigured,
    derived: {
      javaAvailable,
      isRunning,
      instanceActionsLocked,
      canRenameDuringInstall,
      syncBlocked,
      launchDisabled,
      microsoftConfigured,
    },
  };
}
