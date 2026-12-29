import { useEffect, useRef, useState, type ReactNode } from "react";
import { createRoot } from "react-dom/client";
import { Icon, type Glyph } from "./Icon";
import { ObservationExample } from "./ObservationExample";
import { DrillStatus } from "./DrillStatus";
import { Events, History, Metrics, Recent } from "./Readings";
import {
  duration,
  hosts,
  remaining,
  sample,
  scenarios,
  stageText,
  stamp,
  start,
  targetOf,
  type Fixture,
  type Metric,
  type Session,
  type Target,
} from "./preview";
import mark from "../../../src/assets/mark.svg";
import bridge from "../../../src/assets/bridge.png";
import "./style.css";

const pages = {
  overview: "实例概览",
  terminal: "事件控制台",
  history: "采样历史",
  tasks: "任务中心",
  shield: "设备与权限",
  lab: "只读样例",
  settings: "偏好设置",
};
type Page = keyof typeof pages;
type DialogKind = "host" | "instance" | "details" | "leave" | "fixture" | "task";
function Dialog({ title, close, children }: { title: string; close: () => void; children: ReactNode }) {
  const ref = useRef<HTMLDialogElement>(null);
  useEffect(() => {
    const node = ref.current!;
    node.showModal();
    return () => node.close();
  }, []);
  return (
    <dialog
      ref={ref}
      aria-labelledby="dialog-heading"
      onCancel={close}
      onClick={(e) => {
        if (e.target === e.currentTarget) close();
      }}
    >
      <section>
        <h2 id="dialog-heading">
          {title}
          <button className="icon" aria-label="关闭" onClick={close}>
            <Icon name="close" />
          </button>
        </h2>
        {children}
      </section>
    </dialog>
  );
}
function Facts({ rows }: { rows: [string, ReactNode][] }) {
  return (
    <dl>
      {rows.map(([key, v]) => (
        <div key={key}>
          <dt>{key}</dt>
          <dd>{v}</dd>
        </div>
      ))}
    </dl>
  );
}
function Services({ healthy }: { healthy: boolean }) {
  const rows: [Glyph, string, string, boolean][] = [
    ["box", "游戏进程", "运行中", true],
    ["server", "更新进程", healthy ? "运行中" : "已停止", healthy],
    ["globe", "玩家接口", healthy ? "正常" : "异常", healthy],
  ];
  return (
    <section className="card">
      <h2>服务状态</h2>
      {rows.map(([icon, name, state, ok]) => (
        <div className="service" key={name}>
          <Icon name={icon} size={17} />
          {name}
          <span className={"status " + (!ok ? "bad" : "")}>
            <span className="dot" />
            {state}
          </span>
        </div>
      ))}
    </section>
  );
}
const titles: Record<DialogKind, string> = {
  host: "选择管理主机",
  instance: "选择实例",
  leave: "断开当前连接？",
  details: "实例详情",
  fixture: "模拟连接场景",
  task: "更新计划 · 演练预览",
};
function App() {
  const [session, setSession] = useState<Session>(() =>
    start({ host: 0, slot: 0 }, "normal", "connected", true),
  );
  const [page, setPage] = useState<Page>("overview");
  const [modal, setModal] = useState<DialogKind>();
  const [metric, setMetric] = useState<Metric>("online");
  const [dark, setDark] = useState(false);
  const [interval, setIntervalSec] = useState(10);
  const [, setTick] = useState(0);
  const [refreshing, setRefreshing] = useState(false);
  const { stage, mode, target, data } = session;
  const host = hosts[target.host],
    instance = targetOf(target);
  const active = stage === "connected" && !!data;
  const approved = mode !== "monitor";
  const seconds = remaining(session);
  const close = () => setModal(undefined);
  function go(p: Page) {
    setPage(p);
    close();
    document.querySelector("main")?.scrollTo(0, 0);
  }
  function select(t: Target, m: Fixture = mode) {
    setSession(start(t, m));
    go("overview");
  }
  function send() {
    setSession(start(target, mode, mode === "mismatch" ? "mismatch" : "waiting"));
  }
  useEffect(() => {
    if (active) return;
    setRefreshing(false);
    setModal((current) =>
      current === "details" || current === "task" || current === "leave" ? undefined : current,
    );
  }, [active]);
  useEffect(() => {
    if (!active) return;
    const check = () => {
      if (!remaining(session)) {
        setSession((current) =>
          current.stage === "connected" && !remaining(current)
            ? start(current.target, current.mode, "expired")
            : current,
        );
      } else setTick((x) => x + 1);
    };
    const timer = window.setInterval(check, 1000);
    document.addEventListener("visibilitychange", check);
    return () => {
      clearInterval(timer);
      document.removeEventListener("visibilitychange", check);
    };
  }, [active, session.deadline]);
  useEffect(() => {
    if (!active || !interval) return;
    const timer = window.setInterval(() => setSession(sample), interval * 1000);
    return () => clearInterval(timer);
  }, [active, interval, session.deadline]);
  useEffect(() => {
    if (stage !== "waiting") return;
    const timer = window.setTimeout(() => {
      const result = start(target, mode, mode === "denied" ? "denied" : "connected");
      setSession((current) => (current === session ? result : current));
    }, 2000);
    return () => clearTimeout(timer);
  }, [session, stage]);
  useEffect(() => {
    if (!active || mode !== "revoked") return;
    const timer = window.setTimeout(() => {
      setSession((current) =>
        current.stage === "connected" && current.mode === "revoked" && current.deadline === session.deadline
          ? start(current.target, current.mode, "revoked")
          : current,
      );
    }, 6000);
    return () => clearTimeout(timer);
  }, [session.deadline, active, mode]);
  useEffect(() => {
    if (!refreshing) return;
    const timer = window.setTimeout(() => setRefreshing(false), 620);
    return () => clearTimeout(timer);
  }, [refreshing]);
  const nav = (p: Page) => (
    <button
      key={p}
      title={pages[p]}
      aria-label={pages[p]}
      aria-current={page === p ? "page" : undefined}
      onClick={() => go(p)}
    >
      <Icon name={p} />
      <span>{pages[p]}</span>
      {p === "tasks" && <small>预览</small>}
    </button>
  );
  const theme = (
    <button
      className="icon"
      aria-label={dark ? "浅色模式" : "深色模式"}
      title={dark ? "浅色模式" : "深色模式"}
      onClick={() => setDark(!dark)}
    >
      <Icon name={dark ? "sun" : "moon"} />
    </button>
  );
  const identity: [string, ReactNode][] = [
    ["管理主机", host.name],
    ["管理服务 ID", "demo-" + host.alias],
    ["当前实例", instance.name + " · " + instance.id],
  ];
  const access = (
    <>
      <Facts
        rows={[
          ...identity,
          ["设备", "工作站 01"],
          ["会话状态", stageText[stage]],
          ["剩余时间", active ? duration(seconds) : "—"],
          ["允许的读取", active ? (approved ? "实例监控、脱敏事件" : "仅实例监控") : "暂无授权"],
        ]}
      />
      <p>此处仅演示受限 SSH 会话。切换目标或断开连接后，需重新申请，原会话数据会清除。</p>
    </>
  );
  return (
    <div className={"app" + (dark ? " dark" : "")}>
      <aside>
        <div className="brand">
          <img src={mark} alt="" />
          <span>
            Moss <strong>ServiceLink</strong>
          </span>
        </div>
        <button className="host" title="切换主机" aria-label="切换主机" onClick={() => setModal("host")}>
          <span className="serverIcon">
            <Icon name="server" size={19} />
          </span>
          <span className="hostText">
            <strong>{host.name}</strong>
            <small>
              <span className={"dot " + (active ? "" : "off")} />
              {active ? "已连接" : "未连接"} · SSH
            </small>
          </span>
          <Icon name="down" size={15} />
        </button>
        <nav>
          <label>工作区</label>
          {nav("overview")}
          {nav("terminal")}
          {nav("history")}
          <label>管理</label>
          {nav("tasks")}
          {nav("shield")}
          {nav("lab")}
        </nav>
        <div className="push" />
        <nav>{nav("settings")}</nav>
        <button className="device" title="设备与权限" aria-label="本机设备" onClick={() => go("shield")}>
          <span className="tile">
            <Icon name="monitor" size={18} />
          </span>
          <span className="hostText">
            工作站 01<small>模拟设备</small>
          </span>
          <Icon name="next" size={14} />
        </button>
      </aside>
      <div className="workspace">
        <header>
          <h1>{pages[page]}</h1>
          <i />
          {page === "lab" ? (
            <>
              <div className="push" />
              <span className="demo">
                <Icon name="lab" size={14} />
                离线样例
              </span>
            </>
          ) : (
            <>
              <button className="instance" aria-label="切换实例" onClick={() => setModal("instance")}>
                <Icon name="box" size={16} />
                {instance.id}
                <Icon name="down" size={14} />
              </button>
              <div className="push" />
              <button className="demo" title="选择模拟连接场景" onClick={() => setModal("fixture")}>
                <Icon name="lab" size={14} />
                模拟数据
              </button>
              {active && (
                <button
                  className="timer"
                  onClick={() => go("shield")}
                  title="查看会话权限"
                  aria-label="查看会话权限"
                >
                  <Icon name="shield" size={16} />
                  <span>只读</span> {duration(seconds)}
                </button>
              )}
            </>
          )}
          <i />
          {theme}
        </header>
        <main>
          <div className="content">
            {page === "tasks" && <DrillStatus key={session.deadline + "-" + stage} />}
            {page === "lab" ? (
              <ObservationExample />
            ) : page === "settings" ? (
              <>
                <section className="card">
                  <h2>偏好设置</h2>
                  <div className="setting">
                    <div>
                      外观<p>仅在本次预览中生效</p>
                    </div>
                    <button className="outline" onClick={() => setDark(!dark)}>
                      {dark ? "切换到浅色" : "切换到深色"}
                    </button>
                  </div>
                  <div className="setting">
                    <div>
                      自动采样<p>仅在会话有效时采样</p>
                    </div>
                    <select
                      aria-label="自动采样"
                      value={interval}
                      onChange={(e) => setIntervalSec(Number(e.target.value))}
                    >
                      {[0, 10, 20, 30].map((n) => (
                        <option key={n} value={n}>
                          {n ? n + " 秒" : "关闭"}
                        </option>
                      ))}
                    </select>
                  </div>
                  <div className="setting">
                    <div>
                      模拟连接场景<p>{scenarios[mode]}</p>
                    </div>
                    <button className="outline" onClick={() => setModal("fixture")}>
                      切换场景
                    </button>
                  </div>
                </section>
                <section className="card">
                  <h2>关于 ServiceLink</h2>
                  <p>
                    独立界面预览。连接与监控均为模拟，支持查看离线演练摘要，不建立真实 SSH
                    连接，不保存设备密钥或执行服务器操作。
                  </p>
                </section>
              </>
            ) : page === "shield" ? (
              <>
                <section className="card">
                  <h2>
                    设备与权限
                    <Icon name="shield" size={20} />
                  </h2>
                  {access}
                  <div className="actions">
                    {active ? (
                      <button className="outline danger" onClick={() => setModal("leave")}>
                        断开连接
                      </button>
                    ) : (
                      <button className="outline" onClick={() => go("overview")}>
                        返回连接页
                      </button>
                    )}
                    <button className="outline" onClick={() => setModal("fixture")}>
                      切换场景
                    </button>
                  </div>
                </section>
                <section className="card">
                  <h2>授权范围</h2>
                  <p>
                    设备只可读取服主批准的目标。审批、服务启停、提交更新与命令执行均未开放。SSH
                    主机和设备身份需要分别核验。
                  </p>
                </section>
              </>
            ) : !active || !data || !seconds ? (
              <section className="card connect">
                <span className="tile">
                  <Icon name={stage === "waiting" ? "clock" : "shield"} size={24} />
                </span>
                <h2>{stageText[stage]}</h2>
                <p>
                  {host.name} / {instance.name} · {instance.id}
                </p>
                <div className="requestFacts">
                  <Facts
                    rows={[
                      ["管理服务 ID", "demo-" + host.alias],
                      ["本机设备", "工作站 01"],
                      ["申请权限", approved ? "实例监控、脱敏事件" : "仅实例监控"],
                      ["有效期", "5 分钟"],
                    ]}
                  />
                </div>
                <p>
                  {stage === "mismatch"
                    ? "已中止连接。请通过可信渠道核实主机身份。"
                    : stage === "waiting"
                      ? "正在模拟服主审批，等待期间不会读取实例数据。"
                      : "仅模拟设备证明和服主审批，不会连接真实服务器。"}
                </p>
                <div className="actions">
                  {stage === "waiting" ? (
                    <button className="outline" onClick={() => select(target)}>
                      取消申请
                    </button>
                  ) : (
                    stage !== "mismatch" && (
                      <button className="primary" onClick={send}>
                        模拟申请连接
                      </button>
                    )
                  )}
                  <button className="outline" onClick={() => setModal("fixture")}>
                    切换场景
                  </button>
                </div>
              </section>
            ) : (
              <>
                {page === "overview" && (
                  <>
                    <section className="hero card">
                      <img alt="" src={bridge} />
                      <div className="heroText">
                        <div className="title">
                          <strong>{instance.name}</strong>
                          <span className="status">
                            <span className="dot" />
                            运行中
                          </span>
                        </div>
                        <p>
                          {host.name}
                          <span>·</span>Java 版<span>·</span>协议 {instance.protocol}
                        </p>
                        <div className="actions">
                          <button className="primary" onClick={() => go("terminal")}>
                            <Icon name="terminal" size={16} />
                            查看事件
                          </button>
                          <button className="outline" onClick={() => setModal("details")}>
                            实例详情
                            <Icon name="next" size={14} />
                          </button>
                        </div>
                      </div>
                    </section>
                    <div className="sectionHead">
                      <h2>运行概况</h2>
                      <span aria-live="polite">
                        {refreshing ? "已刷新" : "采样于 " + stamp(data.points.at(-1)!.at)}
                      </span>
                      <button
                        className={"icon " + (refreshing ? "spin" : "")}
                        aria-label="刷新采样"
                        title="刷新采样"
                        onClick={() => {
                          setSession(sample);
                          setRefreshing(true);
                        }}
                        disabled={refreshing}
                      >
                        <Icon name="refresh" size={15} />
                      </button>
                    </div>
                    <Metrics
                      data={data}
                      max={instance.max}
                      open={(k) => {
                        setMetric(k);
                        go("history");
                      }}
                    />
                    <div className="bottomGrid">
                      <Recent data={data} open={() => go("terminal")} />
                      <Services healthy={data.healthy} />
                    </div>
                  </>
                )}
                {page === "terminal" && <Events data={data} />}
                {page === "history" && <History points={data.points} metric={metric} change={setMetric} />}
                {page === "tasks" && (
                  <section className="card">
                    <h2>
                      任务中心<small>仅演练预览</small>
                    </h2>
                    <p>示例任务仅展示更新计划。当前只读会话不支持提交或审批。</p>
                    <button className="choice" onClick={() => setModal("task")}>
                      <Icon name="tasks" />
                      <span>
                        资源包更新计划<small>{instance.name} · 待核对</small>
                      </span>
                      <Icon name="next" />
                    </button>
                  </section>
                )}
              </>
            )}
          </div>
        </main>
      </div>
      {modal && (
        <Dialog title={titles[modal]} close={close}>
          {(modal === "host" || modal === "instance") && (
            <>
              <p>切换目标将结束当前会话并清空采样记录。</p>
              {(modal === "host" ? hosts : host.instances).map((item, i) => {
                const selected = i === (modal === "host" ? target.host : target.slot);
                return (
                  <button
                    key={item.name}
                    className="choice"
                    onClick={() =>
                      selected
                        ? close()
                        : select(modal === "host" ? { host: i, slot: 0 } : { ...target, slot: i })
                    }
                  >
                    <Icon name={modal === "host" ? "server" : "box"} />
                    <span>
                      {item.name}
                      <small>{"alias" in item ? item.instances.length + " 个实例" : item.id}</small>
                    </span>
                    <Icon name={selected ? "check" : "next"} />
                  </button>
                );
              })}
            </>
          )}
          {modal === "fixture" && (
            <>
              <p>选择后结束当前模拟会话。重新申请可观察身份验证与授权状态。</p>
              {Object.entries(scenarios).map(([k, v]) => (
                <button key={k} className="choice" onClick={() => select(target, k as Fixture)}>
                  <span>
                    {v}
                    {k === "revoked" && <small>连接 6 秒后失效</small>}
                  </span>
                  <Icon name={k === mode ? "check" : "next"} />
                </button>
              ))}
            </>
          )}
          {modal === "details" && data && (
            <>
              <Facts
                rows={[
                  ...identity,
                  ["游戏协议", String(instance.protocol)],
                  ["运行版本", "服务端未提供"],
                  ["上次采样", stamp(data.points.at(-1)!.at)],
                  ["会话权限", approved ? "监控、脱敏事件" : "仅监控"],
                ]}
              />
              <button className="outline" onClick={() => go("shield")}>
                查看设备与权限
              </button>
            </>
          )}
          {modal === "leave" && (
            <>
              <p>将断开与 {host.name} 的模拟连接并清除本次数据。游戏服务会继续运行。</p>
              <div className="actions">
                <button className="outline" onClick={close}>
                  取消
                </button>
                <button className="primary" onClick={() => select(target)}>
                  确认断开
                </button>
              </div>
            </>
          )}
          {modal === "task" && (
            <>
              <Facts
                rows={[
                  ...identity,
                  ["示例渠道", "sandbox"],
                  ["示例差异", "规则与资源变更"],
                  ["状态", "等待独立审批"],
                ]}
              />
              <p>此计划未提交。预览不会触发任何服务器变更。</p>
            </>
          )}
        </Dialog>
      )}
    </div>
  );
}
createRoot(document.getElementById("root")!).render(<App />);
