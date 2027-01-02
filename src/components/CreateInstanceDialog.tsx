import { ServerPackConnection } from "../components/ServerPackConnection";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  getInstances,
  getSystemMemory,
  getLoaderVersions,
  getJavaMatch,
  getMinecraftVersionJavaMajor,
  getMinecraftVersionCatalog,
  type CreateInstanceRequest,
  type JavaMatchStatus,
  type LoaderKind,
  type LoaderVersionEntry,
  type MinecraftVersionCatalog,
  type PackInspection,
} from "../api";
import type { LauncherController } from "../hooks/useLauncherState";
import { isolationLabels as ISOLATION_LABELS } from "../lib/instancePreferences";
import { usePackSource } from "../hooks/usePackSource";
import { errorMessage, formatBytes, LOADER_LABELS } from "../lib/format";
import { taskPhaseLabel, taskProgress, taskSpeed } from "../lib/tasks";
import { DownloadIcon, PackageIcon, RefreshIcon, RotateIcon, ServerIcon, Spinner } from "./Icons";
import { InstanceTileIcon, type InstanceTile } from "./InstanceTileIcon";
import {
  EmptyState,
  Field,
  Modal,
  Notice,
  ProgressBar,
  StatusBadge,
} from "./Primitives";
import { PackInspectionPanel } from "./PackInspectionPanel";
import { PackCatalog } from "./PackCatalog";
import { PackError, PendingPackFiles } from "./PackError";

type Source = "download" | "pack" | "server";
type IsolationMode = "shared" | "modded" | "full";

const SOURCES: Array<{
  id: Source;
  label: string;
  hint: string;
  icon: typeof DownloadIcon;
}> = [
  { id: "download", label: "下载游戏", hint: "选择版本与加载器", icon: DownloadIcon },
  { id: "pack", label: "导入整合包", hint: "在线搜索 / 本地文件", icon: PackageIcon },
  { id: "server", label: "从服务器获取", hint: "Moss Server CLI", icon: ServerIcon },
];

const LOADERS = ["forge", "neoForge", "fabric", "quilt"] as const;
const VERSION_CATEGORIES = {
  release: "正式版", snapshot: "快照与预发布", old_beta: "历史 Beta",
  old_alpha: "历史 Alpha", installed: "已安装", all: "全部",
};
const VERSION_PAGE = 120;
function isLoader(id: InstanceTile): id is typeof LOADERS[number] {
  return LOADERS.some((kind) => kind === id);
}

export function CreateInstanceDialog({
  open,
  onClose,
  controller,
}: {
  open: boolean;
  onClose: () => void;
  controller: LauncherController;
}) {
  const {
    tauriRuntime,
    status,
    instanceBusy,
    instanceError,
    clearInstanceError,
    handleCreateGameInstance,
    handleInstallPackInstance,
    handleInstallJava,
    activeTask,
    cancelActiveTask,
  } = controller;

  const [source, setSource] = useState<Source>("download");
  const [name, setName] = useState("");
  const [server, setServer] = useState("");
  const [autoJoin, setAutoJoin] = useState(false);
  const [isolation, setIsolation] = useState<IsolationMode>("modded");
  const [catalog, setCatalog] = useState<MinecraftVersionCatalog | null>(null);
  const [catalogBusy, setCatalogBusy] = useState(false);
  const catalogRequest = useRef(0);
  const [catalogError, setCatalogError] = useState<string | null>(null);
  const [versionFilter, setVersionFilter] = useState("");
  const [versionCategory, setVersionCategory] = useState<keyof typeof VERSION_CATEGORIES>("release");
  const [versionLimit, setVersionLimit] = useState(VERSION_PAGE);
  const [minecraftVersion, setMinecraftVersion] = useState("");
  const [loaderKind, setLoaderKind] = useState<LoaderKind>("vanilla");
  const [panel, setPanel] = useState<InstanceTile | null>("game");
  const [customName, setCustomName] = useState<string | null>(null);
  const [loaderRevision, setLoaderRevision] = useState(0);
  const [loaderVersions, setLoaderVersions] = useState<LoaderVersionEntry[]>([]);
  const [loaderBusy, setLoaderBusy] = useState(false);
  const [loaderError, setLoaderError] = useState<string | null>(null);
  const [loaderVersion, setLoaderVersion] = useState("");
  const [localError, setLocalError] = useState<string | null>(null);
  const [javaMajor, setJavaMajor] = useState<number | null>(null);
  const [javaMetadataBusy, setJavaMetadataBusy] = useState(false);
  const [javaMajorFor, setJavaMajorFor] = useState<string | null>(null);
  const [javaCheck, setJavaCheck] = useState<JavaMatchStatus | null>(null);
  const [javaCheckBusy, setJavaCheckBusy] = useState(false);
  const [javaCheckError, setJavaCheckError] = useState<string | null>(null);
  const [javaProbeRevision, setJavaProbeRevision] = useState(0);

  const [online, setOnline] = useState(false);
  const [fetchingPack, setFetchingPack] = useState(false);
  const [memoryMb, setMemoryMb] = useState<number>();
  const [packHint, setPackHint] = useState<{java:string; ram?:number; capped?:boolean}>({java:"正在检测 Java…"});
  const lastPackName=useRef("");
  const locked = instanceBusy;
  const pendingNotice = useRef<HTMLDivElement>(null);
  const waitingFor = activeTask?.pendingFiles?.length ? activeTask.id : undefined;
  useEffect(() => {
    if (open && waitingFor) pendingNotice.current?.scrollIntoView({ block: "nearest" });
  }, [open, waitingFor]);
  const [savingName, setSavingName] = useState(false);
  const [installTarget, setInstallTarget] = useState<{ id: string; name: string; draft: string } | null>(null);
  const renameTaskId = open && locked && source === "download" && controller.derived.canRenameDuringInstall
    ? activeTask?.id : null;

  useEffect(() => {
    setInstallTarget(null);
    if (!renameTaskId) return;
    let stale = false;
    // Creation activates the new instance before downloading its assets.
    void getInstances().then((list) => {
      const target = list.instances.find((item) => item.id === list.activeId);
      if (!stale && target) setInstallTarget({ id: target.id, name: target.name, draft: target.name });
    }).catch((error) => {
      if (!stale) setLocalError(errorMessage(error));
    });
    return () => { stale = true; };
  }, [renameTaskId]);

  const saveInstallName = async () => {
    const next = installTarget?.draft.trim();
    if (!renameTaskId || !installTarget || savingName || !next) return;
    setSavingName(true);
    try {
      if (await controller.handleRenameInstance(installTarget.id, next)) {
        setInstallTarget({ id: installTarget.id, name: next, draft: next });
        setCustomName(next);
      }
    } finally {
      setSavingName(false);
    }
  };
  const packSource = usePackSource({
    playerName: controller.accountStatus.profile?.name || controller.settings.username,
    refreshAccounts: controller.refreshServerAccounts,
    tauriRuntime,
    locked,
    discoveryScope: open ? source : "closed",
    onSelected: (inspection: PackInspection) => {
      const previous = lastPackName.current;
      const suggested = Array.from(inspection.name).slice(0,40).join("");
      lastPackName.current = suggested;
      setName((current) => !current.trim() || current === previous ? suggested : current);
      setOnline(false);
      setMemoryMb(undefined);
      setLocalError(null);
      clearInstanceError();
      setServer(inspection.server?.trim() || "");
      setAutoJoin(
        Boolean(inspection.server?.trim()) && inspection.autoJoin,
      );
    },
  });
  const selectedPack = packSource.selectedPack;
  useEffect(() => {
    if (!open || !tauriRuntime || !selectedPack) return;
    let stale = false;
    setPackHint({java:"正在检测 Java…"});
    const info = selectedPack.inspection;
    const requested = info.recommendedMemoryMb || (Math.max(info.clientFileCount, info.packageCount) >= 150 ? 8192 :
      Math.max(info.clientFileCount, info.packageCount) >= 60 || info.overrideCount >= 2000 ? 6144 : 4096);
    void getSystemMemory().then(m => {
      const safe = Math.min(16384, Math.floor(m.totalMb / 2 / 256) * 256, Math.floor(m.availableMb * 0.8 / 256) * 256);
      if (!stale && safe >= 1024) setPackHint(h => ({...h, ram:Math.min(requested,safe),capped:requested>safe}));
    }).catch(() => undefined);
    const detect = async () => {
      const major = info.gameVersion && await getMinecraftVersionJavaMajor(info.gameVersion);
      if (!major) return "首次准备游戏时再检测 Java";
      const match = await getJavaMatch(major);
      return "Java " + major + (match.found ? " 已匹配" : " 未找到，请在启动前准备");
    };
    void detect().catch(() => "首次准备游戏时再检测 Java").then(java => {
      if (!stale) setPackHint(h => ({ ...h, java }));
    });
    return () => { stale = true; };
  }, [selectedPack, open, tauriRuntime]);
  const effectiveServer = server.trim();
  const effectiveAutoJoin = Boolean(effectiveServer) && autoJoin;

  const loadCatalog = useCallback(async (refresh: boolean) => {
    if (!tauriRuntime) {
      return;
    }
    const request = ++catalogRequest.current;
    setCatalogBusy(true);
    setCatalogError(null);
    try {
      const next = await getMinecraftVersionCatalog(refresh);
      if (request !== catalogRequest.current) return;
      setCatalog(next);
      setMinecraftVersion((current) =>
        next.versions.some((version) => version.id === current) ? current : "",
      );
    } catch (reason) {
      if (request === catalogRequest.current) setCatalogError(errorMessage(reason));
    } finally {
      if (request === catalogRequest.current) setCatalogBusy(false);
    }
  }, [tauriRuntime]);

  useEffect(() => {
    if (!open || source !== "download" || !tauriRuntime) {
      setCatalog(null);
      setPanel("game");
      setMinecraftVersion("");
      setLoaderKind("vanilla");
      setCustomName(null);
      setVersionFilter("");
      setVersionCategory("release");
      setVersionLimit(VERSION_PAGE);
      return;
    }
    void loadCatalog(false);
    return () => { catalogRequest.current += 1; };
  }, [loadCatalog, open, source, tauriRuntime]);

  useEffect(() => {
    if (!open) {
      return;
    }
    setLocalError(null);
    clearInstanceError();
  }, [clearInstanceError, open]);

  useEffect(() => {
    if (
      !open ||
      source !== "download" ||
      !tauriRuntime ||
      loaderKind === "vanilla" ||
      !minecraftVersion
    ) {
      setLoaderVersions([]);
      setLoaderBusy(false);
      setLoaderVersion("");
      setLoaderError(null);
      return;
    }

    let cancelled = false;
    setLoaderBusy(true);
    setLoaderError(null);
    setLoaderVersions([]);
    setLoaderVersion("");
    getLoaderVersions(loaderKind, minecraftVersion)
      .then((versions) => {
        if (cancelled) {
          return;
        }
        setLoaderVersions(versions);
        const recommended =
          versions.find((version) => version.recommended && version.stable) ??
          versions.find((version) => version.stable) ??
          versions[0];
        setLoaderVersion(recommended?.version ?? "");
        if (versions.length === 0) {
          setLoaderError(
            `${LOADER_LABELS[loaderKind]} 没有发布与 Minecraft ${minecraftVersion} 兼容的版本`,
          );
        }
      })
      .catch((reason) => {
        if (!cancelled) {
          setLoaderError(errorMessage(reason));
        }
      })
      .finally(() => {
        if (!cancelled) {
          setLoaderBusy(false);
        }
      });

    return () => {
      cancelled = true;
    };
  }, [loaderKind, minecraftVersion, open, source, tauriRuntime, loaderRevision]);

  useEffect(() => {
    if (!open || !tauriRuntime || !minecraftVersion || !catalog) {
      setJavaMetadataBusy(false);
      setJavaMajor(null);
      setJavaMajorFor(null);
      return;
    }
    let cancelled = false;
    setJavaMajorFor(minecraftVersion);
    setJavaMajor(null);
    const selected = catalog?.versions.find(
      (version) => version.id === minecraftVersion,
    );
    if (selected?.javaMajor != null) {
      setJavaMetadataBusy(false);
      setJavaMajor(selected.javaMajor);
      return;
    }
    setJavaMetadataBusy(true);
    getMinecraftVersionJavaMajor(minecraftVersion)
      .then((major) => {
        if (!cancelled) {
          setJavaMajor(major);
        }
      })
      .catch(() => {
        if (!cancelled) {
          setJavaMajor(null);
        }
      })
      .finally(() => { if (!cancelled) setJavaMetadataBusy(false); });
    return () => {
      cancelled = true;
    };
  }, [catalog, minecraftVersion, open, tauriRuntime]);

  useEffect(() => {
    if (!open || !tauriRuntime || javaMajor == null) {
      setJavaCheck(null);
      setJavaCheckError(null);
      setJavaCheckBusy(false);
      return;
    }
    let cancelled = false;
    setJavaCheckBusy(true);
    setJavaCheck(null);
    setJavaCheckError(null);
    getJavaMatch(javaMajor)
      .then((match) => {
        if (!cancelled) {
          setJavaCheck(match);
        }
      })
      .catch((reason) => {
        if (!cancelled) {
          setJavaCheckError(errorMessage(reason));
        }
      })
      .finally(() => {
        if (!cancelled) {
          setJavaCheckBusy(false);
        }
      });
    return () => {
      cancelled = true;
    };
  }, [javaMajor, javaProbeRevision, open, tauriRuntime]);

  const filteredVersions = useMemo(() => {
    const filter = versionFilter.trim().toLowerCase();
    return (catalog?.versions ?? [])
      .filter(
        (version) =>
          versionCategory === "all" ||
          version.versionType === versionCategory ||
          (versionCategory === "installed" && version.installed),
      )
      .filter(
        (version) => !filter || version.id.toLowerCase().includes(filter),
      );
  }, [catalog, versionCategory, versionFilter]);
  const visibleVersions = filteredVersions.slice(0, versionLimit);

  const javaRequirementKnown =
    Boolean(minecraftVersion) &&
    javaMajorFor === minecraftVersion &&
    javaMajor != null;
  const currentJavaCheck =
    javaRequirementKnown && javaCheck?.requiredMajor === javaMajor
      ? javaCheck
      : null;
  const javaReady = Boolean(currentJavaCheck?.found);
  const autoJava = (loaderKind === "forge" || loaderKind === "neoForge") &&
    status?.javaInstallSupported && javaMajor != null && javaMajor >= 8 && javaMajor <= 25;
  const packInstallable =
    Boolean(selectedPack) &&
    (selectedPack?.inspection.installSupported ?? false);
  const sourceError = localError ?? packSource.error ?? instanceError;
  const recommendedLoader = loaderVersions.find((version) => version.recommended && version.stable)
    ?? loaderVersions.find((version) => version.stable);
  const selectedLoader = loaderVersions.find((entry) => entry.version === loaderVersion);
  const defaultName = minecraftVersion + (loaderKind === "vanilla" ? "" : "-" + LOADER_LABELS[loaderKind]);
  const choosingGame = source === "download" && panel === "game";
  const progress = activeTask ? taskProgress(activeTask) : null;
  const tiles: Array<{ id: InstanceTile; title: string; detail: string }> = [
    ...LOADERS.map((id) => ({
      id, title: LOADER_LABELS[id],
      detail: id !== loaderKind ? (loaderKind === "vanilla" ? "不安装" : "与 " + LOADER_LABELS[loaderKind] + " 不兼容") : loaderBusy ? "加载中…" : loaderVersion || "暂无兼容版本",
    })),
    { id: "game", title: "Minecraft", detail: catalogBusy ? "读取版本中…" : catalog ? minecraftVersion : "选择版本" },
    { id: "java", title: "Java", detail: javaMetadataBusy || javaCheckBusy ? "检测中…" : javaMajor ? javaMajor + (javaReady ? " · 已匹配" : " · 待配置") : "自动检测" },
    { id: "isolation", title: "实例隔离", detail: ISOLATION_LABELS[isolation].label },
    { id: "server", title: "服务器", detail: effectiveServer || "单人游戏" },
  ];
  function openTile(id: InstanceTile) {
    if (isLoader(id) && loaderKind !== id) {
      setLoaderVersions([]);
      setLoaderVersion("");
      setLoaderError(null);
      setLoaderBusy(true);
      setLoaderKind(id);
    }
    setPanel(id);
  }
  function removeLoader() {
    setLoaderKind("vanilla");
    setLoaderVersion("");
    setLoaderError(null);
    setPanel(null);
  }

  const runtimePanel = selectedPack && (
              <div className="pack-runtime">
                <strong>{packHint.java}</strong>
                {selectedPack.inspection.recommendedMemoryMb && <span>作者建议 {selectedPack.inspection.recommendedMemoryMb} MB</span>}
                {packHint.ram && <label className="checkbox">
                  <input type="checkbox" disabled={locked} checked={memoryMb != null} onChange={e => setMemoryMb(e.target.checked ? packHint.ram : undefined)}/>
                  此实例使用 {packHint.ram} MB{packHint.capped ? "（按本机可用内存下调）" : ""}，不勾选沿用全局设置
                </label>}
                <small>{(packHint.capped || (packHint.ram || 0) >= 6144) ? "建议先用较低视距，确认能进入世界后再开启光影。" : "建议首次启动保留原包画质，按实测帧率调整。"}</small>
              </div>
  );

  const close = () => {
    if (!locked && !fetchingPack) {
      onClose();
    }
  };

  const submitDownload = async () => {
    if (!minecraftVersion) {
      setLocalError("请选择 Minecraft 版本");
      return;
    }
    if (loaderKind !== "vanilla" && !loaderVersion) {
      setLocalError("请选择兼容的加载器版本");
      return;
    }
    const request: CreateInstanceRequest = {
      name: customName?.trim() || defaultName,
      server: effectiveServer,
      autoJoin: effectiveAutoJoin,
      minecraftVersion,
      loader:
        loaderKind === "vanilla"
          ? null
          : { kind: loaderKind, version: loaderVersion },
      isolation,
      memoryMb: 4096,
    };
    setLocalError(null);
    const next = await handleCreateGameInstance(request);
    if (next) {
      setName("");
      setServer("");
      onClose();
    }
  };

  const submitPack = async () => {
    if (!selectedPack) {
      setLocalError("请选择整合包文件");
      return;
    }
    if (!name.trim()) {
      setLocalError("请填写实例名称");
      return;
    }
    if (!selectedPack.inspection.installSupported) {
      setLocalError(
        selectedPack.inspection.installBlockedReason ??
          "当前整合包仅支持识别，暂不支持安装",
      );
      return;
    }
    setLocalError(null);
    const ok = await handleInstallPackInstance(
      {
        name: name.trim(),
        server: effectiveServer,
        autoJoin: effectiveAutoJoin,
        packPath: selectedPack.path,
        memoryMb,
        ownerId: selectedPack.ownerId,
      },
      selectedPack.inspection.loader?.kind ?? null,
    );
    if (ok) {
      setName("");
      setServer("");
      packSource.clearSelectedPack();
      onClose();
    }
  };

  const canSubmit =
    !locked && !fetchingPack && !packSource.busy &&
    tauriRuntime &&
    (source === "download"
      ? Boolean(catalog && minecraftVersion) && !catalogBusy && !choosingGame &&
        (loaderKind === "vanilla" || (!loaderBusy && !loaderError && loaderVersions.length > 0)) &&
        (loaderKind === "vanilla" || Boolean(loaderVersion))
      : Boolean(selectedPack) && Boolean(name.trim()) && packInstallable);

  return (
    <Modal
      open={open}
      onClose={close}
      title={source !== "download" ? "新建实例" : choosingGame ? "选择 Minecraft 版本" : "安装新游戏 · " + minecraftVersion}
      size="large"
      closeLabel="取消新建实例"
      dirty={!!(name.trim() || server.trim() || customName?.trim()) && !installTarget}
      closeDisabled={locked || fetchingPack}
      footer={
        <>
          {locked && activeTask && progress && (
            <div className="install-meter" role="status">
              <div>
                <strong>{activeTask.status === "cancelling" ? "正在取消，等待清理" : taskPhaseLabel(activeTask.phase)}</strong>
                <span>{progress.detail} {progress.value != null ? " · " + Math.floor(progress.value) + "%" : ""}</span>
                <span>{taskSpeed(activeTask)}</span>
              </div>
              <ProgressBar value={progress.value} label="当前阶段进度" />
            </div>
          )}
          <button
            className="button button-secondary"
            type="button"
            disabled={fetchingPack || locked && (!activeTask || activeTask.status === "cancelling")}
            onClick={() => locked ? void cancelActiveTask() : close()}
          >
            {locked ? "取消任务" : "取消"}
          </button>
          {!choosingGame && !(online && source === "pack") && !locked && <button
            className="button button-primary"
            type="button"
            disabled={!canSubmit}
            onClick={() =>
              void (source === "download" ? submitDownload() : submitPack())
            }
          >
            <DownloadIcon />
            创建并安装
          </button>}
        </>
      }
    >
      {!tauriRuntime ? (
        <Notice tone="info" title="浏览器预览模式">
          版本下载、加载器安装和整合包导入需要在桌面应用中完成。
        </Notice>
      ) : null}

      <div className="source-tabs" role="tablist" aria-label="实例来源">
        {SOURCES.map(({ id, label, hint, icon: Icon }) => (
          <button
            key={id}
            type="button"
            role="tab"
            aria-selected={source === id}
            className={`source-tab${source === id ? " is-active" : ""}`}
            disabled={locked || fetchingPack || packSource.busy}
            onClick={() => {
              setSource(id);
              setLocalError(null);
            }}
          >
            <Icon />
            <span>
              <strong>{label}</strong>
              <small>{hint}</small>
            </span>
          </button>
        ))}
      </div>

      {source === "download" ? (
        <div className="instance-builder">
          {!choosingGame && <div className="instance-name-strip">
            <label htmlFor="new-game-name">游戏实例名称</label>
            <input id="new-game-name" value={renameTaskId && installTarget ? installTarget.draft : customName ?? defaultName} maxLength={40} autoComplete="off"
              placeholder={defaultName || "自动命名"} disabled={savingName || (locked && !(renameTaskId && installTarget))}
              onChange={(event) => {
                if (renameTaskId && installTarget) setInstallTarget({ ...installTarget, draft: event.target.value });
                else setCustomName(event.target.value);
              }} />
            {renameTaskId && installTarget ? (
              <button type="button" className="save-install-name"
                disabled={savingName || !installTarget.draft.trim() || installTarget.draft.trim() === installTarget.name}
                onClick={() => void saveInstallName()}>
                {savingName ? "保存中…" : installTarget.draft.trim() === installTarget.name ? "已保存" : "保存名称"}
              </button>
            ) : <>
            <button type="button" aria-label="清空名称" title="清空名称" disabled={locked} onClick={() => { setCustomName(""); document.getElementById("new-game-name")?.focus(); }}>×</button>
            <button type="button" aria-label="恢复自动命名" title="恢复自动命名" disabled={locked || customName === null} onClick={() => setCustomName(null)}><RotateIcon /></button>
            </>}
          </div>}
          {!panel ? (
            <div className="instance-tiles">
              {tiles.map(({ id, title, detail }) => (
                <button type="button" key={id} className="instance-tile"
                  data-selected={id === loaderKind}
                  disabled={locked || (isLoader(id) && (!catalog || catalogBusy || (loaderKind !== "vanilla" && loaderKind !== id)))}
                  onClick={() => openTile(id)}>
                  <InstanceTileIcon tile={id} />
                  <strong>{title}</strong>
                  <span>{detail}</span>
                  <i aria-hidden="true">{id === loaderKind ? "✓" : isLoader(id) && loaderKind !== "vanilla" ? "" : "→"}</i>
                </button>
              ))}
            </div>
          ) : (
            <section className="tile-settings">
              {(!choosingGame || minecraftVersion) && <header>
                <button type="button" className="button button-secondary button-compact" disabled={locked} onClick={() => setPanel(null)}>← 返回</button>
                <strong>{tiles.find((tile) => tile.id === panel)?.title}</strong>
                {isLoader(panel) && (
                  <button className="text-button" type="button" disabled={locked} onClick={removeLoader}>不安装加载器</button>
                )}
              </header>}
              {panel === "game" && (
                <div className="version-picker">
                  <div className="version-picker-head">
                    <div>
                      <strong>Minecraft 版本</strong>
                      <span>
                        {catalog
                          ? `${catalog.mirror ? "BMCLAPI 国内镜像" : "Mojang 官方源"}${catalog.stale ? " · 刷新失败，使用缓存" : ""} · ${catalog.versions.length} 个版本`
                          : catalogError ? "读取失败，可在设置 → 下载设置中切换下载源" : "正在读取版本清单"}
                      </span>
                    </div>
                    <button
                      className="button button-secondary button-compact"
                      type="button"
                      disabled={catalogBusy || locked}
                      onClick={() => void loadCatalog(true)}
                    >
                      {catalogBusy ? <Spinner /> : <RefreshIcon />}
                      {catalogError ? "重试" : "刷新"}
                    </button>
                  </div>
                  <div className="version-picker-controls">
                    <input
                      type="search"
                      value={versionFilter}
                      placeholder="搜索版本，例如 1.21"
                      disabled={locked}
                      onChange={(event) => { setVersionFilter(event.target.value); setVersionLimit(VERSION_PAGE); }}
                    />
                    <select aria-label="版本类别" value={versionCategory} disabled={locked}
                      onChange={(event) => {
                        setVersionCategory(event.target.value as typeof versionCategory);
                        setVersionLimit(VERSION_PAGE);
                      }}>
                      {Object.entries(VERSION_CATEGORIES).map(([id, label]) =>
                        <option key={id} value={id}>{label}</option>)}
                    </select>
                  </div>
                  {catalogError ? (
                    <Notice tone="danger" title="版本清单读取失败">
                      {catalogError}
                    </Notice>
                  ) : null}
                  <div className="version-options" role="listbox" aria-label="Minecraft 版本" key={versionCategory + ":" + versionFilter}>
                    {visibleVersions.map((version) => (
                      <button
                        key={version.id}
                        type="button"
                        role="option"
                        aria-selected={version.id === minecraftVersion}
                        className={`version-option${version.id === minecraftVersion ? " is-selected" : ""}`}
                        disabled={locked}
                        onClick={() => {
                          if (version.id !== minecraftVersion) removeLoader();
                          setMinecraftVersion(version.id);
                          setPanel(null);
                        }}
                      >
                        <span>
                          <strong>{version.id}</strong>
                          <small>
                            {VERSION_CATEGORIES[version.versionType as keyof typeof VERSION_CATEGORIES] ?? version.versionType}
                            {version.id === catalog?.latestRelease ? " · 最新稳定" : ""}
                            {version.javaMajor ? ` · Java ${version.javaMajor}` : ""}
                            {version.releaseTime
                              ? ` · ${version.releaseTime.slice(0, 10)}`
                              : ""}
                          </small>
                        </span>
                        {version.installed ? (
                          <StatusBadge tone="success" label="已安装" />
                        ) : null}
                      </button>
                    ))}
                    {!catalogBusy && !catalogError && visibleVersions.length === 0 ? (
                      <p className="muted-note">没有匹配的版本。</p>
                    ) : null}
                  </div>
                  {filteredVersions.length > visibleVersions.length && (
                    <button type="button" className="text-button" disabled={locked || catalogBusy}
                      onClick={() => setVersionLimit(n => n + VERSION_PAGE)}>
                      加载更多版本 · 已显示 {visibleVersions.length} / {filteredVersions.length}
                    </button>
                  )}
                </div>
              )}
              {panel === "server" && (
                <>
                  <Field
                    label="服务器地址（可选）"
                    hint="留空则创建完全独立的单人游戏实例"
                  >
                    <input
                      type="text"
                      value={server}
                      maxLength={255}
                      placeholder="play.example.com:25565"
                      autoComplete="off"
                      disabled={locked}
                      onChange={(event) => setServer(event.target.value)}
                    />
                  </Field>

                  {effectiveServer ? (
                    <label className="checkbox">
                      <input
                        type="checkbox"
                        checked={autoJoin}
                        disabled={locked}
                        onChange={(event) => setAutoJoin(event.target.checked)}
                      />
                      <span>启动后自动加入服务器；关闭后仍保留服务器绑定</span>
                    </label>
                  ) : null}
                </>
              )}
              {panel === "isolation" && (
                <Field label="隔离模式">
                  <select
                    value={isolation}
                    disabled={locked}
                    onChange={(event) =>
                      setIsolation(
                        event.target.value as IsolationMode,
                      )
                    }
                  >
                    {(Object.keys(ISOLATION_LABELS) as Array<keyof typeof ISOLATION_LABELS>).map(
                      (key) => (
                        <option key={key} value={key}>
                          {ISOLATION_LABELS[key].label} — {ISOLATION_LABELS[key].hint}
                        </option>
                      ),
                    )}
                  </select>
                </Field>
              )}
              {isLoader(panel) && (
                <>
                  {loaderBusy ? <span role="status"><Spinner /> 正在获取兼容版本</span> : null}
                  {loaderError ? (
                    <Notice tone="warning" title="无法选择此加载器" action={<button type="button" className="text-button" onClick={() => setLoaderRevision((value) => value + 1)}>重试</button>}>
                      {loaderError}
                    </Notice>
                  ) : null}
                  {loaderVersions.length > 0 && (
                    <>
                      <div className="tile-version-hint">
                        Minecraft {minecraftVersion} · {loaderVersions.length} 个兼容版本
                        {!recommendedLoader && " · 仅有测试版"}
                      </div>
                      <div className="version-options" aria-label="兼容的加载器版本">
                        {loaderVersions.map((entry) => (
                          <button key={entry.version} type="button" disabled={locked}
                            aria-pressed={entry.version === loaderVersion}
                            className={entry.version === loaderVersion ? "version-option is-selected" : "version-option"}
                            onClick={() => { setLoaderVersion(entry.version); setPanel(null); }}>
                            <span><strong>{entry.version}</strong><small>{!entry.stable ? "测试版" : recommendedLoader === entry ? "推荐稳定版" : "稳定版"}</small></span>
                          </button>
                        ))}
                      </div>
                    </>
                  )}
                </>
              )}
              {panel === "java" && (
                <>
                  {catalog && minecraftVersion ? (
                    javaMetadataBusy ? (
                      <Notice tone="info" title="正在读取 Java 要求">正在检查 {minecraftVersion} 的版本信息。</Notice>
                    ) : !javaRequirementKnown ? (
                      <Notice tone="warning" title="Java 要求未确认">
                        无法读取 Minecraft {minecraftVersion} 的 Java 要求。请稍后重试，或在设置中手动配置兼容的 Java。
                      </Notice>
                    ) : javaCheckBusy ? (
                      <Notice tone="info" title={`正在检查 Java ${javaMajor}`}>
                        正在确认本机是否已有与目标版本匹配的 Java 运行时。
                      </Notice>
                    ) : javaCheckError ? (
                      <Notice tone="warning" title={`Java ${javaMajor} 检测失败`}>
                        {javaCheckError}。仍可手动配置 Java 路径后重试。
                      </Notice>
                    ) : javaReady ? (
                      <Notice tone="success" title={`已匹配 Java ${javaMajor}`}>
                        {currentJavaCheck?.version
                          ? `本机 Java ${currentJavaCheck.version} 与目标版本匹配。`
                          : "本机已有与目标版本匹配的 Java。"}
                        {currentJavaCheck?.path ? (
                          <span className="notice-detail">{currentJavaCheck.path}</span>
                        ) : null}
                      </Notice>
                    ) : (
                      <Notice tone="warning" title={`需要 Java ${javaMajor}`}>
                        {autoJava ? "安装游戏时将自动下载匹配的便携 Java，不会更改系统 Java。" : "本机未找到匹配的 Java，请先配置运行环境。"}
                      </Notice>
                    )
                  ) : null}
                  {javaMajor != null &&
                  javaRequirementKnown &&
                  !javaReady &&
                  !javaCheckBusy &&
                  !javaCheckError &&
                  status?.javaInstallSupported ? (
                    <button
                      type="button"
                      className="button button-secondary"
                      disabled={locked}
                      onClick={() => {
                        void (async () => {
                          if (await handleInstallJava(javaMajor)) {
                            setJavaProbeRevision((current) => current + 1);
                          }
                        })();
                      }}
                    >
                      下载便携 Java {javaMajor}
                    </button>
                  ) : null}
                </>
              )}
            </section>
          )}
          {!panel && catalogError && <Notice tone="danger" title="版本清单读取失败" action={<button type="button" className="text-button" onClick={() => void loadCatalog(true)}>重试</button>}>{catalogError}</Notice>}
          {!panel && loaderError && <Notice tone="warning" title="加载器不可用" action={<button className="text-button" type="button" onClick={removeLoader}>恢复原版</button>}>{loaderError}</Notice>}
          {!panel && catalog && !loaderError && (
            <div className="tile-summary">
              <span>{minecraftVersion} · {loaderKind === "vanilla" ? "原版" : LOADER_LABELS[loaderKind] + " " + loaderVersion}{selectedLoader && !selectedLoader.stable ? "（测试版）" : ""}</span>
              {loaderKind !== "vanilla" && <button className="text-button" type="button" disabled={locked} onClick={removeLoader}>恢复原版</button>}
              {javaRequirementKnown && !javaReady && !javaCheckBusy && <button className="text-button" type="button" disabled={locked} onClick={() => setPanel("java")}>{autoJava ? "随安装下载便携 Java" : "配置 Java"} {javaMajor}</button>}
            </div>
          )}
        </div>
      ) : null}


      {source === "pack" && <div className="pack-toolbar pack-source-switch" role="group" aria-label="整合包来源">
        <button className="text-button" type="button" disabled={locked || fetchingPack || packSource.busy} aria-pressed={!online} onClick={() => setOnline(false)}>本地文件</button>
        <button className="text-button" type="button" disabled={locked || fetchingPack || packSource.busy} aria-pressed={online} onClick={() => setOnline(true)}>在线整合包</button>
      </div>}
      {source === "pack" && online && <PackCatalog onSelect={packSource.inspectPath} onBusy={setFetchingPack} task={activeTask} cancel={() => void cancelActiveTask()}/>}
      {source === "pack" && !online ? (
        <div className="form-stack">
          <button
            className={`pack-dropzone${packSource.dragActive ? " is-dragging" : ""}`}
            type="button"
            disabled={!tauriRuntime || packSource.busy || locked}
            onClick={() => void packSource.chooseLocalPack()}
          >
            <span className="pack-dropzone-icon" aria-hidden="true">
              {packSource.inspectBusy ? <Spinner /> : <PackageIcon />}
            </span>
            <span className="pack-dropzone-copy">
              <strong>
                {packSource.inspectBusy
                  ? "正在识别整合包"
                  : selectedPack
                    ? "更换整合包"
                    : "拖入 .mrpack / .zip，或点击选择"}
              </strong>
              <small>只读取包体元数据，不执行包内程序</small>
            </span>
          </button>
          {selectedPack ? (
            <>
              <PackInspectionPanel inspection={selectedPack.inspection} compact />
              {runtimePanel}
              <PackDestinationFields
                name={name}
                setName={setName}
                server={server}
                setServer={setServer}
                autoJoin={autoJoin}
                setAutoJoin={setAutoJoin}
                embeddedServer={selectedPack.inspection.server}
                locked={locked}
              />
            </>
          ) : (
            <EmptyState
              title="尚未选择整合包"
              description="支持 Modrinth、CurseForge、MultiMC、Prism、HMCL 及完整实例 ZIP。"
              icon={<PackageIcon />}
            />
          )}
        </div>
      ) : null}

      {source === "server" ? (
        <div className="form-stack">
          <ServerPackConnection source={packSource} />
          {packSource.catalog?.packs.map((entry) => (
            <div className="server-pack-choice" key={entry.id}>
              <span>
                <strong>{entry.name}</strong>
                <small>
                  {entry.fileName} · {formatBytes(entry.size)}
                </small>
              </span>
              <button
                className="button button-secondary button-compact"
                type="button"
                disabled={packSource.busy || locked}
                onClick={() => void packSource.downloadCatalogEntry(entry)}
              >
                {packSource.downloadingId === entry.id ? (
                  <Spinner />
                ) : (
                  <DownloadIcon />
                )}
                下载并选择
              </button>
            </div>
          ))}
          {selectedPack ? (
            <>
              <PackInspectionPanel inspection={selectedPack.inspection} compact />
              {runtimePanel}
              <PackDestinationFields
                name={name}
                setName={setName}
                server={server}
                setServer={setServer}
                autoJoin={autoJoin}
                setAutoJoin={setAutoJoin}
                embeddedServer={selectedPack.inspection.server}
                locked={locked}
              />
            </>
          ) : (
            <EmptyState
              title="从服务器获取实例"
              description="首次连接会自动绑定账户。选择整合包后，游戏版本、加载器和进服地址会自动填好。"
              icon={<ServerIcon />}
            />
          )}
        </div>
      ) : null}

      {waitingFor && <div ref={pendingNotice}><PendingPackFiles task={activeTask} /></div>}
      {sourceError ? (
        <Notice tone="danger" title="操作失败" role="alert">
          <PackError message={sourceError} />
        </Notice>
      ) : null}

    </Modal>
  );
}

function PackDestinationFields({
  name,
  setName,
  server,
  setServer,
  autoJoin,
  setAutoJoin,
  embeddedServer,
  locked,
}: {
  name: string;
  setName: (value: string) => void;
  server: string;
  setServer: (value: string) => void;
  autoJoin: boolean;
  setAutoJoin: (value: boolean) => void;
  embeddedServer: string | null;
  locked: boolean;
}) {
  const effectiveServer = server.trim();
  return (
    <div className="form-stack">
      <div className="form-grid">
        <Field label="实例名称" hint="最多 40 个字符">
          <input
            type="text"
            value={name}
            maxLength={40}
            disabled={locked}
            onChange={(event) => setName(event.target.value)}
          />
        </Field>
        <Field
          label="服务器地址（可选）"
          hint={
            embeddedServer
              ? `整合包内置服务器：${embeddedServer}`
              : "留空则安装为单人游戏实例"
          }
        >
          <input
            type="text"
            value={server}
            maxLength={255}
            placeholder={embeddedServer ?? "play.example.com:25565"}
            disabled={locked}
              onChange={(event) => setServer(event.target.value)}
          />
        </Field>
      </div>
      {effectiveServer ? (
        <label className="checkbox">
          <input
            type="checkbox"
            checked={autoJoin}
            disabled={locked}
            onChange={(event) => setAutoJoin(event.target.checked)}
          />
          <span>启动后自动加入服务器</span>
        </label>
      ) : null}
    </div>
  );
}
