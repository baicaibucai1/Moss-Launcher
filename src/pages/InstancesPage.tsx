import { lazy, Suspense, useEffect, useState } from "react";
import { useViewState, useWorkspace, type Navigate } from "../hooks/useWorkspace";
import {
  choosePackDestination,
  exportInstancePack,
  listInstanceModCounts,
} from "../api";
import type { LauncherController } from "../hooks/useLauncherState";
import { LOADER_LABELS } from "../lib/format";
import { gameInstallLabel } from "../lib/tasks";
import { PostcardEditor } from "../components/PostcardEditor";
import { InstanceThumbnail, useInstanceCover } from "../components/Homepage";
import { CreateInstanceDialog } from "../components/CreateInstanceDialog";
import { InstanceModsDialog } from "../components/InstanceModsDialog";
import { InstanceLibrary } from "../components/InstanceLibrary";
import { savePostcard } from "../lib/postcards";
import {
  ChevronRightIcon,
  FolderIcon,
  LayersIcon,
  PackageIcon,
  PlusIcon,
  ServerIcon,
} from "../components/Icons";
import {
  EmptyState,
  Modal,
  Notice,
  PageHeader,
  SectionCard,
  StatusBadge,
} from "../components/Primitives";
import type { GameInstance } from "../api";
const RuntimeChangeDialog = lazy(() => import("../components/RuntimeChangeDialog"));
const SettingsDialog = lazy(() => import("../components/InstanceSettingsDialog").then(m => ({ default: m.InstanceSettingsDialog })));

function CurrentSettings({ instance, controller, onClose }: {
  instance: GameInstance; controller: LauncherController; onClose: () => void;
}) {
  const cover = useInstanceCover(instance.id);
  return <SettingsDialog instance={instance} controller={controller} cover={cover} onClose={onClose} />;
}

export function InstancesPage({
  controller,
  onNavigate,
  accountId,
  onReturnToRoom,
}: {
  controller: LauncherController;
  onNavigate: Navigate;
  onReturnToRoom?: () => void;
  accountId?: string;
}) {
  const {
    activeTask,
    instanceList,
    activeInstance,
    instanceError,
    clearInstanceError,
    handleSwitchInstance,
    handleRenameInstance,
    handleCopyInstance,
    handleDeleteInstance,
    handleInstallInstance,
    tauriRuntime,
  } = controller;

  const [pendingId, setPendingId] = useState<string | null>(null);
  const { notify } = useWorkspace();
  const [expanded, setExpanded] = useState<string | null>(null);
  const [settingsOpen, setSettingsOpen] = useState(false);
  const [query, setQuery] = useViewState(onReturnToRoom ? "friends.instanceQuery" : "instances.query", "");
  const [runtimeSource, setRuntimeSource] = useState<GameInstance | null>(null);
  const [createOpen, setCreateOpen] = useState(false);
  const [modsTarget, setModsTarget] = useState<GameInstance | null>(null);
  const [libraryTarget, setLibraryTarget] = useState<GameInstance | null>(null);
  const [localError, setLocalError] = useState<string | null>(null);
  const [exportingId, setExportingId] = useState<string | null>(null);
  const [modCounts, setModCounts] = useState<Record<string, number>>({});
  const [coverTarget, setCoverTarget] = useState<GameInstance | null>(null);
  const [manageTarget, setManageTarget] = useState<GameInstance | null>(null);
  const [manageKind, setManageKind] = useState<
    "rename" | "copy" | "delete" | null
  >(null);
  const [manageName, setManageName] = useState("");
  const [manageBusy, setManageBusy] = useState(false);
  const instances = instanceList?.instances ?? [];
  const visible = instances.filter(instance => [
    instance.name, instance.minecraftVersion, instance.server,
    instance.loader ? LOADER_LABELS[instance.loader.kind] : "原版",
  ].some(value => value?.toLowerCase().includes(query.trim().toLowerCase())));
  const recoveryIssues = instanceList?.recoveryIssues ?? [];
  const recoveryById = new Map(
    recoveryIssues.map((issue) => [issue.id, issue]),
  );
  const locked = controller.derived.instanceActionsLocked;
  const activeInstallationTask = activeTask &&
    !["completed", "failed", "cancelled"].includes(activeTask.status) &&
    ["game-install", "prepare-game", "loader-install"].includes(activeTask.kind)
      ? activeTask : null;
  const renameDuringAssetDownload = controller.derived.canRenameDuringInstall;
  const instanceControlsLocked = locked && !renameDuringAssetDownload;

  useEffect(() => {
    if (!tauriRuntime || !instances.length) {
      return;
    }
    let cancelled = false;
    listInstanceModCounts()
      .then((counts) => {
        if (!cancelled) {
          setModCounts(
            Object.fromEntries(
              counts.map((entry) => [entry.instanceId, entry.count]),
            ),
          );
        }
      })
      .catch(() => undefined);
    return () => {
      cancelled = true;
    };
  }, [instanceList?.instances.length, modsTarget, libraryTarget, tauriRuntime]);

  const openManage = (
    kind: "rename" | "copy" | "delete",
    instance: GameInstance,
  ) => {
    setManageTarget(instance);
    setManageKind(kind);
    setManageName(
      kind === "copy" ? `${instance.name} 副本` : instance.name,
    );
    clearInstanceError();
  };

  const closeManage = () => {
    if (manageBusy) {
      return;
    }
    setManageKind(null);
    setManageTarget(null);
    setManageName("");
  };

  const submitManage = async () => {
    if (!manageTarget || !manageKind || manageBusy) {
      return;
    }
    const name = manageName.trim();
    if (manageKind !== "delete" && !name) {
      return;
    }
    setManageBusy(true);
    try {
      const ok =
        manageKind === "rename"
          ? await handleRenameInstance(manageTarget.id, name)
          : manageKind === "copy"
            ? await handleCopyInstance(manageTarget.id, name)
            : await handleDeleteInstance(manageTarget.id);
      if (ok) {
        notify(manageKind === "delete" ? "已删除实例" : manageKind === "copy" ? "已创建副本" : "名称已保存");
        setExpanded(null);
        if (manageKind === "delete") {
          void savePostcard(manageTarget.id, null).catch(() => controller.setError("实例已删除，但本地封面未清理。"));
        }
        setManageKind(null);
        setManageTarget(null);
        setManageName("");
      }
    } finally {
      setManageBusy(false);
    }
  };

  const handleSwitch = async (id: string) => {
    if (id === activeInstance?.id || pendingId) {
      return;
    }
    setPendingId(id);
    clearInstanceError();
    try {
      if (await handleSwitchInstance(id)) {
        setExpanded(null);
        if (onReturnToRoom) onReturnToRoom();
        else notify("已切换至「" + instances.find(i => i.id === id)?.name + "」", "success", "overview");
      }
    } finally {
      setPendingId(null);
    }
  };

  const handleExport = async (instance: GameInstance) => {
    if (!tauriRuntime || locked || exportingId) {
      return;
    }
    setLocalError(null);
    try {
      const safeName =
        instance.name
          .replace(/[\\/:*?"<>|]/g, "-")
          .replace(/\s+/g, " ")
          .trim()
          .slice(0, 80) || "Moss 实例";
      const destination = await choosePackDestination(`${safeName}.mrpack`);
      if (!destination) {
        return;
      }
      setExportingId(instance.id);
      const report = await exportInstancePack({
        destination,
        includeUserFiles: false,
        instanceId: instance.id,
      });
      notify(`已导出「${instance.name}」，共 ${report.fileCount} 个文件`);
    } catch (reason) {
      setLocalError(
        reason instanceof Error ? reason.message : String(reason),
      );
    } finally {
      setExportingId(null);
    }
  };

  return (
    <div className="page page-instances">
      <PageHeader
        kicker="INSTANCES"
        title="实例列表"
        description={onReturnToRoom ? "选择要用于联机的实例，切换成功后返回好友联机。" :
          "点击实例切换游戏环境。模组管理和实例维护仅作用于所在行。"}
        actions={
          <button
            className="button button-primary"
            type="button"
            disabled={locked || instances.length >= 32}
            title={instances.length >= 32 ? "已达到 32 个实例上限" : undefined}
            onClick={() => setCreateOpen(true)}
          >
            <PlusIcon />
            创建实例
          </button>
        }
      />

      {!tauriRuntime ? (
        <Notice tone="info" title="浏览器预览模式">
          可以切换示例实例和编辑首页。创建实例或启动游戏请使用桌面应用。
        </Notice>
      ) : null}

      {locked ? (
        <Notice tone="warning" title={controller.derived.isRunning ? "游戏正在运行" :
          activeInstallationTask ? "游戏正在下载或安装" : "当前任务进行中"}
          action={!controller.derived.isRunning && <button type="button" className="text-button"
            onClick={() => onNavigate("activity")}>查看任务</button>}>
          {renameDuringAssetDownload
            ? "资源下载期间可以重命名实例。"
            : activeInstallationTask
            ? "当前阶段暂时不能重命名实例。"
            : "游戏运行或任务进行中时不能切换实例。"}
        </Notice>
      ) : null}

      {instanceError ? (
        <Notice
          tone="danger"
          title="实例操作失败"
          role="alert"
          action={
            <button
              className="text-button"
              type="button"
              onClick={clearInstanceError}
            >
              知道了
            </button>
          }
        >
          {instanceError}
        </Notice>
      ) : null}

      {localError ? (
        <Notice tone="danger" title="操作失败" role="alert">
          {localError}
        </Notice>
      ) : null}

      {recoveryIssues.length > 0 ? (
        <Notice
          tone="danger"
          title={`发现 ${recoveryIssues.length} 个实例恢复问题`}
          role="alert"
        >
          <ul className="recovery-issue-list">
            {recoveryIssues.map((issue) => (
              <li key={`${issue.id}:${issue.directory}`}>
                <strong>{issue.id}</strong>
                <code title={issue.directory}>{issue.directory}</code>
                <span>{issue.message}</span>
              </li>
            ))}
          </ul>
        </Notice>
      ) : null}

      {!instanceList ? (
        <p role="status">{controller.error ?? "正在读取实例列表…"}</p>
      ) : instances.length === 0 ? (
        <EmptyState
          title="无实例"
          description="点击「创建实例」下载游戏、导入整合包，或从服务器获取实例。"
          icon={<PackageIcon />}
        />
      ) : (
        <SectionCard
          title="已有实例"
          description={query ? `匹配 ${visible.length} 个，共 ${instances.length} 个` : `共 ${instances.length} 个实例 · 上限 32 个`}
          actions={<input className="workspace-search" type="search" aria-label="搜索实例" placeholder="名称、版本、加载器或服务器"
            value={query} onChange={e => setQuery(e.target.value)} />}
          icon={<LayersIcon />}
        >
          {!visible.length && <EmptyState title="没有匹配的实例" description="试试其他名称或版本。"
            action={<button type="button" className="button" onClick={() => setQuery("")}>清除搜索</button>} />}
          <ul className="instance-list">
            {visible.map((instance) => {
              const isActive = instance.id === instanceList?.activeId;
              const isPending = pendingId === instance.id;
              const recoveryIssue = recoveryById.get(instance.id);
              return (
                <li key={instance.id}>
                  <div className="instance-row-wrap">
                    <button
                      className={`instance-row${isActive ? " is-active" : ""}`}
                      type="button"
                      disabled={locked || (pendingId !== null && !isPending)}
                      title={isActive ? (onReturnToRoom ? "返回好友联机" : "打开实例管理") : "切换至「" + instance.name + "」"}
                      aria-current={isActive ? "true" : undefined}
                      onClick={() => isActive ? (onReturnToRoom ? onReturnToRoom() : setSettingsOpen(true)) : void handleSwitch(instance.id)}
                    >
                      <InstanceThumbnail id={instance.id} />
                      <span className="instance-row-copy">
                        <strong>{instance.name}</strong>
                        <span className="instance-row-meta">
                          {instance.server ? (
                            <>
                              <ServerIcon />
                              {instance.server}
                            </>
                          ) : (
                            <>单机实例 · 启动到主界面</>
                          )}
                        </span>
                        <span className="instance-row-meta">
                          <FolderIcon />
                          {instance.minecraftVersion ?? "未声明版本"}
                          {instance.loader
                            ? ` · ${LOADER_LABELS[instance.loader.kind]} ${instance.loader.version}`
                            : " · Vanilla"}
                          {` · ${isolationLabel(instance.isolation)}`}
                          {` · ${modCounts[instance.id] ?? 0} 个模组`}
                          {instance.autoJoin ? " · 自动进入" : " · 启动到主界面"}
                        </span>
                        {instance.manifestError ? (
                          <span
                            className="instance-row-warning"
                            title={instance.manifestError}
                          >
                            实例清单存在诊断信息
                          </span>
                        ) : null}
                        {recoveryIssue ? (
                          <span
                            className="instance-row-warning"
                            title={recoveryIssue.message}
                          >
                            需修复：{recoveryIssue.message}
                          </span>
                        ) : null}
                      </span>
                      <span className="instance-row-statuses">
                        <StatusBadge
                          tone={installStateBadge(instance.installState).tone}
                          label={installStateBadge(instance.installState).label}
                          pulse={instance.installState === "installing"}
                        />
                        {instance.manifestError ? (
                          <StatusBadge tone="warning" label="清单诊断" />
                        ) : null}
                        {recoveryIssue ? (
                          <StatusBadge tone="danger" label="需修复" />
                        ) : null}
                        {isActive ? (
                          <StatusBadge tone="success" label="当前" />
                        ) : isPending ? (
                          <StatusBadge tone="info" label="切换中" pulse />
                        ) : (
                          <span className="instance-row-action">
                            切换
                            <ChevronRightIcon />
                          </span>
                        )}
                      </span>
                    </button>
                    <div className="instance-row-tools">
                      {isActive && <button type="button" className="text-button" disabled={locked}
                        onClick={() => setSettingsOpen(true)}>实例管理</button>}
                      <button
                        type="button"
                        className="text-button"
                        disabled={locked}
                        onClick={() => setModsTarget(instance)}
                      >
                        模组管理
                      </button>
                      <button type="button" className="text-button" disabled={locked || !tauriRuntime}
                        title="存档、快照、跨实例复制与整合包更新"
                        onClick={() => setLibraryTarget(instance)}>实例维护</button>
                      {instance.installState !== "ready" && <button
                        type="button"
                        className="text-button"
                        disabled={locked || !tauriRuntime || instance.installState === "installing"}
                        onClick={() => void handleInstallInstance(instance.id)}
                      >
                        {gameInstallLabel(instance.installState) ?? "修复游戏"}
                      </button>}
                      <button type="button" className="text-button more-toggle" aria-expanded={expanded === instance.id}
                        aria-controls={"more-" + instance.id} onClick={() => setExpanded(expanded === instance.id ? null : instance.id)}>
                        {expanded === instance.id ? "收起" : "更多"}<ChevronRightIcon />
                      </button>
                    </div>
                  </div>
                  {expanded === instance.id && (
                    <div className="instance-row-tools instance-more" id={"more-" + instance.id} role="group" aria-label={instance.name + "的更多操作"}>
                      {instance.installState === "ready" && <button type="button" className="text-button" disabled={locked || !tauriRuntime}
                        onClick={() => void handleInstallInstance(instance.id)}>修复游戏</button>}
                      <button type="button" className="text-button"
                        disabled={locked || !tauriRuntime || !!recoveryIssue || !!instance.manifestError || instance.installState === "installing"}
                        onClick={() => { clearInstanceError(); setRuntimeSource(instance); }}>切换版本与加载器</button>
                      <button type="button" className="text-button" onClick={() => setCoverTarget(instance)}>
                        编辑首页
                      </button>
                      <button
                        className="text-button"
                        type="button"
                        disabled={instanceControlsLocked || !tauriRuntime}
                        onClick={() => openManage("rename", instance)}
                      >
                        重命名
                      </button>
                      <button
                        className="text-button"
                        type="button"
                        disabled={
                          locked ||
                          !tauriRuntime ||
                          instance.id === "default"
                        }
                        title={
                          instance.id === "default"
                            ? "默认实例共享安装根目录，不能直接复制"
                            : undefined
                        }
                        onClick={() => openManage("copy", instance)}
                      >
                        复制
                      </button>
                      <button
                        className="text-button text-button-danger"
                        type="button"
                        disabled={
                          locked || !tauriRuntime || instance.id === "default"
                        }
                        onClick={() => openManage("delete", instance)}
                      >
                        删除
                      </button>
                      <button
                        className="text-button"
                        type="button"
                        disabled={locked || !tauriRuntime || exportingId !== null}
                        onClick={() => void handleExport(instance)}
                      >
                        {exportingId === instance.id ? "导出中…" : "导出"}
                      </button>
                    </div>
                  )}
                </li>
              );
            })}
          </ul>
        </SectionCard>
      )}

      {settingsOpen && activeInstance && <Suspense fallback={<p role="status">正在加载实例管理…</p>}>
        <CurrentSettings key={activeInstance.id} instance={activeInstance} controller={controller} onClose={() => setSettingsOpen(false)} />
      </Suspense>}
      {coverTarget && <PostcardEditor instance={coverTarget}
        accounts={[{ id: accountId ?? "local", name: controller.settings.username.trim() || "当前玩家" }]}
        onClose={() => setCoverTarget(null)} />}

      {runtimeSource && <Suspense fallback={<p role="status">正在读取版本工具…</p>}>
        <RuntimeChangeDialog source={runtimeSource} controller={controller} onClose={() => setRuntimeSource(null)}
          onSuccess={created => {
            setExpanded(null);
            setQuery("");
            setRuntimeSource(null);
            notify("已切换到「" + created.name + "」，可在实例列表切回原实例");
          }} />
      </Suspense>}

      <CreateInstanceDialog
        open={createOpen}
        onClose={() => setCreateOpen(false)}
        controller={controller}
      />

      {libraryTarget && <InstanceLibrary task={activeTask} cancel={() => void controller.cancelActiveTask()} instance={libraryTarget} instances={instances}
        onLaunchWorld={tauriRuntime && !locked && controller.derived.javaAvailable &&
          libraryTarget.id === activeInstance?.id && activeInstance.installState === "ready" ? (world) => {
            setLibraryTarget(null);
            void controller.launchWorld(world);
          } : undefined}
        onPreferences={async () => {
          if (libraryTarget.id === activeInstance?.id) {
            const result = await controller.refreshInstanceState(libraryTarget.id);
            if (!result.ok) throw Error("偏好已恢复，刷新失败。请重新打开实例。");
          }
        }}
        onClose={() => setLibraryTarget(null)} />}
      <InstanceModsDialog
        instance={modsTarget}
        open={modsTarget !== null}
        onClose={() => setModsTarget(null)}
      />

      {activeInstance ? (
        <SectionCard
          title="当前实例详情"
          description={activeInstance.name}
          icon={<FolderIcon />}
          actions={
            <>
            <button type="button" className="text-button"
              disabled={instanceControlsLocked || !tauriRuntime}
              onClick={() => openManage("rename", activeInstance)}>重命名当前实例</button>
            <button
              className="text-button"
              type="button"
              onClick={() => onNavigate("settings", "server")}
            >
              修改服务器地址
            </button>
            </>
          }
        >
          <dl className="key-value-list">
            <div className="key-value-row">
              <dt>服务器</dt>
              <dd>{activeInstance.server || "未绑定"}</dd>
            </div>
            <div className="key-value-row">
              <dt>游戏版本</dt>
              <dd>{activeInstance.minecraftVersion ?? "未声明"}</dd>
            </div>
            <div className="key-value-row">
              <dt>加载器</dt>
              <dd>
                {activeInstance.loader
                  ? `${LOADER_LABELS[activeInstance.loader.kind]} ${activeInstance.loader.version}`
                  : "Vanilla"}
              </dd>
            </div>
            <div className="key-value-row">
              <dt>启动行为</dt>
              <dd>
                {activeInstance.autoJoin ? "启动后自动进入服务器" : "启动到主界面"}
              </dd>
            </div>
            <div className="key-value-row">
              <dt>实例目录</dt>
              <dd title={activeInstance.gameRoot}>{activeInstance.gameRoot}</dd>
            </div>
            <div className="key-value-row">
              <dt>隔离模式</dt>
              <dd>
                {isolationLabel(activeInstance.isolation)}
                {activeInstance.isolation === "full"
                  ? ` · 运行时 ${activeInstance.runtimeRoot}`
                  : activeInstance.isolation === "shared"
                    ? ` · 游戏根与运行时共享 ${activeInstance.runtimeRoot}`
                    : " · 共享 versions/libraries/assets"}
              </dd>
            </div>
            {activeInstance.manifestError ? (
              <div className="key-value-row">
                <dt>实例清单诊断</dt>
                <dd className="key-value-warning">
                  {activeInstance.manifestError}
                </dd>
              </div>
            ) : null}
            {recoveryById.get(activeInstance.id) ? (
              <div className="key-value-row">
                <dt>恢复问题</dt>
                <dd className="key-value-warning">
                  {recoveryById.get(activeInstance.id)?.message}
                </dd>
              </div>
            ) : null}
          </dl>
        </SectionCard>
      ) : null}

      <Modal
        open={manageKind !== null && manageTarget !== null}
        onClose={closeManage}
        title={
          manageKind === "rename"
            ? "重命名实例"
            : manageKind === "copy"
              ? "复制实例"
              : "删除实例"
        }
        description={manageTarget?.name}
        size="small"
        closeLabel="取消"
        closeDisabled={manageBusy}
        dirty={!!manageTarget && manageKind !== "delete" && manageName !==
          (manageKind === "copy" ? manageTarget.name + " 副本" : manageTarget.name)}
        footer={
          <>
            <button
              className="button button-secondary"
              type="button"
              disabled={manageBusy}
              onClick={closeManage}
            >
              取消
            </button>
            <button
              className={
                manageKind === "delete"
                  ? "button button-danger"
                  : "button button-primary"
              }
              type="button"
              disabled={
                manageBusy ||
                (manageKind === "rename" ? instanceControlsLocked : locked) ||
                (manageKind !== "delete" && !manageName.trim())
              }
              onClick={() => void submitManage()}
            >
              {manageBusy
                ? "处理中…"
                : manageKind === "delete"
                  ? "确认删除"
                  : manageKind === "copy"
                    ? "创建副本"
                    : "保存名称"}
            </button>
          </>
        }
      >
        {manageTarget ? (
          <div className="form-stack">
            {manageKind !== "delete" ? (
              <label className="field">
                <span className="field-label">
                  {manageKind === "copy" ? "新实例名称" : "实例名称"}
                </span>
                <input
                  type="text"
                  value={manageName}
                  maxLength={40}
                  disabled={manageBusy}
                  autoFocus
                  onKeyDown={(event) => {
                    if (event.key === "Enter" && !event.nativeEvent.isComposing) {
                      event.preventDefault();
                      void submitManage();
                    }
                  }}
                  onChange={(event) => setManageName(event.target.value)}
                />
              </label>
            ) : (
              <Notice tone="danger" title="此操作会删除实例目录">
                仅会删除该实例自己的目录；共享游戏根或实例根之外的路径不会被删除。
              </Notice>
            )}
            {instanceError && <Notice tone="danger" role="alert" title="操作失败">{instanceError}</Notice>}
            <dl className="key-value-list">
              <div className="key-value-row">
                <dt>游戏根</dt>
                <dd title={manageTarget.gameRoot}>{manageTarget.gameRoot}</dd>
              </div>
              <div className="key-value-row">
                <dt>运行时根</dt>
                <dd title={manageTarget.runtimeRoot}>
                  {manageTarget.runtimeRoot}
                </dd>
              </div>
              <div className="key-value-row">
                <dt>隔离模式</dt>
                <dd>{isolationLabel(manageTarget.isolation)}</dd>
              </div>
            </dl>
          </div>
        ) : null}
      </Modal>
    </div>
  );
}

function isolationLabel(mode: GameInstance["isolation"]): string {
  if (mode === "shared") {
    return "共享游戏根";
  }
  if (mode === "full") {
    return "完全隔离运行时";
  }
  return "模组隔离";
}

function installStateBadge(
  state: GameInstance["installState"],
): { tone: "neutral" | "info" | "success" | "warning" | "danger"; label: string } {
  switch (state) {
    case "ready":
      return { tone: "success", label: "已安装" };
    case "installing":
      return { tone: "info", label: "安装中" };
    case "needsRepair":
      return { tone: "warning", label: "需要修复" };
    case "failed":
      return { tone: "danger", label: "安装失败" };
    case "interrupted":
      return { tone: "warning", label: "安装中断" };
    case "unknown":
      return { tone: "neutral", label: "状态未知" };
    case "missing":
      return { tone: "warning", label: "待安装" };
  }
}
