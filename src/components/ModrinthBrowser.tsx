import { useEffect, useMemo, useRef, useState } from "react";
import {
  listModrinthProjectVersions,
  isTauriRuntime,
  installModrinth,
  planModrinthInstall,
  recommendModVersions,
  type ModRecommendationReport,
  type RecommendationCompatibilityStatus,
  type GameInstance,
  type LoaderKind,
  type ModrinthPlan,
  type ModrinthPlanEntry,
  type ModrinthSearchHit,
  type ModrinthVersion,
} from "../api";
import { errorMessage, formatBytes, LOADER_LABELS } from "../lib/format";
import { DownloadIcon, Spinner } from "./Icons";
import { ModIntro } from "./ModIntro";
import { ModIcon } from "./ModReview";
import { installBatch, planBatch, type PlannedMod } from "../lib/modPlan";
import { Modal, Notice } from "./Primitives";

export const statusLabel: Record<RecommendationCompatibilityStatus, string> = {
  compatible: "静态检查通过",
  compatibleWithDependencies: "需要安装前置",
  requiresChanges: "需调整其他模组",
  unverified: "待验证",
  incompatible: "存在冲突",
  unavailable: "暂不可用",
};

export function verified(status?: RecommendationCompatibilityStatus | null) {
  return (
    status === "compatible" || status === "compatibleWithDependencies" || status === "requiresChanges"
  );
}

function channel(version: ModrinthVersion) {
  if (version.versionType !== "release") return version.versionType;
  const tokens = version.versionNumber.toLowerCase().split(/[^a-z0-9]+/);
  if (tokens.some((t) => /^(alpha|dev|snapshot)[0-9]*$/.test(t))) return "alpha";
  if (tokens.some((t) => /^(beta|pre|rc)[0-9]*$/.test(t))) return "beta";
  return "release";
}

function ProjectIcon({ hit }: { hit: ModrinthSearchHit }) {
  return (
    <ModIcon
      name={hit.title}
      cacheKey={null}
      fallback={hit.iconUrl}
      projectId={hit.projectId}
      className="modrinth-icon"
    />
  );
}

export function ModrinthBrowser({
  instance,
  selected,
  installedVersions,
  onInstalled,

  items,
  onAdd,
}: {
  items: PlannedMod[];
  onAdd: (item: PlannedMod) => void;
  instance: GameInstance;
  selected: ModrinthSearchHit;
  installedVersions: Set<string>;
  onInstalled: () => Promise<void> | void;
}) {
  const loader = instance.loader?.kind ?? "vanilla";
  const [view, setView] = useState<"download" | "intro">("download");
  const [mc, setMc] = useState(instance.minecraftVersion ?? "");
  const [kind, setKind] = useState<LoaderKind>(loader);
  const currentInstance = mc === instance.minecraftVersion && kind === loader;
  const supported = loader !== "vanilla";
  const [versions, setVersions] = useState<ModrinthVersion[]>([]);
  const [report, setReport] = useState<ModRecommendationReport>();
  const [checking, setChecking] = useState(false);
  const [checkError, setCheckError] = useState("");
  const [versionsBusy, setVersionsBusy] = useState(false);
  const [versionsError, setVersionsError] = useState<string | null>(null);
  const [includeBeta, setIncludeBeta] = useState(false);
  const [includeAlpha, setIncludeAlpha] = useState(false);
  const [target, setTarget] = useState<ModrinthVersion | null>(null);
  const [installMessage, setInstallMessage] = useState<string | null>(null);
  const detailId = useRef(0);
  const desktop = isTauriRuntime();

  const gameVersion = instance.minecraftVersion?.trim() ?? "";
  const filterLoader = kind.toLowerCase();
  const compatibleVersions = useMemo(
    () =>
      versions
        .filter(
          (version) =>
            version.gameVersions.includes(mc) &&
            version.loaders.some((kind) => kind.toLowerCase() === filterLoader) &&
            (version.versionType === "release" ||
              (version.versionType === "beta" && includeBeta) ||
              (version.versionType === "alpha" && includeAlpha)),
        )
        .sort((a, b) => b.datePublished.localeCompare(a.datePublished)),
    [mc, includeAlpha, includeBeta, filterLoader, versions],
  );

  const candidates = new Map(report?.candidates.map((c) => [c.versionId, c]));
  const recommended = compatibleVersions.find((v) => {
    const c = candidates.get(v.id);
    return (
      report &&
      !report.stale &&
      v.id === report.recommendedVersionId &&
      c?.recommended &&
      c.installable &&
      verified(c.compatibilityStatus) &&
      !c.blockingIssues.length
    );
  });
  const ordered = recommended
    ? [recommended, ...compatibleVersions.filter((v) => v !== recommended)]
    : compatibleVersions;

  const checkId = useRef(0);
  function clearCheck() {
    checkId.current++;
    setChecking(false);
    setReport(undefined);
    setCheckError("");
  }

  async function checkInstance(withBeta = includeBeta) {
    if (!selected || checking) return;
    clearCheck();
    const current = checkId.current;
    setChecking(true);
    try {
      const result = await recommendModVersions(instance.id, selected.projectId, {
        includeBeta: withBeta,
        includeAlpha,
        refresh: Boolean(report || checkError),
      });
      if (
        current === checkId.current &&
        result.instanceId === instance.id &&
        result.projectId === selected.projectId
      )
        setReport(result);
    } catch (reason) {
      if (current === checkId.current) setCheckError(errorMessage(reason));
    } finally {
      if (current === checkId.current) setChecking(false);
    }
  }
  useEffect(
    () => () => {
      checkId.current++;
      detailId.current++;
    },
    [],
  );

  useEffect(() => {
    void openDetails(selected);
  }, [selected.projectId]);

  async function openDetails(hit: ModrinthSearchHit, nextMc = gameVersion, nextKind = loader) {
    setView("download");
    if (hit.projectId !== selected?.projectId) {
      setIncludeBeta(false);
      setIncludeAlpha(false);
    }
    setMc(nextMc);
    setKind(nextKind);
    const current = ++detailId.current;
    clearCheck();

    setVersions([]);
    setVersionsError(null);
    setVersionsBusy(true);
    setTarget(null);
    setInstallMessage(null);
    try {
      const items = await listModrinthProjectVersions(hit.projectId, nextMc, nextKind);
      if (current === detailId.current)
        setVersions(items.map((v) => ({ ...v, versionType: channel(v) })));
    } catch (reason) {
      if (current === detailId.current) setVersionsError(errorMessage(reason));
    } finally {
      if (current === detailId.current) setVersionsBusy(false);
    }
  }

  if (!gameVersion)
    return (
      <Notice tone="warning" title="未识别 Minecraft 版本">
        请先在实例管理中确认游戏版本。
      </Notice>
    );
  if (!supported) {
    return (
      <Notice tone="warning" title="原版实例不能直接安装模组">
        请先在实例的“版本与加载器”中安装 Fabric、Forge 或 NeoForge，再通过 Modrinth 获取模组。
      </Notice>
    );
  }

  return (
    <>
      {installMessage && (
        <Notice tone="success" title="安装完成">
          {installMessage}
        </Notice>
      )}
      <div className="modrinth-detail-head">
        <ProjectIcon key={selected.projectId} hit={selected} />
        <div>
          <h3>{selected.title}</h3>
          <p>
            {selected.author || "未知作者"} · {formatCount(selected.downloads)} 次下载
          </p>
        </div>
      </div>
      <div className="mod-sections" role="tablist" aria-label="模组详情">
        <button role="tab" aria-selected={view === "intro"} onClick={() => setView("intro")}>
          介绍
        </button>
        <button role="tab" aria-selected={view === "download"} onClick={() => setView("download")}>
          下载
        </button>
      </div>
      {view === "intro" ? (
        <ModIntro hit={selected} />
      ) : (
        <>
          <div className="mod-filters">
            <label>
              Minecraft
              <select
                aria-label="Minecraft 版本"
                value={mc}
                onChange={(e) => void openDetails(selected, e.target.value, kind)}
              >
                {[...new Set([gameVersion, ...selected.versions.slice().reverse()])].map((v) => (
                  <option key={v} value={v}>
                    {v}
                    {v === gameVersion ? " · 当前" : ""}
                  </option>
                ))}
              </select>
            </label>
            <label>
              加载器
              <select
                aria-label="加载器"
                value={kind}
                onChange={(e) => void openDetails(selected, mc, e.target.value as LoaderKind)}
              >
                {(["neoForge", "forge", "fabric"] as const).map((k) => (
                  <option key={k} value={k}>
                    {LOADER_LABELS[k]}
                    {k === loader ? " · 当前" : ""}
                  </option>
                ))}
              </select>
            </label>
          </div>
          {!currentInstance && (
            <div className="mod-mismatch">
              当前筛选与实例不符，仅供浏览。
              <button className="text-button" onClick={() => void openDetails(selected)}>
                恢复当前实例
              </button>
            </div>
          )}
          <div className="modrinth-version-controls">
            <strong>可用版本</strong>
            <label className="checkbox">
              <input
                type="checkbox"
                checked={includeBeta}
                onChange={(event) => {
                  clearCheck();
                  setIncludeBeta(event.target.checked);
                }}
              />
              <span>Beta</span>
            </label>
            <label className="checkbox">
              <input
                type="checkbox"
                checked={includeAlpha}
                onChange={(event) => {
                  clearCheck();
                  setIncludeAlpha(event.target.checked);
                }}
              />
              <span>Alpha</span>
            </label>
          </div>
          {versionsBusy ? (
            <div className="mods-loading">
              <Spinner /> 正在读取版本
            </div>
          ) : null}
          {versionsError ? (
            <Notice tone="danger" title="版本读取失败">
              {versionsError}
            </Notice>
          ) : null}
          {desktop && currentInstance && compatibleVersions.length > 0 && (
            <section className="mod-check" aria-live="polite">
              <div>
                <strong>
                  {checking
                    ? "正在核对本实例的依赖"
                    : checkError
                      ? "检查失败"
                      : report?.stale
                        ? "缓存已过期"
                        : recommended
                          ? "推荐 " + recommended.versionNumber
                          : report
                            ? "已检查的版本中暂无推荐"
                            : "按当前实例推荐"}
                </strong>
                <button className="text-button" disabled={checking} onClick={() => void checkInstance()}>
                  {checking ? <Spinner /> : report || checkError ? "重新检查" : "检查兼容性"}
                </button>
              </div>
              <p>
                {checking
                  ? "正在检查候选 JAR 和已安装模组，首次检查可能较慢。"
                  : checkError ||
                    (report?.stale
                      ? "请联网重新检查，安装时会再次核对。"
                      : recommended
                        ? candidates.get(recommended.id)?.recommendationReason
                        : report
                          ? "可展开下方的检查结果查看原因，未检查的版本会在生成计划时验证。"
                          : "检查会下载候选 JAR 到缓存，不会修改实例。")}
              </p>
              {!!report?.warnings.length && (
                <details>
                  <summary>检查说明</summary>
                  {report.warnings.join(" ")}
                </details>
              )}
            </section>
          )}
          <ul className="modrinth-versions">
            {ordered.map((version) => {
              const c = report?.stale ? undefined : candidates.get(version.id);
              const blocked =
                c && (!c.installable || !verified(c.compatibilityStatus) || !!c.blockingIssues.length);
              const saved = items.find((i) => i.projectId === selected.projectId);
              const match = saved?.versionId === version.id;
              const file = version.files.find((f) => f.primary) ?? version.files[0];
              return (
                <li key={version.id}>
                  <span>
                    <strong
                      className={installedVersions.has(version.id) ? "mod-current" : ""}
                      title={version.versionNumber || version.name}
                    >
                      {version.versionNumber || version.name}
                    </strong>
                    <small>
                      {installedVersions.has(version.id) ? "已安装 · " : ""}
                      {version === recommended ? "推荐 · " : ""}
                      {version.versionType === "release" ? "正式版" : version.versionType} ·{" "}
                      {version.datePublished.slice(0, 10)} ·{" "}
                      {version.files.find((file) => file.primary)?.filename ??
                        version.files[0]?.filename}
                    </small>
                    {c && (
                      <details className={blocked ? "mod-block" : ""}>
                        <summary>{statusLabel[c.compatibilityStatus]}</summary>
                        {c.recommendationReason}
                        {c.blockingIssues.map((issue, i) => (
                          <p key={i}>{issue.message}</p>
                        ))}
                      </details>
                    )}
                  </span>
                  <div className="version-actions">
                    <button
                      className="text-button"
                      disabled={!currentInstance || !desktop || match}
                      onClick={() =>
                        onAdd({
                          title: selected.title,
                          projectId: selected.projectId,
                          versionId: version.id,
                          version: version.versionNumber || version.name,
                          iconUrl: selected.iconUrl,
                          size: file?.size ?? 0,
                          loader: kind,
                          gameVersion: mc,
                          includeBeta,
                          includeAlpha,
                        })
                      }
                    >
                      {match ? "已在计划" : saved ? "更换版本" : "放入计划"}
                    </button>
                    <button
                      className={
                        version === recommended && desktop
                          ? "button button-primary button-compact"
                          : "button button-secondary button-compact"
                      }
                      type="button"
                      disabled={!currentInstance || !desktop || Boolean(blocked)}
                      title={desktop ? "查看依赖和安装计划" : "请在桌面端安装"}
                      onClick={() => {
                        if (checking) clearCheck();
                        setTarget(version);
                      }}
                    >
                      <DownloadIcon />
                      {blocked ? "不可用" : "下载"}
                    </button>
                  </div>
                </li>
              );
            })}
            {!versionsBusy && !versionsError && compatibleVersions.length === 0 ? (
              <li className="muted-note">
                没有匹配当前游戏版本与加载器的已发布版本。可尝试显示 Beta/Alpha。
              </li>
            ) : null}
          </ul>
        </>
      )}
      {target && (
        <InstallPlanDialog
          instance={instance}
          versionId={target.id}
          autoDownload
          onFindAlternative={(withBeta) => {
            setTarget(null);
            setIncludeBeta(withBeta);
            void checkInstance(withBeta);
          }}
          includeBeta={includeBeta || target.versionType === "beta"}
          includeAlpha={includeAlpha || target.versionType === "alpha"}
          onClose={() => setTarget(null)}
          onSuccess={(message) => {
            setTarget(null);
            clearCheck();
            setInstallMessage(message);
            void onInstalled();
          }}
        />
      )}
    </>
  );
}

export function InstallPlanDialog({
  instance,
  versionId,
  includeBeta,
  includeAlpha,
  onClose,
  onSuccess,
  batch,
  autoDownload = false,
  checkedPlan,
  onFindAlternative,
}: {
  batch?: PlannedMod[];
  onFindAlternative?: (withBeta: boolean) => void;
  autoDownload?: boolean;
  checkedPlan?: ModrinthPlan;
  instance: GameInstance;
  versionId: string;
  includeBeta: boolean;
  includeAlpha: boolean;
  onClose: () => void;
  onSuccess: (message: string) => void | Promise<void>;
}) {
  const checkOnly = Boolean(checkedPlan);
  const [plan, setPlan] = useState<ModrinthPlan | null>(checkedPlan ?? null);
  const [approved, setApproved] = useState<string[]>([]);
  const [failure, setFailure] = useState<{ message: string; details?: string } | null>(null);
  const [attempt, setAttempt] = useState(0);
  const [installing, setInstalling] = useState(false);
  function fail(reason: unknown) {
    const details = (reason as { technicalDetails?: string } | null)?.technicalDetails;
    setFailure({ message: errorMessage(reason), details });
    setApproved([]);
    setPlan(null);
  }
  useEffect(() => {
    if (checkedPlan) return;
    let active = true;
    const timer = setTimeout(() => {
      (batch
        ? planBatch(instance.id, batch)
        : planModrinthInstall(instance.id, versionId, includeBeta, includeAlpha)
      )
        .then((value) => {
          if (active) setPlan(value);
        })
        .catch((reason) => {
          if (active) fail(reason);
        });
    }, 0);
    return () => {
      clearTimeout(timer);
      active = false;
    };
  }, [instance.id, versionId, includeBeta, includeAlpha, attempt, batch, checkedPlan]);

  const blockers = plan ? blockingIssues(plan) : [];
  const warnings = plan?.conflicts.filter((issue) => !issue.blocking) ?? [];
  const ready =
    plan?.primary &&
    !blockers.length &&
    plan.replacements.every((item) => item.canConfirm && approved.includes(item.confirmationToken));
  const satisfied = ready && !plan.downloadItems.length && !plan.replacements.length;

  const started = useRef<ModrinthPlan | null>(null);
  const simple =
    autoDownload &&
    ready &&
    !satisfied &&
    !warnings.length &&
    !plan.required.length &&
    !plan.replacements.length &&
    !plan.optional.length;
  useEffect(() => {
    if (simple && started.current !== plan) {
      started.current = plan;
      void confirmInstall();
    }
  }, [simple, plan]);
  async function confirmInstall() {
    if (!plan || !ready || installing) return;
    setInstalling(true);
    try {
      const report = batch
        ? await installBatch(
            instance.id,
            batch,
            plan.planToken,
            plan.replacements.filter((item) => approved.includes(item.confirmationToken)),
          )
        : await installModrinth(
            instance.id,
            versionId,
            includeBeta,
            includeAlpha,
            plan.planToken,
            plan.replacements.filter((item) => approved.includes(item.confirmationToken)),
          );
      await onSuccess(
        `已安装 ${report.installed.length} 个文件 · ${formatBytes(report.bytes)}` +
          (report.conflicts.length ? ` · 已保留 ${report.conflicts.length} 项冲突` : ""),
      );
    } catch (reason) {
      fail(reason);
    } finally {
      setInstalling(false);
    }
  }
  return (
    <Modal
      open
      onClose={onClose}
      title={
        checkOnly
          ? "计划兼容性检查"
          : batch
            ? "下载全部模组"
            : blockers.length
              ? "模组兼容性检查"
              : plan?.required.length
                ? "需要前置模组"
                : "下载模组"
      }
      description={`安装至「${instance.name}」`}
      size="large"
      closeDisabled={installing || Boolean(simple)}
      footer={
        <>
          <button
            className="button button-secondary"
            disabled={installing || Boolean(simple)}
            onClick={onClose}
          >
            {checkOnly || blockers.length || satisfied ? "关闭" : "取消"}
          </button>
          {failure ? (
            <button
              className="button button-primary"
              onClick={() => {
                setFailure(null);
                setAttempt((n) => n + 1);
              }}
            >
              重试
            </button>
          ) : blockers.length && onFindAlternative ? (
            <button className="button button-primary" onClick={() => onFindAlternative(true)}>
              查找兼容版本{!includeBeta && "（含 Beta）"}
            </button>
          ) : checkOnly || blockers.length || satisfied ? null : (
            <button
              className="button button-primary"
              disabled={installing || !ready || !!satisfied}
              onClick={() => void confirmInstall()}
            >
              {installing ? <Spinner /> : <DownloadIcon />}
              {installing
                ? "正在下载"
                : plan?.replacements.length
                  ? "确认调整并下载"
                  : batch
                    ? "全部下载"
                    : plan?.required.length
                      ? "一键下载含前置"
                      : "确认下载"}
            </button>
          )}
        </>
      }
    >
      {failure ? (
        <Notice tone="danger" title={failure.message}>
          {failure.details && (
            <details>
              <summary>技术详情</summary>
              {failure.details}
            </details>
          )}
        </Notice>
      ) : !plan ? (
        <div className="mods-loading">
          <Spinner /> 正在检查版本与依赖
        </div>
      ) : (
        <div className="plan-summary">
          {checkOnly && !blockers.length && (
            <Notice tone="success" title="未发现新增阻断">
              {plan.replacements.length ? "下载时需要确认版本调整。" : "已检查计划内模组和当前实例。"}
            </Notice>
          )}
          {satisfied && (
            <Notice tone="info" title="已安装所选版本">
              无需重复下载。
            </Notice>
          )}
          <PlanSection
            title={batch ? "计划内模组" : "主要模组"}
            entries={[
              ...(plan.primary ? [plan.primary] : []),
              ...plan.required.filter((e) => batch?.some((i) => i.versionId === e.versionId)),
            ]}
          />
          {!blockers.length &&
            onFindAlternative &&
            plan.replacements.some((r) => r.projectId !== plan.primary?.projectId) && (
              <button
                type="button"
                className="text-button"
                disabled={installing}
                onClick={() => onFindAlternative(true)}
              >
                查找可保留现有前置的组合{!includeBeta && "（含 Beta）"}
              </button>
            )}
          {!blockers.length &&
            plan.replacements.map((item) => (
              <label className="mod-review" key={item.confirmationToken}>
                {!checkOnly && (
                  <input
                    type="checkbox"
                    checked={approved.includes(item.confirmationToken)}
                    disabled={installing || !item.canConfirm || !!blockers.length}
                    onChange={(event) =>
                      setApproved(
                        event.currentTarget.checked
                          ? [...approved, item.confirmationToken]
                          : approved.filter((id) => id !== item.confirmationToken),
                      )
                    }
                  />
                )}
                <span>
                  <strong>{item.projectName}</strong>　
                  {item.installedStatus === "missing" ? "文件缺失" : item.installedVersionNumber} →{" "}
                  <b className="mod-version">{item.targetVersionNumber}</b>
                  <small>{item.reason}</small>
                  <small>
                    {checkOnly
                      ? "待确认"
                      : item.installedStatus === "missing"
                        ? "同意重新下载"
                        : item.canConfirm
                          ? "同意替换"
                          : "无法替换"}{" "}
                    · {item.targetFileName}
                  </small>
                </span>
              </label>
            ))}
          {blockers.length > 0 ? (
            <Notice tone="danger" title="请先解决以下问题">
              <ul className="recovery-issue-list">
                {blockers.map((issue, index) => (
                  <li key={`${issue.kind}-${index}`}>{issue.message}</li>
                ))}
              </ul>
            </Notice>
          ) : null}
          {warnings.length > 0 ? (
            <Notice tone="warning" title="需要保留的冲突">
              <ul className="recovery-issue-list">
                {warnings.map((issue, index) => (
                  <li key={`${issue.kind}-${index}`}>{issue.message}</li>
                ))}
              </ul>
            </Notice>
          ) : null}
          <PlanSection
            title={blockers.length ? "所需前置" : "必需前置 · 将一并下载"}
            entries={plan.required.filter((e) => !batch?.some((i) => i.versionId === e.versionId))}
          />
          <PlanSection title="可选依赖" entries={plan.optional} optional />
          <PlanSection
            title={blockers.length ? "当前已安装" : "已满足 · 保留现有版本"}
            entries={plan.satisfied}
            satisfied
          />
          <PlanSection title="内嵌依赖" entries={plan.embedded} embedded />
          {!blockers.length && (
            <p className="plan-total">
              预计下载 {formatBytes(plan.totalBytes)} · {plan.downloadItems.length} 个文件
            </p>
          )}
        </div>
      )}
    </Modal>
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

export function blockingIssues(plan: ModrinthPlan) {
  return [
    ...plan.missing,
    ...plan.unresolved,
    ...plan.incompatible,
    ...plan.conflicts,
    ...plan.cycles,
  ].filter((issue) => issue.blocking);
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
