import { useEffect, useRef, useState } from "react";
import {
  ActivityIcon,
  ClockIcon,
  InfoIcon,
  MemoryIcon,
  PackageIcon,
  PauseIcon,
  PlayIcon,
  RefreshIcon,
  RotateIcon,
  ServerIcon,
  TerminalIcon,
  WarningIcon,
  SearchIcon,
  Spinner,
} from "../../../src/components/Icons";
import { clock, duration, size, type Profile, type Reading, type Unit, type Target } from "./model";
import { invoke } from "@tauri-apps/api/core";

const labels: Record<string, string> = {
  active: "已激活",
  inactive: "已停止",
  activating: "启动中",
  deactivating: "停止中",
  reloading: "重载中",
  missing: "未安装",
  masked: "已屏蔽",
  failed: "异常",
  unknown: "未知",
};

function Status({ unit }: { unit: Unit }) {
  const running = unit.state === "active" && unit.detail === "running";
  return (
    <span className={"badge " + (running ? "good" : unit.state === "failed" ? "bad" : "")}>
      <i />
      {running ? "运行中" : (labels[unit.state] ?? "未知")}
    </span>
  );
}

function ServiceRow({
  title,
  name,
  unit,
  onLogs,
}: {
  title: string;
  name: string;
  unit: Unit;
  onLogs: () => void;
}) {
  return (
    <div className="service-row">
      <div className="unit">
        <span className="symbol">{title === "Minecraft" ? <PackageIcon /> : <ServerIcon />}</span>
        <div>
          <b>{title}</b>
          <small title={name}>{name}</small>
        </div>
      </div>
      <Status unit={unit} />
      <span>{unit.pid ?? "—"}</span>
      <span>{unit.memoryBytes == null ? "—" : size(unit.memoryBytes / 1024)}</span>
      <button className="logs-link" onClick={onLogs} aria-label={"查看 " + title + " 日志"}>
        <TerminalIcon />
        日志
      </button>
    </div>
  );
}

function Metric({
  icon,
  name,
  value,
  note,
}: {
  icon: React.ReactNode;
  name: string;
  value: number | null;
  note: string;
}) {
  return (
    <article className="metric">
      <div className="line">
        <span className="symbol">{icon}</span>
        {name}
      </div>
      <strong>
        {value == null ? "—" : value.toFixed(1)}
        {value != null && <em> %</em>}
      </strong>
      <div className="meter">
        <div
          style={{ width: (value ?? 0) + "%", background: (value ?? 0) >= 90 ? "var(--warm)" : undefined }}
        />
      </div>
      <small>{note}</small>
    </article>
  );
}

export function Dashboard({
  profile,
  sample: s,
  onLogs,
}: {
  profile: Profile;
  sample: Reading;
  onLogs: (service: string) => void;
}) {
  const mem = s.memoryKib - s.availableKib;
  return (
    <>
      <div className="metrics">
        <Metric icon={<ActivityIcon />} name="CPU 使用率" value={s.cpu} note="全核平均 · 1 秒采样" />
        <Metric
          icon={<MemoryIcon />}
          name="内存使用率"
          value={s.memoryKib ? (mem * 100) / s.memoryKib : null}
          note={size(mem) + " / " + size(s.memoryKib)}
        />
        <Metric
          icon={<PackageIcon />}
          name="根分区使用率"
          value={s.usedKib + s.freeKib ? (s.usedKib * 100) / (s.usedKib + s.freeKib) : null}
          note={"可用 " + size(s.freeKib) + " / " + size(s.diskKib)}
        />
      </div>
      <section className="services">
        <h2>服务状态</h2>
        <div className="panel">
          <div className="service-row caption">
            <span>服务名称</span>
            <span>状态</span>
            <span>PID</span>
            <span>内存占用</span>
            <span>操作</span>
          </div>
          <ServiceRow
            title="Minecraft"
            name={profile.game}
            unit={s.game}
            onLogs={() => onLogs(profile.game)}
          />
          <ServiceRow
            title="Moss Server"
            name={profile.update}
            unit={s.update}
            onLogs={() => onLogs(profile.update)}
          />
        </div>
        {s.dependent ? (
          <div className="note warn">
            <WarningIcon />
            游戏服务依赖 Moss Server，停止或重启它可能导致 Minecraft 停服。
          </div>
        ) : (
          s.dependent === null && (
            <div className="note">
              <InfoIcon />
              未能确认服务依赖，请检查服务名和读取权限。
            </div>
          )
        )}
      </section>
      <footer>
        <span>
          <ServerIcon />
          {s.kernel}
        </span>
        <span>
          <ClockIcon />
          已开机 {duration(s.uptime)}
        </span>
      </footer>
    </>
  );
}

export function History({ readings }: { readings: Reading[] }) {
  return (
    <div className="panel history">
      <div className="caption">
        <span>采样时间</span>
        <span>CPU</span>
        <span>已用内存</span>
        <span>可用磁盘</span>
        <span>Minecraft</span>
        <span>Moss Server</span>
      </div>
      {readings.map((r, index) => (
        <div key={index}>
          <time dateTime={new Date(r.at).toISOString()}>{clock(r.at)}</time>
          <span>{r.cpu == null ? "—" : r.cpu.toFixed(1) + "%"}</span>
          <span>{size(r.memoryKib - r.availableKib)}</span>
          <span>{size(r.freeKib)}</span>
          <Status unit={r.game} />
          <Status unit={r.update} />
        </div>
      ))}
    </div>
  );
}

export type LogData = { lines: string[]; truncated: boolean; at: number };
const operations = { start: "启动", restart: "重启", stop: "停止" };
type Operation = keyof typeof operations;
export function ConsolePanel({
  target,
  sample,
  service,
  select,
  logs,
  error,
  save,
  reportError,
  locked,
  lock,
  refresh,
}: {
  target: Target;
  sample: Reading;
  service: string;
  select: (name: string) => void;
  logs?: LogData;
  error?: string;
  save: (data: LogData) => void;
  reportError: (message: string) => void;
  locked: boolean;
  lock: (value: boolean) => void;
  refresh: () => Promise<void>;
}) {
  const [loading, setLoading] = useState(false);
  const [pending, ask] = useState<Operation | null>(null);
  const [localError, setError] = useState("");
  const [query, filter] = useState("");
  const [rconPassword, setRconPassword] = useState("");
  const [command, setCommand] = useState("");
  const [sending, setSending] = useState(false);
  const terminal = useRef<HTMLPreElement>(null);
  const game = service === target.game;
  const title = game ? "Minecraft" : "Moss Server";
  const lines = logs?.lines.filter((line) => line.toLowerCase().includes(query.trim().toLowerCase())) ?? [];
  async function read() {
    setError("");
    setLoading(true);
    try {
      const result = await invoke<Omit<LogData, "at">>("console", { target, service });
      save({ ...result, at: Date.now() });
    } catch (reason) {
      const message = "日志读取失败，请重试。 " + String(reason);
      setError(message);
      reportError(message);
    } finally {
      setLoading(false);
    }
  }
  async function send(kind: "command" | "chat") {
    const text = command.trim();
    if (!text || sending) return;
    const payload = kind === "chat" ? "say " + text : text;
    setSending(true);
    setError("");
    try {
      const output = await invoke<string>("send_game_command", { target, password: rconPassword, command: payload });
      save({ lines: [...(logs?.lines ?? []), "> " + payload, output].slice(-180), truncated: false, at: Date.now() });
      setCommand("");
    } catch (reason) {
      setError("发送失败。请确认服务器已启用 RCON、端口与密码正确。 " + String(reason));
    } finally {
      setSending(false);
    }
  }
  useEffect(() => {
    if (!logs) void read();
  }, []);
  useEffect(() => {
    if (terminal.current) terminal.current.scrollTop = terminal.current.scrollHeight;
  }, [logs, query]);
  async function confirm(operation: Operation) {
    lock(true);
    setError("");
    ask(null);
    try {
      await invoke("service_action", { target, service, operation });
      await Promise.all([read(), refresh()]);
    } catch (reason) {
      setError(operations[operation] + "失败。" + String(reason));
    } finally {
      lock(false);
    }
  }
  const busy = loading || locked;
  return (
    <section className="console-section">
      <div className="console-tools">
        <select
          aria-label="控制台服务"
          value={service}
          onChange={(e) => select(e.target.value)}
          disabled={busy}
        >
          <option value={target.game}>Minecraft</option>
          <option value={target.update}>Moss Server</option>
        </select>
        <Status unit={game ? sample.game : sample.update} />
        <div className="commands">
          <button onClick={() => ask("start")} disabled={busy}>
            <PlayIcon />
            启动
          </button>
          <button onClick={() => ask("restart")} disabled={busy}>
            <RotateIcon />
            重启
          </button>
          <button className="danger" onClick={() => ask("stop")} disabled={busy}>
            <PauseIcon />
            停止
          </button>
        </div>
      </div>
      {pending && (
        <div className="confirm" role="alertdialog" aria-label="确认服务操作">
          <div>
            <b>
              确认{operations[pending]} {title}？
            </b>
            {pending !== "start" && (
              <p>
                {game
                  ? "在线玩家的连接将中断。"
                  : sample.dependent === false
                    ? "操作会中断更新服务。"
                    : sample.dependent
                      ? "Minecraft 依赖 Moss Server，继续操作可能导致游戏停服。"
                      : "服务依赖未知，请先核对游戏停服风险。"}
              </p>
            )}
          </div>
          <button onClick={() => ask(null)}>取消</button>
          <button className="danger" onClick={() => void confirm(pending)}>
            确认操作
          </button>
        </div>
      )}
      {(error || localError) && (
        <p role="alert">
          {error || localError}
          <button disabled={busy} onClick={() => void read()}>重新读取日志</button>
        </p>
      )}
      <div className="terminal">
        <div className="terminal-bar">
          <TerminalIcon />
          <b title={service}>{service}</b>
          <label>
            <SearchIcon />
            <input
              type="search"
              aria-label="筛选日志"
              placeholder="筛选日志"
              value={query}
              onChange={(e) => filter(e.target.value)}
            />
          </label>
          <button disabled={busy} onClick={() => void read()}>
            {busy ? <Spinner /> : <RefreshIcon />}刷新日志
          </button>
        </div>
        <pre ref={terminal} className="console" aria-label="远程控制台" tabIndex={0}>
          {lines.length
            ? lines.join("\n")
            : loading
              ? "正在读取日志…"
              : query
                ? "没有匹配的日志。"
              : error || localError
                  ? "请点击刷新日志重试。"
                  : "暂无日志。"}
        </pre>
        <div className="terminal-foot">
          <span>{logs ? clock(logs.at) + " 更新" : "systemd"}</span>
          <span>
            {logs?.truncated && "部分日志已截断 · "}
            {lines.length} 行 / 最近 180 行
          </span>
        </div>
        {game && (
          <div className="rcon-composer">
            <label>RCON 密码<input type="password" autoComplete="new-password" spellCheck={false} value={rconPassword} onChange={(event) => setRconPassword(event.target.value)} placeholder="仅保留在本次页面内存" /></label>
            <div className="rcon-send-row">
              <input aria-label="Minecraft 命令或聊天消息" value={command} maxLength={1024} onChange={(event) => setCommand(event.target.value)} onKeyDown={(event) => { if (event.key === "Enter" && (event.ctrlKey || event.metaKey)) void send("command"); }} placeholder="输入命令，如 list，或输入聊天内容" />
              <button disabled={busy || sending || !rconPassword || !command.trim()} onClick={() => void send("command")}>{sending ? "发送中…" : "执行命令"}</button>
              <button disabled={busy || sending || !rconPassword || !command.trim()} onClick={() => void send("chat")}>发送到游戏</button>
            </div>
            <small>聊天按钮会使用 say 命令。命令通过 SSH 隧道发送到服务器本机 RCON。</small>
          </div>
        )}
      </div>
    </section>
  );
}
