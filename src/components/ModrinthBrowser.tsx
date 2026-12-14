import { useEffect, useMemo, useRef, useState } from "react";
import {
  listModrinthProjectVersions,
  isTauriRuntime,
  installModrinth,
  planModrinthInstall,
  searchModrinthMods,
  type GameInstance,
  type ModrinthPlan,
  type ModrinthPlanEntry,
  type ModrinthSearchHit,
  type ModrinthVersion,
} from "../api";
import { errorMessage, formatBytes, LOADER_LABELS } from "../lib/format";
import {
  DownloadIcon,
  PackageIcon,
  RefreshIcon,
  SearchIcon,
  Spinner,
  WarningIcon,
} from "./Icons";
import { Modal, Notice, StatusBadge } from "./Primitives";

function ProjectIcon({ hit }: { hit: ModrinthSearchHit }) {
  const [failed, setFailed] = useState<string | null>(null);
  const url = hit.iconUrl;
  const hue = Array.from(hit.projectId).reduce((sum, c) => sum + c.charCodeAt(0), 0) % 360;
  return (
    <span className="modrinth-icon" aria-hidden="true"
      style={{ background: `hsl(${hue} 38% 93%)`, color: `hsl(${hue} 40% 32%)` }}>
      {hit.title.slice(0, 1).toUpperCase() || "M"}
      {url && url !== failed && url.startsWith("https://cdn.modrinth.com/") &&
        <img key={url} src={url} alt="" loading="lazy" referrerPolicy="no-referrer"
          onError={() => setFailed(url)} onLoad={({currentTarget}) => currentTarget.classList.add("loaded")} />}
    </span>
  );
}

export function ModrinthBrowser({
  instance,
  installedProjectIds,
  onInstalled,
}: {
  instance: GameInstance;
  installedProjectIds: Set<string>;
  onInstalled: () => Promise<void> | void;
}) {
  const loader = instance.loader?.kind ?? "vanilla";
  const supported = loader !== "vanilla";
  const [query, setQuery] = useState("");
  const [sort, setSort] = useState("relevance");
  const [hits, setHits] = useState<ModrinthSearchHit[]>([]);
  const [totalHits, setTotalHits] = useState(0);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [selected, setSelected] = useState<ModrinthSearchHit | null>(null);
  const [versions, setVersions] = useState<ModrinthVersion[]>([]);
  const [versionsBusy, setVersionsBusy] = useState(false);
  const [versionsError, setVersionsError] = useState<string | null>(null);
  const [includeBeta, setIncludeBeta] = useState(false);
  const [includeAlpha, setIncludeAlpha] = useState(false);
  const [plan, setPlan] = useState<ModrinthPlan | null>(null);
  const [planOpen, setPlanOpen] = useState(false);
  const [planBusy, setPlanBusy] = useState(false);
  const [installing, setInstalling] = useState(false);
  const [installMessage, setInstallMessage] = useState<string | null>(null);
  const detailId = useRef(0);
  const [showDetails, setShowDetails] = useState(false);
  const desktop = isTauriRuntime();
  const requestId = useRef(0);

  const gameVersion = instance.minecraftVersion?.trim() ?? "";
  const compatibleVersions = useMemo(
    () =>
      versions.filter(
        (version) =>
          version.gameVersions.includes(gameVersion) &&
          version.loaders.some((kind) => kind.toLowerCase() === loader.toLowerCase()) &&
          (version.versionType === "release" ||
            (version.versionType === "beta" && includeBeta) ||
            (version.versionType === "alpha" && includeAlpha)),
      ).sort((a, b) => b.datePublished.localeCompare(a.datePublished)),
    [gameVersion, includeAlpha, includeBeta, loader, versions],
  );

  const recommended = compatibleVersions.find((v) => v.versionType === "release");
  useEffect(() => () => { detailId.current++; requestId.current++; }, []);

  useEffect(() => {
    if (!supported || !gameVersion) {
      return;
    }
    requestId.current++;
    detailId.current++;
    setShowDetails(false);
    setHits([]);
    setTotalHits(0);
    setSelected(null);
    setLoading(true);
    const timer = window.setTimeout(() => {
      void runSearch(0, true);
    }, query ? 300 : 0);
    return () => window.clearTimeout(timer);
  }, [gameVersion, loader, query, sort, supported]);

  async function runSearch(offset: number, replace: boolean) {
    if (!supported || !gameVersion) {
      return;
    }
    const current = ++requestId.current;
    setLoading(true);
    setError(null);
    try {
      const result = await searchModrinthMods({
        query: query.trim(),
        gameVersion,
        loader,
        offset,
        limit: 20,
        index: sort,
      });
      if (current !== requestId.current) {
        return;
      }
      setHits((existing) => (replace ? result.hits : [...existing, ...result.hits]));
      setTotalHits(result.totalHits);
      if (replace) {
        const first = result.hits.find((hit) => hit.projectId === selected?.projectId) ?? result.hits[0];
        if (first) void openDetails(first);
        else { detailId.current++; setSelected(null); }
      }
    } catch (reason) {
      if (current === requestId.current) {
        setError(errorMessage(reason));
      }
    } finally {
      if (current === requestId.current) {
        setLoading(false);
      }
    }
  }

  async function openDetails(hit: ModrinthSearchHit) {
    const current = ++detailId.current;
    setSelected(hit);
    setVersions([]);
    setVersionsError(null);
    setVersionsBusy(true);
    setPlan(null);
    setPlanOpen(false);
    setInstallMessage(null);
    try {
      const items = await listModrinthProjectVersions(hit.projectId, gameVersion, loader);
      if (current === detailId.current) setVersions(items);
    } catch (reason) {
      if (current === detailId.current) setVersionsError(errorMessage(reason));
    } finally {
      if (current === detailId.current) setVersionsBusy(false);
    }
  }

  async function openPlan(version: ModrinthVersion) {
    setPlanBusy(true);
    setPlanOpen(true);
    setPlan(null);
    try {
      setPlan(
        await planModrinthInstall(
          instance.id,
          version.id,
          includeBeta || version.versionType === "beta",
          includeAlpha || version.versionType === "alpha",
        ),
      );
    } catch (reason) {
      setError(errorMessage(reason));
      setPlanOpen(false);
    } finally {
      setPlanBusy(false);
    }
  }

  async function confirmInstall() {
    if (!plan?.primary) {
      return;
    }
    setInstalling(true);
    setError(null);
    try {
      const report = await installModrinth(
        instance.id,
        plan.primary.versionId,
        includeBeta || plan.primary.versionType === "beta",
        includeAlpha || plan.primary.versionType === "alpha",
      );
      setInstallMessage(
        `已安装 ${report.installed.length} 个文件（${formatBytes(report.bytes)}）${
          report.conflicts.length > 0
            ? `，${report.conflicts.length} 个冲突已保留`
            : ""
        }`,
      );
      setPlanOpen(false);
      await onInstalled();
    } catch (reason) {
      setError(errorMessage(reason));
    } finally {
      setInstalling(false);
    }
  }

  if (!gameVersion) return <Notice tone="warning" title="未识别 Minecraft 版本">请先在实例管理中确认游戏版本。</Notice>;
  if (!supported) {
    return (
      <Notice tone="warning" title="原版实例不能直接安装模组">
        请先在实例的“版本与加载器”中安装 Fabric、Forge 或 NeoForge，再通过
        Modrinth 获取模组。
      </Notice>
    );
  }

  return (
    <div className="modrinth-browser">
      <div className="modrinth-searchbar">
        <label className="modrinth-search-input">
          <SearchIcon />
          <input
            type="search"
            value={query}
            placeholder="搜索 Modrinth 模组"
            onChange={(event) => setQuery(event.target.value)}
          />
        </label>
        <select
          aria-label="排序方式"
          value={sort}
          onChange={(event) => setSort(event.target.value)}
        >
          <option value="relevance">相关性</option>
          <option value="downloads">下载量</option>
          <option value="updated">最近更新</option>
          <option value="newest">最新发布</option>
        </select>
        <button
          className="button button-secondary button-compact"
          type="button"
          aria-label="刷新搜索结果"
          disabled={loading}
          onClick={() => void runSearch(0, true)}
        >
          {loading ? <Spinner /> : <RefreshIcon />}
          刷新
        </button>
      </div>

      {error ? (
        <Notice tone="danger" title="Modrinth 请求失败" role="alert">
          {error}
        </Notice>
      ) : null}
      {installMessage ? (
        <Notice tone="success" title="安装完成">
          {installMessage}
        </Notice>
      ) : null}

      <div className={`modrinth-layout${showDetails ? " show-details" : ""}`}>
        <div className="modrinth-results">
          {loading && hits.length === 0 ? (
            <div className="mods-loading">
              <Spinner /> 正在搜索 Modrinth
            </div>
          ) : null}
          {!loading && !error && hits.length === 0 ? (
            <div className="mods-loading">没有找到兼容的模组。</div>
          ) : null}
          {hits.map((hit) => (
            <button
              type="button"
              key={hit.projectId}
              className={`modrinth-hit${selected?.projectId === hit.projectId ? " is-selected" : ""}`}
              aria-pressed={selected?.projectId === hit.projectId}
              onClick={() => { setShowDetails(true); void openDetails(hit); }}
            >
              <ProjectIcon hit={hit} />
              <span className="modrinth-hit-copy">
                <span className="modrinth-hit-title">
                  <strong>{hit.title}</strong>
                  {installedProjectIds.has(hit.projectId) ? (
                    <StatusBadge tone="success" label="已安装" />
                  ) : null}
                </span>
                <span className="modrinth-hit-description">{hit.description}</span>
                <span className="modrinth-hit-meta">
                  {hit.author || "未知作者"} · {formatCount(hit.downloads)} 次下载 ·{" "}
                  {hit.dateModified.slice(0, 10)}
                </span>
              </span>
            </button>
          ))}
          {hits.length < totalHits ? (
            <button
              className="button button-secondary"
              type="button"
              disabled={loading}
              onClick={() => void runSearch(hits.length, false)}
            >
              {loading ? <Spinner /> : null}
              加载更多（{hits.length}/{totalHits}）
            </button>
          ) : null}
        </div>

        <div className="modrinth-detail" key={selected?.projectId}>
          <button type="button" className="modrinth-back text-button" onClick={() => setShowDetails(false)}>← 返回搜索结果</button>
          {!selected ? (
            <div className="mods-loading">选择左侧模组查看兼容版本。</div>
          ) : (
            <>
              <div className="modrinth-detail-head">
                <ProjectIcon key={selected.projectId} hit={selected} />
                <div>
                  <h3>{selected.title}</h3>
                  <p>{selected.description}</p>
                  <div className="match-tags"><span>Minecraft {gameVersion}</span><span>{LOADER_LABELS[loader]}</span></div>
                </div>
              </div>
              <div className="modrinth-version-controls">
                <strong>兼容版本</strong>
                <label className="checkbox">
                  <input
                    type="checkbox"
                    checked={includeBeta}
                    onChange={(event) => setIncludeBeta(event.target.checked)}
                  />
                  <span>Beta</span>
                </label>
                <label className="checkbox">
                  <input
                    type="checkbox"
                    checked={includeAlpha}
                    onChange={(event) => setIncludeAlpha(event.target.checked)}
                  />
                  <span>Alpha</span>
                </label>
              </div>
              {versionsBusy ? (
                <div className="mods-loading">
                  <Spinner /> 正在读取兼容版本
                </div>
              ) : null}
              {versionsError ? (
                <Notice tone="danger" title="版本读取失败">
                  {versionsError}
                </Notice>
              ) : null}
              <ul className="modrinth-versions">
                {compatibleVersions.map((version) => (
                  <li key={version.id}>
                    <span>
                      <strong title={version.versionNumber || version.name}>{version.versionNumber || version.name}</strong>
                      <small>
                        {version === recommended ? "推荐稳定版" : version.versionType === "release" ? "稳定版" : version.versionType} · {version.datePublished.slice(0, 10)} ·{" "}
                        {version.files.find((file) => file.primary)?.filename ??
                          version.files[0]?.filename}
                      </small>
                    </span>
                    <button
                      className={version === recommended && desktop ? "button button-primary button-compact" : "button button-secondary button-compact"}
                      type="button"
                      disabled={planBusy || !desktop}
                      title={desktop ? "查看依赖和安装计划" : "请在桌面端安装"}
                      onClick={() => void openPlan(version)}
                    >
                      <DownloadIcon />
                      安装计划
                    </button>
                  </li>
                ))}
                {!versionsBusy && !versionsError && compatibleVersions.length === 0 ? (
                  <li className="muted-note">
                    没有匹配当前游戏版本与加载器的已发布版本。可尝试显示 Beta/Alpha。
                  </li>
                ) : null}
              </ul>
            </>
          )}
        </div>
      </div>

      <Modal
        open={planOpen}
        onClose={() => {
          if (!installing) {
            setPlanOpen(false);
          }
        }}
        title="安装计划"
        description={
          plan?.primary
            ? `安装至「${instance.name}」`
            : "正在解析依赖与兼容性"
        }
        size="large"
        closeDisabled={installing}
        footer={
          <>
            <button
              className="button button-secondary"
              type="button"
              disabled={installing}
              onClick={() => setPlanOpen(false)}
            >
              取消
            </button>
            <button
              className="button button-primary"
              type="button"
              disabled={
                installing ||
                planBusy ||
                !plan?.primary ||
                planBlockingCount(plan) > 0
              }
              onClick={() => void confirmInstall()}
            >
              {installing ? <Spinner /> : <DownloadIcon />}
              确认安装
            </button>
          </>
        }
      >
        {planBusy || !plan ? (
          <div className="mods-loading">
            <Spinner /> 正在解析必需依赖、可选依赖和不兼容项
          </div>
        ) : (
          <div className="plan-summary">
            <PlanSection title="主要模组" entries={plan.primary ? [plan.primary] : []} />
            <PlanSection title="必需依赖" entries={plan.required} />
            <PlanSection title="可选依赖" entries={plan.optional} optional />
            <PlanSection title="已满足" entries={plan.satisfied} satisfied />
            <PlanSection title="内嵌依赖" entries={plan.embedded} embedded />
            {planBlockingCount(plan) > 0 ? (
              <Notice tone="danger" title="存在阻断问题">
                <ul className="recovery-issue-list">
                  {blockingIssues(plan).map((issue, index) => (
                    <li key={`${issue.kind}-${index}`}>
                      <WarningIcon />
                      {issue.message}
                    </li>
                  ))}
                </ul>
              </Notice>
            ) : null}
            {plan.conflicts.length > 0 ? (
              <Notice tone="warning" title="需要保留的冲突">
                <ul className="recovery-issue-list">
                  {plan.conflicts.map((issue, index) => (
                    <li key={`${issue.kind}-${index}`}>{issue.message}</li>
                  ))}
                </ul>
              </Notice>
            ) : null}
            <p className="plan-total">
              预计下载 {formatBytes(plan.totalBytes)} · {plan.downloadItems.length} 个文件
            </p>
          </div>
        )}
      </Modal>
    </div>
  );
}

function PlanSection({
  title,
  entries,
  optional,
  satisfied,
  embedded,
}: {
  title: string;
  entries: ModrinthPlanEntry[];
  optional?: boolean;
  satisfied?: boolean;
  embedded?: boolean;
}) {
  if (entries.length === 0) {
    return null;
  }
  return (
    <section className="plan-section">
      <h3>
        {title}
        {optional ? <small>由用户决定，不会自动安装</small> : null}
        {satisfied ? <small>当前实例已满足</small> : null}
        {embedded ? <small>已内嵌，不重复下载</small> : null}
      </h3>
      <ul>
        {entries.map((entry) => (
          <li key={`${entry.projectId}-${entry.versionId}`}>
            <span>{entry.name}</span>
            <small>
              {entry.versionNumber} · {formatBytes(entry.file.size)}
            </small>
          </li>
        ))}
      </ul>
    </section>
  );
}

function blockingIssues(plan: ModrinthPlan) {
  return [
    ...plan.missing,
    ...plan.unresolved,
    ...plan.incompatible,
    ...plan.conflicts,
    ...plan.cycles,
  ].filter((issue) => issue.blocking);
}

function planBlockingCount(plan: ModrinthPlan | null): number {
  return plan ? blockingIssues(plan).length : 0;
}

function formatCount(value: number): string {
  if (value >= 1_000_000) {
    return `${(value / 1_000_000).toFixed(1)}M`;
  }
  if (value >= 1_000) {
    return `${(value / 1_000).toFixed(1)}K`;
  }
  return String(value);
}
