import { useState } from "react";
import { formatMemoryMb } from "../lib/format";
import { ActivityIcon } from "./Icons";

interface Summary {
  windows: number; activeMs: number; fps: number; low: number; p99: number; stalls: number;
  worstMs: number; worstAt: number; worstChunks: number; worstEntities: number;
  gcMs: number; peakHeap: number; pressure: number; slow: number;
  cpuHot: number; gpuHot: number; cpuWindows: number; gpuWindows: number;
  chunkSpikes: number; reductions: number; recoveries: number;
  titleMs: number; mods: string[];
}
interface Sample {
  scene?: string; trialDistance?: number;
  intervalMs: number; fps: number; low: number; heapMb: number; maxHeapMb: number;
  gcMs: number; entities: number; chunks: number; distance: number; gpu: string;
  summary?: Summary | null;
}
export interface Session {
  clean?: boolean; environment?: string;
  endedAt: number; duration: number; heapLimit: number; peakMb: number | null; cpuSeconds: number | null;
  mode?: string | null; adaptive?: boolean; sample: Sample | null;
}
const modes: Record<string, string> = { eco: "节能", balanced: "均衡", speed: "极致性能", quality: "高画质", custom: "自定义" };
const stamp = (s: Session) => new Date(s.endedAt * 1000).toLocaleString("zh-CN", { hour12: false });
const memory = (mb: number | null) => mb ? formatMemoryMb(mb) : "暂无";
const seconds = (ms: number) => (ms / 1000).toFixed(1) + " 秒";

function diagnosis(s: Summary) {
  const notes: string[] = [];
  if (s.windows < 3) return ["采样较短。请在同一场景连续游玩至少 30 秒，再判断瓶颈。"];
  if (s.pressure >= Math.ceil(s.windows / 3))
    notes.push(s.pressure + " 段同时出现高堆占用和较长 GC 耗时。可启用智能内存，并检查高内存占用模组。");
  if (s.gpuHot >= 2) notes.push(s.gpuHot + " 段低帧伴随较高的 GPU 耗时占比。先降低光影质量或试用超分辨率。");
  if (s.cpuHot >= 2) notes.push(s.cpuHot + " 段低帧时渲染线程 CPU 占用较高。可减少实体、粒子或降低视距做对照。");
  if (s.chunkSpikes >= 2) notes.push(s.chunkSpikes + " 段低帧伴随明显区块数量变化。对比原地静止和快速移动的表现。");
  if (!notes.length) notes.push(s.slow || s.stalls
    ? "检测到帧时间波动，暂时无法确定原因。建议在同一路线分别测试开关光影的表现。"
    : "采样期间未发现明显的持续低帧或长停顿。");
  return notes;
}

function Comparison({ current, baseline }: { current: Session; baseline: Session }) {
  const a = current.sample?.summary;
  const b = baseline.sample?.summary;
  const rows: [string, number, number, boolean][] = [];
  if (a && b) {
    rows.push(["平均 FPS", a.fps, b.fps, true], ["1% Low", a.low, b.low, true],
      ["P99 帧时 · ms", a.p99, b.p99, false],
      ["长帧 / 分钟", a.stalls * 60000 / a.activeMs, b.stalls * 60000 / b.activeMs, false],
      ["采样峰值堆 · MiB", a.peakHeap, b.peakHeap, false]);
    if (a.titleMs && b.titleMs) rows.push(["到主菜单 · 秒", a.titleMs / 1000, b.titleMs / 1000, false]);
  }
  if (current.peakMb && baseline.peakMb) rows.push(["峰值工作集 · MiB", current.peakMb, baseline.peakMb, false]);
  const added = a && b ? a.mods.filter(m => !b.mods.includes(m)) : [];
  const removed = a && b ? b.mods.filter(m => !a.mods.includes(m)) : [];
  return <>
    {a && b && (!current.clean || !baseline.clean || !current.sample?.scene ||
      current.sample.scene !== baseline.sample?.scene || !current.environment || current.environment !== baseline.environment ||
      current.sample.gpu !== baseline.sample.gpu || current.sample.maxHeapMb !== baseline.sample.maxHeapMb) &&
      <p>运行条件不一致或缺少场景数据。下表只展示差异，不能据此判断优化效果。</p>}
    {!!rows.length && <table className="report-table">
      <thead><tr><th>指标</th><th>基线</th><th>所选</th><th>变化</th></tr></thead>
      <tbody>{rows.map(([key, next, prev, higher]) => {
        const diff = Number((next - prev).toFixed(1));
        return <tr key={key}><th scope="row">{key}</th><td>{prev.toFixed(1)}</td><td>{next.toFixed(1)}</td>
          <td className={diff && (diff > 0) === higher ? "report-gain" : ""}>{diff > 0 ? "+" : ""}{diff.toFixed(1)}</td></tr>;
      })}</tbody>
    </table>}
    {a && b ? <>
      <p>基线采样 {seconds(b.activeMs)} · {baseline.sample?.gpu} · {memory(baseline.heapLimit)} 堆上限</p>
      {added.length || removed.length ? <details className="report-changes">
        <summary>模组版本变化 · 新增 {added.length}，移除 {removed.length}</summary>
        {!!added.length && <p>新增或升级 · {added.join("、")}</p>}
        {!!removed.length && <p>移除或旧版 · {removed.join("、")}</p>}
      </details> : <p>记录中的模组版本相同。</p>}
      <p>每次最多记录 512 个模组。请固定场景、视角和光影，每次只改一个变量。差异不能直接归因于某个模组。</p>
    </> : <p>两次游戏均需有整局采样，才能对比帧率和模组变化。</p>}
  </>;
}

export default function GameReport({ history, onSetup }: { history: Session[]; onSetup: () => void }) {
  const [selected, setSelected] = useState(0);
  const [compare, setCompare] = useState(1);
  const current = history[selected] ?? history[0];
  if (!current) return <div className="perf-empty">
    <ActivityIcon /><strong>还没有游戏报告</strong>
    <p>在性能优化中勾选「保存游戏报告」并确认应用。游戏退出前请保持 Moss 运行。</p>
    <p>安装 Moss Performance 1.1.0 或更新版本后可查看帧时间、卡顿和模组变化。未安装时仅记录进程统计。</p>
    <button type="button" className="button button-secondary" onClick={onSetup}>前往性能优化</button>
  </div>;
  const sample = current.sample;
  const s = sample?.summary;
  const stats = [
    ["游戏时长", Math.floor(current.duration / 60) + " 分 " + current.duration % 60 + " 秒"],
    ["CPU 累计用时", current.cpuSeconds == null ? "暂无" : current.cpuSeconds.toFixed(1) + " 秒"],
    ["峰值工作集", memory(current.peakMb)], ["启动堆上限", memory(current.heapLimit)],
  ];
  return <>
    <div className="report-picker">
      <label>查看记录<select value={selected} onChange={e => {
        const index = Number(e.target.value);
        if (index === compare) setCompare(selected);
        setSelected(index);
      }}>{history.map((run, i) => <option key={i} value={i}>{stamp(run)}{!i ? " · 最近" : ""}</option>)}</select></label>
      {history.length > 1 && <label>对比基线<select value={compare} onChange={e => setCompare(Number(e.target.value))}>
        <option value={-1}>不对比</option>
        {history.map((run, i) => i !== selected && <option key={i} value={i}>{stamp(run)}</option>)}
      </select></label>}
    </div>
    {s && sample ? <>
      <div className="report-summary">{[
        ["平均 FPS", s.fps.toFixed(1)], ["1% Low", s.low.toFixed(1)],
        ["P99 帧时", s.p99.toFixed(1) + " ms"], ["≥100 ms 长帧", s.stalls + " 次"],
      ].map(([name, value]) => <div key={name}>{name}<strong>{value}</strong></div>)}</div>
      <p>{sample.gpu} · {current.mode ? modes[current.mode] ?? "已应用方案" : "游戏原设置"} · 前台采样 {seconds(s.activeMs)} · {s.windows} 段</p>
      <div className="report-findings">
        <h4>卡顿分析</h4>
        {diagnosis(s).map(text => <p key={text}>{text}</p>)}
        <small>最长一帧 {s.worstMs.toFixed(1)} ms，出现在第 {s.worstAt} 段。段末有 {s.worstChunks} 个区块、{s.worstEntities} 个实体。</small>
      </div>
      <p>堆占用峰值 {s.peakHeap} / {sample.maxHeapMb} MiB · GC 累计 {s.gcMs} ms · 低帧 {s.slow} 段</p>
      <p>渲染线程有效采样 {s.cpuWindows} 段 · GPU 有效采样 {s.gpuWindows} 段{!s.gpuWindows && "，可尝试打开 F3 后采样"}</p>
      {current.adaptive && <p>视距临时降低 {s.reductions} 次，回升 {s.recoveries} 次，末次视距 {sample.distance}。</p>}
      {!!sample.trialDistance && <p>本次试验的运行时视距上限为 {sample.trialDistance} 个区块。</p>}
      {s.titleMs > 0 && <p>JVM 启动至主菜单约 {seconds(s.titleMs)}。</p>}
    </> : sample ? <>
      <h4>旧版报告 · 最后一段 {seconds(sample.intervalMs)}</h4>
      <p>{sample.gpu} · 平均 FPS {sample.fps.toFixed(1)} · 1% Low {sample.low.toFixed(1)} · GC {sample.gcMs} ms</p>
      <p>视距 {sample.distance} · {sample.chunks} 个区块 · {sample.entities} 个实体 · 堆 {sample.heapMb} / {sample.maxHeapMb} MiB</p>
    </> : <p>本次只有进程统计。请安装匹配的 Moss Performance 1.1.0 或更新版本，进入世界连续前台游玩至少 10 秒。</p>}
    {history[compare] && <Comparison current={current} baseline={history[compare]} />}
    <div className="perf-grid">{stats.map(([name, value]) =>
      <div className="perf-stat" key={name}>{name}<strong>{value}</strong></div>)}</div>
  </>;
}
