import { visiblePoll } from "../lib/visiblePoll";
import { useEffect, useRef, useState } from "react";
import {
  getFriendRoom, leaveFriendRoom, startFriendRoom, friendModPlan, installFriendMods, type FriendModPlan,
  getLoaderVersions, getMinecraftVersionCatalog,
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

const names = { auto: "自动选择", dual: "双通道", terracotta: "陶瓦联机", iroh: "Moss 联机" };
const hints = {
  auto: "优先 Iroh，开房失败时尝试陶瓦。只开放一个世界",
  dual: "同时开通 Iroh 和陶瓦，好友可自动换线",
  terracotta: "兼容 HMCL 等启动器，首次下载约 8 MB",
  iroh: "Iroh 试用 · 可手动指定游戏端口",
};
type Favorite = { name: string; instanceId: string };
const FAVORITES = "moss.friends.favorites.v1";
function favorites(): Favorite[] {
  try {
    const data = JSON.parse(localStorage.getItem(FAVORITES) || "[]");
    return Array.isArray(data) ? data.filter(f => typeof f?.name === "string" &&
      typeof f.instanceId === "string").slice(0, 20) : [];
  } catch { return []; }
}
type Temporary = { id: string; previous: string };

function CopyField({ label, value }: { label: string; value: string }) {
  const [result, setResult] = useState("");
  useEffect(() => {
    if (!result) return;
    const timer = window.setTimeout(() => setResult(""), 2200);
    return () => window.clearTimeout(timer);
  }, [result]);
  useEffect(() => { setResult(""); }, [value]);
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

function JoinGame({ id, instanceId, controller, running, auto, disabled, switchInstance, leave, temporary, onTemporary }: {
  id: number; instanceId: string; controller: LauncherController;
  temporary: boolean; onTemporary: (created: Temporary) => void;
  running: boolean; auto: boolean; disabled: boolean; switchInstance: () => void; leave: () => void;
}) {
  const [plan, setPlan] = useState<FriendModPlan | null>();
  const [prompt, setPrompt] = useState(false);
  const [installing, setInstalling] = useState(false);
  const [creating, setCreating] = useState(false);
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
      if (next && (!next.compatible || next.missing.length || next.extras.length)) {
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
      if (next?.compatible && next.missing.length === 0 && !next.extras.length) {
        setPrompt(false);
        pending.current = true;
      } else if (next?.extras.length && !next.missing.length) {
        setIssue("已补齐房主模组。本机仍有额外模组，请确认是否继续。");
      } else {
        setIssue("已安装 " + count + " 个。未收录、已停用、超过 128 MiB 或有冲突的模组请在模组管理中核对。");
      }
    } catch (e) {
      setIssue(errorMessage(e));
    } finally {
      setInstalling(false);
    }
  }

  const differences = plan && (!plan.compatible || plan.missing.length > 0 || plan.extras.length > 0);
  const candidates = controller.instanceList?.instances.filter(i => i.id !== instanceId && i.installState === "ready" &&
    i.minecraftVersion === plan?.game && (i.loader?.kind ?? "vanilla") === (plan?.loader?.kind ?? "vanilla") &&
    (!plan?.loader || i.loader?.version === plan.loader.version)) ?? [];
  const locked = running || creating || installing || !!controller.busy || controller.instanceBusy;
  async function createTemporary() {
    if (!plan || locked) return;
    setCreating(true);
    setIssue("");
    try {
      const catalog = await getMinecraftVersionCatalog();
      if (!catalog.versions.some(v => v.id === plan.game)) throw Error("版本目录中未找到房主的游戏版本，请手动选择实例。");
      if (plan.loader) {
        const versions = await getLoaderVersions(plan.loader.kind, plan.game);
        if (!versions.some(v => v.version === plan.loader?.version && v.gameVersion === plan.game))
          throw Error("当前版本目录没有匹配的加载器，请手动选择实例。");
      }
      const current = await getFriendRoom();
      if (!alive.current || current?.id !== id || current.phase !== "ready") return;
      const next = await controller.handleCreateGameInstance({
        name: "临时联机 " + Date.now().toString(36), minecraftVersion: plan.game, loader: plan.loader,
        server: "", autoJoin: false, isolation: "modded", memoryMb: 4096,
      });
      if (next) onTemporary({ id: next.id, previous: instanceId });
      else setIssue("临时实例未完成，请在任务页检查下载状态。");
    } catch (e) { setIssue(errorMessage(e)); }
    finally { setCreating(false); }
  }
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
      {!plan.compatible ? " · 实例不匹配" : differences ? " · 缺少 " + plan.missing.length + " 个 · 额外 " + plan.extras.length + " 个" : " · 已匹配"}</p>}
    {differences && <button className="button button-primary" onClick={() => setPrompt(true)}>
      {plan.compatible ? "查看模组差异" : "查看版本差异"}</button>}
    {!differences && !running && plan !== undefined && <button className="button button-primary" disabled={disabled} onClick={launch}>
      <PlayIcon />{controller.phase === "idle" ? "启动并加入" : "启动中…"}</button>}
    {(differences || issue) && <button className="button" disabled={installing} onClick={recheck}>重新检查</button>}
    {issue && !prompt && <p className="friend-error" role="alert">{issue}</p>}
    {requested && controller.error && <p className="friend-error" role="alert">{controller.error}</p>}
    {plan && <Modal open={prompt} onClose={() => setPrompt(false)} closeDisabled={installing || creating}
      title={!plan.compatible ? "游戏版本或加载器不匹配" : "模组差异 · 缺少 " + plan.missing.length + " 个 · 额外 " + plan.extras.length + " 个"}
      description={"房主使用 " + environment}
      footer={<>
        {installing ? <button className="button" onClick={leave}>取消下载并退出房间</button> :
          <button className="button" disabled={creating} onClick={() => setPrompt(false)}>暂不处理</button>}
        {!plan.compatible ? <button className="button button-primary" disabled={creating} onClick={switchInstance}>切换实例</button> :
          !running && <>
            <button className="button" disabled={disabled || locked} onClick={launch}>跳过并加入</button>
            {!!plan.missing.length && <button className="button button-primary" disabled={disabled || locked} onClick={() => void install()}>
              {installing ? "正在下载并校验…" : plan.extras.length ? "补齐缺少的模组" : "下载并加入"}
            </button>}
          </>}
      </>}>
      <div className="friend-mods">
        {!plan.compatible ? <p>请切换到匹配的实例，再回到好友联机。已建立的房间连接会保留。</p> :
          running ? <p>请先退出游戏，再下载模组。启动器不会关闭正在运行的游戏。</p> :
          !!plan.missing.length && <p>从 Modrinth 下载到「{controller.activeInstance?.name}」，共 {formatBytes(plan.missing.reduce((sum, m) => sum + m.size, 0))}。只添加校验一致的文件，不覆盖已有模组。模组会运行代码，请仅接受可信好友的邀请。</p>}
        {!running && candidates.length > 0 && <div>版本匹配的实例（切换后复查模组）
          {candidates.map(i => <button key={i.id} className="text-button" disabled={locked}
            onClick={() => void controller.handleSwitchInstance(i.id)}>切换到「{i.name}」</button>)}</div>}
        {!running && !temporary && <div className="friend-temporary">
          <p>新建独立游戏目录并安装房主版本，模组另行确认。不会更改原实例。离房后可切回原实例并手动清理。</p>
          <button className="button button-secondary button-compact" disabled={locked}
            onClick={() => void createTemporary()}>{creating ? "正在准备临时实例…" : "创建临时联机实例"}</button>
        </div>}
        {plan.extras.length > 0 && <details><summary>本机额外模组 · {plan.extras.length} 个，不自动移除</summary>
          <ul>{plan.extras.map((name,index) => <li key={index}>{name}</li>)}</ul></details>}
        {!!plan.missing.length && <strong>{plan.compatible ? "待补齐" : "房主模组"}</strong>}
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
  const [engine, setEngine] = useViewState<FriendEngine>("friends.engine", "auto");
  const [lastJoin, setLastJoin] = useViewState<{ id: number; invite: string } | null>("friends.retry", null);
  const [temporary, setTemporary] = useViewState<Temporary | null>("friends.temporary", null);
  const [saved, setSaved] = useState(favorites);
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
  const instances = controller.instanceList?.instances ?? [];
  const original = instances.find(i => i.id === temporary?.previous);
  const temporaryInstance = instances.find(i => i.id === temporary?.id);
  const host = room && !room.host && room.hostName;
  const remembered = saved.some(f => f.name === host && f.instanceId === activeInstance?.id);
  function storeFavorites(items: Favorite[]) {
    try {
      localStorage.setItem(FAVORITES, JSON.stringify(items));
      setSaved(items);
    } catch { setError("无法保存常用好友，请检查本地存储空间。"); }
  }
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
        if (room?.phase === "ended") {
          await leaveFriendRoom(room.sessionId);
          setRoom(null);
        }
        const next = await startFriendRoom(request, player);
        setRoom(next);
        setLastJoin(request.action === "join" ? { id: next.sessionId, invite: request.invite } : null);
        if (request.action === "join" && phase === "idle" && activeInstance?.installState === "ready") {
          setJoinTarget(next.id + "/" + activeInstance.id);
        }
        if (request.action === "join") setInvite(current => current === invite ? "" : current);
      } else if (room) {
        await leaveFriendRoom(room.sessionId);
        setRoom(null);
        setLastJoin(null);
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
  const usingTerracotta = room ? room.engine !== "iroh" : engine !== "iroh";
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

      {temporaryInstance && <div className="friend-temporary">
        <span>临时实例 · {temporaryInstance.name}。为保留可能的新存档，退出后请在实例列表的「更多」中按需删除。</span>
        {original && original.id !== activeInstance?.id && <button className="text-button"
          disabled={gameRunning || controller.instanceBusy || !!controller.busy}
          onClick={() => void controller.handleSwitchInstance(original.id)}>切回「{original.name}」</button>}
        <button className="text-button" onClick={() => onNavigate("instances")}>管理实例</button>
        <button className="text-button" onClick={() => setTemporary(null)}>保留并收起</button>
      </div>}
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
            {room.fallback && <p>已切换到陶瓦线路{!room.host && "，请手动核对环境并加入"}。</p>}
            {room.retries > 0 && <p>自动重连 {room.retries}/2 次{room.phase === "ready" && " · 已恢复通道，请在游戏中重新连接下方地址"}</p>}
            {room.phase === "ready" && !room.host && room.pingMs != null &&
              <p className="friend-quality">世界响应 {room.pingMs} ms · 最近 {room.probes} 次检查，{room.missed} 次未响应</p>}
            {room.message && <p role="status">{room.message}</p>}
            {room.invite && <>
              {room.mossInvite && <CopyField label={room.engine === "dual" ? "双通道邀请码" : "Moss 邀请码"} value={room.mossInvite} />}
              <CopyField label={room.engine === "iroh" ? "Moss 邀请码" : "陶瓦码"} value={room.invite} />
              <p>{room.engine === "dual" && "陶瓦码用于兼容其他启动器。双通道邀请的陶瓦部分在房间关闭前可能仍然有效。"}
                {room.engine === "terracotta" && (room.mossInvite
                ? "陶瓦码仅供连接。"
                : "当前陶瓦码不含模组清单。Moss 邀请需连接 Iroh 公共节点。")}
                Iroh 邀请会分享已启用的模组清单，2 小时内有效。请仅发给信任的好友。</p>
            </>}
            {room.address && <>
              <CopyField label="地址" value={room.address} />
              <p>游戏已运行或未自动进服时，在「多人游戏 → 直接连接」粘贴上方地址。</p>
              {installLabel && !gameRunning && (
                <button type="button" className="button button-primary" onClick={() => onNavigate("overview")}>
                  {homeAction}
                </button>
              )}
              {activeInstance && <JoinGame key={[room.id,activeInstance.id,room.engine,room.retries].join("/")} id={room.id}
                instanceId={activeInstance.id} controller={controller} running={gameRunning}
                auto={!room.fallback && !room.retries && joinTarget === room.id + "/" + activeInstance.id}
                disabled={startDisabled || !!installLabel}
                temporary={temporary?.id === activeInstance.id} onTemporary={setTemporary}
                switchInstance={() => onNavigate("instances")} leave={() => void changeRoom()} />}
              {host && activeInstance && <button type="button" className="text-button" disabled={remembered}
                onClick={() => storeFavorites([{ name: host, instanceId: activeInstance.id },
                  ...saved.filter(f => f.name !== host)].slice(0, 20))}>
                {remembered ? "已记住好友与当前实例" : "记住「" + host + "」与当前实例"}
              </button>}
              {(!activeInstance || !derived.javaAvailable) && !gameRunning &&
                <p>请在实例列表中选择已安装游戏和 Java 的实例。</p>}
            </>}
            <div className="friend-actions">
              {!active && lastJoin?.id === room.sessionId && <button className="button button-primary" disabled={disabled}
                onClick={() => void changeRoom({ action: "join", invite: lastJoin.invite })}>重新连接</button>}
              <button type="button" className="button" disabled={working} onClick={() => void changeRoom()}>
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
              {(["auto", "dual", "terracotta", "iroh"] as const).map((id) => (
                <label key={id}>
                  <input type="radio" name="engine" checked={engine === id} onChange={() => setEngine(id)} />
                  <span>{names[id]}<small>{hints[id]}</small></span>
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
                placeholder="U/… 或 MOSS-…" spellCheck={false} autoComplete="off" maxLength={320} />
            </label>
            {invite.trim().startsWith("MOSS-A-1-") && <p>双通道邀请 · Iroh 不通时会启动陶瓦，备用线路需手动核对游戏环境。</p>}
            <button type="submit" className="button" disabled={disabled || !invite.trim()}>{gameRunning || installLabel ? "加入房间" : "连接并加入游戏"}</button>
            {saved.length > 0 && <div className="friend-saved">
              <h3>常用好友</h3>
              <p>切换到上次使用的实例后，粘贴好友发来的新邀请码。昵称仅作备注。</p>
              {saved.map(f => {
                const target = instances.find(i => i.id === f.instanceId);
                return <div key={f.name}><button type="button" className="text-button" disabled={!target || target.active ||
                  gameRunning || controller.instanceBusy || !!controller.busy}
                  onClick={() => void controller.handleSwitchInstance(f.instanceId)}>
                  {f.name} · {target?.name ?? "实例已移除"}{target?.active ? "（当前）" : ""}
                </button><button type="button" className="text-button" onClick={() => storeFavorites(saved.filter(item => item !== f))}>移除</button></div>;
              })}
            </div>}
          </form>
        </div>
      )}
      {tauriRuntime && !player && <button type="button" className="text-button" onClick={() => onNavigate("account")}>请先选择游戏账户</button>}
      {pollError && <p className="friend-error" role="alert">暂时无法读取房间状态，正在重试…</p>}
      {(error || controller.instanceError) && <p className="friend-error" role="alert">{error || controller.instanceError}</p>}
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
        {(usingTerracotta || !room) && <span>陶瓦联机 © Burning_TNT · Terracotta v0.4.2 · AGPL-3.0-or-later。只开放一个世界，Windows 可能提示允许网络访问。</span>}
      </div>
    </section>
  );
}
