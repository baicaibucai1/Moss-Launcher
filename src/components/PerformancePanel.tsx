import { invoke } from "@tauri-apps/api/core";
import { useCallback, useEffect, useState } from "react";
import type { GameInstance } from "../api";
import type { LauncherController } from "../hooks/useLauncherState";
import { errorMessage, formatMemoryMb } from "../lib/format";
import { ActivityIcon } from "./Icons";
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
interface Sample {
  updatedAt: number; intervalMs: number; fps: number; low: number; heapMb: number; maxHeapMb: number;
  gcMs: number; entities: number; chunks: number; distance: number; gpu: string;
}
interface Session {
  endedAt: number; duration: number; heapLimit: number; peakMb: number | null; cpuSeconds: number | null;
  sample: Sample | null;
}
interface Overview {
  token: string; plan: Plan | null; values: (string | null)[]; cpu: string; gpus: string[]; threads: number;
  total: number | null; available: number | null; mods: number; recommended: number | null; customJvm: boolean;
  last: Session | null;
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

function Report({ last, onSetup }: { last: Session | null; onSetup: () => void }) {
  if (!last) return <div className="perf-empty">
    <ActivityIcon />
    <strong>还没有游戏报告</strong>
    <p>在性能优化中勾选「保存游戏报告」并应用方案。保持 Moss 运行，退出游戏后即可查看。</p>
    <button type="button" className="button button-secondary" onClick={onSetup}>前往性能优化</button>
  </div>;
  const s = last.sample;
  const stats = [
    ["运行时间", Math.floor(last.duration / 60) + " 分 " + last.duration % 60 + " 秒"],
    ["CPU 累计用时", last.cpuSeconds == null ? "暂无" : last.cpuSeconds.toFixed(1) + " 秒"],
    ["峰值工作集", memory(last.peakMb)], ["启动堆上限", memory(last.heapLimit)],
  ];
  return <>
    <h3>上次记录 · {new Date(last.endedAt * 1000).toLocaleString()}</h3>
    <div className="perf-grid">{stats.map(([name, value]) =>
      <div className="perf-stat" key={name}>{name}<strong>{value}</strong></div>)}</div>
    {s ? <>
      <h3>最后一段前台采样 · {(s.intervalMs / 1000).toFixed(1)} 秒</h3>
      <p>{s.gpu} · 实际视距 {s.distance} · {s.chunks} 个区块 · {s.entities} 个实体</p>
      <div className="perf-grid">
        <div className="perf-stat">平均 FPS / 1% Low（估算）<strong>{s.fps.toFixed(1)} / {s.low.toFixed(1)}</strong></div>
        <div className="perf-stat">已用堆 / 上限 · GC 耗时<strong>{s.heapMb} / {s.maxHeapMb} MiB · {s.gcMs} ms</strong></div>
      </div>
      <p>{s.gcMs > s.intervalMs * 0.05 && s.heapMb > s.maxHeapMb * 0.8
        ? "本次采样堆占用和回收耗时偏高，可检查内存建议或排查高占用模组。"
        : s.fps < 40 || s.low < s.fps * 0.5
          ? "帧率较低或波动明显。先检查帧率限制，再尝试降低视距，回到同一场景对比。"
          : "本段采样未发现明显异常。建议在相同场景对比调整前后的表现。"}</p>
    </> : <p>没有本次游戏的帧率样本。请安装匹配的 Moss Performance，并在世界中连续保持前台游玩至少 10 秒。</p>}
  </>;
}

function suggested(d: Overview) {
  return d.threads <= 4 || (d.total && d.total <= 8192) || (d.available && d.available < 4096) ? "eco" : "balanced";
}

const tabs = { performance: "性能优化", mods: "性能模组", report: "上次报告" };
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
  return <>
    <div className="instance-content" key={tab}>
      <h3>{tabs[tab]}</h3>
      <div className="performance">
        {!tauriRuntime && <p>演示数据 · 请在桌面端应用方案。</p>}
        {tab === "performance" && (instance.isolation === "shared" || instance.id === "default") && <p>使用同一游戏目录的实例会共用方案、画质备份和报告。</p>}
        {tab === "mods" && <PerformanceMods instance={instance} disabled={locked}
          onInstalled={() => void refresh(true)} />}
        {tab !== "mods" && !data && !failure && <p role="status">正在读取硬件与游戏设置…</p>}
        {tab === "report" && data && <Report last={data.last} onSetup={() => onNavigate("performance")} />}
        {tab === "performance" && data && plan && <>
          <div className="perf-hardware">
            <div><strong>{data.cpu || "未识别处理器"} · {data.threads} 线程</strong>
              <p>{data.gpus.join(" / ") || "未识别显卡"} · Java {status?.javaVersion ?? instance.java.major ?? "待检测"}</p></div>
            <div><strong>{memory(data.available)} 可用 / {memory(data.total)}</strong>
              <p>{data.mods} 个模组文件 · 建议{modes[suggested(data)]}</p></div>
          </div>
          <h4>游戏启动</h4>
          <div className="perf-grid perf-startup">
            {toggle("memory", "智能内存", data.customJvm ? "保留自定义 JVM 参数" :
              (data.recommended ?? 0) >= 1536 ? "当前建议 " + memory(data.recommended) + "，启动时重算" : "余量不足，沿用实例设置", data.customJvm)}
            {toggle("g1", "优先 G1 GC", data.customJvm ? "保留自定义 JVM 参数" : "适用于 Java 17+ HotSpot，已有策略优先", data.customJvm)}
            {toggle("record", "保存游戏报告", "仅本地保留最近一次，退出游戏后查看")}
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
          <p>需单独将 Moss Performance 放入 mods 目录，适用于 1.21.1 和 NeoForge 21.1.268 及更高的 21.1 版本。无此模组时以下选项不生效。</p>
          <div className="perf-grid">
            {toggle("adaptive", "自适应视距", "持续低帧时临时降低，恢复流畅后逐步调回", !helper)}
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
