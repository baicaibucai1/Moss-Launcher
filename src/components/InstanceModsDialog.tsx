import { useCallback, useEffect, useMemo, useState } from "react";
import {
  addInstanceMod,
  isTauriRuntime,
  chooseModFile,
  deleteInstanceMod,
  listInstanceMods,
  setInstanceModEnabled,
  type GameInstance,
  type InstalledMod,
  type ModScanReport,
} from "../api";
import { errorMessage, formatBytes, LOADER_LABELS } from "../lib/format";
import {
  PackageIcon,
  PlusIcon,
  RefreshIcon,
  Spinner,
  WarningIcon,
} from "./Icons";
import {
  EmptyState,
  Modal,
  Notice,
  StatusBadge,
} from "./Primitives";
import { ModrinthBrowser } from "./ModrinthBrowser";

type ModTab = "installed" | "browse";

export function InstanceModsDialog({
  instance,
  open,
  onClose,
}: {
  instance: GameInstance | null;
  open: boolean;
  onClose: () => void;
}) {
  const desktop = isTauriRuntime();
  const [tab, setTab] = useState<ModTab>(desktop ? "installed" : "browse");
  const [report, setReport] = useState<ModScanReport | null>(null);
  const [loading, setLoading] = useState(false);
  const [busyPath, setBusyPath] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [query, setQuery] = useState("");
  const [deleteTarget, setDeleteTarget] = useState<InstalledMod | null>(null);

  const reload = useCallback(async () => {
    if (!instance) {
      return;
    }
    setLoading(true);
    setError(null);
    try {
      setReport(await listInstanceMods(instance.id));
    } catch (reason) {
      setError(errorMessage(reason));
    } finally {
      setLoading(false);
    }
  }, [instance]);

  useEffect(() => {
    if (open && instance) {
      setTab(desktop ? "installed" : "browse");
      setQuery("");
      setDeleteTarget(null);
      setReport(null);
      if (desktop) void reload();
    }
  }, [desktop, instance, open, reload]);

  const filtered = useMemo(() => {
    const needle = query.trim().toLowerCase();
    return (report?.mods ?? []).filter(
      (mod) =>
        !needle ||
        mod.name.toLowerCase().includes(needle) ||
        mod.fileName.toLowerCase().includes(needle) ||
        mod.modId.toLowerCase().includes(needle) ||
        mod.authors.some((author) => author.toLowerCase().includes(needle)),
    );
  }, [query, report]);

  const enabledCount = report?.mods.filter((mod) => mod.enabled).length ?? 0;
  const installedProjectIds = useMemo(
    () =>
      new Set(
        (report?.mods ?? []).flatMap((mod) =>
          typeof mod.source === "object" && "modrinth" in mod.source
            ? [mod.source.modrinth.projectId]
            : [],
        ),
      ),
    [report],
  );

  const toggleMod = async (mod: InstalledMod) => {
    if (!instance || busyPath) {
      return;
    }
    setBusyPath(mod.relativePath);
    setError(null);
    try {
      await setInstanceModEnabled(instance.id, mod.relativePath, !mod.enabled);
      await reload();
    } catch (reason) {
      setError(errorMessage(reason));
    } finally {
      setBusyPath(null);
    }
  };

  const confirmDelete = async () => {
    if (!instance || !deleteTarget || busyPath) {
      return;
    }
    setBusyPath(deleteTarget.relativePath);
    setError(null);
    try {
      await deleteInstanceMod(
        instance.id,
        deleteTarget.relativePath,
        deleteTarget.managed,
      );
      setDeleteTarget(null);
      await reload();
    } catch (reason) {
      setError(errorMessage(reason));
    } finally {
      setBusyPath(null);
    }
  };

  const addLocal = async () => {
    if (!instance || busyPath) {
      return;
    }
    try {
      const path = await chooseModFile();
      if (!path) {
        return;
      }
      setBusyPath(path);
      setError(null);
      setReport(await addInstanceMod(instance.id, path));
    } catch (reason) {
      setError(errorMessage(reason));
    } finally {
      setBusyPath(null);
    }
  };

  return (
    <>
      <Modal
        open={open}
        onClose={onClose}
        title={instance ? `${instance.name} · 模组` : "实例模组"}
        description={
          instance
            ? `Minecraft ${instance.minecraftVersion ?? "未声明"} · ${
                instance.loader
                  ? `${LOADER_LABELS[instance.loader.kind]} ${instance.loader.version}`
                  : "Vanilla"
              }`
            : undefined
        }
        size="large"
        closeLabel="关闭模组管理"
        footer={tab === "installed" && desktop && (
          <>
            <span className="muted-note" title={report?.modsDir}>
              {report?.modsDir ?? ""}
            </span>
            <button
              className="button button-secondary"
              type="button"
              disabled={loading || Boolean(busyPath)}
              onClick={() => void reload()}
            >
              {loading ? <Spinner /> : <RefreshIcon />}
              重新扫描
            </button>
          </>
        )}
      >
        <div className="mods-toolbar">
          <div className="mods-tabs" role="tablist" aria-label="模组视图">
            <button
              type="button"
              role="tab"
              aria-selected={tab === "installed"}
              className={tab === "installed" ? "is-active" : ""}
              onClick={() => setTab("installed")}
            >
              已安装
              {desktop && <span>{report?.mods.length ?? 0}</span>}
            </button>
            <button
              type="button"
              role="tab"
              aria-selected={tab === "browse"}
              className={tab === "browse" ? "is-active" : ""}
              onClick={() => setTab("browse")}
            >
              获取模组
            </button>
          </div>
          {!desktop ? <span className="muted-note">Web 预览 · 仅浏览</span> : tab === "installed" ? (
            <div className="mods-toolbar-actions">
              <input
                type="search"
                value={query}
                placeholder="搜索名称、文件名或模组 ID"
                onChange={(event) => setQuery(event.target.value)}
              />
              <button
                className="button button-primary button-compact"
                type="button"
                disabled={Boolean(busyPath)}
                onClick={() => void addLocal()}
              >
                {busyPath === null ? <PlusIcon /> : <Spinner />}
                添加本地 JAR
              </button>
            </div>
          ) : null}
        </div>

        {tab === "browse" ? (
          <div className="mods-browse">
            {instance ? (
              <ModrinthBrowser
                key={[instance.id, instance.minecraftVersion, instance.loader?.kind].join(":")}
                instance={instance}
                installedProjectIds={installedProjectIds}
                onInstalled={reload}
              />
            ) : null}
          </div>
        ) : !desktop ? (
          <Notice tone="info" title="本地模组">请在桌面端查看已安装的模组。</Notice>
        ) : (
          <>
            {error ? (
              <Notice tone="danger" title="模组操作失败" role="alert">
                {error}
              </Notice>
            ) : null}
            {loading && !report ? (
              <div className="mods-loading">
                <Spinner />
                正在读取模组元数据
              </div>
            ) : null}
            {report && report.warnings.length > 0 ? (
              <Notice tone="warning" title="部分模组元数据需要检查">
                <ul className="recovery-issue-list">
                  {report.warnings.map((warning) => (
                    <li key={warning}>{warning}</li>
                  ))}
                </ul>
              </Notice>
            ) : null}
            {report && report.mods.length === 0 ? (
              <EmptyState
                title="没有已安装模组"
                description="可以从本地添加 JAR，或在“获取模组”中通过 Modrinth 安装。"
                icon={<PackageIcon />}
                action={
                  <button
                    className="button button-secondary"
                    type="button"
                    onClick={() => void addLocal()}
                  >
                    添加本地 JAR
                  </button>
                }
              />
            ) : (
              <ul className="mods-list">
                {filtered.map((mod) => (
                  <li className="mod-row" key={mod.relativePath}>
                    <span className="mod-icon" aria-hidden="true">
                      {mod.icon?.startsWith("data:image/") ? (
                        <img src={mod.icon} alt="" />
                      ) : (
                        (mod.name.trim()[0] ?? "M").toUpperCase()
                      )}
                    </span>
                    <div className="mod-copy">
                      <div className="mod-title">
                        <strong title={mod.name}>{mod.name}</strong>
                        <span>{mod.version || "未知版本"}</span>
                        {!mod.enabled ? (
                          <StatusBadge tone="neutral" label="已禁用" />
                        ) : null}
                        {mod.modified ? (
                          <StatusBadge tone="warning" label="本地已修改" />
                        ) : null}
                      </div>
                      <p>{mod.description || "没有提供简介"}</p>
                      <div className="mod-meta">
                        <span>{sourceLabel(mod)}</span>
                        {mod.modId ? <span>{mod.modId}</span> : null}
                        <span>{formatBytes(mod.size)}</span>
                        {mod.authors.length > 0 ? (
                          <span title={mod.authors.join(", ")}>
                            {mod.authors.slice(0, 2).join(", ")}
                          </span>
                        ) : null}
                      </div>
                      {mod.warning || mod.parseError ? (
                        <span className="mod-warning" title={mod.parseError ?? mod.warning ?? ""}>
                          <WarningIcon />
                          {mod.warning ?? "元数据解析失败，已回退到文件名"}
                        </span>
                      ) : null}
                    </div>
                    <div className="mod-actions">
                      <button
                        className="text-button"
                        type="button"
                        disabled={Boolean(busyPath)}
                        onClick={() => void toggleMod(mod)}
                      >
                        {busyPath === mod.relativePath ? (
                          <Spinner />
                        ) : mod.enabled ? (
                          "禁用"
                        ) : (
                          "启用"
                        )}
                      </button>
                      <button
                        className="text-button text-button-danger"
                        type="button"
                        disabled={Boolean(busyPath)}
                        onClick={() => setDeleteTarget(mod)}
                      >
                        移除
                      </button>
                    </div>
                  </li>
                ))}
              </ul>
            )}
            {report && report.truncated ? (
              <p className="muted-note">
                模组数量超过扫描上限，仅显示前 {report.mods.length} 个条目。
              </p>
            ) : null}
            {report ? (
              <p className="muted-note">
                {enabledCount} 个启用 · {report.mods.length - enabledCount} 个禁用。
                禁用通过安全重命名完成，不会执行 JAR 内代码。
              </p>
            ) : null}
          </>
        )}
      </Modal>

      <Modal
        open={deleteTarget !== null}
        onClose={() => setDeleteTarget(null)}
        title="移除模组"
        description={deleteTarget?.fileName}
        size="small"
        footer={
          <>
            <button
              className="button button-secondary"
              type="button"
              disabled={Boolean(busyPath)}
              onClick={() => setDeleteTarget(null)}
            >
              取消
            </button>
            <button
              className="button button-danger"
              type="button"
              disabled={Boolean(busyPath)}
              onClick={() => void confirmDelete()}
            >
              {busyPath ? <Spinner /> : null}
              确认移除
            </button>
          </>
        }
      >
        {deleteTarget ? (
          <div className="form-stack">
            <dl className="key-value-list">
              <div className="key-value-row">
                <dt>文件</dt>
                <dd>{deleteTarget.relativePath}</dd>
              </div>
              <div className="key-value-row">
                <dt>来源</dt>
                <dd>{sourceLabel(deleteTarget)}</dd>
              </div>
            </dl>
            {isManagedByPackOrServer(deleteTarget) ? (
              <Notice tone="warning" title="该模组由整合包或服务器管理">
                删除后下一次服务器同步或整合包更新可能重新安装它。继续只会删除当前实例中的文件。
              </Notice>
            ) : null}
            {deleteTarget.modified ? (
              <Notice tone="warning" title="检测到本地修改">
                文件摘要与上次应用记录不一致。删除会永久移除这份本地修改。
              </Notice>
            ) : null}
          </div>
        ) : null}
      </Modal>
    </>
  );
}

function sourceLabel(mod: InstalledMod): string {
  if (typeof mod.source === "string") {
    if (mod.source === "player") {
      return "玩家添加";
    }
    if (mod.source === "server") {
      return "服务器管理";
    }
    return "未知来源";
  }
  if ("modrinth" in mod.source) {
    return `Modrinth · ${mod.source.modrinth.projectId}`;
  }
  return `整合包 · ${mod.source.pack.owner}`;
}

function isManagedByPackOrServer(mod: InstalledMod): boolean {
  return (
    mod.managed &&
    (mod.source === "server" ||
      mod.source === "unknown" ||
      (typeof mod.source === "object" && "pack" in mod.source))
  );
}
