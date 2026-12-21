import { invoke } from "@tauri-apps/api/core";
import { useCallback, useEffect, useState } from "react";
import type { GameInstance } from "../api";
import type { LauncherController } from "../hooks/useLauncherState";
import { errorMessage, formatMemoryMb } from "../lib/format";
import GameReport, { type Session } from "./GameReport";
import GraphicsMods from "./GraphicsMods";
import PerformanceMods from "./PerformanceMods";
import "./performance.css";

const modes = { eco: "节能", balanced: "均衡", speed: "极致性能", quality: "高画质", custom: "自定义" };
type Mode = keyof typeof modes;
const presets = {
  eco: { render: 8, simulation: 5, fps: 60, fancy: false, particles: 2, shadows: false },
  balanced: { render: 12, simulation: 8, fps: 120, fancy: true, particles: 1, shadows: true },
  speed: { render: 6, simulation: 5, fps: 260, fancy: false, particles: 2, shadows: false },
  quality: { render: 18, simulation: 12, fps: 120, fancy: true, particles: 0, shadows: true },
};
type Plan = typeof presets.balanced & {
  mode: Mode; graphics: boolean; memory: boolean; g1: boolean; record: boolean; adaptive: boolean; background: boolean;
};
const trialLabels = { off: "未启用", collecting: "采样中", ready: "有建议", testing: "验证中", kept: "已保留", reverted: "已回退", stale: "已暂停" };
interface Trial {
  state: keyof typeof trialLabels; reason: string; proposal?: string;
  original?: number; cap?: number; count?: number;
  base?: { low: number }; result?: { low: number };
}
interface Overview {
  cards?: { name: string; dedicated: number; shared: number }[];
  displays?: { width: number; height: number; hz: number; primary: boolean }[];
  experiment?: Trial;
  token: string; plan: Plan | null; values: (string | null)[]; cpu: string; gpus: string[]; threads: number;
  total: number | null; available: number | null; mods: number; recommended: number | null; customJvm: boolean;
  last: Session | null; history?: Session[];
}
const demo: Overview = {
  token: "", plan: null, values: ["12", "8", "120", "1", "0", "true"], cpu: "示例处理器", gpus: ["示例显卡"],
  threads: 8, total: 16384, available: 9000, mods: 80, recommended: 5120, customJvm: false, last: null,
};
const memory = (mb: number | null) => mb ? formatMemoryMb(mb) : "未知";
const labels = ["渲染距离", "模拟距离", "帧率上限", "图像品质", "粒子效果", "实体阴影"];
const options = [[], [], [], ["流畅", "高品质", "极佳"], ["全部", "少量", "最少"], ["关闭", "开启"]];
function pretty(i: number, v: string | null) {
  if (v === null) return "游戏默认";
  if (i === 2 && v === "260") return "不限";
  return options[i][Number(v === "true" ? 1 : v === "false" ? 0 : v)] ?? v;
}

function suggested(d: Overview) {
  return d.threads <= 4 || (d.total && d.total <= 8192) || (d.available && d.available < 4096) ? "eco" : "balanced";
}

const tabs = { performance: "性能优化", mods: "性能模组", graphics: "超分与插帧", report: "游戏报告" };
type Tool = keyof typeof tabs;

export default function PerformancePanel({ instance, controller, tab, disabled, preferencesPending,
  onApplying, onDirty, onNavigate, onClose }: {
  instance: GameInstance; controller: LauncherController; tab: Tool | null;
  disabled: boolean; preferencesPending: boolean;
  onApplying: (value: boolean) => void; onDirty: (value: boolean) => void;
  onNavigate: (id: Tool) => void; onClose: () => void;
}) {
  const { tauriRuntime, derived, status } = controller;
  const [data, setData] = useState<Overview>();
  const [plan, setPlan] = useState<Plan>();
  const [baseline, setBaseline] = useState<Plan>();
  const [busy, setBusy] = useState(false);
  const [failure, setFailure] = useState("");
  const [message, setMessage] = useState("");
  const id = instance.id;
  const locked = !tauriRuntime || disabled || busy || derived.instanceActionsLocked;
  const dirty = !!plan && !!baseline && (Object.keys(plan) as (keyof Plan)[]).some(k => plan[k] !== baseline[k]);
  useEffect(() => { onDirty(dirty); }, [dirty, onDirty]);
  useEffect(() => { setMessage(""); }, [tab]);
  const modern = /^1\.(1[89]|2[01])(\.\d+)?$/.test(instance.minecraftVersion ?? "");
  const helper = instance.minecraftVersion === "1.21.1" && instance.loader?.kind === "neoForge" &&
    /^21\.1\.\d+$/.test(instance.loader.version) && Number(instance.loader.version.split(".")[2]) >= 268;
  const refresh = useCallback(async (keepDraft = false) => {
    setFailure("");
    try {
      const d = tauriRuntime ? await invoke<Overview>("performance_overview", { instanceId: id }) : demo;
      setData(d);
      const mode = suggested(d);
      const initial: Plan = d.plan ?? {
        mode, ...presets[mode], graphics: false, memory: false,
        g1: false, record: false, adaptive: false, background: false,
      };
      if (!keepDraft) { setPlan(initial); setBaseline(initial); }
    } catch (e) { setFailure(errorMessage(e)); setData(undefined); }
  }, [id, tauriRuntime]);
  useEffect(() => { void refresh(); }, [refresh]);

  async function save(next: Plan | null) {
    if (!data || locked) return;
    setBusy(true);
    onApplying(true);
    setFailure("");
    setMessage("");
    try {
      await invoke("change_performance", { instanceId: id, token: data.token, plan: next });
      await refresh();
      setMessage(next ? "方案已保存，下次启动游戏生效。" : "已移除方案并恢复原设置。已安装的模组和历史报告保留。");
    } catch (e) { setFailure(errorMessage(e)); }
    finally { setBusy(false); onApplying(false); }
  }
  function patch(changes: Partial<Plan>) {
    setMessage("");
    setPlan(p => p && { ...p, ...changes });
  }
  function toggle(key: "graphics" | "memory" | "g1" | "record" | "adaptive" | "background",
    title: string, note: string, disabled = false) {
    return <label className="perf-item"><input type="checkbox" checked={!!plan?.[key]}
      disabled={busy || (disabled && !plan?.[key])} onChange={e => patch({ [key]: e.target.checked })} />
      <span>{title}<small>{note}</small></span></label>;
  }
  const nextValues = plan ? [plan.render, plan.simulation, plan.fps, +plan.fancy, plan.particles, plan.shadows].map(String) : [];
  if (!tab) return null;
  const canApply = dirty && (!plan?.graphics || modern) && (helper || !(plan?.background || plan?.adaptive));
  const trial = data?.experiment;
  const sample = data?.last?.sample;
  async function changeTrial() {
    if (!data || !trial || locked || dirty || preferencesPending) return;
    setBusy(true);
    onApplying(true);
    setMessage("");
    setFailure("");
    try {
      await invoke("change_distance_trial", { instanceId: id, token: data.token, proposal: trial.proposal ?? null });
      await refresh();
      setMessage(trial.proposal ? "下次进入匹配场景时开始验证" : "已清除试验，不再限制视距");
    } catch (e) { setFailure(errorMessage(e)); }
    finally { onApplying(false); setBusy(false); }
  }
  return <>
    <div className="instance-content" key={tab}>
      <h3>{tabs[tab]}</h3>
      <div className="performance">
        {!tauriRuntime && <p>演示数据 · 请在桌面端应用方案。</p>}
        {tab === "performance" && (instance.isolation === "shared" || instance.id === "default") && <p>同一游戏目录共用方案、画质备份和 8 条记录的容量。新报告按实例与版本筛选。</p>}
        {tab === "mods" && <PerformanceMods instance={instance} disabled={locked}
          onInstalled={() => void refresh(true)} />}
        {tab !== "mods" && !data && !failure && <p role="status">正在读取硬件与游戏设置…</p>}
        {tab === "report" && data && <GameReport history={data.history ?? (data.last ? [data.last] : [])}
          onSetup={() => onNavigate("performance")} />}
        {tab === "graphics" && data && <GraphicsMods instance={instance} disabled={locked}
          gpus={data.gpus} lastGpu={data.last?.sample?.gpu} onInstalled={() => void refresh(true)} />}
        {tab === "performance" && data && plan && <>
          <div className="perf-hardware">
            <div><strong>{data.cpu || "未识别处理器"} · {data.threads} 线程</strong>
              <p>Java {status?.javaVersion ?? instance.java.major ?? "待检测"} · {data.gpus.length ? data.gpus.length + " 个图形适配器" : "显卡未知"}</p></div>
            <div><strong>{memory(data.available)} 可用 / {memory(data.total)}</strong>
              <p>{data.mods} 个模组文件 · 建议{modes[suggested(data)]}</p></div>
            <details className="perf-devices">
              <summary>显卡、显示器与上次负载</summary>
              {data.cards?.length ? data.cards.map((c, index) => <p key={index}>{c.name} · 专用显存 {c.dedicated} MiB · 共享上限 {c.shared} MiB</p>)
                : <p>{data.gpus.join(" / ") || "未识别显卡"}</p>}
              {data.displays?.map((d, index) => <p key={index}>{d.primary ? "主屏" : "扩展屏"} · {d.width} × {d.height}{d.hz > 1 && " · " + d.hz + " Hz"}</p>)}
              {sample ? <p>上次游戏使用 {sample.gpu} · 末次 {sample.chunks} 区块、{sample.entities} 实体
                {sample.summary && " · 峰值堆 " + memory(sample.summary.peakHeap)}</p>
                : <p>尚无游戏内显卡和场景负载记录。</p>}
            </details>
          </div>
          {trial && helper && <section className="perf-stat trial-summary">
            <strong>同场景视距试验 · {trialLabels[trial.state]}</strong>
            <p>{trial.reason || "回到原区域和画质，每次至少玩 30 秒，正常退出后计算结果。"}</p>
            {trial.base && <p>视距 {trial.original} → {trial.cap} 个区块 · 基线 1% Low {trial.base.low.toFixed(1)} FPS
              {!!trial.count && trial.result && " · 试验 " + trial.result.low.toFixed(1) + " FPS"}
              {trial.state === "testing" && " · 已验证 " + trial.count + "/2 次"}</p>}
            {(trial.state === "ready" || trial.state === "testing") &&
              <p>只限制运行时视距。两次平均 1% Low 提升至少 5% 且平均帧率与 P99 帧时间退化不超过 3% 才保留，异常退出自动回退。</p>}
            {trial.state !== "off" && trial.state !== "collecting" && <>
              {(dirty || preferencesPending) && <p>请先处理未保存的设置。应用新性能方案会清除试验。</p>}
              <button className="button button-secondary button-compact" disabled={locked || dirty || preferencesPending}
                onClick={() => void changeTrial()}>{trial.proposal ? "开始视距试验" :
                  trial.state === "reverted" || trial.state === "stale" ? "清除试验记录" : "撤销视距限制"}</button>
            </>}
          </section>}
          <h4>游戏启动</h4>
          <div className="perf-grid perf-startup">
            {toggle("memory", "智能内存", data.customJvm ? "保留自定义 JVM 参数" :
              (data.recommended ?? 0) >= 1536 ? "当前建议 " + memory(data.recommended) + "，启动时重算" : "余量不足，沿用实例设置", data.customJvm)}
            {toggle("g1", "优先 G1 GC", data.customJvm ? "保留自定义 JVM 参数" : "适用于 Java 17+ HotSpot，已有策略优先", data.customJvm)}
            {toggle("record", "保存游戏报告", "本地保留最近 8 次，退出后可比较")}
          </div>
          <h4>游戏画质</h4>
          {toggle("graphics", "应用画质预设", !modern ? "适用于 Minecraft 1.18 至 1.21 系列" :
            data.plan?.graphics ? "取消勾选并应用将恢复首次备份的六项设置" : "首次应用时备份以下六项，保留键位、音量等设置", !modern)}
          {modern && <>
            <div className="pref-modes">{(Object.keys(modes) as Mode[]).map(mode =>
              <button key={mode} disabled={busy} aria-pressed={plan.mode === mode && plan.graphics}
                onClick={() => patch({ mode, graphics: true, ...(mode === "custom" ? {} : presets[mode]) })}>{modes[mode]}</button>)}</div>
            {plan.graphics && <div className="perf-options">
              {labels.map((name, i) => <label key={name}>
                <span>{name}<small>当前 {pretty(i, data.values[i])}</small></span>
                {i < 3 ? <>
                  <input aria-label={name} type="range" disabled={busy} min={[2,5,30][i]} max={[32,32,260][i]}
                    step={i === 2 ? 10 : 1} value={nextValues[i]} onChange={e => patch({ mode: "custom",
                      [["render","simulation","fps"][i]]: Number(e.target.value) })} />
                  <strong>{pretty(i, nextValues[i])}</strong>
                </> : <select aria-label={name} disabled={busy} value={i === 5 ? +plan.shadows : nextValues[i]}
                  onChange={e => patch({ mode: "custom", [["fancy","particles","shadows"][i-3]]:
                    i === 4 ? Number(e.target.value) : e.target.value === "1" })}>
                  {options[i].slice(0, i === 3 ? 2 : 3).map((v,j) => <option key={v} value={j}>{v}</option>)}
                </select>}
              </label>)}
            </div>}
          </>}
          <h4>游戏内调节</h4>
          <p>视距试验需要 Moss Performance 1.2.0 或更新版本。请将辅助模组放入 mods 目录，适用于 1.21.1 和 NeoForge 21.1.268 及更高的 21.1 版本。无此模组时只能记录进程统计，以下选项不生效。</p>
          <div className="perf-grid">
            {toggle("adaptive", "自适应视距", "结合帧率和 1% Low，持续卡顿才降低，稳定后逐步回升", !helper)}
            {toggle("background", "后台限帧", "游戏窗口失焦时最多 30 FPS", !helper)}
          </div>
        </>}
      </div>
    </div>
    <footer className="instance-actions">
      {failure ? <>
        <span className="perf-note" role="alert">{failure}</span>
        <button className="button" disabled={busy} onClick={() => void refresh()}>重新读取</button>
      </> : message ? <span className="perf-note" role="status">{message}</span>
        : preferencesPending && <span className="perf-note">常规设置仍有未保存的更改</span>}
      {tab === "performance" && data?.plan && <button className="text-button instance-reset" disabled={locked}
        onClick={() => void save(null)}>恢复原设置</button>}
      <button className="button button-secondary" disabled={busy} onClick={onClose}>
        {dirty || preferencesPending ? "取消" : "关闭"}
      </button>
      {tab === "performance" && <button className="button button-primary" disabled={!canApply || locked}
        onClick={() => void save(plan!)}>{busy ? "正在应用…" : "确认应用"}</button>}
    </footer>
  </>;
}
