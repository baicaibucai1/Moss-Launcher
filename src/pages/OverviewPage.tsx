import { visiblePoll } from "../lib/visiblePoll";
import { lazy, Suspense, useEffect, useState } from "react";
import { getServerAnnouncement, type ServerAnnouncement } from "../api";
import type { LauncherController } from "../hooks/useLauncherState";
import type { AccountBook } from "../hooks/useAccounts";
import { AddAccountDialog } from "../components/AddAccountDialog";
import { useWorkspace, type Navigate } from "../hooks/useWorkspace";
import { ServerBinding } from "../components/ServerBinding";
import { formatMemoryMb, LOADER_LABELS } from "../lib/format";
import { resolveMemoryMb } from "../lib/settings";
import { formatTaskDuration, gameInstallLabel, taskPhaseLabel, taskProgress, taskSpeed } from "../lib/tasks";
import {
  CheckIcon, LayersIcon, ChevronDownIcon, DownloadIcon, EditIcon, InfoIcon, PackageIcon,
  PlusIcon, PlayIcon, PlayersIcon, RefreshIcon, SignalIcon, Spinner,
} from "../components/Icons";
import { CreateInstanceDialog } from "../components/CreateInstanceDialog";
import { EmptyState, KeyValueList, Modal, Notice } from "../components/Primitives";
import { HttpSourceNotice, LaunchNotices } from "../components/LaunchNotices";
import { PostcardEditor } from "../components/PostcardEditor";
import { CoverThumbnail, InstanceThumbnail, useInstanceCover } from "../components/Homepage";
import { WorldPostcard } from "../components/WorldPostcard";
import { OnlinePlayers } from "../components/OnlinePlayers";
import { ScrollingName } from "../components/ScrollingName";

const InstanceSettingsDialog = lazy(() => import("../components/InstanceSettingsDialog").then(m => ({ default: m.InstanceSettingsDialog })));

const InstanceModsDialog = lazy(() => import("../components/InstanceModsDialog").then(m => ({ default: m.InstanceModsDialog })));

const previewStats = [
  { onlinePlayers: 7, maxPlayers: 20, latencyMs: 32, playerNames: ["Rowan", "Yuki", "Mika", "Kite", "Pine", "Rin", "Nova"] },
  { onlinePlayers: 3, maxPlayers: 12, latencyMs: 48, playerNames: ["Yuki", "Mika"] },
  { onlinePlayers: 12, maxPlayers: 24, latencyMs: 26, playerNames: [] },
];

export function OverviewPage({ controller, onNavigate, book }: {
  book: AccountBook;
  controller: LauncherController;
  onNavigate: Navigate;
}) {
  const {
    tauriRuntime, status, activeInstance, instanceList, serverStatus, serverSync,
    phase, busy, pid, activeTask, derived, instanceBusy, serverAddressPending,
    settings, systemMemory, accountStatus, serverAccount, activeServerAddress,
    handleLaunch, handleInstallInstance, handleSync, handleSwitchInstance, refreshServerStatus,
    refreshServerSync,
  } = controller;
  const accountId = book.current?.id;
  const { notify } = useWorkspace();
  const [dialog, setDialog] = useState<"switch" | "details" | "manage" | "mods" | "downloads" | "cover" | "bind" | null>(null);
  const [createOpen, setCreateOpen] = useState(false);
  const [previewing, setPreviewing] = useState(false);
  const [homeRefresh, setHomeRefresh] = useState(0);
  const [expanded, setExpanded] = useState(false);
  const compact = phase === "running" && settings.lightweight && !expanded && !dialog && !createOpen;
  useEffect(() => { if (phase !== "running") setExpanded(false); }, [phase]);
  useEffect(() => {
    if (!previewing) return;
    const timer = window.setTimeout(() => setPreviewing(false), 3600);
    return () => window.clearTimeout(timer);
  }, [previewing]);

  const instances = instanceList?.instances ?? [];
  const index = instances.findIndex((instance) => instance.id === activeInstance?.id);
  const hasServer = activeServerAddress.length > 0;
  const manifest = hasServer && !serverAddressPending && serverSync.data?.supported ? serverSync.data : null;
  const homeAddress = compact || serverAddressPending ? "" : activeServerAddress;
  const [announcement, setAnnouncement] = useState<ServerAnnouncement | null>(null);
  const manifestUrl = manifest?.manifestUrl ?? null;
  useEffect(() => {
    setAnnouncement(null);
    if (!homeAddress || !tauriRuntime) return;
    let active = true;
    async function load() {
      try {
        const next = await getServerAnnouncement(homeAddress, manifestUrl);
        if (active) setAnnouncement(next);
      } catch {
        // Announcements are optional and cannot block a game launch.
      }
    }
    const stop = visiblePoll(load, 60000);
    return () => { active = false; stop(); };
  }, [activeInstance?.id, homeAddress, manifestUrl, homeRefresh, tauriRuntime]);
  const cover = useInstanceCover(compact ? "" : activeInstance?.id ?? "", homeAddress, manifest?.manifestUrl ?? null, homeRefresh);
  const serverName = manifest?.name?.trim();
  const stats = tauriRuntime ? (hasServer ? serverStatus.data : null) : previewStats[index];
  const offline = hasServer && serverStatus.phase === "offline";
  const minecraft = serverSync.data?.minecraft ?? activeInstance?.minecraftVersion ?? status?.gameVersion;
  const loader = manifest ? manifest.loader : activeInstance?.loader;
  const loaderLabel = loader ? `${LOADER_LABELS[loader.kind]} ${loader.version}` : "Vanilla";
  const autoJoin = hasServer
    ? (serverSync.data?.autoJoin ?? activeInstance?.autoJoin ?? status?.instanceAutoJoin)
    : false;
  const memory = resolveMemoryMb(controller.launchPreferences, systemMemory?.totalMb, systemMemory?.availableMb);
  const missingName = !serverAccount && !accountStatus.profile && !settings.username.trim();
  const locked = derived.instanceActionsLocked || previewing;
  const needsUpdate = hasServer && serverSync.phase === "update";
  const recheck = hasServer && serverSync.phase === "error";
  const checking = hasServer && (serverAddressPending || serverSync.phase === "probing");
  const traveling = previewing || phase === "checking" || phase === "launching" ||
    busy === "launching" || busy === "syncing" || busy === "preparing";
  const progress = activeTask ? taskProgress(activeTask) : null;
  const gameTask = activeTask && !derived.isRunning &&
    (activeTask.kind === "game-launch" || activeTask.kind === "game-install") ? activeTask : null;
  const downloading = gameTask?.kind === "game-install";
  const installLabel = activeInstance && gameInstallLabel(activeInstance.installState);
  const installing = activeInstance?.installState === "installing";
  const installerNeedsJava = activeInstance?.loader?.kind === "neoForge" || activeInstance?.loader?.kind === "forge";
  const autoJava = installerNeedsJava && !derived.javaAvailable && status?.javaInstallSupported &&
    !activeInstance?.java.path && (!activeInstance?.java.major || activeInstance.java.major === status.javaRequiredMajor) &&
    (status.javaRequiredMajor == null || (status.javaRequiredMajor >= 8 && status.javaRequiredMajor <= 25));
  const action = recheck ? "recheck" : installLabel ? "install" : needsUpdate ? "sync" : "launch";
  const disabled = !tauriRuntime ? locked || !activeInstance
    : action === "launch" ? derived.launchDisabled
    : locked || checking || installing ||
      (action === "sync" && activeInstance?.isolation === "shared") ||
      (action === "install" && installerNeedsJava && !derived.javaAvailable && !autoJava);

  function switchTo(id: string) {
    if (locked) return;
    setDialog(null);
    if (id !== activeInstance?.id) void handleSwitchInstance(id).then(ok => {
      if (ok) notify("已切换至「" + instances.find(i => i.id === id)?.name + "」");
      else notify("切换失败，请在实例列表查看原因", "danger", "instances");
    });
  }

  function start() {
    if (disabled) return;
    if (!tauriRuntime) setPreviewing(true);
    else if (action === "recheck") void refreshServerSync();
    else if (action === "install" && activeInstance) void handleInstallInstance(activeInstance.id);
    else if (action === "sync") void handleSync();
    else if (action === "launch") void handleLaunch();
  }

  function launchLabel() {
    if (previewing) return "启动演示中";
    if (derived.isRunning) return "游戏运行中";
    if (gameTask) {
      if (gameTask.status === "cancelling") return "正在取消";
      return taskPhaseLabel(gameTask.phase);
    }
    if (busy === "updating") return "正在更新启动器";
    if (busy === "syncing") return "正在更新";
    if (busy === "installingJava") return "正在安装 Java";
    if (traveling) return phase === "checking" || busy === "preparing" ? "正在准备" : "正在启动";
    if (instanceBusy) return "处理中";
    if (checking) return "检查同步";
    if (action === "recheck") return "重新检查";
    if (installLabel) return installLabel;
    if (action === "sync") return "更新客户端";
    return autoJoin === false ? "启动游戏" : "进入服务器";
  }

  function statusLabel() {
    if (!tauriRuntime) return previewing ? "模拟启动，不会打开游戏" : "浏览器预览";
    if (gameTask) return `${downloading ? "下载" : "启动"}详情 · ${formatTaskDuration(gameTask)}`;
    if (activeTask) return taskPhaseLabel(activeTask.phase);
    if (derived.isRunning) return pid ? `运行中 · PID ${pid}` : "游戏运行中";
    if (traveling || checking || instanceBusy) return launchLabel();
    if (recheck) return "同步检查失败";
    if (installLabel && autoJava) return ("将自动准备便携 Java " + (status?.javaRequiredMajor ?? "")).trim();
    if (installLabel && installerNeedsJava && !derived.javaAvailable) return "请检查 Java 环境";
    switch (activeInstance?.installState) {
      case "missing": return "游戏尚未下载";
      case "installing": return "游戏正在安装";
      case "interrupted": return "下载已中断";
      case "failed": return "上次安装失败";
      case "needsRepair": return "游戏文件不完整";
      case "unknown": return "安装状态未知";
    }
    if (needsUpdate) return "客户端需要更新";
    if (!status) return "等待启动器就绪";
    if (!derived.javaAvailable) return "等待安装 Java";
    if (missingName) return "请设置游戏昵称";
    if (!hasServer) return "单人游戏实例";
    return serverSync.phase === "current" ? "客户端已同步" : "常规服务器";
  }

  const working = traveling || checking || instanceBusy || installing || !!gameTask || busy === "installingJava" || busy === "updating";
  const ready = tauriRuntime && !disabled && action === "launch";
  if (compact) return <section className="compact-game">
    <p role="status">游戏运行中{pid ? " · PID " + pid : ""}</p>
    <h1>{activeInstance?.name ?? "Minecraft"}</h1>
    <p>轻量模式已启用，好友联机和进程监控仍在运行。退出游戏后自动恢复首页。</p>
    <div>
      <button className="button button-primary" onClick={() => onNavigate("friends")}>好友联机</button>
      <button className="button button-secondary" onClick={() => onNavigate("activity")}>查看任务</button>
      <button className="text-button" onClick={() => setExpanded(true)}>展开完整首页</button>
    </div>
  </section>;
  if (!activeInstance) {
    return (
      <div className="page-overview overview-empty">
        {!instanceList ? (
          <p role="status">{controller.error ?? "正在读取实例列表…"}</p>
        ) : (
          <EmptyState
            icon={<LayersIcon />}
            title="无实例"
            description="创建第一个实例，下载游戏、导入整合包或从服务器获取客户端。"
            action={
              <button className="button button-primary" type="button" onClick={() => setCreateOpen(true)}>
                <PlusIcon />创建实例
              </button>
            }
          />
        )}
        <CreateInstanceDialog open={createOpen} onClose={() => setCreateOpen(false)} controller={controller} />
      </div>
    );
  }

  const name = activeInstance.name;
  return (
    <div className="page-overview">
      <WorldPostcard instances={instances} index={index} locked={locked}
        cover={cover} address={homeAddress} manifestUrl={manifest?.manifestUrl ?? null} refresh={homeRefresh}
        serverAccountId={serverAccount?.server?.toLowerCase() === activeServerAddress.toLowerCase()
          ? serverAccount.account.accountId : null}
        onBind={() => setDialog("bind")} onSigned={() => setHomeRefresh(value => value + 1)}
        accountId={accountId} onSwitch={switchTo}>
        <button className="world-version" type="button" title="查看运行环境" onClick={() => setDialog("details")}>
          <PackageIcon /><span>Minecraft {minecraft ?? "—"}</span><span>{loaderLabel}</span>
          {manifest?.insecureTransport && !needsUpdate && (
            <small className="sync-http" title="更新源使用 HTTP，请仅在可信网络中更新">HTTP 未加密</small>
          )}
        </button>
      </WorldPostcard>

      <LaunchNotices key={activeInstance?.id} controller={controller} onNavigate={onNavigate} />
      {tauriRuntime && missingName && (
        <Notice tone="warning" title="请先设置游戏昵称" action={
          <button type="button" className="text-button" onClick={() => onNavigate("account")}>前往账户</button>
        } />
      )}

      <div className="launchpad">
        <div className="world-identity">
          <h1>
            <button className="world-title" type="button" aria-haspopup="dialog" title={`${name} · 切换实例`}
              onClick={() => setDialog("switch")}>
              <ScrollingName name={name} /><ChevronDownIcon />
            </button>
          </h1>
          {serverName && serverName !== name && <p className="world-server-name">{serverName}</p>}
          {gameTask ? (
            <div className="world-meta launch-detail">
              <button type="button" title={downloading ? "查看下载详情" : "查看启动详情"} onClick={() => onNavigate("activity")}>
                <DownloadIcon />
                {gameTask.status === "cancelling" ? "正在等待当前操作结束" : [
                  progress?.detail,
                  progress?.value != null ? Math.floor(progress.value) + "%" : null,
                  taskSpeed(gameTask),
                ].filter(Boolean).join(" · ") || (downloading ? "查看下载详情" : "查看启动详情")}
              </button>
              {gameTask.phase !== "launching" && gameTask.status !== "cancelling" && (
                <button type="button" className="text-button"
                  onClick={() => void controller.cancelActiveTask(gameTask.id)}>{downloading ? "取消下载" : "取消启动"}</button>
              )}
            </div>
          ) : (
            <div className="world-meta">
              {hasServer && !offline && !serverAddressPending && stats ? <>
                <OnlinePlayers key={`${activeInstance?.id}:${activeServerAddress}`}
                  address={activeServerAddress} manifestUrl={manifest?.manifestUrl ?? null}
                  serverName={serverName || name} stats={stats} checkedAt={serverStatus.checkedAt} preview={!tauriRuntime} />
                <button type="button" title="服务器与运行环境" onClick={() => setDialog("details")}>
                  <SignalIcon />{stats.latencyMs} ms
                </button>
              </> : (
                <button type="button" title="服务器与运行环境" onClick={() => setDialog("details")}>
                  <PlayersIcon />{!hasServer ? "未绑定服务器 · 主界面" : offline ? "服务器离线" : "正在查询"}
                </button>
              )}
              {announcement && <button type="button" className="announcement-trigger" title={announcement.text}
                onClick={() => setDialog("details")}><InfoIcon />公告</button>}
              {tauriRuntime && hasServer && (
                <button type="button" aria-label="刷新服务器状态与同步" title="刷新服务器状态与同步"
                  disabled={locked || checking || serverStatus.phase === "loading"}
                  onClick={() => { setHomeRefresh((value) => value + 1); void refreshServerStatus(); void refreshServerSync(); }}>
                  <RefreshIcon />
                </button>
              )}
              {activeInstance && <button type="button" disabled={locked} title="编辑首页" aria-label="编辑首页" onClick={() => setDialog("cover")}>
                <EditIcon />
              </button>}
            </div>
          )}
        </div>
        <button type="button" className="launch-button" disabled={disabled} aria-busy={working} onClick={start}
          title={tauriRuntime ? undefined : "浏览器预览仅演示启动动画"}>
          {working ? <Spinner /> : action === "recheck" ? <RefreshIcon /> : action === "launch" ? <PlayIcon /> : <DownloadIcon />}
          {launchLabel()}
          {traveling && progress?.value != null && <span className="launch-progress" style={{ width: `${progress.value}%` }} />}
        </button>
      </div>

      <footer className="world-footer">
        <nav aria-label="实例快捷操作">
          <button type="button" disabled={!activeInstance || locked} onClick={() => setDialog("manage")}><LayersIcon />实例管理</button>
          <button type="button" disabled={!activeInstance || locked} onClick={() => setDialog("mods")}><PackageIcon />模组管理</button>
          <button type="button" disabled={!activeInstance || locked} onClick={() => setDialog("downloads")}><DownloadIcon />下载资源</button>
        </nav>
        <button type="button" title={!working && !derived.javaAvailable && tauriRuntime ? "检查 Java 环境" :
          !working && missingName ? "选择账户" : "查看下载与任务"} onClick={() => {
            if (!working && !derived.javaAvailable && tauriRuntime) onNavigate("settings", "environment");
            else if (!working && missingName) onNavigate("account");
            else onNavigate("activity");
          }}>
          {ready ? <CheckIcon /> : <InfoIcon />}<span role="status">{statusLabel()}</span>
        </button>
      </footer>

      {dialog === "bind" && (
        <AddAccountDialog forCheckIn controller={controller} book={book}
          onSelect={() => setHomeRefresh(value => value + 1)} onClose={() => setDialog(null)} />
      )}
      <Suspense fallback={<div role="status" className="loading-state">正在加载实例工具…</div>}>
        {dialog === "manage" && activeInstance && (
          <InstanceSettingsDialog key={activeInstance.id} controller={controller} instance={activeInstance}
            cover={cover} onClose={() => setDialog(null)} />
        )}
        {(dialog === "mods" || dialog === "downloads") && activeInstance && (
          <InstanceModsDialog downloads={dialog === "downloads"} instance={activeInstance} open onClose={() => setDialog(null)} />
        )}
      </Suspense>
      <Modal open={dialog === "switch"} onClose={() => setDialog(null)} title="切换实例" size="small"
        footer={<>
          {activeInstance && <button type="button" className="text-button" onClick={() => setDialog("cover")}>编辑当前首页</button>}
          <button type="button" className="button" onClick={() => onNavigate("instances")}>实例列表</button>
        </>}>
        {instances.length === 0 && <p>还没有实例，可以从整合包创建。</p>}
        {dialog === "switch" && instances.map((instance) => (
          <button type="button" className="switch-choice" key={instance.id} disabled={locked}
            aria-current={instance.id === activeInstance?.id ? "true" : undefined} onClick={() => switchTo(instance.id)}>
            {instance.id === activeInstance.id ? <CoverThumbnail cover={cover} /> : <InstanceThumbnail id={instance.id} />}
            <span>{instance.name}<small>{instance.minecraftVersion} · {instance.loader ? LOADER_LABELS[instance.loader.kind] : "Vanilla"}</small></span>
            {instance.id === activeInstance?.id && <CheckIcon />}
          </button>
        ))}
      </Modal>
      {dialog === "cover" && activeInstance && <PostcardEditor instance={activeInstance}
        accounts={[{ id: accountId ?? "local", name: settings.username.trim() || "当前玩家" }]}
        onClose={() => setDialog(null)} />}
      <Modal open={dialog === "details"} onClose={() => setDialog(null)} title="服务器与运行环境" description={name}
        footer={<button type="button" className="button" onClick={() => onNavigate("settings", "environment")}>运行环境设置</button>}>
        <ServerBinding controller={controller} />
        {announcement && <Notice tone="info" title={"服务器公告 · " + new Date(announcement.updatedAt * 1000).toLocaleString("zh-CN")}>
          <span style={{ whiteSpace: "pre-wrap", overflowWrap: "anywhere" }}>{announcement.text}</span>
        </Notice>}
        {!hasServer ? (
          <Notice tone="info" title="当前是单人游戏实例">
            启动后将进入 Minecraft 主界面。
          </Notice>
        ) : offline ? <Notice tone="warning" title="服务器离线">{serverStatus.error}</Notice> : serverStatus.data && (
          <div className="server-description">
            {serverStatus.data.favicon && <img src={serverStatus.data.favicon} alt="" />}
            <p>{serverStatus.data.motd || "暂无服务器简介"}</p>
          </div>
        )}
        {manifest?.insecureTransport && <HttpSourceNotice />}
        <KeyValueList items={[
          ...(hasServer ? [
            { label: "服务器状态", value: offline ? "未能连接" : serverStatus.phase === "loading" ? "查询中" : stats ? "在线" : "等待查询" },
            { label: "在线人数", value: !offline && stats ? `${stats.onlinePlayers} / ${stats.maxPlayers} · ${stats.latencyMs} ms` : "—" },
            { label: "最近查询", value: serverStatus.checkedAt ? new Date(serverStatus.checkedAt).toLocaleTimeString("zh-CN") : "—" },
            { label: "服务器版本", value: offline ? "—" : serverStatus.data?.versionName ?? "—" },
          ] : []),
          { label: "启动行为", value: autoJoin === false ? "进入主界面" : "自动进入服务器" },
          { label: "游戏窗口", value: controller.launchPreferences.fullscreen ? "全屏启动" : [controller.launchPreferences.width, controller.launchPreferences.height].join(" × ") },
          { label: "运行内存", value: `${controller.launchPreferences.memoryMode === "auto" ? "自动" : "手动"} · ${formatMemoryMb(memory)}` },
          { label: "Java", value: status?.javaVersion ?? status?.javaPath ?? "—", title: status?.javaPath ?? undefined },
          { label: "实例目录", value: activeInstance?.gameRoot ?? status?.dataRoot ?? "—" },
          { label: "共享文件", value: status?.installRoot ?? "—" },
          { label: "进程", value: pid ? `PID ${pid}` : "尚未启动" },
        ]} />
      </Modal>
    </div>
  );
}
