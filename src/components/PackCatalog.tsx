import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { getGameSource, type TaskSnapshot } from "../api";
import { errorMessage, formatBytes } from "../lib/format";
import { DownloadIcon, SearchIcon, Spinner } from "./Icons";
import { Notice } from "./Primitives";

type Project = { id: string; title: string; description: string; downloads: number; slug: string; restricted: boolean };
type Version = { id: string; name: string; filename: string; size: number; date: string; channel: string; compatibility: string };
type Source = "modrinth" | "curseforge";
const count = new Intl.NumberFormat("zh-CN", { notation: "compact", maximumFractionDigits: 1 });

export function PackCatalog({ onSelect, onBusy, task, cancel }: {
  onSelect: (path: string) => Promise<void>;
  onBusy: (busy: boolean) => void;
  task?: TaskSnapshot | null;
  cancel: () => void;
}) {
  const [platform, setPlatform] = useState<Source>("modrinth");
  const [term, setTerm] = useState("");
  const [page, setPage] = useState(0);
  const [retry, setRetry] = useState(0);
  const [selected, select] = useState<Project>();
  const [items, setItems] = useState<Project[]>([]);
  const [releasePage, setReleasePage] = useState(0);
  const [more, setMore] = useState(false);
  const [versions, setVersions] = useState<Version[]>([]);
  const [loading, setLoading] = useState(true);
  const [pending, setPending] = useState("");
  const [error, setError] = useState("");
  const [mirror, setMirror] = useState<boolean>();
  useEffect(() => {
    void getGameSource().then(source => setMirror(source !== "official" && localStorage.getItem("mossbridge.content.source") !== "official"))
      .catch(() => setMirror(false));
  }, []);
  useEffect(() => {
    if (mirror == null) return;
    let active = true;
    setLoading(true);
    setError("");
    setVersions([]);
    setMore(false);
    if (!selected) setItems([]);
    if (selected?.restricted) { setLoading(false); return; }
    const query = { platform, kind: "modpack", mirror, term: term.trim(), sort: "relevance", offset: (selected ? releasePage : page) * 24, project: selected?.id };
    const timer = window.setTimeout(async () => {
      try {
        if (selected) {
          const files = await invoke<{versions: Version[]; more: boolean}>("content_versions", { query });
          if (active) { setVersions(files.versions); setMore(files.more); }
        } else {
          const projects = await invoke<Project[]>("search_content", { query });
          if (active) setItems(projects);
        }
      } catch (e) { if (active) setError(errorMessage(e)); }
      finally { if (active) setLoading(false); }
    }, selected || !term ? 0 : 350);
    return () => { active = false; clearTimeout(timer); };
  }, [platform, term, page, releasePage, selected, retry, mirror]);
  async function choose(file: Version) {
    if (!selected || pending) return;
    setPending(file.id); onBusy(true); setError("");
    try {
      const { pack } = await invoke<{pack: string}>("download_content", {
        query: { kind: "modpack", platform, mirror, project: selected.id, version: file.id, offset: releasePage * 24 },
      });
      if (!pack) throw Error("未获得整合包，请重新选择版本");
      await onSelect(pack);
    } catch (e) { setError(errorMessage(e)); }
    finally { setPending(""); onBusy(false); }
  }
  const website = selected && (platform === "modrinth" ? "https://modrinth.com/modpack/" + selected.id
    : "https://www.curseforge.com/minecraft/modpacks/" + encodeURIComponent(selected.slug));
  return <div className="pack-market">
    {selected ? <>
      <div className="pack-toolbar">
        <button type="button" className="text-button" disabled={!!pending} onClick={() => select(undefined)}>← 返回结果</button>
        <strong>{selected.title}</strong>
        <a href={website} target="_blank" rel="noreferrer">项目页 ↗</a>
      </div>
      <p>{selected.description}</p>
    </> : <div className="pack-toolbar">
      <select aria-label="整合包平台" value={platform} onChange={e => {setPlatform(e.target.value as Source);setPage(0);}}>
        <option value="modrinth">Modrinth</option><option value="curseforge">CurseForge</option>
      </select>
      <label className="modrinth-search-input"><SearchIcon/><input type="search" aria-label="搜索整合包" placeholder="搜索整合包，不限当前实例版本" value={term} onChange={e => {setTerm(e.target.value);setPage(0);}}/></label>
    </div>}
    {loading && <p role="status"><Spinner/> 正在读取{selected ? "发布版本" : "整合包"}…</p>}
    {error && <Notice tone="danger" title="请求失败" action={<button className="text-button" type="button" onClick={() => setRetry(retry+1)}>重试</button>}>{error}</Notice>}
    {pending && <div role="status" className="pack-toolbar"><Spinner/> 下载并校验中
      {task?.kind === "content-download" && <><span>{formatBytes(task.completedBytes)} / {formatBytes(task.totalBytes)}</span>
      <button type="button" className="text-button" onClick={cancel}>取消下载</button></>}</div>}
    {!loading && !error && (selected ? !versions.length : !items.length) && <p>{selected ? "本页没有可由第三方下载的版本，可查看其他版本或从项目页下载后本地导入。" : "没有找到整合包，请尝试其他关键词或平台。"}</p>}
    <div className="pack-results" key={selected ? selected.id + ":" + releasePage : platform + page + term}>
      {!selected && items.map(item => <button type="button" key={item.id} onClick={() => { setReleasePage(0); select(item); }}>
        <span><strong>{item.title}</strong><small>{item.description}</small></span>
        <small>{item.restricted ? "仅官网" : count.format(item.downloads) + " 次下载"}</small>
      </button>)}
      {selected && versions.map(v => <button key={v.id} type="button" disabled={!!pending} onClick={() => void choose(v)}>
        <span><strong>{v.name || v.filename}</strong>{v.compatibility && <small>{v.compatibility}</small>}<small>{v.channel} · {v.date.slice(0,10)} · {formatBytes(v.size)} · {v.filename}</small></span>
        <span><DownloadIcon/> 下载预览</span>
      </button>)}
    </div>
    {selected && (more || releasePage > 0) && <div className="pack-toolbar">
      <small>发布版本 · 第 {releasePage + 1} 页</small>
      <button type="button" className="text-button" disabled={loading || !!pending || !releasePage} onClick={() => setReleasePage(releasePage - 1)}>上一页</button>
      <button type="button" className="text-button" disabled={loading || !!pending || !more} onClick={() => setReleasePage(releasePage + 1)}>下一页</button>
    </div>}
    {!selected && <div className="pack-toolbar">
      <small>{mirror ? "镜像优先" : "仅官方源"} · 第 {page + 1} 页</small>
      <button className="text-button" type="button" disabled={loading || !page} onClick={() => setPage(page-1)}>上一页</button>
      <button className="text-button" type="button" disabled={loading || items.length < 24} onClick={() => setPage(page+1)}>下一页</button>
    </div>}
  </div>;
}
