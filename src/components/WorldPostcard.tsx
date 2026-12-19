import { useEffect, useState, type ReactNode } from "react";
import { serverCheckIn, serverHomeClick, type GameInstance, type HomeFeedback } from "../api";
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

export function WorldPostcard({ instances, index, locked, accountId, onSwitch, address, manifestUrl,
  refresh, children, serverAccountId, onBind, onSigned }: {
  serverAccountId: string | null;
  onBind: () => void;
  onSigned: () => void;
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
          card.mode === "server" ? (
            <ServerHome key={JSON.stringify([current.id, address, manifestUrl, serverAccountId])}
              instance={current} address={address} manifestUrl={manifestUrl} page={page}
              account={serverAccountId} refresh={refresh} onBind={onBind} onSigned={onSigned} />
          ) : <HomeFrame page={page} title={`${current.name} · 自定义网页`} />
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

function ServerHome({ instance, address, manifestUrl, page, account, refresh, onBind, onSigned }: {
  instance: GameInstance;
  address: string;
  manifestUrl: string | null;
  page: string;
  account: string | null;
  refresh: number;
  onBind: () => void;
  onSigned: () => void;
}) {
  const [status, setStatus] = useState<HomeFeedback>();
  const hasCheckIn = page.includes('data-action="check-in"');
  useEffect(() => {
    if (!account || !hasCheckIn) return;
    let active = true;
    let timer: number;
    async function read(id: string) {
      try {
        const result = await serverCheckIn(instance.id, id, address);
        if (!active) return;
        setStatus({
          label: result.checkedIn ? "今日已签" : undefined,
          disabled: result.checkedIn,
          message: result.totalDays ? `连续 ${result.streak} 天 · 累计 ${result.totalDays} 天` : "",
        });
        const delay = Math.min(86_401_000, Math.max(1000, result.nextResetAt * 1000 - Date.now() + 1000));
        timer = window.setTimeout(() => void read(id), delay);
      } catch {
        if (active) timer = window.setTimeout(() => void read(id), 60_000);
      }
    }
    void read(account);
    return () => { active = false; window.clearTimeout(timer); };
  }, [account, address, instance.id, hasCheckIn, refresh]);

  async function sendAction(action: string): Promise<HomeFeedback> {
    const checkIn = action === "check-in";
    if (checkIn && !account) {
      onBind();
      return {};
    }
    try {
      const result = await serverHomeClick(instance.id, address, manifestUrl, checkIn ? account : null, action);
      if (checkIn) {
        setStatus(result);
        onSigned();
      }
      return result;
    } catch (error) {
      if (checkIn && /重新绑定|重新换绑|请先绑定/.test(String(error))) {
        onBind();
        return {};
      }
      throw error;
    }
  }

  return <HomeFrame page={page} title={`${instance.name} · 服务器首页`} onAction={sendAction} status={status} />;
}
