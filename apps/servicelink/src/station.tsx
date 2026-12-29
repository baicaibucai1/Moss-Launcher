import { useEffect, useRef, useState } from "react";
import { createRoot } from "react-dom/client";
import { invoke } from "@tauri-apps/api/core";
import mark from "../../../src/assets/mark.svg";
import { Icon, type Glyph } from "./Icon";
import "./style.css";
import "./station.css";

const kinds = {
  join: "玩家加入",
  leave: "玩家离开",
  disconnect: "连接中断",
  ready: "游戏服务就绪",
  stopping: "游戏服务正在停止",
  tick_lag: "游戏刻延迟",
  other: "其他事件",
};
const levels = { info: "信息", warn: "警告", error: "错误", other: "其他" };
type Unit = { active: string; restarts: number | null; memoryBytes: number | null };
type Game =
  | { state: "unreachable" }
  | { state: "reachable"; online: number; max: number; gameProbeLatencyMs: number };
type View = {
  phase: string;
  until: number;
  measured: number;
  reading: null | {
    status: {
      game: Game;
      gameUnit: Unit;
      updateUnit: Unit;
      playerHttp: { healthy: boolean; status: number | null };
    };
    events: { level: keyof typeof levels; kind: keyof typeof kinds }[];
  };
};
const empty: View = { phase: "offline", until: 0, measured: 0, reading: null };
const errors: Record<string, string> = {
  busy: "此设备正在使用中，请先断开另一个窗口。",
  unpaired: "当前 Windows 用户尚未配对，请由服主登记这台设备。",
  connection: "未能建立受信连接。请检查网络、主机密钥和专用入口，再重试。",
  expired: "本次授权已到期。请重新连接，若仍失败请联系服主续期。",
  mismatch: "身份或实例映射不匹配，请联系服主核对设备绑定。",
  clock: "设备时间异常，请校准系统时间后重试。",
  limit: "本次会话已达到读取上限，请重新连接。",
  denied: "服主未授权本次读取，或设备权限已撤销。",
  storage: "无法安全读取本机身份，请检查 Windows 用户和设备目录权限。",
  closed: "会话中断，已清除观测数据。请检查连接后重试。",
  ipc: "本机连接服务未响应。请重新打开 ServiceLink。",
};
const stateText: Record<string, string> = {
  active: "运行中",
  inactive: "未运行",
  failed: "失败",
  activating: "启动中",
  deactivating: "停止中",
  reloading: "重载中",
  maintenance: "维护中",
  refreshing: "刷新中",
};
function UnitCard({ title, unit }: { title: string; unit: Unit }) {
  const bytes = unit.memoryBytes;
  return (
    <section className="card">
      <h2>
        {title}
        <small>{stateText[unit.active] ?? "未知"}</small>
      </h2>
      <dl>
        <div>
          <dt>进程内存</dt>
          <dd>
            {bytes === null
              ? "—"
              : bytes < 1048576
                ? bytes + " B"
                : (bytes / 1048576).toFixed(0) + " MiB"}
          </dd>
        </div>
        <div>
          <dt>重启次数</dt>
          <dd>{unit.restarts ?? "—"}</dd>
        </div>
      </dl>
    </section>
  );
}
const tabs: [Glyph, string][] = [
  ["overview", "实例概览"],
  ["terminal", "脱敏事件"],
  ["shield", "设备与权限"],
];
function App() {
  const [view, set] = useState(empty);
  const [tab, select] = useState(0);
  const [dark, theme] = useState(matchMedia("(prefers-color-scheme: dark)").matches);
  const [busy, wait] = useState(false);
  const epoch = useRef(0);
  const command = useRef(false);
  useEffect(() => {
    let active = true;
    let timer: number;
    async function tick() {
      const n = epoch.current;
      if (!command.current) {
        const next = await invoke<View>("snapshot").catch(() => ({ ...empty, phase: "ipc" }));
        if (active && n === epoch.current) set(next);
      }
      if (active) timer = window.setTimeout(tick, 500);
    }
    void tick();
    return () => {
      active = false;
      clearTimeout(timer);
    };
  }, []);
  async function act(op: "connect" | "disconnect" | "refresh") {
    if (command.current) return;
    epoch.current++;
    command.current = true;
    wait(true);
    if (op === "disconnect") set(empty);
    try {
      const ok = await invoke(op);
      if (ok === false) set({ ...empty, phase: "busy" });
      else set(await invoke<View>("snapshot"));
    } catch {
      set({ ...empty, phase: "ipc" });
    } finally {
      wait(false);
      command.current = false;
    }
  }
  const { phase, reading } = view;
  const loading = phase === "connecting" || phase === "pending";
  const live = phase === "live" && reading !== null;
  const remain = Math.max(0, view.until - Math.floor(Date.now() / 1000));
  const label = live ? "已连接" : phase === "pending" ? "等待授权" : loading ? "正在连接" : "未连接";
  const game = reading?.status.game;
  const online = game?.state === "reachable" ? game : null;
  const events = reading?.events ?? [];
  return (
    <div className={"app station" + (dark ? " dark" : "")}>
      <aside>
        <div className="brand">
          <img src={mark} alt="" />
          Moss <strong>ServiceLink</strong>
        </div>
        <div className="host">
          <span className="serverIcon">
            <Icon name="server" />
          </span>
          <div className="hostText">
            <strong>测试服务器</strong>
            <small>
              <i className="dot" style={{ background: live ? "var(--green)" : "var(--muted)" }} />
              {label} · 只读
            </small>
          </div>
        </div>
        {tabs.map(([glyph, title], i) => (
          <button
            key={glyph}
            className="stationTab"
            aria-pressed={i === tab}
            onClick={() => select(i)}
          >
            <Icon name={glyph} />
            {title}
          </button>
        ))}
        <button className="stationTab themeControl" onClick={() => theme(!dark)}>
          <Icon name={dark ? "sun" : "moon"} />
          {dark ? "浅色模式" : "深色模式"}
        </button>
      </aside>
      <div className="workspace">
        <header className="stationBar">
          <h1>{tabs[tab][1]}</h1>
          {live && (
            <button disabled={busy} onClick={() => act("refresh")}>
              <Icon name="refresh" size={16} />
              刷新
            </button>
          )}
          <button
            className="stationAction"
            disabled={busy}
            onClick={() => act(live || loading ? "disconnect" : "connect")}
          >
            <Icon name="plug" size={16} />
            {live
              ? "断开连接"
              : loading
                ? "取消连接"
                : phase === "offline"
                  ? "连接服务器"
                  : "重新连接"}
          </button>
        </header>
        <div className="stationBody">
          <section className="stationHead">
            <div>
              <div className="stationKicker">MOSS SERVICE　/　只读监控</div>
              <strong>测试服务器</strong>
            </div>
            {live && (
              <div className="stationTime">
                采样于 {new Date(view.measured * 1000).toLocaleTimeString("zh-CN", { hour12: false })}
                <br />
                授权剩余 {Math.floor(remain / 60)} 分 {remain % 60} 秒
              </div>
            )}
          </section>
          {!live && (
            <section className="card stationIdle" role="status">
              <span className="tile">
                <Icon name={loading ? "clock" : errors[phase] ? "shield" : "plug"} />
              </span>
              <h2>{phase === "offline" ? "连接主实例" : errors[phase] ? "连接不可用" : label}</h2>
              <p>
                {errors[phase] ??
                  (loading
                    ? phase === "pending"
                      ? "正在核对服主的只读授权。"
                      : "正在校验主机与设备身份…"
                    : "点击右上角「连接服务器」，查看运行状态和最近事件。")}
              </p>
            </section>
          )}
          {live && tab === 0 && (
            <>
              <section className="card observation">
                <h2>
                  实时状态<small>每 15 秒刷新</small>
                </h2>
                <div className="summary">
                  <div>
                    游戏探测<strong>{online ? "可达" : "不可达"}</strong>
                  </div>
                  <div>
                    在线玩家<strong>{online ? online.online + " / " + online.max : "—"}</strong>
                  </div>
                  <div>
                    游戏探测延迟<strong>{online ? online.gameProbeLatencyMs + " ms" : "—"}</strong>
                  </div>
                  <div>
                    玩家接口<strong>{reading.status.playerHttp.healthy ? "正常" : "异常"}</strong>
                  </div>
                </div>
              </section>
              <div className="metrics observationUnits">
                <UnitCard title="游戏进程" unit={reading.status.gameUnit} />
                <UnitCard title="更新进程" unit={reading.status.updateUnit} />
              </div>
            </>
          )}
          {live && tab !== 2 && (
            <section className="card">
              <h2>
                最近事件<small>已脱敏 · {events.length} 条</small>
              </h2>
              {!events.length && <p>此次未返回事件。</p>}
              {(tab === 0 ? events.slice(-3) : events).map((row, i) => (
                <div className="stationRow" key={i}>
                  <span data-level={row.level}>{levels[row.level]}</span>
                  {kinds[row.kind]}
                </div>
              ))}
              {tab === 0 && events.length > 3 && (
                <button className="stationMore" onClick={() => select(1)}>
                  查看全部事件 <Icon name="next" size={14} />
                </button>
              )}
            </section>
          )}
          {tab === 2 && (
            <section className="card stationPolicy">
              <h2>只读访问范围</h2>
              <p>仅限测试服务器的主实例。允许读取运行状态和最近 20 条脱敏事件。</p>
              <p>
                每次连接均需通过 SSH 主机校验、设备签名和服主策略核验，最长 5
                分钟。断开后清除本次数据。
              </p>
              <p>无法执行控制台命令、重启、发布或更新。</p>
            </section>
          )}
        </div>
      </div>
    </div>
  );
}
createRoot(document.getElementById("root")!).render(<App />);
