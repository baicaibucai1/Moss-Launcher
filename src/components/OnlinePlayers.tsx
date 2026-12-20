import { useEffect, useMemo, useState } from "react";
import { getOnlinePlayerSkin, type ServerStatus } from "../api";
import { defaultSkin, readSkin, type Skin } from "../lib/skins";
import { PlayersIcon } from "./Icons";
import { Modal } from "./Primitives";
import { SkinFace } from "./SkinPreview";

const faceLimit = 3;
type Stats = Pick<ServerStatus, "playerNames" | "onlinePlayers" | "maxPlayers">;

function roster(stats: Stats) {
  const names = new Map<string, string>();
  for (const value of stats.playerNames) {
    const name = value.replace(/§[0-9a-fk-orx]/gi, "").trim();
    if (!/^[\p{L}\p{N}_]{1,16}$/u.test(name)) continue;
    const key = name.toLowerCase();
    if (!names.has(key)) names.set(key, name);
  }
  return Array.from(names.values()).slice(0, stats.onlinePlayers);
}

async function loadFace(address: string, manifestUrl: string | null, name: string) {
  if (!/^[A-Za-z0-9_]{3,16}$/.test(name)) return null;
  try {
    const bytes = await getOnlinePlayerSkin(address, manifestUrl, name);
    if (!bytes) return null;
    return await readSkin(new Blob([new Uint8Array(bytes)], { type: "image/png" }));
  } catch {
    return null;
  }
}

export function OnlinePlayers({ address, manifestUrl, serverName, stats, checkedAt, preview }: {
  address: string;
  manifestUrl: string | null;
  serverName: string;
  stats: Stats;
  checkedAt: number | null;
  preview: boolean;
}) {
  const [open, setOpen] = useState(false);
  const [filter, setFilter] = useState("");
  const names = useMemo(() => roster(stats), [stats]);
  const requests = useMemo(() => new Map<string, Promise<Skin | null>>(), [address, manifestUrl, checkedAt]);
  const [skins, setSkins] = useState<Map<string, Skin>>(new Map());
  const count = `${stats.onlinePlayers} / ${stats.maxPlayers} 在线`;

  useEffect(() => {
    if (preview) return;
    let cancelled = false;
    const queue = names.slice(0, open ? names.length : faceLimit);
    async function worker() {
      while (!cancelled && queue.length) {
        const name = queue.shift()!;
        const request = requests.get(name) ?? loadFace(address, manifestUrl, name);
        requests.set(name, request);
        const skin = await request;
        if (cancelled) return;
        setSkins((previous) => {
          if (previous.get(name) === (skin ?? undefined)) return previous;
          const next = new Map(previous);
          if (skin) next.set(name, skin);
          else next.delete(name);
          return next;
        });
      }
    }
    for (let index = 0; index < faceLimit; index++) void worker();
    return () => { cancelled = true; };
  }, [requests, names, open, address, manifestUrl, preview]);

  const players = names.map((name, index) => ({
    name, skin: preview ? defaultSkin((index + 1) % 3) : skins.get(name),
  }));
  const faces = players.flatMap(({ name, skin }) => skin ? [{ name, skin }] : []).slice(0, faceLimit);
  return (
    <>
      <button type="button" className="online-trigger" title="查看在线玩家" aria-haspopup="dialog"
        aria-label={`查看在线玩家，${count}`} onClick={() => setOpen(true)}>
        {faces.length ? <span className="online-faces" aria-hidden="true">
          {faces.map(({ name, skin }) => <span key={name} title={name}><SkinFace skin={skin} /></span>)}
        </span> : <PlayersIcon />}
        {count}
      </button>
      <Modal open={open} title="在线玩家" description={`${serverName} · ${count}`} size="small" onClose={() => {setOpen(false); setFilter("");}}>
        {checkedAt && <small>最近查询 · {new Date(checkedAt).toLocaleTimeString("zh-CN")} · 公开名单 {players.length} 人</small>}
        {(players.length > 5 || filter) && <input aria-label="筛选在线玩家" placeholder="按玩家名筛选"
          value={filter} onChange={e => setFilter(e.target.value)} />}
        {filter && !players.some(p => p.name.toLowerCase().includes(filter.trim().toLowerCase())) && <p>公开名单中没有匹配的玩家。</p>}
        {players.length > 0 && <ul className="online-roster" aria-label="在线玩家名单">
          {players.filter(p => p.name.toLowerCase().includes(filter.trim().toLowerCase())).map(({ name, skin }) => <li key={name}>
            {skin ? <SkinFace skin={skin} /> : <span className="roster-initial" aria-hidden="true">{Array.from(name)[0].toUpperCase()}</span>}
            <span>{name}</span>
          </li>)}
        </ul>}
        {!stats.onlinePlayers ? <p className="roster-note">当前没有玩家在线。</p>
          : !players.length ? <p className="roster-note">服务器未公开在线玩家名单。</p>
          : players.length < stats.onlinePlayers && <p className="roster-note">服务器仅公开了 {players.length} 位在线玩家的名字。</p>}
      </Modal>
    </>
  );
}
