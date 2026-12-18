import { useEffect, useState, type ReactNode } from "react";
import type { GameInstance } from "../api";
import { useCardImage, usePostcard } from "../lib/postcards";
import { readPlayRecord } from "../lib/playerProfile";
import { ChevronRightIcon, ClockIcon, TrophyIcon } from "./Icons";
import { HomeFrame, useHomePage } from "./Homepage";

const previewRecords: Record<string, { minutes: number; achievements: number }> = {
  default: { minutes: 128 * 60 + 36, achievements: 47 },
  "preview-valley": { minutes: 64 * 60 + 12, achievements: 31 },
  "preview-birch": { minutes: 23 * 60 + 48, achievements: 16 },
};

function WorldStats({ accountId, instanceId, imported }: { accountId?: string; instanceId: string; imported?: number }) {
  const preview = previewRecords[instanceId];
  const [record, setRecord] = useState(() => accountId ? readPlayRecord(accountId) : undefined);
  const achievements = imported ?? preview?.achievements;
  useEffect(() => {
    if (!accountId || preview) return;
    const update = () => setRecord(readPlayRecord(accountId));
    window.addEventListener("mossbridge-playtime", update);
    return () => window.removeEventListener("mossbridge-playtime", update);
  }, [accountId, preview]);

  const minutes = preview?.minutes ?? Math.floor((record?.duration ?? 0) / 60000);
  const hours = Math.floor(minutes / 60);
  return (
    <dl className="world-stats" aria-label={preview ? "游玩记录示例" : "当前账户的本机游玩记录"}>
      <div>
        <dt><ClockIcon />游玩时长</dt>
        <dd>
          {hours > 0 && <>{hours}<small>小时</small></>}
          {minutes === 0 && record && <small>不足</small>}
          {minutes === 0 && record ? 1 : minutes % 60}<small>分钟</small>
        </dd>
      </div>
      {achievements !== undefined && <div title={imported !== undefined ? "已导入存档成就" : "示例数据"}>
        <dt><TrophyIcon />已获成就</dt>
        <dd>{achievements}<small>项</small></dd>
      </div>}
    </dl>
  );
}

export function WorldPostcard({ instances, index, locked, accountId, onSwitch, address, manifestUrl, refresh, children }: {
  children: ReactNode;
  address: string;
  manifestUrl: string | null;
  refresh: number;
  instances: GameInstance[];
  index: number;
  locked: boolean;
  accountId?: string;
  onSwitch: (id: string) => void;
}) {
  const current = instances[index];
  const card = usePostcard(current?.id ?? "");
  const page = useHomePage(card, current?.id ?? "", address, manifestUrl, refresh);
  const { src, focus, fallback } = useCardImage(card);
  const [failed, setFailed] = useState<string>();
  const cover = !src || src === failed ? fallback : src;
  const hasChoices = instances.length > 1;
  const offset = Math.min(Math.max(0, index - 2), Math.max(0, instances.length - 5));
  const move = (direction: number) => onSwitch(instances[(index + direction + instances.length) % instances.length].id);

  return (
    <section className={`world-stage${hasChoices ? " has-choices" : ""}`} aria-label="实例首页">
      <div className="world-visual">
        {page && current ? (
          <HomeFrame key={current.id} page={page} title={`${current.name} · ${card.mode === "custom" ? "自定义网页" : "服务器首页"}`} />
        ) : current && (
          <div className="world-image" key={current.id}>
            <img src={cover} alt={current.name + "封面"} style={{ objectPosition: focus }} draggable={false}
              onError={() => setFailed(cover)} />
            <WorldStats key={accountId} accountId={accountId} instanceId={current.id}
              imported={accountId === card.achievementAccountId ? card.achievementSummary?.unlocked : undefined} />
          </div>
        )}
      </div>
      {hasChoices && <>
        <button type="button" className="world-arrow prev" aria-label="上一个实例" disabled={locked} onClick={() => move(-1)}>
          <ChevronRightIcon />
        </button>
        <button type="button" className="world-arrow next" aria-label="下一个实例" disabled={locked} onClick={() => move(1)}>
          <ChevronRightIcon />
        </button>
      </>}
      <div className="world-caption">
        {children}
        {hasChoices && <div className="world-selector">
          {instances.slice(offset, offset + 5).map((item) => (
            <button type="button" key={item.id} aria-current={item.id === current?.id ? "true" : undefined}
              disabled={locked} title={item.name} aria-label={`切换到${item.name}`} onClick={() => onSwitch(item.id)} />
          ))}
        </div>}
      </div>
    </section>
  );
}
