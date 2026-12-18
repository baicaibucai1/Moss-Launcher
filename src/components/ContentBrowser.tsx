import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { isTauriRuntime, searchModrinthMods, type ModrinthSearchHit, type GameInstance } from "../api";
import { ModrinthBrowser } from "./ModrinthBrowser";
import type { PlannedMod } from "../lib/modPlan";
import { formatBytes, errorMessage } from "../lib/format";
import { DownloadIcon, SearchIcon, RefreshIcon, Spinner } from "./Icons";
import { Notice } from "./Primitives";
import { ModIcon } from "./ModReview";

export type ResourceKind = "mod" | "shader" | "resourcepack";
export type Platform = "modrinth" | "curseforge";
type Project = {
  platform: Platform;
  hit?: ModrinthSearchHit;
  id: string;
  title: string;
  description: string;
  icon: string;
  downloads: number;
  slug: string;
  restricted: boolean;
};
type Version = {
  id: string;
  name: string;
  filename: string;
  channel: string;
  date: string;
  size: number;
  dependencies: number;
};
const labels = { mod: "模组", shader: "光影", resourcepack: "资源包" };
const paths = { mod: "mc-mods", shader: "shaders", resourcepack: "texture-packs" };
const count = new Intl.NumberFormat("zh-CN", { notation: "compact", maximumFractionDigits: 1 });
function projectKey(p: Project) {
  return (
    (p.slug || p.title)
      .toLowerCase()
      .trim()
      .replace(/[ _-]+/g, "-") || p.platform + p.id
  );
}
function mergeProjects(rows: Project[]) {
  const entries = new Map<string, Project>();
  for (const row of rows) {
    const key = projectKey(row);
    const existing = entries.get(key);
    if (!existing || (existing.restricted && !row.restricted) || (row.hit && !existing.hit))
      entries.set(key, row);
  }
  return [...entries.values()];
}

export function ContentBrowser({
  instance,
  kind,
  installedVersions,
  installedProjectIds,
  onInstalled,
  items,
  onAdd,
  initialQuery,
  onJar,
}: {
  instance: GameInstance;
  kind: ResourceKind;
  installedVersions: Set<string>;
  installedProjectIds: Set<string>;
  onInstalled: () => Promise<void>;
  items: PlannedMod[];
  onAdd: (item: PlannedMod) => void;
  initialQuery: string;
  onJar: (path: string) => Promise<void>;
}) {
  const [mirror, setMirror] = useState(
    () => localStorage.getItem("mossbridge.content.source") !== "official",
  );
  const [term, setTerm] = useState(kind === "mod" ? initialQuery : "");
  const [sort, setSort] = useState("relevance");
  const [offset, setOffset] = useState(0);
  const [revision, refresh] = useState(0);
  const [list, setList] = useState<Project[]>([]);
  const [selected, select] = useState<Project>();
  const [loading, setLoading] = useState(true);
  const [files, setFiles] = useState<Version[]>();
  const [error, setError] = useState("");
  const [detailError, setDetailError] = useState("");
  const [details, showDetails] = useState(false);
  const [intro, setIntro] = useState(false);
  const [pending, setPending] = useState("");
  const [notice, setNotice] = useState("");
  const [failure, setFailure] = useState("");
  const instanceId = instance.id;
  const platform = selected?.platform;
  const label = labels[kind];
  const website =
    selected &&
    (platform === "curseforge"
      ? "https://www.curseforge.com/minecraft/" + paths[kind] + "/" + encodeURIComponent(selected.slug)
      : "https://modrinth.com/" + kind + "/" + selected.id);
  function open(p?: Project) {
    select(p);
    setFiles(undefined);
    setDetailError("");
    setIntro(false);
  }
  useEffect(() => {
    let active = true;
    setLoading(true);
    setError("");
    if (!offset) {
      setList([]);
      open();
      showDetails(false);
    }
    const query = { instanceId, kind, mirror, term: term.trim(), offset, sort };
    const search = async (source: Platform): Promise<Project[]> => {
      if (kind === "mod" && source === "modrinth") {
        const loader = instance.loader?.kind;
        if (!loader || loader === "vanilla" || !instance.minecraftVersion)
          throw new Error("请先为当前实例设置模组加载器。");
        const result = await searchModrinthMods({
          query: query.term,
          gameVersion: instance.minecraftVersion,
          loader,
          offset,
          limit: 24,
          index: sort,
        });
        return result.hits.map((hit) => ({
          id: hit.projectId,
          title: hit.title,
          slug: hit.slug,
          description: hit.description,
          icon: hit.iconUrl || "",
          downloads: hit.downloads,
          restricted: false,
          platform: source,
          hit,
        }));
      }
      if (!isTauriRuntime()) return [];
      const data = await invoke<Project[]>("search_content", { query: { ...query, platform: source } });
      return data.map((p) => ({ ...p, platform: source }));
    };
    const timer = setTimeout(
      () => {
        const pages: Project[][] = [[], []];
        let finished = 0;
        const errors: string[] = [];
        const sources: Platform[] = ["modrinth", "curseforge"];
        sources.forEach(
          (source, index) =>
            void search(source)
              .then((page) => {
                pages[index] = page;
              })
              .catch((reason) => errors.push(errorMessage(reason)))
              .finally(() => {
                if (!active) return;
                finished++;
                const page = pages[0]
                  .flatMap((p, i) => (pages[1][i] ? [p, pages[1][i]] : [p]))
                  .concat(pages[1].slice(pages[0].length));
                if (sort === "downloads") page.sort((a, b) => b.downloads - a.downloads);
                // Prefer the dependency-aware project when both catalogs list the same item.
                const merged = mergeProjects(page);
                setList((prev) => (offset ? mergeProjects([...prev, ...merged]) : merged));
                if (!offset && merged.length)
                  select((old) =>
                    old ? (merged.find((p) => projectKey(p) === projectKey(old)) ?? old) : merged[0],
                  );
                if (finished === 2) {
                  setLoading(false);
                  setMore(pages.some((rows) => rows.length === 24));
                  if (errors.length)
                    setError(
                      merged.length ? "部分下载源暂时不可用，已显示可用结果。" : errors.join(" · "),
                    );
                }
              }),
        );
      },
      term ? 320 : 0,
    );
    return () => {
      active = false;
      clearTimeout(timer);
    };
  }, [
    instanceId,
    kind,
    mirror,
    term,
    offset,
    revision,
    sort,
    instance.minecraftVersion,
    instance.loader?.kind,
  ]);
  const [more, setMore] = useState(false);
  useEffect(() => {
    setFiles(undefined);
    setDetailError("");
    setIntro(false);
    if (!selected || selected.restricted || selected.hit) return;
    let active = true;
    void invoke<Version[]>("content_versions", {
      query: { instanceId, kind, platform, mirror, project: selected.id },
    })
      .then((v) => {
        if (active) setFiles(v);
      })
      .catch((e) => {
        if (active) setDetailError(errorMessage(e));
      });
    return () => {
      active = false;
    };
  }, [instanceId, kind, platform, mirror, selected]);
  async function download(file: Version) {
    if (!selected || pending) return;
    setPending(file.id);
    setNotice("");
    setFailure("");
    try {
      const result = await invoke<{ installed: boolean; jar: string | null }>("download_content", {
        query: { instanceId, kind, platform, mirror, project: selected.id, version: file.id },
      });
      if (result.jar) {
        await onJar(result.jar);
        return;
      }
      setNotice(
        (result.installed ? "已下载到 " : "文件已存在于 ") +
          (kind === "shader" ? "shaderpacks/" : "resourcepacks/") +
          file.filename,
      );
    } catch (e) {
      setFailure(errorMessage(e));
    } finally {
      setPending("");
    }
  }
  function icon(p: Project) {
    return (
      <ModIcon
        name={p.title}
        className="modrinth-icon"
        cacheKey={null}
        fallback={p.icon}
        projectId={p.hit?.projectId}
      />
    );
  }
  return (
    <div className="modrinth-browser content-browser">
      <div className="modrinth-searchbar">
        <label className="modrinth-search-input">
          <SearchIcon />
          <input
            type="search"
            placeholder={"搜索" + label}
            value={term}
            onChange={(e) => {
              setTerm(e.target.value);
              setOffset(0);
            }}
          />
        </label>
        {kind === "mod" && (
          <select
            aria-label="排序方式"
            value={sort}
            onChange={(e) => {
              setSort(e.target.value);
              setOffset(0);
            }}
          >
            <option value="relevance">相关性</option>
            <option value="downloads">下载量</option>
            <option value="updated">最近更新</option>
            <option value="newest">最新发布</option>
          </select>
        )}
        <select
          aria-label="下载线路"
          value={mirror ? "mirror" : "official"}
          onChange={(e) => {
            setMirror(e.target.value === "mirror");
            setOffset(0);
            localStorage.setItem("mossbridge.content.source", e.target.value);
          }}
        >
          <option value="mirror">国内优先 · MCIM</option>
          <option value="official">仅官方源</option>
        </select>
        <button
          className="button button-secondary button-compact"
          aria-label="刷新资源"
          onClick={() => {
            setOffset(0);
            refresh((r) => r + 1);
          }}
        >
          <RefreshIcon />
          刷新
        </button>
      </div>
      {error && (
        <Notice tone={list.length ? "warning" : "danger"} title={list.length ? "部分结果" : "搜索失败"}>
          {error}
        </Notice>
      )}
      {pending && (
        <div className="content-note" role="status">
          <Spinner /> 正在下载并校验，可在任务中心查看进度或取消。
        </div>
      )}
      {notice && (
        <div className="content-note" role="status">
          {notice}
        </div>
      )}
      {failure && (
        <Notice tone="danger" title="下载失败">
          {failure}
        </Notice>
      )}
      <div className={"modrinth-layout" + (details ? " show-details" : "")}>
        <div className="modrinth-results">
          {list.map((p) => (
            <button
              type="button"
              className={
                "modrinth-hit" +
                (p.id === selected?.id && p.platform === selected.platform ? " is-selected" : "")
              }
              key={p.platform + p.id}
              onClick={() => {
                if (selected !== p) open(p);
                showDetails(true);
              }}
            >
              {icon(p)}
              <span className="modrinth-hit-copy">
                <span className="modrinth-hit-title">
                  <strong>{p.title}</strong>
                  {p.hit && installedProjectIds.has(p.id) && <small>已安装</small>}
                </span>
                <span className="modrinth-hit-description">{p.description}</span>
                <span className="modrinth-hit-meta">
                  {count.format(p.downloads)} 次下载{p.restricted ? " · 仅官网" : ""}
                </span>
              </span>
            </button>
          ))}
          {loading ? (
            <div className="mods-loading">
              <Spinner />
              正在搜索…
            </div>
          ) : !list.length && !error ? (
            <div className="mods-loading">没有找到匹配的{label}</div>
          ) : more ? (
            <button className="button button-secondary" onClick={() => setOffset(offset + 24)}>
              加载更多
            </button>
          ) : null}
        </div>
        <div className="modrinth-detail" key={selected ? selected.platform + selected.id : "empty"}>
          <button className="modrinth-back text-button" onClick={() => showDetails(false)}>
            ← 返回搜索结果
          </button>
          {selected?.hit ? (
            <ModrinthBrowser
              selected={selected.hit}
              instance={instance}
              installedVersions={installedVersions}
              onInstalled={onInstalled}
              items={items}
              onAdd={onAdd}
            />
          ) : selected ? (
            <>
              <div className="modrinth-detail-head">
                {icon(selected)}
                <div>
                  <h3>{selected.title}</h3>
                  <p>
                    {label} · Minecraft {instance.minecraftVersion}
                  </p>
                </div>
              </div>
              <div className="mod-sections" role="tablist">
                <button role="tab" aria-selected={intro} onClick={() => setIntro(true)}>
                  介绍
                </button>
                <button role="tab" aria-selected={!intro} onClick={() => setIntro(false)}>
                  下载
                </button>
                <a href={website} target="_blank" rel="noreferrer">
                  项目页 ↗
                </a>
              </div>
              {intro ? (
                <article className="mod-intro">
                  <p>{selected.description}</p>
                </article>
              ) : selected.restricted ? (
                <p className="content-note">作者限制了第三方下载，请前往项目页获取。</p>
              ) : (
                <>
                  <p className="content-note">
                    {kind === "shader"
                      ? "保存到 shaderpacks，游戏内需使用 Iris 或 OptiFine 等加载光影。"
                      : kind === "resourcepack"
                        ? "保存到 resourcepacks，请在游戏的资源包设置中启用。"
                        : "已按实例加载器筛选。下载后将检查 JAR 兼容性，再确认导入。"}
                  </p>
                  {detailError ? (
                    <Notice tone="warning" title="读取版本失败">
                      {detailError}
                    </Notice>
                  ) : !files ? (
                    <div className="mods-loading">
                      <Spinner />
                      正在读取版本…
                    </div>
                  ) : !files.length ? (
                    <p className="content-note">没有适合当前实例的直连文件，请查看项目页。</p>
                  ) : (
                    <ul className="modrinth-versions">
                      {files.map((file) => (
                        <li key={file.id}>
                          <span>
                            <strong title={file.filename}>{file.name || file.filename}</strong>
                            <small>
                              {file.channel} · {file.date.slice(0, 10)} · {formatBytes(file.size)}
                            </small>
                            {file.dependencies > 0 && (
                              <small>声明了 {file.dependencies} 个前置，请按项目说明另行安装。</small>
                            )}
                          </span>
                          <button
                            className="button button-secondary button-compact"
                            disabled={!!pending}
                            onClick={() => void download(file)}
                          >
                            {pending === file.id ? <Spinner /> : <DownloadIcon />}下载
                          </button>
                        </li>
                      ))}
                    </ul>
                  )}
                </>
              )}
            </>
          ) : (
            <div className="mods-loading">选择{label}查看版本</div>
          )}
        </div>
      </div>
    </div>
  );
}
