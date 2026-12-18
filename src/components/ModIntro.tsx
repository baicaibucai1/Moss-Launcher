import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { type ModrinthSearchHit, isTauriRuntime } from "../api";

type Entry = { title: string; summary: string; url: string };
const entries = new Map<string, Entry>();
export function ModIntro({ hit }: { hit: ModrinthSearchHit }) {
  const [entry, setEntry] = useState(entries.get(hit.projectId));
  const [pending, setPending] = useState(!entry && isTauriRuntime());
  useEffect(() => {
    if (!pending) return;
    let active = true;
    void invoke<Entry | null>("mod_wiki_summary", { title: hit.title })
      .then((value) => {
        if (value) {
          entries.set(hit.projectId, value);
          if (active) setEntry(value);
        }
      })
      .catch(() => {})
      .finally(() => {
        if (active) setPending(false);
      });
    return () => {
      active = false;
    };
  }, [hit.projectId, hit.title, pending]);
  return (
    <article className="mod-intro">
      {pending && <small>正在查询 MC 百科…</small>}
      {entry && (
        <>
          <h4>{entry.title}</h4>
          <p>{entry.summary}</p>
          <a href={entry.url} rel="noreferrer" target="_blank">
            MC 百科 · 查看原文 ↗
          </a>
        </>
      )}
      <h4>Modrinth</h4>
      <p>{hit.description}</p>
      <div className="match-tags">
        {hit.categories.map((c) => (
          <span key={c}>{c}</span>
        ))}
      </div>
      {!entry && !pending && (
        <a
          href={"https://search.mcmod.cn/s?mold=1&key=" + encodeURIComponent(hit.title)}
          rel="noreferrer"
          target="_blank"
        >
          在 MC 百科搜索 ↗
        </a>
      )}
    </article>
  );
}
