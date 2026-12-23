import type { TaskSnapshot } from "../api";
import { formatBytes } from "../lib/format";
import { Notice } from "./Primitives";
import { useState } from "react";

export function PackError({ message }: { message: string }) {
  const [copied, setCopied] = useState("");
  const [summary, ...lines] = message.split(/\r?\n/);
  if (!summary.includes("个文件需手动补齐") || !lines.length) return <>{message}</>;

  return (
    <div className="pack-required">
      <span>{summary}</span>
      {lines.map((line, i) => {
        const link = line.match(/^(.*?)  (https:\/\/www\.curseforge\.com\/minecraft\/(?:mc-mods|texture-packs)\/[\w-]+\/files\/\d+)$/);
        if (!link) return <span key={i}>{line}</span>;
        const [, path, url] = link;
        return (
          <div key={url} className="pack-required-file">
            <span>{path}</span>
            <button type="button" className="text-button" onClick={async () => {
              try {
                await navigator.clipboard.writeText(url);
                setCopied(url);
              } catch {
                setCopied("manual:" + url);
              }
            }}>{copied === url ? "已复制" : "复制官网链接"}</button>
            {copied === "manual:" + url && <span style={{userSelect: "text"}}>{url}</span>}
          </div>
        );
      })}
    </div>
  );
}

export function PendingPackFiles({ task }: { task?: TaskSnapshot | null }) {
  const [copied, setCopied] = useState("");
  const files = task?.pendingFiles;
  if (!files?.length || task?.status !== "running") return null;
  const urls = files.map(file => file.page).join("\n");
  async function copy(value: string) {
    try { await navigator.clipboard.writeText(value); setCopied(value); }
    catch { setCopied("manual"); }
  }
  return <Notice tone="warning" title={"等待补齐 " + files.length + " 个文件"}>
    <div className="pack-required">
      <span>请在官网按指定版本下载，原文件名保存到系统「下载」文件夹或整合包旁。无需解压，校验通过后自动继续。</span>
      {files.length > 1 && <button className="text-button" type="button" onClick={() => void copy(urls)}>{copied === urls ? "已复制全部链接" : "复制全部链接"}</button>}
      <div className="pack-pending-list">
        {files.map(f => <div key={f.page} className="pack-required-file">
          <span>{f.name} · {formatBytes(f.size)}{f.mismatch ? " · 同名文件未通过校验" : ""}</span>
          {/^https:\/\/www\.curseforge\.com\/minecraft\/(mc-mods|texture-packs)\/[\w-]+\/files\/\d+$/.test(f.page) &&
            <a href={f.page} target="_blank" rel="noreferrer">官方文件页 ↗</a>}
          <button className="text-button" type="button" onClick={() => void copy(f.page)}>{copied === f.page ? "已复制" : "复制链接"}</button>
          {copied === "manual" && <span style={{userSelect:"text"}}>{f.page}</span>}
        </div>)}
      </div>
    </div>
  </Notice>;
}
