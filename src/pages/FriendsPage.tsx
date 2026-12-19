import { useEffect, useState } from "react";
import {
  getFriendRoom, leaveFriendRoom, startFriendRoom,
  type FriendEngine, type FriendRequest, type FriendRoom,
} from "../api";
import { CheckIcon, CopyIcon, PlayIcon, Spinner } from "../components/Icons";
import { PageHeader } from "../components/Primitives";
import type { LauncherController } from "../hooks/useLauncherState";
import { errorMessage } from "../lib/format";
import type { PageId } from "../types";
import "./friends.css";

const names = { terracotta: "陶瓦联机", iroh: "Moss 联机" };

function CopyField({ label, value }: { label: string; value: string }) {
  const [result, setResult] = useState("");
  useEffect(() => {
    if (!result) return;
    const timer = window.setTimeout(() => setResult(""), 2200);
    return () => window.clearTimeout(timer);
  }, [result]);
  async function copy() {
    try {
      await navigator.clipboard.writeText(value);
      setResult("已复制");
    } catch {
      setResult("请手动复制");
    }
  }
  return (
    <div className="friend-copy field">
      <input aria-label={label} value={value} readOnly onFocus={(e) => e.currentTarget.select()} />
      <button type="button" className="button" onClick={() => void copy()}>
        {result === "已复制" ? <CheckIcon /> : <CopyIcon />}{result || "复制" + label}
      </button>
    </div>
  );
}

export function FriendsPage({ controller, onNavigate }: {
  controller: LauncherController;
  onNavigate: (page: PageId) => void;
}) {
  const { activeInstance, accountStatus, settings, tauriRuntime, derived, phase } = controller;
  const player = (accountStatus.profile?.name ?? settings.username).trim();
  const [engine, setEngine] = useState<FriendEngine>("terracotta");
  const [port, setPort] = useState("");
  const [invite, setInvite] = useState("");
  const [room, setRoom] = useState<FriendRoom | null>(null);
  const [loading, setLoading] = useState(tauriRuntime);
  const [working, setWorking] = useState(false);
  const [error, setError] = useState("");
  const [pollError, setPollError] = useState(false);
  const [launchRequested, setLaunchRequested] = useState(false);
  const active = room && room.phase !== "ended";
  const disabled = working || loading || !tauriRuntime || !player;

  // The backend owns the room even while the user is on another page.
  useEffect(() => {
    if (!tauriRuntime || working) return;
    let current = true;
    let timer: number | undefined;
    async function refresh() {
      try {
        const next = await getFriendRoom();
        if (!current) return;
        setPollError(false);
        setRoom(next);
        if (!next || next.phase === "ended") return;
      } catch {
        if (!current) return;
        setPollError(true);
      } finally {
        if (current) setLoading(false);
      }
      timer = window.setTimeout(refresh, 900);
    }
    void refresh();
    return () => { current = false; window.clearTimeout(timer); };
  }, [tauriRuntime, working]);

  async function changeRoom(request?: FriendRequest) {
    setError("");
    setWorking(true);
    setLaunchRequested(false);
    try {
      if (request) {
        setRoom(await startFriendRoom(request, player));
        setInvite("");
      } else if (room) {
        await leaveFriendRoom(room.id);
        setRoom(null);
      }
    } catch (reason) {
      setError(errorMessage(reason));
    } finally {
      setWorking(false);
    }
  }

  const startDisabled = !activeInstance || !derived.javaAvailable || !player ||
    !controller.status || !!controller.busy || controller.instanceBusy || phase !== "idle" || working;
  const gameRunning = phase === "running";
  const usingTerracotta = room ? room.engine === "terracotta" : engine === "terracotta";
  return (
    <section className="page friends">
      <PageHeader title="好友联机" actions={
        <button className="friend-instance" type="button" onClick={() => onNavigate("instances")}>
          <span>{activeInstance?.name ?? "选择实例"}</span>
          {activeInstance?.minecraftVersion && <small>{activeInstance.minecraftVersion}</small>}
        </button>
      } />

      {loading ? <Spinner label="读取房间状态" /> : room ? (
        <div className="friend-room">
          <div className="friend-room-main">
            <div className="friend-room-heading">
              <h2>{names[room.engine]}</h2>
              {room.phase === "connecting" && <Spinner />}
              {room.phase === "ready" && <span className="friend-online">
                {room.host ? "房间已开放" : "已连接房主"}
                {room.route && (room.route === "direct" ? " · 直连" : " · 中继")}
                {room.rttMs !== null && <span> · {room.rttMs} ms</span>}
              </span>}
            </div>
            {room.message && <p role="status">{room.message}</p>}
            {room.invite && <>
              <CopyField label="邀请码" value={room.invite} />
              <p>仅分享给信任的好友。{room.engine === "iroh" && "邀请自开房起 2 小时内有效。"}离开世界后联机结束。</p>
            </>}
            {room.address && <>
              <CopyField label="地址" value={room.address} />
              <p>游戏中可在「多人游戏 → 直接连接」粘贴此地址。请使用与房主匹配的游戏版本和模组。</p>
              {!gameRunning && <button className="button button-primary" type="button" disabled={startDisabled}
                onClick={() => { setLaunchRequested(true); void controller.handleLaunch(room.id); }}>
                <PlayIcon />{phase === "idle" ? "启动并加入" : "启动中…"}
              </button>}
              {(!activeInstance || !derived.javaAvailable) && !gameRunning &&
                <p>请在实例列表中选择已安装游戏和 Java 的实例。</p>}
              {launchRequested && controller.error && <p className="friend-error" role="alert">{controller.error}</p>}
            </>}
            <div><button type="button" className="button" disabled={working} onClick={() => void changeRoom()}>
              {!active ? "返回" : room.phase === "connecting" ? "取消" : room.host ? "关闭房间" : "退出房间"}
            </button></div>
          </div>
          {room.members.length > 0 && <aside>
            <h2>{room.engine === "iroh" && !room.host ? "本次连接" : "房间成员"}</h2>
            <ul className="friend-members">
              {room.members.map((name, index) => <li key={index}>{name}
                {room.hostName === name && room.members.indexOf(name) === index && <small>房主</small>}
              </li>)}
            </ul>
          </aside>}
        </div>
      ) : (
        <div className="friend-forms">
          <form onSubmit={(event) => {
            event.preventDefault();
            void changeRoom({ action: "host", engine, port: engine === "iroh" && port ? Number(port) : undefined });
          }}>
            <h2>创建房间</h2>
            <p>进入单人世界，按 Esc 选择「对局域网开放」，然后回来创建房间。</p>
            <fieldset aria-label="联机方式" className="friend-engines">
              {(["terracotta", "iroh"] as const).map((id) => (
                <label key={id}>
                  <input type="radio" name="engine" checked={engine === id} onChange={() => setEngine(id)} />
                  <span>{names[id]}<small>{id === "terracotta" ? "兼容 HMCL 等启动器，首次下载约 8 MB" : "Iroh 试用 · 好友也需使用 Moss"}</small></span>
                </label>
              ))}
            </fieldset>
            {engine === "iroh" && <label className="field friend-port">
              <span className="field-label">游戏端口</span>
              <input type="number" min={1024} max={65535} value={port}
                onChange={(e) => setPort(e.target.value)} placeholder="留空自动查找" />
            </label>}
            <button type="submit" className="button button-primary" disabled={disabled}>创建房间</button>
          </form>
          <form onSubmit={(event) => {
            event.preventDefault();
            void changeRoom({ action: "join", invite: invite.trim() });
          }}>
            <h2>加入房间</h2>
            <p>粘贴朋友发来的邀请码，自动识别陶瓦或 Moss 联机。</p>
            <label className="field">
              <span className="field-label">邀请码</span>
              <input value={invite} onChange={(e) => setInvite(e.target.value)}
                placeholder="U/… 或 MOSS-…" spellCheck={false} autoComplete="off" maxLength={256} />
            </label>
            <button type="submit" className="button" disabled={disabled || !invite.trim()}>加入房间</button>
          </form>
        </div>
      )}
      {pollError && <p className="friend-error" role="alert">暂时无法读取房间状态，正在重试…</p>}
      {error && <p className="friend-error" role="alert">{error}</p>}
      <div className="friend-info">
        {!tauriRuntime ? <span>请使用桌面版创建或加入房间。</span> :
          player ? <span>联机昵称 · {player}</span> : <span>请先在账户页设置游戏昵称。</span>}
        <span>直连时双方可见彼此的公网地址。Moss 联机使用 Iroh 公共节点辅助连接，直连失败时可能经限速中继传输。</span>
        {(usingTerracotta || !room) && <span>陶瓦联机 © Burning_TNT · Terracotta v0.4.2 · AGPL-3.0-or-later</span>}
      </div>
    </section>
  );
}
