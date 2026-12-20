import { useEffect, useRef, useState } from "react";
import { listInstanceMods, listModrinthProjectVersions, type GameInstance } from "../api";
import type { PlannedMod } from "../lib/modPlan";
import { errorMessage, LOADER_LABELS } from "../lib/format";
import { InstallPlanDialog } from "./ModrinthBrowser";

// Resolve each project against the exact game and loader at the user's request.
// Never replace a local or disabled equivalent just because its hash is unknown.
const catalog = [
  ["sodium", "Sodium", "渲染", "sodium,embeddium,rubidium,optifine,magnesium"],
  ["lithium", "Lithium", "游戏逻辑", "lithium,radium,canary"],
  ["ferrite-core", "FerriteCore", "内存", "ferritecore"],
  ["modernfix", "ModernFix", "资源与加载", "modernfix"],
  ["entityculling", "Entity Culling", "实体剔除", "entityculling"],
  ["immediatelyfast", "ImmediatelyFast", "即时渲染", "immediatelyfast"],
  ["moreculling", "More Culling", "方块剔除", "moreculling"],
  ["spark", "spark", "按需诊断", "spark"],
] as const;

type Candidate = { title: string; note: string; item?: PlannedMod };

export default function PerformanceMods({ instance, disabled, onInstalled }: {
  instance: GameInstance; disabled: boolean; onInstalled: () => void;
}) {
  const [results, setResults] = useState<Candidate[]>([]);
  const [selected, setSelected] = useState<string[]>([]);
  const [batch, setBatch] = useState<PlannedMod[]>();
  const [message, setMessage] = useState("");
  const [failure, setFailure] = useState("");
  const [scanning, setScanning] = useState(false);
  const stopped = useRef(false);
  useEffect(() => () => { stopped.current = true; }, []);
  const loader = instance.loader?.kind;
  const mc = instance.minecraftVersion;
  if (!mc || !loader || loader === "vanilla") return <p>需要先安装匹配的模组加载器。画质和内存方案也支持原版游戏。</p>;
  async function scan() {
    if (!mc || !loader) return;
    stopped.current = false;
    setScanning(true);
    setSelected([]);
    setResults([]);
    setFailure("");
    setMessage("正在检查本地模组…");
    try {
      const report = await listInstanceMods(instance.id);
      if (report.truncated) throw Error("模组清单不完整，请先在模组管理中检查。");
      const items: Candidate[] = [];
      let cursor = 0;
      const match = async () => {
       while (!stopped.current && cursor < catalog.length) {
        const index = cursor++;
        const [slug, title, effect, ids] = catalog[index];
        const existing = report.mods.find(m => ids.split(",").some(id =>
          m.modId?.toLowerCase() === id || m.modIds?.some(alias => alias.toLowerCase() === id) ||
          m.fileName.toLowerCase().startsWith(id + "-")));
        if (existing) {
          items[index] = { title, note: (existing.enabled ? "已有 " : "已停用 ") + existing.name };
          continue;
        }
        setMessage("正在匹配 " + title + "… 可切换页面停止后续查询。");
        try {
          const versions = await listModrinthProjectVersions(slug, mc, loader);
          const v = versions.filter(v => v.versionType === "release" && v.gameVersions.includes(mc) &&
            v.loaders.includes(loader.toLowerCase()) && !/(^|[^a-z])(alpha|beta|snapshot|pre|rc|dev)\d*([^a-z]|$)/i.test(v.versionNumber))
            .sort((a, b) => b.datePublished.localeCompare(a.datePublished))[0];
          const file = v?.files.find(f => f.primary) ?? v?.files[0];
          if (!file || !v) { items[index] = { title, note: "无匹配正式版" }; continue; }
          const known = report.mods.some(m => typeof m.source === "object" && m.source &&
            "modrinth" in m.source && m.source.modrinth.projectId === v.projectId);
          if (known) { items[index] = { title, note: "本地已有此项目" }; continue; }
          items[index] = { title, note: effect + " · " + v.versionNumber, item: {
            title, version: v.versionNumber, gameVersion: mc, loader, size: file.size,
            projectId: v.projectId, versionId: v.id, includeBeta: false, includeAlpha: false,
          } };
        } catch { items[index] = { title, note: "查询失败，可重新匹配" }; }
       }
      };
      await Promise.all([match(), match()]);
      if (stopped.current) return;
      setResults(items);
      setMessage(report.mods.some(m => m.modId === "create") ?
        "已检测到机械动力。建议先备份实例，分批测试渲染模组及其与机械动力的兼容性。" :
        "选择需要的项目，下一步将检查依赖与冲突。运行时兼容性还需进游戏验证。");
    } catch (error) {
      setMessage("");
      setFailure(errorMessage(error));
    } finally { setScanning(false); }
  }
  const available = results.flatMap(r => r.item && selected.includes(r.item.versionId) ? [r.item] : []);
  return <>
    <p>点击匹配后，从 Modrinth 查找适用于 Minecraft {mc} 和 {LOADER_LABELS[loader]} 的正式版。保留已停用的模组，建议安装前先创建快照。</p>
    <div className="perf-actions">
      <button className="button" disabled={disabled || scanning} onClick={() => void scan()}>匹配性能模组</button>
      {results.length > 0 && <button className="button button-primary" disabled={disabled || !available.length}
        onClick={() => setBatch(available)}>检查安装计划 · {available.length}</button>}
    </div>
    {message && <p role="status">{message}</p>}
    {failure && <p role="alert">{failure}</p>}
    <div className="perf-grid">
      {results.map(({ title, note, item }) => <label key={title} className="perf-item">
        <input type="checkbox" disabled={disabled || !item} checked={!!item && selected.includes(item.versionId)}
          onChange={e => item && setSelected(e.target.checked ? [...selected, item.versionId] : selected.filter(id => id !== item.versionId))} />
        <span>{title}<small>{note}</small></span>
      </label>)}
    </div>
    {batch && <InstallPlanDialog batch={batch} versionId={batch[0].versionId} instance={instance}
      includeAlpha={false} includeBeta={false} onClose={() => setBatch(undefined)}
      onSuccess={result => {
        setMessage(result); setBatch(undefined); setResults([]); setSelected([]); onInstalled();
      }} />}
  </>;
}
