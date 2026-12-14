import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { open, save } from "@tauri-apps/plugin-dialog";

declare global {
  interface Window {
    __TAURI_INTERNALS__?: unknown;
  }
}

export interface LauncherStatus {
  launcherVersion: string;
  dataRoot: string;
  installRoot: string;
  instanceId: string;
  instanceName: string;
  instanceServer: string;
  instanceAutoJoin: boolean;
  javaPath: string | null;
  javaVersion: string | null;
  javaError: string | null;
  javaRequiredMajor: number | null;
  javaInstallSupported: boolean;
  gameVersion: string;
  curseforgeKeyConfigured: boolean;
}

export interface SystemMemory {
  installedMb: number | null;
  totalMb: number;
  availableMb: number;
}

export interface JavaInstallResult {
  path: string;
  version: string;
  major: number;
  taskId: string;
}

export interface JavaMatchStatus {
  requiredMajor: number;
  found: boolean;
  path: string | null;
  version: string | null;
}

export interface PreparedGame {
  installed: boolean;
  version: string;
  dataRoot: string;
  installRoot: string;
}

export interface GameInstance {
  id: string;
  name: string;
  server: string;
  gameRoot: string;
  runtimeRoot: string;
  minecraftVersion: string | null;
  loader: PackLoader | null;
  autoJoin: boolean;
  active: boolean;
  account: string | null;
  java: {
    path: string | null;
    major: number | null;
  };
  memoryMb: number;
  jvmArgs: string[];
  gameArgs: string[];
  isolation: "shared" | "modded" | "full";
  isolationOptions?: GameInstance["isolation"][];
  managedFilesVersion: number;
  installState:
    | "missing"
    | "installing"
    | "ready"
    | "needsRepair"
    | "failed"
    | "interrupted"
    | "unknown";
  installedVersionId: string | null;
  manifestError?: string;
}

export interface InstanceList {
  activeId: string;
  installRoot: string;
  instances: GameInstance[];
  recoveryIssues?: InstanceRecoveryIssue[];
}

export interface InstanceRecoveryIssue {
  id: string;
  directory: string;
  message: string;
}

export interface CreateInstanceRequest {
  name: string;
  server?: string;
  autoJoin?: boolean;
  minecraftVersion?: string | null;
  loader?: PackLoader | null;
  account?: string | null;
  java?: {
    path?: string | null;
    major?: number | null;
  };
  memoryMb?: number;
  jvmArgs?: string[];
  gameArgs?: string[];
  isolation?: "shared" | "modded" | "full";
}

export interface MinecraftVersionEntry {
  id: string;
  versionType: string;
  releaseTime: string;
  url: string;
  sha1: string | null;
  installed: boolean;
  javaMajor: number | null;
}

export interface MinecraftVersionCatalog {
  mirror: boolean;
  schemaVersion: number;
  fetchedAt: number;
  stale: boolean;
  latestRelease: string | null;
  latestSnapshot: string | null;
  versions: MinecraftVersionEntry[];
}

export interface LoaderVersionEntry {
  version: string;
  stable: boolean;
  recommended: boolean;
  gameVersion: string;
  channel: string | null;
  releasedAt: string | null;
}

export type ModSource =
  | "player"
  | "server"
  | "unknown"
  | { modrinth: { projectId: string; versionId: string } }
  | { pack: { owner: string } };

export interface ModOwnership {
  owner: string;
  recordSource: string;
  expectedSha256: string;
  appliedSha256: string;
  modified: boolean;
  protection: "managed" | "userData";
}

export interface InstalledMod {
  fileName: string;
  relativePath: string;
  enabled: boolean;
  size: number;
  sha256: string;
  name: string;
  version: string;
  modId: string;
  authors: string[];
  description: string;
  loaders: string[];
  icon: string | null;
  source: ModSource;
  owner: string | null;
  managed: boolean;
  modified: boolean;
  ownership: ModOwnership | null;
  environment: string | null;
  minecraftDependency: string | null;
  loaderDependency: string | null;
  parseError: string | null;
  warning: string | null;
}

export interface ModScanReport {
  modsDir: string;
  mods: InstalledMod[];
  warnings: string[];
  skippedEntries: number;
  truncated: boolean;
}

export interface InstanceModCount {
  instanceId: string;
  count: number;
}

export type ModrinthSide = "required" | "optional" | "unsupported" | "unknown";
export type ModrinthVersionType = "release" | "beta" | "alpha" | "unknown";
export type ModrinthDependencyType =
  | "required"
  | "optional"
  | "incompatible"
  | "embedded";

export interface ModrinthSearchHit {
  projectId: string;
  projectType: string;
  slug: string;
  author: string;
  title: string;
  description: string;
  categories: string[];
  versions: string[];
  downloads: number;
  follows: number;
  iconUrl: string | null;
  dateModified: string;
  clientSide: ModrinthSide;
  serverSide: ModrinthSide;
}

export interface ModrinthSearchResults {
  hits: ModrinthSearchHit[];
  offset: number;
  limit: number;
  totalHits: number;
}

export interface ModrinthFileHashes {
  sha1: string | null;
  sha512: string | null;
}

export interface ModrinthFile {
  url: string;
  filename: string;
  primary: boolean;
  size: number;
  hashes: ModrinthFileHashes;
}

export interface ModrinthDependency {
  versionId: string | null;
  projectId: string | null;
  fileName: string | null;
  dependencyType: ModrinthDependencyType;
}

export interface ModrinthVersion {
  id: string;
  projectId: string;
  name: string;
  versionNumber: string;
  versionType: ModrinthVersionType;
  gameVersions: string[];
  loaders: string[];
  datePublished: string;
  downloads: number;
  files: ModrinthFile[];
  dependencies: ModrinthDependency[];
}

export interface ModrinthPlanEntry {
  projectId: string;
  versionId: string;
  name: string;
  versionNumber: string;
  versionType: ModrinthVersionType;
  gameVersions: string[];
  loaders: string[];
  file: ModrinthFile;
  filename: string;
  relativePath: string;
  depth: number;
}

export interface ModrinthPlanIssue {
  kind: string;
  projectId: string | null;
  versionId: string | null;
  dependencyType: ModrinthDependencyType | null;
  message: string;
  blocking: boolean;
}

export interface ModrinthPlan {
  primary: ModrinthPlanEntry | null;
  required: ModrinthPlanEntry[];
  optional: ModrinthPlanEntry[];
  embedded: ModrinthPlanEntry[];
  satisfied: ModrinthPlanEntry[];
  missing: ModrinthPlanIssue[];
  unresolved: ModrinthPlanIssue[];
  incompatible: ModrinthPlanIssue[];
  conflicts: ModrinthPlanIssue[];
  cycles: ModrinthPlanIssue[];
  totalBytes: number;
  downloadItems: Array<{
    projectId: string;
    versionId: string;
    filename: string;
    relativePath: string;
    url: string;
    size: number;
    sha1: string | null;
    sha512: string | null;
  }>;
}

export interface ModrinthInstallReport {
  installed: Array<{
    relativePath: string;
    projectId: string;
    versionId: string;
    sha256: string;
    size: number;
  }>;
  skipped: Array<{
    relativePath: string;
    projectId: string;
    versionId: string;
    reason: string;
  }>;
  conflicts: ModrinthPlanIssue[];
  bytes: number;
  ownershipRevision: number;
}

export interface LaunchRequest {
  username: string;
  memoryMb: number;
  server: string | null;
  width: number;
  height: number;
  language: string;
  mouseSensitivity: number;
  masterVolume: number;
  clientId?: string | null;
}

export interface LaunchStarted {
  pid: number;
  startedAt: number;
}

export interface ActiveLaunch {
  pid: number;
  instanceId: string;
  instanceName: string;
  startedAt: number;
  processCreatedAt100ns?: number;
}

export interface MinecraftProfile {
  id: string;
  name: string;
}

export interface AccountStatus {
  configured: boolean;
  profile: MinecraftProfile | null;
}

export type AccountMode = "offline" | "managed" | "mixed";
export type SkinModel = "classic" | "slim";

export interface AccountSkin {
  hash: string;
  model: SkinModel;
  url: string;
  updatedAt: number;
}

export interface ServerAccountIdentity {
  accountId: string;
  playerName: string;
  playerUuid: string;
  skin: AccountSkin | null;
  createdAt: number;
  updatedAt: number;
}

export interface AccountServerConfig {
  schemaVersion: number;
  mode: AccountMode;
  server: string | null;
  enrollmentRequiresKey: boolean;
  skinMaxBytes: number;
}

export interface ServerAccountView {
  cliUrl: string;
  server: string | null;
  mode: AccountMode;
  account: ServerAccountIdentity;
  deviceName: string;
  lastUsedAt: number;
  active: boolean;
}

export interface ServerAccountList {
  activeCliUrl: string | null;
  accounts: ServerAccountView[];
}

export interface ServerAccountConnection {
  config: AccountServerConfig;
  accessKeyConfigured: boolean;
  existingAccount: ServerAccountView | null;
}

export interface EnrollServerAccountResult {
  account: ServerAccountView;
  recoveryCode: string;
}

export interface DeviceCodePrompt {
  userCode: string;
  verificationUri: string;
  verificationUriComplete: string | null;
  expiresIn: number;
  interval: number;
  message: string;
}

export interface ServerStatus {
  host: string;
  port: number;
  motd: string;
  onlinePlayers: number;
  maxPlayers: number;
  playerNames: string[];
  versionName: string | null;
  protocol: number | null;
  latencyMs: number;
  favicon: string | null;
}

export interface ServerSyncStatus {
  supported: boolean;
  gameRoot: string | null;
  manifestUrl: string | null;
  insecureTransport: boolean;
  name: string | null;
  packVersion: string | null;
  revision: string | null;
  minecraft: string | null;
  loader: PackLoader | null;
  autoJoin: boolean | null;
  fileCount: number;
  missingFiles: number;
  mismatchedFiles: number;
  updateBytes: number;
}

export interface ServerSyncApplied {
  revision: string;
  updatedFiles: number;
  skippedFiles: number;
  downloadedBytes: number;
  deletedFiles: number;
  protectedFiles: number;
  conflictFiles: number;
}

export type ServerSyncChange =
  | "added"
  | "changed"
  | "deleted"
  | "userModified"
  | "extra"
  | "conflict"
  | "unchanged";

export interface ServerSyncOperation {
  relativePath: string;
  change: ServerSyncChange;
  reason: string;
}

export interface ServerSyncPlan {
  supported: boolean;
  gameRoot: string;
  manifestUrl: string | null;
  revision: string | null;
  additions: number;
  changes: number;
  deletions: number;
  protectedFiles: number;
  conflictFiles: number;
  extraFiles: number;
  downloadBytes: number;
  operations: ServerSyncOperation[];
}

export type PackFormat =
  | "modrinth"
  | "curseForge"
  | "multiMc"
  | "completeZip";
export type LoaderKind =
  | "vanilla"
  | "fabric"
  | "quilt"
  | "forge"
  | "neoForge";

export interface PackLoader {
  kind: LoaderKind;
  version: string;
}

export interface PackContent {
  path: string;
  fileCount: number;
  bytes: number;
}

export interface PackInspection {
  path: string;
  fileName: string;
  format: PackFormat;
  name: string;
  version: string;
  gameVersion: string | null;
  loader: PackLoader | null;
  server: string | null;
  serverName: string | null;
  autoJoin: boolean;
  fileCount: number;
  clientFileCount: number;
  hashedFileCount: number;
  totalDownloadBytes: number;
  overrideCount: number;
  downloadHosts: string[];
  packageCount: number;
  embeddedFileCount: number;
  embeddedBytes: number;
  content: PackContent[];
  installSupported: boolean;
  installBlockedReason: string | null;
  confidence: number;
  missing: string[];
  warnings: string[];
}

export interface PackCatalogEntry {
  id: string;
  name: string;
  fileName: string;
  size: number;
  sha256: string;
  downloadUrl: string;
}

export interface PackCatalog {
  schemaVersion: number;
  server: string | null;
  packs: PackCatalogEntry[];
}

export interface CurseForgeKeyStatus {
  configured: boolean;
}

export interface PackExportReport {
  fileCount: number;
  bytes: number;
  path: string;
}

export interface ExportInstanceRequest {
  destination: string;
  includeUserFiles: boolean;
  instanceId?: string;
}

export interface ServerPackDownload {
  path: string;
  inspection: PackInspection;
  server: string | null;
  ownerId: string | null;
}

export interface InstallPackInstanceRequest {
  name: string;
  server?: string | null;
  autoJoin?: boolean | null;
  packPath: string;
  ownerId?: string | null;
}

export type StageKind =
  | "metadata"
  | "checking"
  | "downloading"
  | "installing"
  | "preparing"
  | "ready"
  | "launching"
  | "running"
  | "exited"
  | "error";

export type StageLevel = "info" | "success" | "warning" | "error";

export interface StagePayload {
  stage: StageKind;
  message: string;
  level: StageLevel;
  taskId?: string;
}

export interface ExitedPayload {
  pid: number;
  startedAt: number;
  code: number | null;
  success: boolean;
}

export interface JavaInstallPayload {
  major: number;
  phase: "metadata" | "downloading" | "complete";
  message: string;
  downloadedBytes: number | null;
  totalBytes: number | null;
  taskId?: string;
}

export type TaskStatus =
  | "pending"
  | "running"
  | "cancelling"
  | "completed"
  | "failed"
  | "cancelled";

export type TaskErrorCode =
  | "cancelled"
  | "interrupted"
  | "invalid_plan"
  | "dependency_failed"
  | "network"
  | "timeout"
  | "hash_mismatch"
  | "size_mismatch"
  | "io"
  | "security"
  | "authentication"
  | "not_found"
  | "unsupported"
  | "other";

export interface TaskSnapshot {
  id: string;
  kind: string;
  status: TaskStatus;
  phase: string;
  completedSteps: number;
  totalSteps: number;
  completedBytes: number;
  totalBytes: number;
  speedBps: number;
  error: { code: TaskErrorCode; message: string } | null;
  startedAtMs: number;
  finishedAtMs: number | null;
}

interface LauncherEventHandlers {
  onStage: (payload: StagePayload) => void;
  onExited: (payload: ExitedPayload) => void;
  onJavaInstall: (payload: JavaInstallPayload) => void;
  onAuthDeviceCode: (payload: DeviceCodePrompt) => void;
  onAccountChanged: (payload: MinecraftProfile) => void;
  onTask?: (payload: TaskSnapshot) => void;
}

const demoStatus: LauncherStatus = {
  launcherVersion: "0.1.4",
  dataRoot: "浏览器预览模式",
  installRoot: "浏览器预览模式",
  instanceId: "default",
  instanceName: "松林生存服",
  instanceServer: "play.example.com:25565",
  instanceAutoJoin: true,
  javaPath: null,
  javaVersion: null,
  javaError: "浏览器预览模式不会探测本机 Java",
  javaRequiredMajor: 21,
  javaInstallSupported: true,
  gameVersion: "1.21.1",
  curseforgeKeyConfigured: false,
};

const demoSystemMemory: SystemMemory = {
  installedMb: 32 * 1024,
  totalMb: 32524,
  availableMb: 7680,
};

const demoServerSyncPlan: ServerSyncPlan = {
  supported: true,
  gameRoot: "浏览器预览模式",
  manifestUrl: "https://example.com/v1/client/manifest.json",
  revision: "preview-2026-12-12",
  additions: 3,
  changes: 2,
  deletions: 1,
  protectedFiles: 4,
  conflictFiles: 1,
  extraFiles: 2,
  downloadBytes: 48_234_496,
  operations: [
    {
      relativePath: "mods/example-camera-1.2.0.jar",
      change: "added",
      reason: "服务器新增文件",
    },
    {
      relativePath: "config/example-client.toml",
      change: "changed",
      reason: "服务器文件摘要已更新",
    },
    {
      relativePath: "mods/obsolete-overlay.jar",
      change: "deleted",
      reason: "服务器已移除该受管文件",
    },
    {
      relativePath: "config/local-keybinds.toml",
      change: "userModified",
      reason: "检测到本地修改，更新时将保留",
    },
    {
      relativePath: "resourcepacks/custom-pack.zip",
      change: "extra",
      reason: "用户额外文件，不参与服务器更新",
    },
    {
      relativePath: "mods/shared-library.jar",
      change: "conflict",
      reason: "该文件由其他来源管理，更新不会覆盖",
    },
  ],
};

const demoBase: GameInstance = {
  id: "default",
  name: demoStatus.instanceName,
  server: demoStatus.instanceServer,
  gameRoot: demoStatus.dataRoot,
  runtimeRoot: demoStatus.installRoot,
  minecraftVersion: demoStatus.gameVersion,
  loader: { kind: "neoForge", version: "21.1.268" },
  autoJoin: true,
  active: true,
  account: null,
  java: { path: null, major: null },
  memoryMb: 4096,
  jvmArgs: [],
  gameArgs: [],
  isolation: "modded",
  managedFilesVersion: 0,
      installState: "ready",
  installedVersionId: "neoforge-21.1.268",
};

function cloneGameInstance(instance: GameInstance): GameInstance {
  return {
    ...instance,
    loader: instance.loader ? { ...instance.loader } : null,
    java: { ...instance.java },
    jvmArgs: [...instance.jvmArgs],
    gameArgs: [...instance.gameArgs],
    isolationOptions: instance.isolationOptions ? [...instance.isolationOptions] : undefined,
  };
}

function cloneInstanceList(list: InstanceList): InstanceList {
  return {
    ...list,
    instances: list.instances.map(cloneGameInstance),
    recoveryIssues: list.recoveryIssues?.map((issue) => ({ ...issue })),
  };
}

const initialDemoInstances: InstanceList = {
  activeId: demoBase.id,
  installRoot: demoStatus.installRoot,
  instances: [
    cloneGameInstance({ ...demoBase, isolationOptions: ["full"] }),
    cloneGameInstance({
      ...demoBase, id: "preview-valley", name: "河谷建筑社", server: "valley.example.com:25565",
      minecraftVersion: "1.20.4", loader: { kind: "fabric", version: "0.15.7" }, active: false,
      isolationOptions: ["full"],
    }),
    cloneGameInstance({
      ...demoBase, id: "preview-birch", name: "白桦原野", server: "birch.example.com:25565",
      minecraftVersion: "1.21.4", loader: null, active: false,
      isolationOptions: ["full"],
    }),
  ],
};

const PREVIEW_HISTORY_KEY = "mossbridgePreviewState";

function readPreviewInstances(): InstanceList {
  const fallback = cloneInstanceList(initialDemoInstances);
  if (typeof window === "undefined") {
    return fallback;
  }
  try {
    const state = window.history.state as
      | Record<string, unknown>
      | null
      | undefined;
    const stored = state?.[PREVIEW_HISTORY_KEY] as
      | Partial<InstanceList>
      | undefined;
    if (
      !stored ||
      typeof stored.activeId !== "string" ||
      typeof stored.installRoot !== "string" ||
      !Array.isArray(stored.instances)
    ) {
      return fallback;
    }
    const expectedIds = new Set(
      initialDemoInstances.instances.map((instance) => instance.id),
    );
    if (
      stored.instances.length !== expectedIds.size ||
      !stored.instances.every(
        (instance) =>
          instance &&
          typeof instance.id === "string" &&
          expectedIds.has(instance.id) &&
          typeof instance.gameRoot === "string" &&
          typeof instance.runtimeRoot === "string" &&
          (instance.isolation === "shared" ||
            instance.isolation === "modded" ||
            instance.isolation === "full"),
      )
    ) {
      return fallback;
    }
    const loaded = cloneInstanceList(stored as InstanceList);
    if (!loaded.instances.some((instance) => instance.id === loaded.activeId)) {
      return fallback;
    }
    loaded.instances = loaded.instances.map((instance) => ({
      ...instance,
      active: instance.id === loaded.activeId,
    }));
    return loaded;
  } catch {
    return fallback;
  }
}

function rememberPreviewInstances() {
  if (typeof window === "undefined") {
    return;
  }
  try {
    const currentState =
      window.history.state &&
      typeof window.history.state === "object" &&
      !Array.isArray(window.history.state)
        ? (window.history.state as Record<string, unknown>)
        : {};
    window.history.replaceState(
      {
        ...currentState,
        [PREVIEW_HISTORY_KEY]: cloneInstanceList(previewInstances),
      },
      "",
      window.location.href,
    );
  } catch {}
}

let previewInstances = readPreviewInstances();

export function isTauriRuntime(): boolean {
  return typeof window !== "undefined" && Boolean(window.__TAURI_INTERNALS__);
}

export async function getLauncherStatus(): Promise<LauncherStatus> {
  if (!isTauriRuntime()) {
    const active =
      previewInstances.instances.find(
        (instance) => instance.id === previewInstances.activeId,
      ) ?? previewInstances.instances[0];
    return {
      ...demoStatus,
      ...(active
        ? {
            instanceId: active.id,
            instanceName: active.name,
            instanceServer: active.server,
            instanceAutoJoin: active.autoJoin,
            gameVersion: active.minecraftVersion ?? demoStatus.gameVersion,
            dataRoot: active.gameRoot,
            installRoot: previewInstances.installRoot,
          }
        : {}),
    };
  }

  return invoke<LauncherStatus>("get_launcher_status");
}

export async function installJava(major = 21): Promise<JavaInstallResult> {
  if (!isTauriRuntime()) {
    throw new Error("Java 安装需要在桌面应用中使用");
  }

  return invoke<JavaInstallResult>("install_java", { major });
}

export async function getSystemMemory(): Promise<SystemMemory> {
  if (!isTauriRuntime()) {
    return demoSystemMemory;
  }

  return invoke<SystemMemory>("get_system_memory");
}

export async function listTasks(): Promise<TaskSnapshot[]> {
  if (!isTauriRuntime()) {
    return demoTaskHistory();
  }

  return invoke<TaskSnapshot[]>("list_tasks");
}

function demoTaskHistory(): TaskSnapshot[] {
  const now = Date.now();
  return [
    {
      id: "demo-pack-install",
      kind: "pack-install",
      status: "completed",
      phase: "completed",
      completedSteps: 8,
      totalSteps: 8,
      completedBytes: 382_664_704,
      totalBytes: 382_664_704,
      speedBps: 0,
      error: null,
      startedAtMs: now - 12 * 60_000,
      finishedAtMs: now - 9 * 60_000,
    },
    {
      id: "demo-server-sync",
      kind: "server-sync",
      status: "failed",
      phase: "downloading",
      completedSteps: 42,
      totalSteps: 119,
      completedBytes: 86_507_520,
      totalBytes: 372_897_389,
      speedBps: 0,
      error: {
        code: "network",
        message: "下载源连接超时，任务已安全停止，未完成的文件不会写入实例。",
      },
      startedAtMs: now - 38 * 60_000,
      finishedAtMs: now - 34 * 60_000,
    },
    {
      id: "demo-java-install",
      kind: "java-install",
      status: "completed",
      phase: "completed",
      completedSteps: 3,
      totalSteps: 3,
      completedBytes: 47_185_920,
      totalBytes: 47_185_920,
      speedBps: 0,
      error: null,
      startedAtMs: now - 2 * 60 * 60_000,
      finishedAtMs: now - 2 * 60 * 60_000 + 74_000,
    },
  ];
}

export async function getTask(taskId: string): Promise<TaskSnapshot> {
  if (!isTauriRuntime()) {
    throw new Error("任务状态需要在桌面应用中使用");
  }

  return invoke<TaskSnapshot>("get_task", { taskId });
}

export async function cancelTask(taskId: string): Promise<TaskSnapshot> {
  if (!isTauriRuntime()) {
    throw new Error("取消任务需要在桌面应用中使用");
  }

  return invoke<TaskSnapshot>("cancel_task", { taskId });
}

export async function getAccountStatus(): Promise<AccountStatus> {
  if (!isTauriRuntime()) {
    return { configured: false, profile: null };
  }

  return invoke<AccountStatus>("get_account_status");
}

export async function signInMicrosoft(
  clientId?: string | null,
): Promise<MinecraftProfile> {
  if (!isTauriRuntime()) {
    throw new Error("微软登录需要在桌面应用中使用");
  }

  return invoke<MinecraftProfile>("sign_in_microsoft", {
    clientId: clientId ?? null,
  });
}

export async function refreshMicrosoftAccount(): Promise<MinecraftProfile> {
  if (!isTauriRuntime()) {
    throw new Error("微软账号刷新需要在桌面应用中使用");
  }

  return invoke<MinecraftProfile>("refresh_microsoft_account");
}

export async function signOutMicrosoft(): Promise<void> {
  if (!isTauriRuntime()) {
    return;
  }

  await invoke("sign_out_microsoft");
}

export async function listServerAccounts(): Promise<ServerAccountList> {
  if (!isTauriRuntime()) {
    return { activeCliUrl: null, accounts: [] };
  }

  return invoke<ServerAccountList>("list_server_accounts");
}

export async function connectServerAccount(
  cliUrl: string,
  accessKey: string | null,
): Promise<ServerAccountConnection> {
  if (!isTauriRuntime()) {
    throw new Error("服务器账户需要在桌面应用中连接");
  }

  return invoke<ServerAccountConnection>("connect_server_account", {
    cliUrl,
    accessKey,
  });
}

export async function enrollServerAccount(
  cliUrl: string,
  playerName: string,
  deviceName?: string | null,
): Promise<EnrollServerAccountResult> {
  if (!isTauriRuntime()) {
    throw new Error("服务器账户登记需要在桌面应用中完成");
  }

  return invoke<EnrollServerAccountResult>("enroll_server_account", {
    cliUrl,
    playerName,
    deviceName: deviceName ?? null,
  });
}

export async function rebindServerAccount(
  cliUrl: string,
  recoveryCode: string,
  deviceName?: string | null,
): Promise<ServerAccountView> {
  if (!isTauriRuntime()) {
    throw new Error("服务器账户换绑需要在桌面应用中完成");
  }

  return invoke<ServerAccountView>("rebind_server_account", {
    cliUrl,
    recoveryCode,
    deviceName: deviceName ?? null,
  });
}

export async function refreshServerAccount(
  cliUrl: string,
): Promise<ServerAccountView> {
  if (!isTauriRuntime()) {
    throw new Error("服务器账户刷新需要在桌面应用中完成");
  }

  return invoke<ServerAccountView>("refresh_server_account", { cliUrl });
}

export async function renameServerAccount(
  cliUrl: string,
  playerName: string,
): Promise<ServerAccountView> {
  if (!isTauriRuntime()) {
    throw new Error("服务器账户改名需要在桌面应用中完成");
  }

  return invoke<ServerAccountView>("rename_server_account", {
    cliUrl,
    playerName,
  });
}

export async function uploadServerAccountSkin(
  cliUrl: string,
  bytes: number[],
  model: SkinModel,
): Promise<ServerAccountView> {
  if (!isTauriRuntime()) {
    throw new Error("皮肤上传需要在桌面应用中完成");
  }

  return invoke<ServerAccountView>("upload_server_account_skin", {
    cliUrl,
    bytes,
    model,
  });
}

export async function deleteServerAccountSkin(
  cliUrl: string,
): Promise<ServerAccountView> {
  if (!isTauriRuntime()) {
    throw new Error("皮肤管理需要在桌面应用中完成");
  }

  return invoke<ServerAccountView>("delete_server_account_skin", { cliUrl });
}

export async function deleteServerAccount(cliUrl: string): Promise<void> {
  if (!isTauriRuntime()) {
    return;
  }

  await invoke("delete_server_account", { cliUrl });
}

export async function setActiveServerAccount(cliUrl: string): Promise<void> {
  if (!isTauriRuntime()) {
    return;
  }

  await invoke("set_active_server_account", { cliUrl });
}

export async function getServerAccountSkin(
  cliUrl: string,
): Promise<Uint8Array> {
  if (!isTauriRuntime()) {
    throw new Error("皮肤预览需要在桌面应用中加载");
  }

  const bytes = await invoke<number[]>("get_server_account_skin", { cliUrl });
  return Uint8Array.from(bytes);
}

export async function getInstances(): Promise<InstanceList> {
  if (!isTauriRuntime()) {
    return cloneInstanceList(previewInstances);
  }

  return invoke<InstanceList>("get_instances");
}

export async function getCurseForgeKeyStatus(): Promise<CurseForgeKeyStatus> {
  if (!isTauriRuntime()) {
    return { configured: false };
  }

  return invoke<CurseForgeKeyStatus>("get_curseforge_key_status");
}

export async function setCurseForgeApiKey(
  key: string,
): Promise<CurseForgeKeyStatus> {
  if (!isTauriRuntime()) {
    throw new Error("CurseForge API key 需要在桌面应用中保存");
  }

  return invoke<CurseForgeKeyStatus>("set_curseforge_api_key", { key });
}

export async function clearCurseForgeApiKey(): Promise<CurseForgeKeyStatus> {
  if (!isTauriRuntime()) {
    return { configured: false };
  }

  return invoke<CurseForgeKeyStatus>("clear_curseforge_api_key");
}

export async function switchInstance(id: string): Promise<GameInstance> {
  if (!isTauriRuntime()) {
    const next = previewInstances.instances.find((item) => item.id === id);
    if (!next) throw new Error("示例实例不存在");
    previewInstances = {
      ...previewInstances,
      activeId: next.id,
      instances: previewInstances.instances.map((item) =>
        cloneGameInstance({ ...item, active: item.id === next.id }),
      ),
    };
    rememberPreviewInstances();
    return cloneGameInstance(
      previewInstances.instances.find((item) => item.id === id)!,
    );
  }

  return invoke<GameInstance>("switch_instance", { id });
}

export async function createInstance(
  request: CreateInstanceRequest,
): Promise<GameInstance> {
  if (!isTauriRuntime()) {
    throw new Error("创建实例需要在桌面应用中使用");
  }

  return invoke<GameInstance>("create_instance", { request });
}

export async function createGameInstance(
  request: CreateInstanceRequest,
  install = true,
): Promise<GameInstance> {
  if (!isTauriRuntime()) {
    throw new Error("创建实例需要在桌面应用中使用");
  }

  return invoke<GameInstance>("create_game_instance", { request, install });
}

export async function installInstance(
  instanceId: string,
): Promise<GameInstance> {
  if (!isTauriRuntime()) {
    throw new Error("安装实例需要在桌面应用中使用");
  }
  return invoke<GameInstance>("install_instance", { instanceId });
}

export type GameSource = "auto" | "official" | "bmclapi";

export function getGameSource(): Promise<GameSource> {
  return invoke<GameSource>("get_game_source");
}

export function setGameSource(source: GameSource): Promise<void> {
  return invoke<void>("set_game_source", { source });
}

export async function getMinecraftVersionCatalog(
  refresh = false,
): Promise<MinecraftVersionCatalog> {
  if (!isTauriRuntime()) {
    throw new Error("Minecraft 版本列表需要在桌面应用中使用");
  }
  return invoke<MinecraftVersionCatalog>("list_minecraft_versions", {
    refresh,
  });
}

export async function getLoaderVersions(
  kind: LoaderKind,
  minecraftVersion: string,
  refresh = false,
): Promise<LoaderVersionEntry[]> {
  if (!isTauriRuntime()) {
    throw new Error("加载器版本列表需要在桌面应用中使用");
  }
  return invoke<LoaderVersionEntry[]>("list_loader_versions", {
    kind,
    minecraftVersion,
    refresh,
  });
}

export async function getMinecraftVersionJavaMajor(
  versionId: string,
): Promise<number | null> {
  if (!isTauriRuntime()) {
    return null;
  }
  return invoke<number | null>("get_minecraft_version_java_major", {
    versionId,
  });
}

export async function getJavaMatch(major: number): Promise<JavaMatchStatus> {
  if (!isTauriRuntime()) {
    return {
      requiredMajor: major,
      found: false,
      path: null,
      version: null,
    };
  }
  return invoke<JavaMatchStatus>("get_java_match", { major });
}

export async function listInstanceMods(
  instanceId: string,
): Promise<ModScanReport> {
  if (!isTauriRuntime()) {
    throw new Error("模组管理需要在桌面应用中使用");
  }
  return invoke<ModScanReport>("list_instance_mods", { instanceId });
}

export async function setInstanceModEnabled(
  instanceId: string,
  relativePath: string,
  enabled: boolean,
): Promise<void> {
  if (!isTauriRuntime()) {
    throw new Error("模组管理需要在桌面应用中使用");
  }
  await invoke("set_instance_mod_enabled", {
    instanceId,
    relativePath,
    enabled,
  });
}

export async function deleteInstanceMod(
  instanceId: string,
  relativePath: string,
  allowManaged = false,
): Promise<void> {
  if (!isTauriRuntime()) {
    throw new Error("模组管理需要在桌面应用中使用");
  }
  await invoke("delete_instance_mod", {
    instanceId,
    relativePath,
    allowManaged,
  });
}

export async function addInstanceMod(
  instanceId: string,
  sourcePath: string,
): Promise<ModScanReport> {
  if (!isTauriRuntime()) {
    throw new Error("模组管理需要在桌面应用中使用");
  }
  return invoke<ModScanReport>("add_instance_mod", {
    instanceId,
    sourcePath,
  });
}

export async function listInstanceModCounts(): Promise<InstanceModCount[]> {
  if (!isTauriRuntime()) {
    return [];
  }
  return invoke<InstanceModCount[]>("list_instance_mod_counts");
}

// The browser preview only reads public metadata. Desktop installs use Tauri.
async function previewModrinth(path: string, params: URLSearchParams): Promise<unknown> {
  const response = await fetch("https://api.modrinth.com/v2/" + path + "?" + params, {
    referrerPolicy: "no-referrer", signal: AbortSignal.timeout(15000),
  });
  if (!response.ok) throw new Error("Modrinth HTTP " + response.status);
  return JSON.parse(await response.text(), (_, value) => {
    if (!value || typeof value !== "object" || Array.isArray(value)) return value;
    return Object.fromEntries(Object.entries(value).map(([key, field]) =>
      [key.replace(/_([a-z])/g, (_, letter: string) => letter.toUpperCase()), field]));
  });
}

export async function searchModrinthMods(request: {
  query: string;
  gameVersion: string;
  loader: LoaderKind;
  offset?: number;
  limit?: number;
  index?: string;
}): Promise<ModrinthSearchResults> {
  if (!isTauriRuntime()) {
    const { query, gameVersion, loader, index = "relevance", offset = 0, limit = 20 } = request;
    const facets = [["project_type:mod"], ["versions:" + gameVersion],
      ["categories:" + loader.toLowerCase()], ["client_side!=unsupported"]];
    const params = new URLSearchParams({ query, facets: JSON.stringify(facets), index,
      offset: String(offset), limit: String(limit) });
    const result = await previewModrinth("search", params) as ModrinthSearchResults;
    return result;
  }
  return invoke<ModrinthSearchResults>("search_modrinth_mods", request);
}

export async function listModrinthProjectVersions(
  projectId: string,
  gameVersion: string,
  loader: LoaderKind,
): Promise<ModrinthVersion[]> {
  if (!isTauriRuntime()) {
    return await previewModrinth("project/" + encodeURIComponent(projectId) + "/version",
      new URLSearchParams({ game_versions: JSON.stringify([gameVersion]),
        loaders: JSON.stringify([loader.toLowerCase()]) })) as ModrinthVersion[];
  }
  return invoke<ModrinthVersion[]>("list_modrinth_project_versions", {
    projectId,
    gameVersion,
    loader,
  });
}

export async function planModrinthInstall(
  instanceId: string,
  versionId: string,
  includeBeta = false,
  includeAlpha = false,
): Promise<ModrinthPlan> {
  if (!isTauriRuntime()) {
    throw new Error("Modrinth 安装计划需要在桌面应用中使用");
  }
  return invoke<ModrinthPlan>("plan_modrinth_install", {
    instanceId,
    versionId,
    includeBeta,
    includeAlpha,
  });
}

export async function installModrinth(
  instanceId: string,
  versionId: string,
  includeBeta = false,
  includeAlpha = false,
): Promise<ModrinthInstallReport> {
  if (!isTauriRuntime()) {
    throw new Error("Modrinth 安装需要在桌面应用中使用");
  }
  return invoke<ModrinthInstallReport>("install_modrinth", {
    instanceId,
    versionId,
    includeBeta,
    includeAlpha,
  });
}

export async function updateInstanceIsolation(instance: GameInstance, isolation: GameInstance["isolation"]): Promise<GameInstance> {
  if (!isTauriRuntime()) {
    const current = previewInstances.instances.find(
      (item) => item.id === instance.id,
    );
    if (!current) throw new Error("示例实例不存在");
    if (previewInstances.activeId !== instance.id) {
      throw new Error("只能修改当前实例的隔离模式。");
    }
    if (current.isolation !== instance.isolation) {
      throw new Error("实例隔离模式已变化，请重新读取实例状态后重试。");
    }
    if (isolation !== current.isolation) {
      if (isolation === "shared") {
        throw new Error("网页预览仅支持在标准隔离与完全隔离之间切换。");
      }
      const updated = cloneGameInstance({
        ...current,
        isolation,
        runtimeRoot:
          isolation === "full"
            ? current.gameRoot + "/.runtime"
            : previewInstances.installRoot,
        isolationOptions: isolation === "full" ? ["modded"] : ["full"],
      });
      previewInstances = {
        ...previewInstances,
        instances: previewInstances.instances.map((item) =>
          item.id === updated.id ? updated : cloneGameInstance(item),
        ),
      };
      rememberPreviewInstances();
      return cloneGameInstance(updated);
    }
    return cloneGameInstance(current);
  }
  return invoke<GameInstance>("update_instance_isolation", {
    instanceId: instance.id, expectedIsolation: instance.isolation, isolation,
  });
}

export async function updateInstanceServer(
  instanceId: string,
  server: string,
  autoJoin?: boolean,
): Promise<GameInstance> {
  if (!isTauriRuntime()) {
    const current = previewInstances.instances.find(
      (item) => item.id === instanceId,
    );
    if (!current) throw new Error("示例实例不存在");
    const updated = cloneGameInstance({
      ...current,
      server,
      autoJoin: autoJoin ?? current.autoJoin,
    });
    previewInstances = {
      ...previewInstances,
      instances: previewInstances.instances.map((item) =>
        item.id === updated.id ? updated : cloneGameInstance(item),
      ),
    };
    rememberPreviewInstances();
    return cloneGameInstance(updated);
  }

  return invoke<GameInstance>("update_instance_server", {
    instanceId,
    server,
    autoJoin,
  });
}

export async function renameInstance(
  id: string,
  name: string,
): Promise<GameInstance> {
  if (!isTauriRuntime()) {
    const instance = previewInstances.instances.find((item) => item.id === id);
    if (!instance) {
      throw new Error("Instance not found");
    }
    const updated = cloneGameInstance({ ...instance, name });
    previewInstances = {
      ...previewInstances,
      instances: previewInstances.instances.map((item) =>
        item.id === updated.id ? updated : cloneGameInstance(item),
      ),
    };
    rememberPreviewInstances();
    return cloneGameInstance(updated);
  }
  return invoke<GameInstance>("rename_instance", { id, name });
}

export async function copyInstance(
  id: string,
  name: string,
): Promise<GameInstance> {
  if (!isTauriRuntime()) {
    const instance = previewInstances.instances.find((item) => item.id === id);
    if (!instance) {
      throw new Error("Instance not found");
    }
    return cloneGameInstance({
      ...instance,
      id: `${id}-copy`,
      name,
      active: false,
    });
  }
  return invoke<GameInstance>("copy_instance", { id, name });
}

export async function deleteInstance(id: string): Promise<void> {
  if (!isTauriRuntime()) {
    return;
  }
  await invoke("delete_instance", { id });
}

export async function prepareGame(): Promise<PreparedGame> {
  if (!isTauriRuntime()) {
    throw new Error("安装功能需要在桌面应用中使用");
  }

  return invoke<PreparedGame>("prepare_game");
}

export async function choosePackFile(): Promise<string | null> {
  if (!isTauriRuntime()) {
    throw new Error("整合包识别需要在桌面应用中使用");
  }

  const selected = await open({
    title: "选择 Minecraft 整合包",
    multiple: false,
    directory: false,
    filters: [
      {
        name: "Minecraft 整合包 (.mrpack, .zip)",
        extensions: ["mrpack", "zip"],
      },
    ],
  });

  return typeof selected === "string" ? selected : null;
}

export async function chooseModFile(): Promise<string | null> {
  if (!isTauriRuntime()) {
    throw new Error("添加本地模组需要在桌面应用中使用");
  }

  const selected = await open({
    title: "选择 Minecraft 模组",
    multiple: false,
    directory: false,
    filters: [
      {
        name: "Minecraft 模组 (.jar)",
        extensions: ["jar"],
      },
    ],
  });

  return typeof selected === "string" ? selected : null;
}

export async function choosePackDestination(
  defaultName: string,
): Promise<string | null> {
  if (!isTauriRuntime()) {
    throw new Error("整合包导出需要在桌面应用中使用");
  }

  const selected = await save({
    title: "导出整合包",
    defaultPath: defaultName,
    filters: [
      {
        name: "Modrinth 整合包 (.mrpack)",
        extensions: ["mrpack"],
      },
    ],
  });

  return typeof selected === "string" ? selected : null;
}

export async function inspectPack(path: string): Promise<PackInspection> {
  if (!isTauriRuntime()) {
    throw new Error("整合包识别需要在桌面应用中使用");
  }

  return invoke<PackInspection>("inspect_pack_file", { path });
}

export async function exportInstancePack(
  request: ExportInstanceRequest,
): Promise<PackExportReport> {
  if (!isTauriRuntime()) {
    throw new Error("整合包导出需要在桌面应用中使用");
  }

  return invoke<PackExportReport>("export_instance_pack", { request });
}

export async function listServerPacks(
  baseUrl: string,
  accessKey: string,
): Promise<PackCatalog> {
  if (!isTauriRuntime()) {
    throw new Error("服务器整合包目录需要在桌面应用中使用");
  }

  return invoke<PackCatalog>("list_server_packs", { baseUrl, accessKey });
}

export async function downloadServerPack(
  baseUrl: string,
  accessKey: string,
  packId: string,
): Promise<ServerPackDownload> {
  if (!isTauriRuntime()) {
    throw new Error("下载服务器整合包需要在桌面应用中使用");
  }

  return invoke<ServerPackDownload>("download_server_pack", {
    baseUrl,
    accessKey,
    packId,
  });
}

export async function installPackInstance(
  request: InstallPackInstanceRequest,
): Promise<GameInstance> {
  if (!isTauriRuntime()) {
    throw new Error("安装整合包需要在桌面应用中使用");
  }

  return invoke<GameInstance>("install_pack_instance", { request });
}

export async function getServerStatus(
  address: string,
): Promise<ServerStatus> {
  if (!isTauriRuntime()) {
    throw new Error("服务器状态需要在桌面应用中使用");
  }

  return invoke<ServerStatus>("get_server_status", { address });
}

export function getServerHomepage(address: string, manifestUrl: string | null) {
  return invoke<string | null>("get_server_homepage", { address, manifestUrl });
}

export function getOnlinePlayerSkin(address: string, manifestUrl: string | null, playerName: string) {
  return invoke<number[] | null>("get_online_player_skin", { address, manifestUrl, playerName });
}

export async function checkServerSync(
  address: string,
): Promise<ServerSyncStatus> {
  if (!isTauriRuntime()) {
    throw new Error("服务器同步检查需要在桌面应用中使用");
  }

  return invoke<ServerSyncStatus>("check_server_sync", { address });
}

export async function planServerSync(
  address: string,
): Promise<ServerSyncPlan> {
  if (!isTauriRuntime()) {
    return demoServerSyncPlan;
  }

  return invoke<ServerSyncPlan>("plan_server_sync", { address });
}

export async function applyServerSync(
  address: string,
): Promise<ServerSyncApplied> {
  if (!isTauriRuntime()) {
    throw new Error("服务器同步需要在桌面应用中使用");
  }

  return invoke<ServerSyncApplied>("apply_server_sync", { address });
}

export async function launchGame(
  request: LaunchRequest,
): Promise<LaunchStarted> {
  if (!isTauriRuntime()) {
    throw new Error("启动功能需要在桌面应用中使用");
  }

  return invoke<LaunchStarted>("launch_game", { request });
}

export async function getLaunchStatus(): Promise<ActiveLaunch | null> {
  if (!isTauriRuntime()) {
    return null;
  }

  return invoke<ActiveLaunch | null>("get_launch_status");
}

export async function subscribeToLauncherEvents(
  handlers: LauncherEventHandlers,
): Promise<() => void> {
  if (!isTauriRuntime()) {
    return () => undefined;
  }

  const unlisteners: UnlistenFn[] = [];
  try {
    unlisteners.push(
      await listen<StagePayload>("launcher://stage", (event) => {
        handlers.onStage(event.payload);
      }),
    );
    unlisteners.push(
      await listen<ExitedPayload>("launcher://exited", (event) => {
        handlers.onExited(event.payload);
      }),
    );
    unlisteners.push(
      await listen<JavaInstallPayload>("launcher://java-install", (event) => {
        handlers.onJavaInstall(event.payload);
      }),
    );
    unlisteners.push(
      await listen<TaskSnapshot>("launcher://task", (event) => {
        handlers.onTask?.(event.payload);
      }),
    );
    unlisteners.push(
      await listen<DeviceCodePrompt>(
        "launcher://auth-device-code",
        (event) => {
          handlers.onAuthDeviceCode(event.payload);
        },
      ),
    );
    unlisteners.push(
      await listen<MinecraftProfile>("launcher://account-changed", (event) => {
        handlers.onAccountChanged(event.payload);
      }),
    );
  } catch (error) {
    for (const unlisten of unlisteners) {
      unlisten();
    }
    throw error;
  }

  return () => {
    for (const unlisten of unlisteners) {
      unlisten();
    }
  };
}
