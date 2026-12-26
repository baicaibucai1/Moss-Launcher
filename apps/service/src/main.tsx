import { useEffect, useRef, useState } from "react";
import { createRoot } from "react-dom/client";
import { invoke, isTauri } from "@tauri-apps/api/core";
import { WindowControls } from "../../../src/components/WindowControls";
import { Brand } from "../../../src/components/Brand";
import {
  ActivityIcon,
  ClockIcon,
  GearIcon,
  PlusIcon,
  RefreshIcon,
  ServerIcon,
  SignalIcon,
  Spinner,
  TerminalIcon,
} from "../../../src/components/Icons";
import { Dashboard, History, ConsolePanel, type LogData } from "./Dashboard";
import { Editor } from "./Editor";
import {
  clock,
  defaults,
  loadProfiles,
  parseProfile,
  storage,
  type Profile,
  type Reading,
  type Sample,
} from "./model";
import "./service.css";

const desktop = isTauri();
const lastServer = "moss.service.selected.v1";
let counter = 0;
const pages = [
  { name: "概览", icon: ActivityIcon },
  { name: "控制台", icon: TerminalIcon },
  { name: "采样历史", icon: ClockIcon },
] as const;
type Page = (typeof pages)[number]["name"];

function Workspace({
  profile,
  edit,
  editor,
  close,
  save,
  remove,
  locked,
  lock,
}: {
  profile: Profile;
  edit: () => void;
  editor: Profile | null;
  close: () => void;
  save: (p: Profile) => void;
  remove: () => void;
  locked: boolean;
  lock: (value: boolean) => void;
}) {
  const [page, navigate] = useState<Page>("概览");
  const [service, select] = useState(profile.game);
  const [logs, setLogs] = useState<Record<string, LogData>>({});
  const [consoleErrors, setConsoleErrors] = useState<Record<string, string>>({});
  const { host, user, port, identity, game, update } = profile;
  const target = { host, user, port, identity, game, update, rconPort: profile.rconPort };
  const [readings, setReadings] = useState<Reading[]>([]);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [interval, setIntervalSeconds] = useState(0);
  const [visible, setVisible] = useState(!document.hidden);
  const active = useRef<number | null>(null);

  function cancel() {
    const request = active.current;
    active.current = null;
    if (request != null) void invoke("cancel_sample", { request }).catch(() => {});
  }

  async function refresh() {
    if (active.current != null) return;
    if (!desktop) {
      setError("请在 Moss Service 桌面版中连接 SSH。");
      return;
    }
    const request = ++counter;
    active.current = request;
    setBusy(true);
    setError("");

    try {
      const sample = await invoke<Sample>("sample", {
        target,
        request,
      });
      if (active.current === request)
        setReadings((old) => [{ ...sample, at: Date.now() }, ...old.slice(0, 19)]);
    } catch (reason) {
      if (active.current === request) {
        setError(String(reason));
        setIntervalSeconds(0);
      }
    } finally {
      if (active.current === request) {
        active.current = null;
        setBusy(false);
      }
    }
  }

  useEffect(() => {
    void refresh();
    const onChange = () => setVisible(!document.hidden);
    document.addEventListener("visibilitychange", onChange);
    return () => {
      document.removeEventListener("visibilitychange", onChange);
      cancel();
    };
  }, []);
  useEffect(() => {
    if (locked || !interval || !visible || busy || !readings.length) return;
    const id = window.setTimeout(() => void refresh(), interval * 1000);
    return () => clearTimeout(id);
  }, [interval, visible, busy, readings, locked]);

  const sample = readings[0];
  const title = page === "概览" ? "服务器概览" : page;
  function showLogs(name: string) {
    select(name);
    navigate("控制台");
  }
  return (
    <div className="layout">
      <main key={page} className="content" aria-label={title} hidden={!!editor}>
        <div className="heading">
          <div className="title">
            <h1>{title}</h1>
            <p title={user + "@" + host + ":" + port}>
              {page === "采样历史"
                ? "本次连接 · 已记录 " + readings.length + " 条，保留最近 20 条"
                : user + "@" + host + " · SSH " + port}
            </p>
          </div>
          {(page !== "控制台" || !sample) && (
            <div className="refresh-tools">
              {sample && (
                <select
                  aria-label="刷新间隔"
                  value={interval}
                  onChange={(e) => setIntervalSeconds(Number(e.target.value))}
                  disabled={busy || !!error}
                >
                  <option value={0}>手动刷新</option>
                  {[30, 60, 300].map((sec) => (
                    <option key={sec} value={sec}>
                      每 {sec < 60 ? sec + " 秒" : sec / 60 + " 分钟"}
                    </option>
                  ))}
                </select>
              )}
              <button
                className="primary"
                onClick={() => {
                  if (!busy) void refresh();
                  else {
                    cancel();
                    setBusy(false);
                    setIntervalSeconds(0);
                  }
                }}
              >
                {busy ? <Spinner /> : sample ? <RefreshIcon /> : <SignalIcon />}
                {busy ? "取消采样" : sample ? "刷新" : "连接"}
              </button>
            </div>
          )}
        </div>
        {error && (
          <p role="alert">
            {error}
            {sample && " 当前显示上一次成功采样的数据。"}
            {sample && (
              <button onClick={() => void refresh()} disabled={busy}>
                重新采样
              </button>
            )}
          </p>
        )}
        {!sample ? (
          <div className="panel idle">
            <ServerIcon />
            <h2>{busy ? "正在连接并读取系统状态" : error ? "未能读取服务器状态" : "等待连接"}</h2>
            <p>{busy ? "采样完成后自动断开 SSH。" : "点击连接读取系统资源和服务状态。"}</p>
          </div>
        ) : page === "概览" ? (
          <Dashboard sample={sample} profile={profile} onLogs={showLogs} />
        ) : page === "采样历史" ? (
          <History readings={readings} />
        ) : (
          <ConsolePanel
            key={service}
            target={target}
            sample={sample}
            service={service}
            select={select}
            logs={logs[service]}
            error={consoleErrors[service]}
            save={(data) => {
              setLogs((prev) => ({ ...prev, [service]: data }));
              setConsoleErrors((prev) => ({ ...prev, [service]: "" }));
            }}
            reportError={(reason) =>
              setConsoleErrors((prev) => ({ ...prev, [service]: String(reason) }))
            }
            locked={locked}
            lock={lock}
            refresh={refresh}
          />
        )}
      </main>
      {editor && (
        <main className="editor" aria-label="连接设置">
          <Editor initial={editor} close={close} remove={remove} save={save} />
        </main>
      )}
      <aside aria-label="服务器功能侧栏">
        <div className="rail-brand"><Brand /><span>Service</span></div>
        <nav aria-label="功能导航">
          {pages.map(({ name, icon: Icon }) => (
            <button
              key={name}
              onClick={() => navigate(name)}
              aria-current={page === name ? "page" : undefined}
              disabled={locked}
            >
              <Icon />
              {name}
            </button>
          ))}
        </nav>
        <div className="rail-end">
          {error && (
            <div className="rail-error" role="status" title={error}>
              <i className="stale" />
              <span>连接失败 · {error}</span>
              <button aria-label="重新连接 SSH" disabled={busy} onClick={() => void refresh()}>
                <RefreshIcon />
              </button>
            </div>
          )}
          <div className="sample-status">
            <span>
              <i className={error ? "stale" : !sample ? "idle-dot" : ""} />
              {busy ? "正在采样" : error ? "采样失败" : sample ? "上次采样" : "等待连接"}
            </span>
            {sample && <time>{clock(sample.at)}</time>}
          </div>
          <button onClick={edit} disabled={locked}>
            <GearIcon />
            连接设置
          </button>
        </div>
      </aside>
    </div>
  );
}

function App({ suggestion }: { suggestion: Profile }) {
  const [profiles, setProfiles] = useState<Profile[] | null>(() => {
    try {
      const saved = loadProfiles();
      if (!suggestion.host || !suggestion.user || !suggestion.identity) return saved;
      const restored = saved.map((profile) => {
        if (
          profile.host !== suggestion.host ||
          profile.port !== suggestion.port ||
          profile.user !== suggestion.user
        )
          return profile;
        return {
          ...profile,
          identity: suggestion.identity,
          game: suggestion.game,
          update: suggestion.update,
          rconPort: suggestion.rconPort,
        };
      });
      if (JSON.stringify(restored) !== JSON.stringify(saved)) {
        localStorage.setItem(storage, JSON.stringify(restored));
      }
      return restored;
    } catch {
      return null;
    }
  });

  const [current, choose] = useState(() => {
    const first = profiles?.[0]?.id ?? "";
    try {
      const saved = localStorage.getItem(lastServer);
      return profiles?.find((p) => p.id === saved)?.id ?? first;
    } catch {
      return first;
    }
  });
  const [editor, open] = useState<Profile | null>(profiles?.length ? null : suggestion);
  const [error, setError] = useState("");
  const [locked, lock] = useState(false);
  const [revision, resetSession] = useState(0);
  const selected = profiles?.find((p) => p.id === current);
  useEffect(() => {
    if (!profiles) return;
    try {
      if (current) localStorage.setItem(lastServer, current);
      else localStorage.removeItem(lastServer);
    } catch {
      setError("无法记住当前选择，请检查本机存储权限。");
    }
  }, [current, profiles]);
  function persist(next: Profile[], id: string) {
    try {
      localStorage.setItem(storage, JSON.stringify(next));
    } catch {
      setError("无法保存本机连接配置，请检查本机存储权限。");
      return;
    }
    setError("");
    setProfiles(next);
    choose(id);
    resetSession((n) => n + 1);
    open(next.length ? null : defaults);
  }
  return (
    <>
      <header data-tauri-drag-region="deep">
        <Brand />
        <b>Service</b>
        {selected && profiles && !editor && (
          <div className="server-picker" data-tauri-drag-region="false">
            <ServerIcon />
            <select
              aria-label="切换服务器"
              title={selected.name + " · " + selected.host}
              value={current}
              disabled={locked}
              onChange={(e) => {
                choose(e.target.value);
                setError("");
              }}
            >
              {profiles.map((p) => (
                <option key={p.id} value={p.id}>
                  {p.name} · {p.host}
                </option>
              ))}
            </select>
            <button
              aria-label="添加服务器"
              title="添加服务器"
              onClick={() => open(defaults)}
              disabled={locked}
            >
              <PlusIcon />
            </button>
          </div>
        )}
        <div className="drag" data-tauri-drag-region="" />
        <WindowControls enabled={desktop} />
      </header>
      {error && <p role="alert">{error}</p>}
      {!profiles ? (
        <p role="alert">无法读取连接列表，已停止写入以保护原记录。请检查 WebView2 本地存储。</p>
      ) : (
        <>
          {!selected && editor && (
            <main className="editor">
              <Editor
                initial={editor}
                close={profiles.length ? () => open(null) : undefined}
                remove={() => {}}
                save={(p) => {
                  const next = { ...p, id: p.id || crypto.randomUUID() };
                  persist(
                    p.id ? profiles.map((item) => (item.id === p.id ? next : item)) : [...profiles, next],
                    next.id,
                  );
                }}
              />
            </main>
          )}
          {selected && (
            <Workspace
              key={selected.id + ":" + revision}
              profile={selected}
              locked={locked}
              lock={lock}
              editor={editor}
              edit={() => open(selected)}
              close={() => {
                open(null);
                setError("");
              }}
              remove={() => {
                const next = profiles.filter((p) => p.id !== selected.id);
                persist(next, next[0]?.id ?? "");
              }}
              save={(p) => {
                const next = { ...p, id: p.id || crypto.randomUUID() };
                persist(
                  p.id ? profiles.map((item) => (item.id === p.id ? next : item)) : [...profiles, next],
                  next.id,
                );
              }}
            />
          )}
        </>
      )}
    </>
  );
}

async function initialProfile() {
  try {
    if (desktop) {
      const raw = await invoke<string | null>("initial_profile");
      if (raw) return parseProfile({ ...JSON.parse(raw), id: "" });
    }
  } catch {
    // Missing or invalid optional configuration must not block manual setup.
  }
  return defaults;
}

void initialProfile().then((suggestion) => {
  createRoot(document.getElementById("root")!).render(<App suggestion={suggestion} />);
});
