import { useCallback, useEffect, useMemo, useState } from "react";
import {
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
import { usePackSource } from "../hooks/usePackSource";
import { errorMessage, formatBytes, LOADER_LABELS } from "../lib/format";
import { taskPhaseLabel } from "../lib/tasks";
import { DownloadIcon, PackageIcon, RefreshIcon, ServerIcon, Spinner } from "./Icons";
import {
  EmptyState,
  Field,
  Modal,
  Notice,
  StatusBadge,
} from "./Primitives";
import { PackInspectionPanel } from "./PackInspectionPanel";

type Source = "download" | "pack" | "server";
type IsolationMode = "shared" | "modded" | "full";

const SOURCES: Array<{
  id: Source;
  label: string;
  hint: string;
  icon: typeof DownloadIcon;
}> = [
  { id: "download", label: "下载游戏", hint: "选择版本与加载器", icon: DownloadIcon },
  { id: "pack", label: "导入整合包", hint: "本地 .mrpack / .zip", icon: PackageIcon },
  { id: "server", label: "从服务器获取", hint: "Mossbridge Server CLI", icon: ServerIcon },
];

const LOADERS: LoaderKind[] = [
  "vanilla",
  "fabric",
  "forge",
  "neoForge",
  "quilt",
];

const ISOLATION_LABELS = {
  modded: {
    label: "标准隔离",
    hint: "独立保存模组、配置和存档，共享游戏运行库与资源。",
  },
  full: {
    label: "完全隔离",
    hint: "游戏数据与 versions、libraries、assets 全部位于实例目录。",
  },
  shared: {
    label: "共享目录",
    hint: "使用共享游戏根，可能影响默认实例；仅建议高级用户使用。",
  },
} as const;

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
  const [catalogError, setCatalogError] = useState<string | null>(null);
  const [versionFilter, setVersionFilter] = useState("");
  const [versionCategory, setVersionCategory] = useState<"release" | "preview" | "all">("release");
  const [minecraftVersion, setMinecraftVersion] = useState("");
  const [loaderKind, setLoaderKind] = useState<LoaderKind>("vanilla");
  const [loaderVersions, setLoaderVersions] = useState<LoaderVersionEntry[]>([]);
  const [loaderBusy, setLoaderBusy] = useState(false);
  const [loaderError, setLoaderError] = useState<string | null>(null);
  const [loaderVersion, setLoaderVersion] = useState("");
  const [localError, setLocalError] = useState<string | null>(null);
  const [javaMajor, setJavaMajor] = useState<number | null>(null);
  const [javaMajorFor, setJavaMajorFor] = useState<string | null>(null);
  const [javaCheck, setJavaCheck] = useState<JavaMatchStatus | null>(null);
  const [javaCheckBusy, setJavaCheckBusy] = useState(false);
  const [javaCheckError, setJavaCheckError] = useState<string | null>(null);
  const [javaProbeRevision, setJavaProbeRevision] = useState(0);

  const locked = instanceBusy;
  const packSource = usePackSource({
    tauriRuntime,
    locked,
    onSelected: (inspection: PackInspection) => {
      setName((current) => current.trim() || inspection.name);
      setServer((current) =>
        current.trim() || inspection.server?.trim() || "",
      );
      setAutoJoin(
        Boolean(inspection.server?.trim()) && inspection.autoJoin,
      );
    },
  });
  const selectedPack = packSource.selectedPack;
  const effectiveServer = server.trim();
  const effectiveAutoJoin = Boolean(effectiveServer) && autoJoin;

  const loadCatalog = useCallback(async (refresh: boolean) => {
    if (!tauriRuntime) {
      return;
    }
    setCatalogBusy(true);
    setCatalogError(null);
    try {
      const next = await getMinecraftVersionCatalog(refresh);
      setCatalog(next);
      setMinecraftVersion((current) => {
        if (current && next.versions.some((version) => version.id === current)) {
          return current;
        }
        return (
          next.versions.find((version) => version.id === next.latestRelease)?.id ??
          next.versions.find(
            (version) => version.versionType === "release" && version.installed,
          )?.id ??
          next.versions.find((version) => version.versionType === "release")
            ?.id ??
          next.versions[0]?.id ??
          ""
        );
      });
    } catch (reason) {
      setCatalogError(errorMessage(reason));
    } finally {
      setCatalogBusy(false);
    }
  }, [tauriRuntime]);

  useEffect(() => {
    if (open && !catalog && !catalogBusy && tauriRuntime) {
      void loadCatalog(false);
    }
  }, [catalog, catalogBusy, loadCatalog, open, tauriRuntime]);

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
      !tauriRuntime ||
      loaderKind === "vanilla" ||
      !minecraftVersion
    ) {
      setLoaderVersions([]);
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
  }, [loaderKind, minecraftVersion, open, tauriRuntime]);

  useEffect(() => {
    if (!open || !tauriRuntime || !minecraftVersion) {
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
      setJavaMajor(selected.javaMajor);
      return;
    }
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
      });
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

  const visibleVersions = useMemo(() => {
    const filter = versionFilter.trim().toLowerCase();
    return (catalog?.versions ?? [])
      .filter(
        (version) =>
          versionCategory === "all" ||
          (versionCategory === "release" && version.versionType === "release") ||
          (versionCategory === "preview" && version.versionType !== "release"),
      )
      .filter(
        (version) => !filter || version.id.toLowerCase().includes(filter),
      )
      .slice(0, 240);
  }, [catalog, versionCategory, versionFilter]);

  const javaRequirementKnown =
    Boolean(minecraftVersion) &&
    javaMajorFor === minecraftVersion &&
    javaMajor != null;
  const currentJavaCheck =
    javaRequirementKnown && javaCheck?.requiredMajor === javaMajor
      ? javaCheck
      : null;
  const javaReady = Boolean(currentJavaCheck?.found);
  const packInstallable =
    Boolean(selectedPack) &&
    (selectedPack?.inspection.installSupported ?? false);
  const sourceError = localError ?? packSource.error ?? instanceError;
  const recommendedLoader = loaderVersions.find((version) => version.recommended && version.stable)
    ?? loaderVersions.find((version) => version.stable);

  const close = () => {
    if (!locked) {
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
      name: name.trim() || `${minecraftVersion}${loaderKind === "vanilla" ? "" : ` ${LOADER_LABELS[loaderKind]}`}`,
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
    !locked &&
    tauriRuntime &&
    (source === "download"
      ? Boolean(minecraftVersion) &&
        (loaderKind === "vanilla" || loaderBusy || (!loaderError && loaderVersions.length > 0)) &&
        (loaderKind === "vanilla" || Boolean(loaderVersion))
      : Boolean(selectedPack) && Boolean(name.trim()) && packInstallable);

  return (
    <Modal
      open={open}
      onClose={close}
      title="新建实例"
      description="下载游戏、导入整合包或从服务器获取；创建后立即安装真实游戏文件。"
      size="large"
      closeLabel="取消新建实例"
      closeDisabled={locked}
      footer={
        <>
          <button
            className="button button-secondary"
            type="button"
            disabled={locked}
            onClick={close}
          >
            取消
          </button>
          <button
            className="button button-primary"
            type="button"
            disabled={!canSubmit}
            onClick={() =>
              void (source === "download" ? submitDownload() : submitPack())
            }
          >
            {locked ? (
              <>
                <Spinner />
                正在安装
              </>
            ) : (
              <>
                <DownloadIcon />
                创建并安装
              </>
            )}
          </button>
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
            disabled={locked}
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
        <div className="form-stack">
          <div className="form-grid">
          <Field label="实例名称" hint="留空时自动命名，最多 40 个字符">
              <input
                type="text"
                value={name}
                maxLength={40}
                placeholder={minecraftVersion ? `${minecraftVersion}${loaderKind === "vanilla" ? "" : ` ${LOADER_LABELS[loaderKind]}`}` : "例如：1.21.1 生存"}
                autoComplete="off"
                disabled={locked}
                onChange={(event) => setName(event.target.value)}
              />
            </Field>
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
          </div>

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

          <div className="version-picker">
            <div className="version-picker-head">
              <div>
                <strong>Minecraft 版本</strong>
                <span>
                  {catalog
                    ? `来自 ${catalog.stale ? "过期缓存" : "Mojang 版本清单"} · ${catalog.versions.length} 个版本`
                    : "正在读取版本清单"}
                </span>
              </div>
              <button
                className="button button-secondary button-compact"
                type="button"
                disabled={catalogBusy || locked}
                onClick={() => void loadCatalog(true)}
              >
                {catalogBusy ? <Spinner /> : <RefreshIcon />}
                刷新
              </button>
            </div>
            <div className="version-picker-controls">
              <input
                type="search"
                value={versionFilter}
                placeholder="搜索版本，例如 1.21"
                disabled={locked}
                onChange={(event) => setVersionFilter(event.target.value)}
              />
              <select aria-label="版本类别" value={versionCategory} disabled={locked}
                onChange={(event) => setVersionCategory(event.target.value as typeof versionCategory)}>
                <option value="release">正式版</option>
                <option value="preview">快照与 Beta / Alpha</option>
                <option value="all">全部</option>
              </select>
            </div>
            {catalogError ? (
              <Notice tone="danger" title="版本清单读取失败">
                {catalogError}
              </Notice>
            ) : null}
            <div className="version-options" role="listbox" aria-label="Minecraft 版本">
              {visibleVersions.map((version) => (
                <button
                  key={version.id}
                  type="button"
                  role="option"
                  aria-selected={version.id === minecraftVersion}
                  className={`version-option${version.id === minecraftVersion ? " is-selected" : ""}`}
                  disabled={locked}
                  onClick={() => setMinecraftVersion(version.id)}
                >
                  <span>
                    <strong>{version.id}</strong>
                    <small>
                      {version.versionType === "release"
                        ? "正式版"
                        : version.versionType === "snapshot"
                          ? "快照"
                          : version.versionType}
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
              {!catalogBusy && visibleVersions.length === 0 ? (
                <p className="muted-note">没有匹配的版本。</p>
              ) : null}
            </div>
          </div>

          <div className="form-grid">
            <Field label="加载器">
              <select
                value={loaderKind}
                disabled={locked}
                onChange={(event) =>
                  setLoaderKind(event.target.value as LoaderKind)
                }
              >
                {LOADERS.map((kind) => (
                  <option key={kind} value={kind}>
                    {LOADER_LABELS[kind]}
                  </option>
                ))}
              </select>
            </Field>
            {loaderKind !== "vanilla" ? (
              <Field
                label="加载器版本"
                hint={
                  loaderBusy
                    ? "正在获取兼容版本"
                    : "默认优先稳定版，可手动选择其他兼容版本"
                }
              >
                <select
                  value={loaderVersion}
                  disabled={locked || loaderBusy || loaderVersions.length === 0}
                  onChange={(event) => setLoaderVersion(event.target.value)}
                >
                  {loaderVersions.length === 0 ? (
                    <option value="">
                      {loaderBusy ? "正在加载…" : "没有兼容版本"}
                    </option>
                  ) : null}
                  {loaderVersions.map((version) => (
                    <option key={version.version} value={version.version}>
                      {version.version}
                      {version.recommended
                        ? "（推荐）"
                        : version.stable
                          ? ""
                          : "（测试版）"}
                    </option>
                  ))}
                </select>
              </Field>
            ) : null}
          </div>

          {loaderError ? (
            <Notice tone="warning" title="加载器版本">
              {loaderError}
            </Notice>
          ) : null}
          {minecraftVersion ? (
            !javaRequirementKnown ? (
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
                本机没有找到目标版本要求的主版本 Java。Minecraft 不会自动假定其他主版本兼容。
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
        </div>
      ) : null}

      {source === "pack" ? (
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
              description="支持 Modrinth .mrpack、CurseForge 整合包和完整实例 ZIP。"
              icon={<PackageIcon />}
            />
          )}
        </div>
      ) : null}

      {source === "server" ? (
        <div className="form-stack">
          <div className="form-grid">
            <Field label="Server CLI 地址" hint="HTTP 仅适合内网，公网请使用 HTTPS">
              <input
                type="text"
                value={packSource.cliUrl}
                placeholder="http://127.0.0.1:35384"
                disabled={packSource.busy || locked}
                onChange={(event) => packSource.setCliUrl(event.target.value)}
              />
            </Field>
            <Field label="访问密钥" hint="留空表示无需鉴权">
              <input
                type="password"
                value={packSource.accessKey}
                placeholder="可留空"
                disabled={packSource.busy || locked}
                onChange={(event) =>
                  packSource.setAccessKey(event.target.value)
                }
              />
            </Field>
          </div>
          <div className="section-actions">
            <button
              className="button button-secondary"
              type="button"
              disabled={
                packSource.busy || locked || !packSource.cliUrl.trim()
              }
              onClick={() => void packSource.scanCatalog()}
            >
              {packSource.catalogBusy ? <Spinner /> : <RefreshIcon />}
              扫描服务器整合包
            </button>
            {packSource.catalog ? (
              <StatusBadge
                tone={
                  packSource.catalog.packs.length > 0 ? "success" : "warning"
                }
                label={`${packSource.catalog.packs.length} 个整合包`}
              />
            ) : null}
          </div>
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
              description="扫描 Server CLI 目录并下载整合包；服务器文件仍通过完整性校验和文件所有权记录。"
              icon={<ServerIcon />}
            />
          )}
        </div>
      ) : null}

      {sourceError ? (
        <Notice tone="danger" title="操作失败" role="alert">
          {sourceError}
        </Notice>
      ) : null}

      {activeTask && !activeTask.finishedAtMs ? (
        <Notice
          tone="info"
          title={`${taskPhaseLabel(activeTask.phase)} · ${activeTask.completedSteps}/${activeTask.totalSteps} 步`}
          action={
            <button
              className="text-button"
              type="button"
              onClick={() => void cancelActiveTask()}
            >
              取消任务
            </button>
          }
        >
          {activeTask.totalBytes > 0
            ? `${formatBytes(activeTask.completedBytes)} / ${formatBytes(activeTask.totalBytes)}`
            : "安装任务正在运行"}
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
