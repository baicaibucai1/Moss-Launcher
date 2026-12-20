import { visiblePoll } from "../lib/visiblePoll";
import { useEffect, useRef, useState } from "react";
import {
  getFriendRoom, leaveFriendRoom, startFriendRoom, friendModPlan, installFriendMods, type FriendModPlan,
  type FriendEngine, type FriendRequest, type FriendRoom,
} from "../api";
import { CheckIcon, ChevronRightIcon, CopyIcon, PlayIcon, Spinner } from "../components/Icons";
import { Modal, PageHeader } from "../components/Primitives";
import { useViewState } from "../hooks/useWorkspace";
import type { LauncherController } from "../hooks/useLauncherState";
import { errorMessage, formatBytes, LOADER_LABELS } from "../lib/format";
import { gameInstallLabel } from "../lib/tasks";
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

function JoinGame({ id, instanceId, controller, running, auto, disabled, switchInstance, leave }: {
  id: number; instanceId: string; controller: LauncherController;
  running: boolean; auto: boolean; disabled: boolean; switchInstance: () => void; leave: () => void;
}) {
  const [plan, setPlan] = useState<FriendModPlan | null>();
  const [prompt, setPrompt] = useState(false);
  const [installing, setInstalling] = useState(false);
  const [issue, setIssue] = useState("");
  const [revision, setRevision] = useState(0);
  const [requested, setRequested] = useState(false);
  const pending = useRef(auto);
  const alive = useRef(true);
  const { handleLaunch } = controller;

  useEffect(() => {
    let current = true;
    alive.current = true;
    void friendModPlan(id, instanceId).then((next) => {
      if (!current) return;
      setPlan(next);
      if (next && (!next.compatible || next.missing.length)) {
        pending.current = false;
        setPrompt(true);
      }
    }).catch((e) => {
      if (!current) return;
      pending.current = false;
      setIssue(errorMessage(e));
    });
    return () => { current = false; alive.current = false; };
  }, [id, instanceId, revision]);

  useEffect(() => {
    if (running) pending.current = false;
    if (disabled || installing || plan === undefined || !pending.current || issue) return;
    pending.current = false;
    setRequested(true);
    void handleLaunch(id);
  }, [id, disabled, running, installing, plan, issue, handleLaunch]);

  async function install() {
    if (!plan?.compatible || running || installing) return;
    setInstalling(true);
    setIssue("");
    try {
      const count = await installFriendMods(id, instanceId, plan.missing.map(m => m.sha256));
      if (!alive.current) return;
      const next = await friendModPlan(id, instanceId);
      if (!alive.current) return;
      setPlan(next);
      if (next?.compatible && next.missing.length === 0) {
        setPrompt(false);
        pending.current = true;
      } else {
        setIssue("已安装 " + count + " 个。未收录、已停用、超过 128 MiB 或有冲突的模组请在模组管理中核对。");
      }
    } catch (e) {
      setIssue(errorMessage(e));
    } finally {
      setInstalling(false);
    }
  }

  const differences = plan && (!plan.compatible || plan.missing.length > 0);
  const environment = plan && ("Minecraft " + plan.game + " · " + (plan.loader
    ? LOADER_LABELS[plan.loader.kind] + " " + plan.loader.version : "原版"));
  function launch() {
    pending.current = false;
    setPrompt(false);
    setRequested(true);
    void handleLaunch(id);
  }
  function recheck() {
    setPrompt(false);
    setIssue("");
    setPlan(undefined);
    pending.current = !running;
    setRevision(n => n + 1);
  }
  return <>
    {plan === undefined && !issue && <Spinner label="正在比对游戏版本与模组" />}
    {plan === null && <p>该邀请码没有提供模组清单，请自行核对游戏版本和模组。</p>}
    {plan && <p>{environment} · {plan.total} 个模组
      {!plan.compatible ? " · 实例不匹配" : plan.missing.length ? " · 缺少 " + plan.missing.length + " 个" : " · 已匹配"}</p>}
    {differences && <button className="button button-primary" onClick={() => setPrompt(true)}>
      {plan.compatible ? "查看缺少的模组" : "查看版本差异"}</button>}
    {!differences && !running && plan !== undefined && <button className="button button-primary" disabled={disabled} onClick={launch}>
      <PlayIcon />{controller.phase === "idle" ? "启动并加入" : "启动中…"}</button>}
    {(differences || issue) && <button className="button" disabled={installing} onClick={recheck}>重新检查</button>}
    {issue && !prompt && <p className="friend-error" role="alert">{issue}</p>}
    {requested && controller.error && <p className="friend-error" role="alert">{controller.error}</p>}
    {plan && <Modal open={prompt} onClose={() => setPrompt(false)} closeDisabled={installing}
      title={!plan.compatible ? "游戏版本或加载器不匹配" : "缺少 " + plan.missing.length + " 个模组"}
      description={"房主使用 " + environment}
      footer={<>
        {installing ? <button className="button" onClick={leave}>取消下载并退出房间</button> :
          <button className="button" onClick={() => setPrompt(false)}>暂不处理</button>}
        {!plan.compatible ? <button className="button button-primary" onClick={switchInstance}>切换实例</button> :
          !running && <>
            <button className="button" disabled={disabled || installing} onClick={launch}>跳过并加入</button>
            <button className="button button-primary" disabled={disabled || installing} onClick={() => void install()}>
              {installing ? "正在下载并校验…" : "下载并加入"}
            </button>
          </>}
      </>}>
      <div className="friend-mods">
        {!plan.compatible ? <p>请切换到匹配的实例，再回到好友联机。已建立的房间连接会保留。</p> :
          running ? <p>请先退出游戏，再下载模组。启动器不会关闭正在运行的游戏。</p> :
          <p>从 Modrinth 下载到「{controller.activeInstance?.name}」，共 {formatBytes(plan.missing.reduce((sum, m) => sum + m.size, 0))}。只添加校验一致的文件，不覆盖已有模组。模组会运行代码，请仅接受可信好友的邀请。</p>}
        {plan.missing.length > 0 && <ul>{plan.missing.map(m =>
          <li key={m.sha256}><span>{m.name} {m.version}</span><small>{formatBytes(m.size)}</small></li>)}</ul>}
        {issue && <p className="friend-error" role="alert">{issue}</p>}
      </div>
    </Modal>}
  </>;
}

export function FriendsPage({ controller, onNavigate }: {
  controller: LauncherController;
  onNavigate: (page: PageId) => void;
}) {
  const { activeInstance, accountStatus, settings, tauriRuntime, derived, phase } = controller;
  const player = (accountStatus.profile?.name ?? settings.username).trim();
  const [engine, setEngine] = useViewState<FriendEngine>("friends.engine", "terracotta");
  const [port, setPort] = useViewState("friends.port", "");
  const [invite, setInvite] = useViewState("friends.invite", "");
  const [room, setRoom] = useState<FriendRoom | null>(null);
  const [loading, setLoading] = useState(tauriRuntime);
  const [working, setWorking] = useState(false);
  const [error, setError] = useState("");
  const [pollError, setPollError] = useState(false);
  const [guide, setGuide] = useState(false);
  const [joinTarget, setJoinTarget] = useState<string | null>(null);
  const active = room && room.phase !== "ended";
  const installLabel = activeInstance && gameInstallLabel(activeInstance.installState);
  const homeAction = activeInstance?.installState === "installing" || controller.activeTask?.kind === "game-install"
    ? "去首页查看下载" : "去首页" + (installLabel ?? "启动游戏");
  const disabled = working || loading || !tauriRuntime || !player;
  useEffect(() => { setJoinTarget(null); }, [activeInstance?.id]);

  // The backend owns the room even while the user is on another page.
  useEffect(() => {
    if (!tauriRuntime || working) return;
    let current = true;
    async function refresh(): Promise<void | false> {
      try {
        const next = await getFriendRoom();
        if (!current) return;
        setPollError(false);
        setRoom(next);
        if (next?.phase === "ended") return false;
      } catch {
        if (!current) return;
        setPollError(true);
      } finally {
        if (current) setLoading(false);
      }
    }
    const stop = visiblePoll(refresh, 900, { refreshOnShow: true });
    return () => { current = false; stop(); };
  }, [tauriRuntime, working]);

  async function changeRoom(request?: FriendRequest) {
    setError("");
    if (request?.action === "host" && !gameRunning) {
      setGuide(true);
      return;
    }
    setWorking(true);
    setJoinTarget(null);
    try {
      if (request) {
        const next = await startFriendRoom(request, player);
        setRoom(next);
        if (request.action === "join" && phase === "idle" && activeInstance?.installState === "ready") {
          setJoinTarget(next.id + "/" + activeInstance.id);
        }
        if (request.action === "join") setInvite(current => current === invite ? "" : current);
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
  const gameRunning = phase === "running" || controller.pid != null;
  const usingTerracotta = room ? room.engine === "terracotta" : engine === "terracotta";
  return (
    <section className="page friends">
      <PageHeader title="好友联机" description={active ? "切换页面不会断开连接。离开房间请使用下方操作。" :
        "房主先开放单人世界，好友粘贴邀请码加入。"} actions={
        <button className="friend-instance" type="button" title="切换联机实例" onClick={() => onNavigate("instances")}>
          <span>{activeInstance ? "当前实例 · " + activeInstance.name : "选择实例"}</span>
          {activeInstance?.minecraftVersion && <small>{activeInstance.minecraftVersion}</small>}
          <ChevronRightIcon />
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
              {room.mossInvite && <CopyField label="Moss 邀请码" value={room.mossInvite} />}
              <CopyField label={room.engine === "iroh" ? "Moss 邀请码" : "陶瓦码"} value={room.invite} />
              <p>{room.engine === "terracotta" && (room.mossInvite
                ? "陶瓦码仅供连接。"
                : "当前陶瓦码不含模组清单。Moss 邀请需连接 Iroh 公共节点。")}
                Moss 邀请会分享已启用的模组清单，2 小时内有效。请仅发给信任的好友。</p>
            </>}
            {room.address && <>
              <CopyField label="地址" value={room.address} />
              <p>游戏已运行或未自动进服时，在「多人游戏 → 直接连接」粘贴上方地址。</p>
              {installLabel && !gameRunning && (
                <button type="button" className="button button-primary" onClick={() => onNavigate("overview")}>
                  {homeAction}
                </button>
              )}
              {activeInstance && (!installLabel || gameRunning) && <JoinGame key={room.id + "/" + activeInstance.id} id={room.id}
                instanceId={activeInstance.id} controller={controller} running={gameRunning}
                auto={joinTarget === room.id + "/" + activeInstance.id} disabled={startDisabled}
                switchInstance={() => onNavigate("instances")} leave={() => void changeRoom()} />}
              {(!activeInstance || !derived.javaAvailable) && !gameRunning &&
                <p>请在实例列表中选择已安装游戏和 Java 的实例。</p>}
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
            <p>{gameRunning ? "进入单人世界，按 Esc → 对局域网开放 → 创建局域网世界。" : "没有正在运行的实例。请先从 Moss 启动游戏并开放单人世界。"}</p>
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
            <button type="submit" className="button button-primary" disabled={working || !tauriRuntime || (gameRunning && disabled)}>
              {working ? "正在准备…" : gameRunning ? "创建房间" : "如何开放局域网"}
            </button>
          </form>
          <form onSubmit={(event) => {
            event.preventDefault();
            void changeRoom({ action: "join", invite: invite.trim() });
          }}>
            <h2>加入房间</h2>
            <p>粘贴邀请码后点击连接。Moss 会比对模组，缺少时先询问再下载。</p>
            <label className="field">
              <span className="field-label">邀请码</span>
              <input value={invite} onChange={(e) => setInvite(e.target.value)}
                placeholder="U/… 或 MOSS-…" spellCheck={false} autoComplete="off" maxLength={256} />
            </label>
            <button type="submit" className="button" disabled={disabled || !invite.trim()}>{gameRunning || installLabel ? "加入房间" : "连接并加入游戏"}</button>
          </form>
        </div>
      )}
      {tauriRuntime && !player && <button type="button" className="text-button" onClick={() => onNavigate("account")}>请先选择游戏账户</button>}
      {pollError && <p className="friend-error" role="alert">暂时无法读取房间状态，正在重试…</p>}
      {error && <p className="friend-error" role="alert">{error}</p>}
      <Modal open={guide && !gameRunning} title="先开放一个单人世界" size="small" onClose={() => setGuide(false)}
        description="没有正在运行的实例。请用 Moss 启动要分享的游戏。"
        footer={<button className="button button-primary" onClick={() => { setGuide(false); onNavigate(activeInstance ? "overview" : "instances"); }}>
          {activeInstance ? homeAction : "选择实例"}</button>}>
        <ol className="friend-steps">
          <li>在 Minecraft 中选择「单人游戏」，进入要分享的存档。</li>
          <li>按 Esc 选择「对局域网开放」，设置游戏模式，点击「创建局域网世界」。</li>
          <li>聊天栏出现端口号后，保持世界打开，回到「好友联机」创建房间。</li>
        </ol>
      </Modal>
      <div className="friend-info">
        {!tauriRuntime ? <span>请使用桌面版创建或加入房间。</span> :
          player && <span>联机昵称 · {player}</span>}
        <span>直连时双方可见彼此的公网地址。Moss 联机使用 Iroh 公共节点辅助连接，直连失败时可能经限速中继传输。</span>
        {(usingTerracotta || !room) && <span>陶瓦联机 © Burning_TNT · Terracotta v0.4.2 · AGPL-3.0-or-later</span>}
      </div>
    </section>
  );
}
