import { useState } from "react";
import { listInstanceMods, listModrinthProjectVersions, type GameInstance } from "../api";
import type { PlannedMod } from "../lib/modPlan";
import { errorMessage } from "../lib/format";
import { InstallPlanDialog } from "./ModrinthBrowser";

const sr = { title: "Super Resolution", project: "Hf3Qz2H3", version: "jWmuRsaI", prefix: "super_resolution" };
const fg = { title: "Wisteria", project: "5XsC9NVt", version: "BBs14dQP", prefix: "wisteria" };

export default function GraphicsMods({ instance, disabled, gpus, lastGpu, onInstalled }: {
  instance: GameInstance; disabled: boolean; gpus: string[]; lastGpu?: string; onInstalled: () => void;
}) {
  const [generate, setGenerate] = useState(false);
  const [checking, setChecking] = useState(false);
  const [batch, setBatch] = useState<PlannedMod[]>();
  const [message, setMessage] = useState("");
  const [failure, setFailure] = useState("");
  const supported = instance.minecraftVersion === "1.21.1" && instance.loader?.kind === "neoForge";
  const rtx = (lastGpu ? [lastGpu] : gpus).some(gpu => /\bRTX\s*[45]0[5-9]0\b/i.test(gpu));
  const locked = disabled || checking || !supported;
  async function check() {
    if (locked || (generate && !rtx)) return;
    setChecking(true);
    setFailure("");
    setMessage("");
    try {
      const report = await listInstanceMods(instance.id);
      if (report.truncated) throw Error("模组清单不完整，请先检查模组管理。");
      const items: PlannedMod[] = [];
      for (const entry of generate ? [sr, fg] : [sr]) {
        const local = report.mods.find(m => [m.modId, ...(m.modIds ?? [])].some(id =>
          id?.toLowerCase().replaceAll("_", "") === entry.prefix.replaceAll("_", "")) ||
          m.fileName.toLowerCase().startsWith(entry.prefix + "-") ||
          (m.source && typeof m.source === "object" && "modrinth" in m.source && m.source.modrinth.projectId === entry.project));
        if (local) {
          if (!local.enabled || local.modified || !(local.source && typeof local.source === "object" &&
            "modrinth" in local.source && local.source.modrinth.versionId === entry.version)) {
            throw Error("已有其他版本、本地或停用的 " + entry.title + "。请先在模组管理中核对，Moss 不会自动覆盖。");
          }
          continue;
        }
        const versions = await listModrinthProjectVersions(entry.project, "1.21.1", "neoForge");
        const version = versions.find(v => v.id === entry.version && v.projectId === entry.project &&
          v.gameVersions.includes("1.21.1") && v.loaders.includes("neoforge") && v.versionType === "alpha");
        const file = version?.files.find(f => f.primary) ?? version?.files[0];
        if (!version || !file) throw Error(entry.title + " 的指定版本不可用，请稍后再试。");
        items.push({ title: entry.title, projectId: entry.project, versionId: entry.version,
          loader: "neoForge", gameVersion: "1.21.1", size: file.size, version: version.versionNumber,
          includeAlpha: true, includeBeta: false });
      }
      if (items.length) setBatch(items);
      else setMessage("指定版本已经安装。请在游戏内的 Super Resolution 设置中配置。");
    } catch (e) { setFailure(errorMessage(e)); }
    finally { setChecking(false); }
  }
  return <>
    <p>{lastGpu ? "上次游戏显卡 · " + lastGpu : "系统显示设备 · " + (gpus.join(" / ") || "未识别")}</p>
    <div className="perf-grid">
      <div className="perf-stat">超分辨率 · Alpha<strong>Super Resolution</strong>
        <small>0.9.3-alpha.2 · 在游戏中选择 DLSS、FSR 或 XeSS 等算法，支持情况取决于硬件和渲染后端。</small></div>
      <div className="perf-stat">帧生成 · Alpha<strong>Wisteria</strong>
        <small>0.1.0-alpha.1 · 仅提供 NVIDIA DLSS 插帧。FSR 与 XeSS 插帧尚未接入。</small></div>
    </div>
    {!supported ? <p>目前只为 Minecraft 1.21.1 + NeoForge 提供这组实验版本。其他实例不会安装。</p> : <>
      <label className="perf-item"><input type="checkbox" disabled={locked || !rtx} checked={generate && rtx}
        onChange={e => { setGenerate(e.target.checked); setMessage(""); setFailure(""); }} />
        <span>同时安装 Wisteria 插帧组件<small>{rtx ? "检测到 RTX 40 / 50 系型号。仍需核对实际使用的显卡、驱动与 Vulkan 设置。" :
          "未识别到 RTX 40 / 50 系游戏显卡，仍可单独检查超分辨率。"}</small></span></label>
      <p>这组第三方模组包含或可能下载原生运行库，可能需要重启游戏。请先创建快照，在副本中验证光影兼容性。安装后需在游戏中开启，Moss 不会更改驱动或系统设置。</p>
      <div className="perf-actions"><button type="button" className="button button-primary" disabled={locked}
        onClick={() => void check()}>{checking ? "正在核对…" : generate && rtx ? "检查超分与插帧安装计划" : "检查超分安装计划"}</button></div>
    </>}
    <p>插帧提升显示流畅度，无法修复服务器掉刻或缩短游戏逻辑耗时。游戏报告统计渲染回调，无法测量最终插帧输出。</p>
    {failure && <p role="alert">{failure}</p>}
    {message && <p role="status">{message}</p>}
    {batch && <InstallPlanDialog instance={instance} batch={batch} versionId={batch[0].versionId}
      includeAlpha includeBeta={false} onClose={() => setBatch(undefined)}
      onSuccess={text => { setBatch(undefined); setMessage(text + "。请在游戏中配置。"); onInstalled(); }} />}
  </>;
}
