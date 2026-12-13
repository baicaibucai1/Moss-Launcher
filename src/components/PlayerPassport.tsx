import { useEffect, useId, useState } from "react";
import type { PlayerAccount } from "../hooks/useAccounts";
import { offlineUuid, readPlayRecord } from "../lib/playerProfile";
import { CheckIcon, CopyIcon } from "./Icons";

function PersonalSeal({ identity }: { identity: string }) {
  const arc = useId();
  const seed = Array.from(identity).reduce((hash, character) => Math.imul(hash ^ character.charCodeAt(0), 16777619), 2166136261) >>> 0;
  const spokes = 4 + (seed % 5);
  const serial = seed.toString(16).padStart(8, "0").toUpperCase();
  return (
    <svg className="personal-seal" viewBox="0 0 100 100" aria-hidden="true">
      <defs><path id={arc} d="M50 50m-37 0a37 37 0 1 1 74 0a37 37 0 1 1-74 0" /></defs>
      <g fill="none" stroke="currentColor" strokeWidth="1.4">
        <circle cx="50" cy="50" r="48" /><circle cx="50" cy="50" r="32" />
      </g>
      <text><textPath href={`#${arc}`} textLength="230">MOSSBRIDGE · PLAYER · {serial} · </textPath></text>
      {Array.from({ length: spokes }, (_, index) => (
        <g key={index} transform={`rotate(${index * 360 / spokes} 50 50)`}>
          <ellipse cx="50" cy="32" rx={3 + (seed >> 5 & 3)} ry="10" fill="currentColor"
            transform={`rotate(${(seed >> 8 & 31) + 10} 50 32)`} />
        </g>
      ))}
      <circle cx="50" cy="50" r="6" fill="var(--orange)" />
    </svg>
  );
}

function durationText(duration: number) {
  const minutes = Math.floor(duration / 60000);
  if (minutes < 1) return "不足 1 分钟";
  return minutes < 60 ? `${minutes} 分钟` : `${Math.floor(minutes / 60)} 小时 ${minutes % 60} 分`;
}

export function PlayerPassport({ account }: { account: PlayerAccount }) {
  const { id, name, kind, server } = account;
  const uuid = account.uuid ?? (kind === "offline" ? offlineUuid(name) : undefined);
  const [copy, setCopy] = useState("");
  const [record, setRecord] = useState(() => readPlayRecord(id));
  useEffect(() => {
    const update = () => setRecord(readPlayRecord(id));
    window.addEventListener("mossbridge-playtime", update);
    return () => window.removeEventListener("mossbridge-playtime", update);
  }, [id]);
  useEffect(() => {
    if (!copy) return;
    const timer = window.setTimeout(() => setCopy(""), 1800);
    return () => window.clearTimeout(timer);
  }, [copy]);
  return (
    <>
      <PersonalSeal identity={uuid ?? id} />
      {uuid && <button type="button" className="passport-uuid" title={uuid} aria-label="复制 UUID" onClick={async () => {
        try { await navigator.clipboard.writeText(uuid); setCopy("已复制"); }
        catch { setCopy(uuid); }
      }}>
        UUID <code>{uuid.slice(0, 8)}…{uuid.slice(-4)}</code>{copy === "已复制" ? <CheckIcon /> : <CopyIcon />}
      </button>}
      {copy && <span className="passport-copy" role="status">{copy}</span>}
      {server && <details className="account-identity">
        <summary>绑定信息</summary>
        <p>CLI {server.cliUrl}</p><p>设备 {server.deviceName}</p>
      </details>}
      <dl className="passport-stats">
        <div><dt>最近游玩</dt><dd>{record ? new Date(record.lastPlayed).toLocaleDateString("zh-CN") : "暂无记录"}</dd></div>
        <div><dt>本机时长</dt><dd>{record ? durationText(record.duration) : "—"}</dd></div>
      </dl>
    </>
  );
}
