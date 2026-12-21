import { useEffect, useMemo, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { isTauriRuntime } from "../api";
import { errorMessage } from "../lib/format";
import { getIcon, preview, type Candidate, type ModIssue } from "../lib/modManager";
import { Modal, Notice } from "./Primitives";
import { Spinner } from "./Icons";

export function ModIcon({
  name,
  cacheKey,
  fallback,
  projectId,
  className = "mod-icon",
}: {
  name: string;
  cacheKey: string | null;
  fallback?: string | null;
  projectId?: string;
  className?: string;
}) {
  const [icon, setIcon] = useState<string>();
  const [remote, setRemote] = useState<string>();
  const [failed, setFailed] = useState<string[]>([]);
  useEffect(() => {
    let active = true;
    setIcon(undefined);
    setRemote(undefined);
    setFailed([]);
    if (cacheKey)
      void getIcon(cacheKey)
        .then((payload) => {
          if (active) setIcon(payload?.dataUrl);
        })
        .catch(() => {});
    return () => {
      active = false;
    };
  }, [cacheKey, projectId, fallback]);
  const valid = [icon, fallback].find(
    (url) =>
      url &&
      !failed.includes(url) &&
      (url.startsWith("data:image/") ||
        url.startsWith("https://cdn.modrinth.com/") ||
        url.startsWith("https://media.forgecdn.net/") ||
        url.startsWith("https://mediafilez.forgecdn.net/")),
  );
  useEffect(() => {
    if (!isTauriRuntime() || !projectId || valid) return;
    let active = true;
    const timer = setTimeout(
      () =>
        void invoke<string | null>("mod_project_icon", { projectId })
          .then((data) => {
            if (active && data?.startsWith("data:image/")) setRemote(data);
          })
          .catch(() => {}),
      200,
    );
    return () => {
      active = false;
      clearTimeout(timer);
    };
  }, [valid, projectId]);
  const url = valid || remote;
  const hue = Array.from(projectId || name).reduce((sum, c) => sum + c.charCodeAt(0), 0) % 360;
  return (
    <span
      className={className}
      aria-hidden="true"
      style={{
        background: `color-mix(in srgb, hsl(${hue} 50% 50%) 16%, var(--surface))`,
        color: `color-mix(in srgb, hsl(${hue} 48% 50%) 40%, var(--text))`,
      }}
    >
      {url && !failed.includes(url) ? (
        <img
          key={url}
          src={url}
          alt=""
          loading="lazy"
          referrerPolicy="no-referrer"
          onError={() => setFailed((prev) => [...prev, url])}
        />
      ) : (
        (name.trim()[0] || "M").toUpperCase()
      )}
    </span>
  );
}

export function fixHint(issue: ModIssue) {
  const related = issue.relatedModName || issue.relatedModId || "对应前置";
  const required = issue.requiredVersion ? "（需要 " + issue.requiredVersion + "）" : "";
  switch (issue.suggestedAction) {
    case "installDependency": return "安装 " + related + required;
    case "enableDependency": return "在已安装列表启用 " + related;
    case "updateDependency": return "在版本列表升级 " + related + required;
    case "downgradeDependency": return "在版本列表回退 " + related + required;
    case "disableMod": return "先禁用冲突的一方，再检查兼容性和依赖。";
    case "removeDuplicate": return "保留与当前实例兼容的一份，备份后移除其余副本。";
    case "changeLoader": return "换用与此实例加载器匹配的模组版本。";
    case "manualReview":
      if (issue.code === "incompatibleJavaVersion") return "在实例设置中选择匹配的 Java" + required;
      if (issue.code === "incompatibleMinecraftVersion") return "查找适用于当前 Minecraft 的版本。";
      return "";
  }
}

export function Issues({ issues, search, locate }: {
  issues: ModIssue[]; search?: (query: string) => void; locate?: (name: string) => void;
}) {
  if (!issues.length) return null;
  const count = issues.filter((i) => i.blocking).length;
  return (
    <details className="mod-issues" open={count > 0}>
      <summary>
        {count ? `${count} 项阻断 · ` : ""}
        {issues.length} 条兼容性提示
      </summary>
      {[...issues]
        .sort((a, b) => Number(b.blocking) - Number(a.blocking))
        .map((issue, index) => (
          <div key={index} className={issue.blocking ? "mod-block" : ""}>
            <strong>{issue.blocking ? "阻断" : issue.severity === "warning" ? "警告" : "提示"}</strong>　
            {issue.message}
            {fixHint(issue) && <small className="mod-fix">建议 · {fixHint(issue)}</small>}
            {issue.affectedFiles.length > 0 && <small className="mod-fix">
              相关文件 {issue.affectedFiles.map(file => locate ?
                <button type="button" className="text-button" key={file}
                  onClick={() => locate(file.split("/").pop() || file)}>{file}</button>
                : <span key={file}>{file}　</span>)}
            </small>}
            {search &&
              issue.relatedModId &&
              ["installDependency", "updateDependency", "downgradeDependency"].includes(
                issue.suggestedAction,
              ) && (
                <button
                  className="text-button"
                  onClick={() => search(issue.relatedModName || issue.relatedModId!)}
                >
                  查找前置
                </button>
              )}
          </div>
        ))}
    </details>
  );
}

export function ImportReview({
  fromCatalog,
  items,
  instanceId,
  busy,
  onClose,
  onImport,
}: {
  fromCatalog?: boolean;
  items: Candidate[];
  instanceId: string;
  busy: boolean;
  onClose: () => void;
  onImport: (items: Candidate[]) => Promise<void>;
}) {
  const [selected, setSelected] = useState(() =>
    items.filter((i) => i.canImport && !i.requiresConfirmation),
  );
  const [review, setReview] = useState<{
    selection: Candidate[];
    issues: ModIssue[];
    failure?: string;
  }>();
  const [failure, setFailure] = useState("");
  const operations = useMemo(
    () => [
      ...Array.from(new Set(selected.flatMap((item) => item.replaceTargets))).map((relativePath) => ({
        kind: "delete" as const,
        relativePath,
      })),
      ...selected.map((item) => ({ kind: "add" as const, sourcePath: item.sourcePath })),
    ],
    [selected],
  );
  useEffect(() => {
    if (!operations.length) return;
    let active = true;
    const timer = setTimeout(() => {
      void preview(instanceId, operations)
        .then((result) => {
          if (active) setReview({ selection: selected, issues: result.introducedIssues });
        })
        .catch((reason) => {
          if (active) setReview({ selection: selected, issues: [], failure: errorMessage(reason) });
        });
    }, 150);
    return () => {
      active = false;
      clearTimeout(timer);
    };
  }, [instanceId, operations, selected]);
  const current = review?.selection === selected ? review : null;
  return (
    <Modal
      open
      title={fromCatalog ? "安装已下载的模组" : "导入本地模组"}
      description="原始文件将保留。替换现有文件需要单独勾选。"
      onClose={onClose}
      closeDisabled={busy}
      footer={
        <>
          <button className="button button-secondary" disabled={busy} onClick={onClose}>
            取消
          </button>
          <button
            className="button button-primary"
            disabled={busy || !selected.length || !current || !!current.failure}
            onClick={() => void onImport(selected).catch((reason) => setFailure(errorMessage(reason)))}
          >
            {busy && <Spinner />}
            {current?.issues.some((i) => i.blocking) ? "仍要导入" : "确认导入"} · {selected.length}
          </button>
        </>
      }
    >
      {items.map((item, index) => (
        <label className="mod-review" key={index}>
          <input
            type="checkbox"
            disabled={!item.canImport || busy}
            checked={selected.includes(item)}
            onChange={(event) =>
              setSelected(
                event.currentTarget.checked ? [...selected, item] : selected.filter((i) => i !== item),
              )
            }
          />
          <ModIcon name={item.name} cacheKey={item.iconCacheKey} />
          <span>
            <strong>{item.name}</strong> <b className="mod-version">{item.version}</b>
            <small>{item.fileName}</small>
            {item.requiresConfirmation && <small>同意替换 {item.replaceTargets.join("、")}</small>}
            {[item.error, item.parseError, ...item.warnings].filter(Boolean).map((message, i) => (
              <small key={i}>{message}</small>
            ))}
          </span>
        </label>
      ))}
      {selected.length > 0 && !current && (
        <div className="mods-loading">
          <Spinner /> 正在检查依赖
        </div>
      )}
      {current && <Issues issues={current.issues} />}
      {(failure || current?.failure) && (
        <Notice tone="danger" title="导入检查失败">
          {failure || current?.failure}
        </Notice>
      )}
    </Modal>
  );
}
