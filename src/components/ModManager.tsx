import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { useViewState } from "../hooks/useWorkspace";
import {
  checkModUpdates,
  listCompatibleModVersions,
  type ModrinthPlan,
  type ModUpdateCheckReport,
  type ModVersionSummary,
  type ModrinthVersionType,
  isTauriRuntime,
  chooseModFiles,
  deleteInstanceMod,
  listInstanceMods,
  setInstanceModEnabled,
  type GameInstance,
  type InstalledMod,
  type ModScanReport,
} from "../api";
import { errorMessage, formatBytes, LOADER_LABELS } from "../lib/format";
import { PackageIcon, PlusIcon, RefreshIcon, Spinner, WarningIcon } from "./Icons";
import { EmptyState, Modal, Notice, StatusBadge } from "./Primitives";
import { getCurrentWebview } from "@tauri-apps/api/webview";
import {
  analyze,
  inspect,
  importFiles,
  preview,
  type Candidate,
  type ModIssue,
} from "../lib/modManager";
import { ModIcon, ImportReview, Issues } from "./ModReview";
import { blockingIssues, InstallPlanDialog, statusLabel, verified } from "./ModrinthBrowser";

import {
  MAX_PLAN_MODS,
  planBatch,
  readPlan,
  savePlan,
  matchesInstance,
  type PlannedMod,
} from "../lib/modPlan";

import { ContentBrowser } from "./ContentBrowser";
type ModTab = "installed" | "browse" | "plan" | "shader" | "resourcepack";

type Target = { versionId: string; releaseType: ModrinthVersionType };
export default function Manager({
  instance,
  onClose,
  downloads,
}: {
  downloads?: boolean;
  instance: GameInstance;
  onClose: () => void;
}) {
  const desktop = isTauriRuntime();
  const id = instance.id;
  const [initial] = useState(() => {
    try {
      return { items: readPlan(id), error: "" };
    } catch (reason) {
      return { items: [], error: errorMessage(reason) };
    }
  });
  const [items, setItems] = useState<PlannedMod[]>(initial.items);
  const [planUnreadable, setPlanUnreadable] = useState(Boolean(initial.error));
  const [planError, setPlanError] = useState(initial.error);
  const [planLimitNotice, setPlanLimitNotice] = useState("");
  const [planRecoveryOpen, setPlanRecoveryOpen] = useState(false);
  const [planRecoveryError, setPlanRecoveryError] = useState("");
  const [batch, setBatch] = useState<"check" | "download">();
  const [completed, setCompleted] = useState("");
  const planRequest = useRef(0);
  const [planCheck, setPlanCheck] = useState<{
    pending?: boolean;
    result?: ModrinthPlan;
    error?: string;
  }>({});
  const invalidatePlan = useCallback(() => {
    planRequest.current++;
    setPlanCheck({});
    setBatch((current) => (current === "check" ? undefined : current));
  }, []);
  async function checkPlan() {
    if (items.length > MAX_PLAN_MODS) return;
    const token = ++planRequest.current;
    setPlanCheck({ pending: true });
    try {
      const result = await planBatch(id, items);
      if (token === planRequest.current) setPlanCheck({ result });
    } catch (reason) {
      if (token === planRequest.current) setPlanCheck({ error: errorMessage(reason) });
    }
  }
  function persist(next: PlannedMod[]) {
    if (planUnreadable) return;
    try {
      savePlan(id, next);
      invalidatePlan();
      setItems(next);
      setPlanError("");
      setPlanLimitNotice("");
      setCompleted("");
    } catch (reason) {
      setPlanError("保存计划失败，原计划已保留，请重试。" + errorMessage(reason));
    }
  }
  function resetCorruptPlan() {
    if (!planUnreadable) return;
    setPlanRecoveryError("");
    try {
      savePlan(id, []);
      invalidatePlan();
      setItems([]);
      setPlanUnreadable(false);
      setPlanError("");
      setPlanLimitNotice("");
      setCompleted("");
      setPlanRecoveryOpen(false);
    } catch (reason) {
      setPlanRecoveryError("清空计划写入失败，请重试。" + errorMessage(reason));
    }
  }
  function addToPlan(item: PlannedMod) {
    if (planUnreadable) return;
    if (items.some((i) => i.projectId === item.projectId)) {
      persist(items.map((i) => (i.projectId === item.projectId ? item : i)));
      return;
    }
    if (items.length >= MAX_PLAN_MODS) {
      setPlanLimitNotice(
        `下载计划已达 ${MAX_PLAN_MODS} 项上限，未添加“${item.title}”。请先移出其他模组；计划内同一模组可直接更换版本。`,
      );
      return;
    }
    persist([...items, item]);
  }
  const mismatched = items.some((item) => !matchesInstance(item, instance));
  const overLimit = items.length > MAX_PLAN_MODS;
  const planLimitWarning = overLimit
    ? `当前已保存 ${items.length} 项，超过 ${MAX_PLAN_MODS} 项上限。原有计划已保留，请逐项移出至上限以内后再检查或下载。`
    : planLimitNotice ||
      (items.length >= MAX_PLAN_MODS
        ? `已达到 ${MAX_PLAN_MODS} 项上限。可更换计划内同一模组的版本；新增其他模组前请先移出。`
        : "");
  const [issues, setIssues] = useState<ModIssue[]>([]);
  const [updates, setUpdates] = useState<ModUpdateCheckReport>();
  const [queue, setQueue] = useState<Target[]>([]);
  const [selection, setSelection] = useState<string[]>();
  const [upgrade, setUpgrade] = useState<PlannedMod[]>();
  const historyId = useRef(0);
  const [loadingHistory, setLoadingHistory] = useState<string>();
  const [history, setHistory] = useState<{
    name: string;
    versions: ModVersionSummary[];
    warnings: string[];
  }>();
  const [fromCatalog, setFromCatalog] = useState(false);
  const [importing, setImporting] = useState<Candidate[]>();
  const [drag, setDrag] = useState(false);
  const [message, setMessage] = useState("");
  const [search, setSearch] = useState("");
  const [change, setChange] = useState<{
    mod: InstalledMod;
    kind: "disable" | "delete";
    issues: ModIssue[];
  }>();
  const [tab, setTab] = useState<ModTab>(desktop ? (downloads ? "browse" : "installed") : "browse");
  const [report, setReport] = useState<ModScanReport | null>(null);
  const [loading, setLoading] = useState(false);
  const [busyPath, setBusyPath] = useState<string | null>(null);
  useEffect(() => {
    historyId.current++;
    setLoadingHistory(undefined);
  }, [tab, busyPath]);
  const [error, setError] = useState<string | null>(null);
  const [query, setQuery] = useViewState("mods.filter." + id, "");
  const deleteTarget = change?.mod;
  const analysisId = useRef(0);
  const updateId = useRef(0);
  const [checkingMods, setCheckingMods] = useState(false);
  const [checkingUpdates, setCheckingUpdates] = useState(false);
  const checkInstalled = useCallback(
    async (manual: boolean) => {
      const token = ++analysisId.current;
      setCheckingMods(true);
      try {
        const scan = manual ? await listInstanceMods(id) : undefined;
        if (token !== analysisId.current) return;
        const result = await analyze(id);
        if (token !== analysisId.current) return;
        setIssues(result.issues);
        if (scan) {
          setReport(scan);
          setMessage(
            "已检查 " +
              scan.mods.length +
              " 个模组 · " +
              result.issues.filter((i) => i.blocking).length +
              " 项阻断",
          );
        }
      } catch (reason) {
        if (token === analysisId.current) setError(errorMessage(reason));
      } finally {
        if (token === analysisId.current) setCheckingMods(false);
      }
    },
    [id],
  );
  const reload = useCallback(async () => {
    const token = ++analysisId.current;
    historyId.current++;
    setLoadingHistory(undefined);
    updateId.current++;
    setCheckingUpdates(false);
    setCheckingMods(false);
    invalidatePlan();
    setLoading(true);
    setError(null);
    setUpdates(undefined);
    setIssues([]);
    try {
      const scan = await listInstanceMods(id);
      if (token !== analysisId.current) return;
      setReport(scan);
      if (scan.mods.length) void checkInstalled(false);
    } catch (reason) {
      setError(errorMessage(reason));
    } finally {
      setLoading(false);
    }
  }, [id, checkInstalled, invalidatePlan]);

  useEffect(() => {
    if (desktop) void reload();
    return () => {
      analysisId.current++;
      updateId.current++;
      planRequest.current++;
    };
  }, [desktop, reload]);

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
  const [cursor, setCursor] = useState({ query, page: 0 });
  useEffect(() => { setCursor({ query, page: 0 }); }, [query]);
  const pages = Math.ceil(filtered.length / 50);
  const page = cursor.query === query ? Math.max(0, Math.min(cursor.page, pages - 1)) : 0;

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

  const locked = Boolean(busyPath) || loading;
  const run = async (label: string, work: () => Promise<void>) => {
    if (locked) return;
    setBusyPath(label);
    setError(null);
    setMessage("");
    try {
      await work();
    } catch (reason) {
      setError(errorMessage(reason));
    } finally {
      setBusyPath(null);
    }
  };

  const reviewChange = (mod: InstalledMod, kind: "disable" | "delete") =>
    run(mod.relativePath, async () => {
      const result = await preview(id, [{ kind, relativePath: mod.relativePath }]);
      setChange({ mod, kind, issues: result.introducedIssues });
    });
  const confirmChange = async () => {
    if (!change) return;
    const { kind, mod } = change;
    setChange(undefined);
    await run(mod.relativePath, async () => {
      if (kind === "delete") await deleteInstanceMod(id, mod.relativePath, mod.managed);
      else await setInstanceModEnabled(id, mod.relativePath, false);
      await reload();
    });
  };
  const addLocal = useCallback(
    async (paths?: string[]) => {
      if (busyPath || loading) return;
      setBusyPath("import");
      setError(null);
      setMessage("");
      try {
        const files = paths ?? (await chooseModFiles());
        if (!files?.length) return;
        if (files.some((p) => !p.toLowerCase().endsWith(".jar")))
          throw new Error("请仅选择 .jar 格式的模组文件");
        setFromCatalog(false);
        setImporting((await inspect(id, [...new Set(files)])).items);
      } catch (reason) {
        setError(errorMessage(reason));
      } finally {
        setBusyPath(null);
      }
    },
    [id, busyPath, loading],
  );

  const allowDrop =
    desktop && tab === "installed" && !locked && !importing && !change && !history && !queue.length && !selection && !upgrade;
  useEffect(() => {
    if (!allowDrop) {
      setDrag(false);
      return;
    }
    let active = true;
    let stop: (() => void) | undefined;
    void Promise.resolve()
      .then(() =>
        getCurrentWebview().onDragDropEvent(({ payload }) => {
          if (!active) return;
          setDrag(payload.type === "enter" || payload.type === "over");
          if (payload.type === "drop") void addLocal(payload.paths);
        }),
      )
      .then((fn) => {
        if (active) stop = fn;
        else fn();
      })
      .catch(() => {
        if (active) setError("拖放不可用，请使用添加本地 JAR。");
      });
    return () => {
      active = false;
      stop?.();
    };
  }, [allowDrop, addLocal]);

  const results = new Map(updates?.results.map((result) => [result.relativePath, result]));
  const candidates =
    updates?.candidates.filter(
      (c) =>
        !updates.stale &&
        c.installable &&
        verified(c.compatibilityStatus) &&
        !c.blockingIssues.length &&
        report?.mods.some(
          (mod) =>
            mod.enabled &&
            !mod.modified &&
            mod.relativePath === c.relativePath &&
            typeof mod.source === "object" &&
            "modrinth" in mod.source &&
            mod.source.modrinth.projectId === c.projectId,
        ),
    ) ?? [];
  const target = queue[0];
  const currentRelease = history?.versions.find(v => v.isCurrent)?.publishedAt;
  const selectable = Array.from(new Map(candidates.map(c => [c.projectId, c])).values());
  const selected = selectable.filter(c => selection?.includes(c.projectId));
  return (
    <>
      <Modal
        open
        onClose={onClose}
        title={instance ? `${instance.name} · 模组与资源` : "实例模组"}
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
        closeDisabled={!!busyPath}
        footer={
          tab === "installed" &&
          desktop && (
            <>
              <span className="mods-directory" title={report?.modsDir}>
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
          )
        }
      >
        <div className="mods-toolbar" data-mod-manager>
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
              disabled={!!busyPath}
              onClick={() => {
                setSearch("");
                setTab("browse");
              }}
            >
              获取模组
            </button>
            {desktop && (
              <button
                type="button"
                role="tab"
                aria-selected={tab === "plan"}
                className={tab === "plan" ? "is-active" : ""}
                disabled={!!busyPath}
                onClick={() => setTab("plan")}
              >
                下载计划 <span>{items.length}</span>
              </button>
            )}
            {desktop &&
              (["shader", "resourcepack"] as const).map((k) => (
                <button
                  key={k}
                  role="tab"
                  aria-selected={tab === k}
                  className={tab === k ? "is-active" : ""}
                  disabled={!!busyPath}
                  onClick={() => setTab(k)}
                >
                  {k === "shader" ? "光影" : "资源包"}
                </button>
              ))}
          </div>
          {!desktop ? (
            <span className="muted-note">Web 预览 · 仅浏览</span>
          ) : tab === "installed" ? (
            <div className="mods-toolbar-actions">
              <input
                type="search"
                aria-label="搜索已安装模组"
                value={query}
                placeholder="搜索名称、文件名或模组 ID"
                onChange={(event) => setQuery(event.target.value)}
              />
              <button
                className="button button-primary button-compact"
                type="button"
                disabled={locked}
                onClick={() => void addLocal()}
              >
                {busyPath === "import" ? <Spinner /> : <PlusIcon />}
                添加本地 JAR
              </button>
            </div>
          ) : null}
        </div>

        {planError && (
          <Notice
            tone="danger"
            title={planUnreadable ? "下载计划无法读取" : "下载计划保存失败"}
            action={
              planUnreadable ? (
                <button
                  className="button button-danger button-compact"
                  type="button"
                  onClick={() => {
                    setPlanRecoveryError("");
                    setPlanRecoveryOpen(true);
                  }}
                >
                  清空此实例计划
                </button>
              ) : undefined
            }
          >
            {planUnreadable ? planError + " 恢复前无法修改下载计划。" : planError}
          </Notice>
        )}
        {planLimitWarning && (
          <Notice tone="warning" title={overLimit ? "下载计划超过上限" : "下载计划已达上限"}>
            {planLimitWarning}
          </Notice>
        )}
        {tab === "plan" ? (
          <>
            <div className="mod-tools">
              <span>
                {overLimit
                  ? `当前 ${items.length} 项 · 上限 ${MAX_PLAN_MODS} 项`
                  : `保存在当前实例 · 退出后保留 · 最多 ${MAX_PLAN_MODS} 项`}
              </span>
              <button
                className="button button-secondary button-compact"
                disabled={!items.length || mismatched || locked || planCheck.pending || overLimit}
                onClick={() => void checkPlan()}
              >
                {planCheck.pending ? "正在检查…" : "检查兼容性"}
              </button>
              <button
                className="button button-primary button-compact"
                disabled={!items.length || mismatched || locked || overLimit}
                onClick={() => setBatch("download")}
              >
                全部下载
              </button>
            </div>
            {planCheck.result && (
              <div className="mod-result mod-tools" role="status">
                <span>
                  {blockingIssues(planCheck.result).length
                    ? "发现 " + blockingIssues(planCheck.result).length + " 项阻断"
                    : "未发现阻断问题"}{" "}
                  · 待下载 {planCheck.result.downloadItems.length} 个文件
                </span>
                <button className="text-button" onClick={() => setBatch("check")}>
                  查看检查结果
                </button>
              </div>
            )}
            {planCheck.error && (
              <Notice tone="warning" title="计划检查失败">
                {planCheck.error}
              </Notice>
            )}
            {completed && (
              <div className="mod-result" role="status">
                {completed}
              </div>
            )}
            {mismatched && (
              <Notice tone="warning" title="实例环境已变化">
                移除或重新选择不匹配的模组后再继续。
              </Notice>
            )}
            {!items.length ? (
              <EmptyState
                title="计划中还没有模组"
                description="在「获取模组」中选择版本，点击「放入计划」。"
                icon={<PackageIcon />}
                action={
                  <button className="button button-secondary" onClick={() => setTab("browse")}>
                    获取模组
                  </button>
                }
              />
            ) : (
              <ul className="mods-list">
                {items.map((item) => (
                  <li className="mod-row" key={item.projectId}>
                    <ModIcon
                      name={item.title}
                      projectId={item.projectId}
                      cacheKey={null}
                      fallback={item.iconUrl}
                    />
                    <div className="mod-copy">
                      <div className="mod-title">
                        <strong>{item.title}</strong>
                        <b className="mod-version">{item.version}</b>
                        {!matchesInstance(item, instance) && (
                          <span className="mod-block">环境不匹配</span>
                        )}
                      </div>
                      <p>
                        Minecraft {item.gameVersion} · {LOADER_LABELS[item.loader]} ·{" "}
                        {formatBytes(item.size)}
                      </p>
                    </div>
                    <button
                      className="text-button"
                      onClick={() => {
                        setSearch(item.title);
                        setTab("browse");
                      }}
                    >
                      更换版本
                    </button>
                    <button
                      className="text-button text-button-danger"
                      onClick={() => persist(items.filter((i) => i !== item))}
                    >
                      移出计划
                    </button>
                  </li>
                ))}
              </ul>
            )}
            {batch &&
              (batch === "download" || planCheck.result) &&
              items.length > 0 &&
              !overLimit && (
                <InstallPlanDialog
                  batch={items}
                  checkedPlan={batch === "check" ? planCheck.result : undefined}
                  instance={instance}
                  versionId={items[0].versionId}
                  includeBeta={false}
                  includeAlpha={false}
                  onClose={() => setBatch(undefined)}
                  onSuccess={async (text) => {
                    setBatch(undefined);
                    persist([]);
                    setCompleted(text);
                    await reload();
                  }}
                />
              )}
          </>
        ) : tab === "browse" || tab === "shader" || tab === "resourcepack" ? (
          <div className="mods-browse">
            <ContentBrowser
              key={tab + instance.id}
              instance={instance}
              kind={tab === "browse" ? "mod" : tab}
              onJar={async (path) => {
                const inspected = await inspect(id, [path]);
                setFromCatalog(true);
                setImporting(inspected.items);
              }}
              initialQuery={search}
              items={items}
              onAdd={addToPlan}
              installedProjectIds={installedProjectIds}
              installedVersions={
                new Set(
                  report?.mods.flatMap((mod) =>
                    typeof mod.source === "object" && "modrinth" in mod.source
                      ? [mod.source.modrinth.versionId]
                      : [],
                  ),
                )
              }
              onInstalled={reload}
            />
          </div>
        ) : !desktop ? (
          <Notice tone="info" title="本地模组">
            请在桌面端查看已安装的模组。
          </Notice>
        ) : (
          <>
            {drag && <div className="mod-drop">松开以检查并导入 JAR 文件</div>}
            <div className="mod-tools">
              <span>
                {enabledCount} 个启用 · {(report?.mods.length ?? 0) - enabledCount} 个禁用　可直接拖入
                JAR
              </span>
              {!!candidates.length && (
                <button
                  className="text-button"
                  disabled={locked}
                  onClick={() => setSelection(selectable.slice(0, MAX_PLAN_MODS).map(c => c.projectId))}
                >
                  批量更新 ({selectable.length})
                </button>
              )}
              <button
                className="text-button"
                disabled={locked || checkingMods || !report?.mods.length}
                onClick={() => void checkInstalled(true)}
              >
                {checkingMods ? "正在检查…" : "检查兼容性"}
              </button>
              <button
                className="text-button"
                disabled={
                  locked ||
                  checkingUpdates ||
                  !report?.mods.length ||
                  !instance.loader ||
                  instance.loader.kind === "vanilla"
                }
                title="按文件哈希在 Modrinth 检查兼容的正式版"
                onClick={async () => {
                  const token = ++updateId.current;
                  setCheckingUpdates(true);
                  try {
                    setUpdates(undefined);
                    const check = await checkModUpdates(id, { refresh: true });
                    if (token !== updateId.current) return;
                    setUpdates(check);
                    setMessage(
                      `已检查 ${check.results.length} 个模组 · ${check.candidates.length} 个更新` +
                        (check.stale ? " · 使用历史缓存" : "") +
                        " " +
                        check.warnings.join(" "),
                    );
                  } catch (reason) {
                    if (token === updateId.current) setError(errorMessage(reason));
                  } finally {
                    if (token === updateId.current) setCheckingUpdates(false);
                  }
                }}
              >
                {checkingUpdates ? "正在检查…" : "检查更新"}
              </button>
            </div>
            {message && (
              <div className="mod-result" role="status">
                {message}
              </div>
            )}
            <Issues
              issues={issues}
              locate={setQuery}
              search={(value) => {
                setSearch(value);
                setTab("browse");
              }}
            />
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
              <>
              {pages > 1 && <nav className="mod-pages" aria-label="已安装模组分页">
                <span aria-live="polite">共 {filtered.length} 项 · 第 {page + 1} / {pages} 页</span>
                <button className="text-button" disabled={!page} onClick={() => setCursor({ query, page: page - 1 })}>上一页</button>
                <button className="text-button" disabled={page + 1 >= pages} onClick={() => setCursor({ query, page: page + 1 })}>下一页</button>
              </nav>}
              <ul className="mods-list" key={query + ":" + page}>
                {!filtered.length && !!report?.mods.length && (
                  <li className="muted-note">没有匹配的模组</li>
                )}
                {filtered.slice(page * 50, page * 50 + 50).map((mod) => {
                  const result = results.get(mod.relativePath);
                  const candidate = candidates.find((item) => item.relativePath === mod.relativePath);
                  const problems = issues.filter(
                    (i) =>
                      i.blocking &&
                      (i.modId === mod.modId || i.affectedFiles.includes(mod.relativePath)),
                  );
                  return (
                    <li className="mod-row" key={mod.relativePath} data-disabled={!mod.enabled}>
                      <ModIcon
                        name={mod.name}
                        cacheKey={mod.iconCacheKey}
                        projectId={
                          typeof mod.source === "object" && "modrinth" in mod.source
                            ? mod.source.modrinth.projectId
                            : (result?.projectId ?? undefined)
                        }
                        fallback={mod.icon || result?.identity.iconUrl}
                      />
                      <div className="mod-copy">
                        <div className="mod-title">
                          <strong title={mod.name}>{mod.name}</strong>
                          <b className="mod-version">
                            {result?.currentVersionNumber || mod.version || "未知版本"}
                          </b>
                          {!!problems.length && (
                            <span
                              className="mod-block"
                              title={problems.map((i) => i.message).join("\n")}
                            >
                              兼容性问题
                            </span>
                          )}
                          {candidate ? (
                            <button
                              className="text-button"
                              disabled={locked}
                              onClick={() =>
                                setQueue([
                                  {
                                    versionId: candidate.targetVersionId,
                                    releaseType: candidate.releaseType,
                                  },
                                ])
                              }
                            >
                              更新至 {candidate.targetVersionNumber}
                            </button>
                          ) : (
                            result && (
                              <span title={result.reason}>
                                {
                                  {
                                    upToDate: "已是最新",
                                    updateAvailable: "有新版本",
                                    newerThanRecommended: "高于推荐版",
                                    incompatible: "不兼容",
                                    unknown: "未识别",
                                    unmanaged: "手动管理",
                                    disabled: "已禁用",
                                    missing: "文件缺失",
                                  }[result.status]
                                }
                              </span>
                            )
                          )}
                          {!mod.enabled ? <StatusBadge tone="neutral" label="已禁用" /> : null}
                          {mod.modified ? <StatusBadge tone="warning" label="本地已修改" /> : null}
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
                          disabled={
                            locked ||
                            loadingHistory === mod.relativePath ||
                            !instance.loader ||
                            instance.loader.kind === "vanilla"
                          }
                          onClick={async () => {
                            const token = ++historyId.current;
                            setLoadingHistory(mod.relativePath);
                            try {
                              const info = await listCompatibleModVersions(id, mod.relativePath, {
                                includeBeta: false,
                                includeAlpha: false,
                              });
                              if (token !== historyId.current) return;
                              setHistory({
                                name: mod.name,
                                versions: info.versions.map((v) =>
                                  info.stale
                                    ? {
                                        ...v,
                                        recommended: false,
                                        isRecommended: false,
                                        installable: false,
                                      }
                                    : v,
                                ),
                                warnings: info.warnings,
                              });
                            } catch (reason) {
                              if (token === historyId.current) setError(errorMessage(reason));
                            } finally {
                              if (token === historyId.current) setLoadingHistory(undefined);
                            }
                          }}
                        >
                          {loadingHistory === mod.relativePath ? <Spinner /> : "版本"}
                        </button>
                        <button
                          className="text-button"
                          disabled={locked}
                          onClick={() =>
                            mod.enabled
                              ? void reviewChange(mod, "disable")
                              : void run(mod.relativePath, async () => {
                                  await setInstanceModEnabled(id, mod.relativePath, true);
                                  await reload();
                                })
                          }
                        >
                          {busyPath === mod.relativePath ? <Spinner /> : mod.enabled ? "禁用" : "启用"}
                        </button>
                        <button
                          className="text-button text-button-danger"
                          type="button"
                          disabled={locked}
                          onClick={() => void reviewChange(mod, "delete")}
                        >
                          移除
                        </button>
                      </div>
                    </li>
                  );
                })}
              </ul>
              </>
            )}
            {report && report.truncated ? (
              <p className="muted-note">模组数量超过扫描上限，仅显示前 {report.mods.length} 个条目。</p>
            ) : null}
          </>
        )}
      </Modal>
      {importing && (
        <ImportReview
          fromCatalog={fromCatalog}
          items={importing}
          instanceId={id}
          busy={locked}
          onClose={() => setImporting(undefined)}
          onImport={async (selected) => {
            setBusyPath("import");
            try {
              const result = await importFiles(id, selected);
              setImporting(undefined);
              setTab("installed");
              setMessage(
                [
                  result.cancelled ? "已取消" : "导入完成",
                  `新增 ${result.imported} · 替换 ${result.replaced}`,
                  ...result.items
                    .filter((i) => !["imported", "replaced"].includes(i.status))
                    .map((i) => i.fileName + " " + i.message),
                ].join("　"),
              );
              await reload();
            } finally {
              setBusyPath(null);
            }
          }}
        />
      )}
      {history && (
        <Modal open title={history.name + " · 正式版本"} onClose={() => setHistory(undefined)}>
          {history.warnings.map((w, i) => (
            <small key={i}>{w}</small>
          ))}
          {!history.versions.length && <p>没有找到匹配的版本。</p>}
          {history.versions.map((v) => (
            <div className="mod-history" key={v.versionId}>
              <span>
                <b className="mod-version">{v.versionNumber}</b>
                <small>
                  {v.releaseType} · {v.publishedAt.slice(0, 10)} · {formatBytes(v.downloadSize)}{" "}
                  {v.isRecommended && v.installable && verified(v.compatibilityStatus) && " · 推荐"}
                  {v.compatibilityStatus && " · " + statusLabel[v.compatibilityStatus]}
                </small>
                {v.recommendationReason && <small>{v.recommendationReason}</small>}
                {v.changelog && (
                  <details>
                    <summary>更新说明</summary>
                    {v.changelog}
                  </details>
                )}
              </span>
              <button
                className="button button-secondary button-compact"
                disabled={v.isCurrent || !v.installable || !verified(v.compatibilityStatus)}
                onClick={() => {
                  setHistory(undefined);
                  setQueue([v]);
                }}
              >
                {v.isCurrent
                  ? "当前版本"
                  : v.installable && verified(v.compatibilityStatus)
                    ? currentRelease && Date.parse(v.publishedAt) < Date.parse(currentRelease)
                      ? "回退到此版" : "安装计划"
                    : "不可安装"}
              </button>
            </div>
          ))}
        </Modal>
      )}
      {selection && <Modal open title="批量更新模组" onClose={() => setSelection(undefined)}
        description="统一检查依赖与冲突。替换前自动保留模组回退点，可在实例维护中恢复。"
        footer={<>
          <button className="text-button" onClick={() => setSelection(selection.length ? [] :
            selectable.slice(0, MAX_PLAN_MODS).map(c => c.projectId))}>{selection.length ? "取消全选" : "选择前 " + Math.min(MAX_PLAN_MODS, selectable.length) + " 项"}</button>
          <button className="button button-primary" disabled={!selected.length || !instance.loader || !instance.minecraftVersion}
            onClick={() => {
              setUpgrade(selected.map(c => ({
                projectId: c.projectId, versionId: c.targetVersionId, version: c.targetVersionNumber,
                title: report?.mods.find(m => m.relativePath === c.relativePath)?.name ?? c.fileName,
                gameVersion: instance.minecraftVersion!, loader: instance.loader!.kind, size: c.downloadSize,
                includeBeta: c.releaseType === "beta", includeAlpha: c.releaseType === "alpha",
              })));
              setSelection(undefined);
            }}>检查更新计划 · {selected.length}</button>
        </>}>
        {selectable.length > MAX_PLAN_MODS && <p>每批最多 {MAX_PLAN_MODS} 项。完成后可重新检查其余更新。</p>}
        {selectable.map(c => <label className="mod-update-choice" key={c.projectId}>
          <input type="checkbox" checked={selection.includes(c.projectId)}
            disabled={selection.length >= MAX_PLAN_MODS && !selection.includes(c.projectId)}
            onChange={e => setSelection(e.target.checked ? [...selection, c.projectId] :
              selection.filter(id => id !== c.projectId))} />
          <span>{c.currentFileName}<small>{c.currentVersionNumber ?? "当前版本"} → {c.targetVersionNumber} · {formatBytes(c.downloadSize)}</small></span>
        </label>)}
      </Modal>}
      {upgrade && <InstallPlanDialog batch={upgrade} instance={instance} versionId={upgrade[0].versionId}
        includeBeta={false} includeAlpha={false} onClose={() => setUpgrade(undefined)}
        onSuccess={async text => { setUpgrade(undefined); setMessage(text); await reload(); }} />}
      {target && (
        <InstallPlanDialog
          key={target.versionId}
          instance={instance}
          versionId={target.versionId}
          includeBeta={target.releaseType === "beta"}
          includeAlpha={target.releaseType === "alpha"}
          onClose={() => setQueue([])}
          onSuccess={async (text) => {
            setMessage(text);
            await reload();
            setQueue(queue.slice(1));
          }}
        />
      )}
      <Modal
        open={planRecoveryOpen}
        onClose={() => {
          setPlanRecoveryError("");
          setPlanRecoveryOpen(false);
        }}
        title="清空损坏的下载计划"
        description={`实例「${instance.name}」`}
        size="small"
        footer={
          <>
            <button
              className="button button-secondary"
              type="button"
              onClick={() => {
                setPlanRecoveryError("");
                setPlanRecoveryOpen(false);
              }}
            >
              取消
            </button>
            <button className="button button-danger" type="button" onClick={resetCorruptPlan}>
              {planRecoveryError ? "重试清空" : "确认清空"}
            </button>
          </>
        }
      >
        <div className="form-stack">
          <Notice tone="warning" title="将覆盖该实例保存的损坏计划">
            仅会覆盖当前实例的本地下载计划并恢复为空计划。其他实例各自保存，清空后原损坏数据无法恢复。
          </Notice>
          {planRecoveryError && (
            <Notice tone="danger" title="清空失败，可重试">
              {planRecoveryError}
            </Notice>
          )}
        </div>
      </Modal>
      <Modal
        open={!!change}
        closeDisabled={!!busyPath}
        onClose={() => setChange(undefined)}
        title={change?.kind === "disable" ? "禁用模组" : "移除模组"}
        description={deleteTarget?.fileName}
        size="small"
        footer={
          <>
            <button
              className="button button-secondary"
              type="button"
              disabled={Boolean(busyPath)}
              onClick={() => setChange(undefined)}
            >
              取消
            </button>
            <button
              className="button button-danger"
              type="button"
              disabled={Boolean(busyPath)}
              onClick={() => void confirmChange()}
            >
              {busyPath ? <Spinner /> : null}
              {change?.kind === "disable" ? "确认禁用" : "确认移除"}
            </button>
          </>
        }
      >
        {deleteTarget ? (
          <div className="form-stack">
            <Issues issues={change?.issues ?? []} />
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
            {change?.kind === "delete" && isManagedByPackOrServer(deleteTarget) ? (
              <Notice tone="warning" title="该模组由整合包或服务器管理">
                删除后下一次服务器同步或整合包更新可能重新安装它。继续只会删除当前实例中的文件。
              </Notice>
            ) : null}
            {change?.kind === "delete" && deleteTarget.modified ? (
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
