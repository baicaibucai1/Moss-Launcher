import { useEffect, useState } from "react";
import {
  getJavaMatch, getLoaderVersions, getMinecraftVersionCatalog, previewRuntimeChange,
  type GameInstance, type LoaderKind, type LoaderVersionEntry,
  type MinecraftVersionCatalog, type RuntimePreview, type RuntimeSelection,
} from "../api";
import type { LauncherController } from "../hooks/useLauncherState";
import { errorMessage, formatBytes, LOADER_LABELS } from "../lib/format";
import { readPreferences } from "../lib/instancePreferences";
import { taskPhaseLabel, taskProgress } from "../lib/tasks";
import { Field, Modal, Notice, ProgressBar } from "./Primitives";
import { Spinner } from "./Icons";
import "./runtime-change.css";

const kinds: LoaderKind[] = ["vanilla", "fabric", "forge", "neoForge", "quilt"];

function describe(game: string | null, loader: GameInstance["loader"]) {
  return (game || "版本未知") + " · " + (loader ? LOADER_LABELS[loader.kind] + " " + loader.version : "原版");
}

export default function RuntimeChangeDialog({ source, controller, onClose, onSuccess }: {
  source: GameInstance;
  controller: LauncherController;
  onClose: () => void;
  onSuccess: (instance: GameInstance) => void;
}) {
  const [catalog, setCatalog] = useState<MinecraftVersionCatalog>();
  const [revision, refresh] = useState(0);
  const [game, setGame] = useState(source.minecraftVersion ?? "");
  const [all, setAll] = useState(false);
  const [kind, setKind] = useState<LoaderKind>(source.loader?.kind ?? "vanilla");
  const [build, setBuild] = useState("");
  const [versions, setVersions] = useState<LoaderVersionEntry[]>([]);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState("");
  const [mods, setMods] = useState(true);
  const [config, setConfig] = useState(false);
  const [resources, setResources] = useState(false);
  const [customName, setCustomName] = useState<string>();
  const [checking, setChecking] = useState(false);
  const [plan, setPlan] = useState<{selection: RuntimeSelection; preview: RuntimePreview}>();
  const [memory] = useState(() => readPreferences(source.id));
  const [java, setJava] = useState("");
  const [disable, setDisable] = useState(false);
  const [installing, setInstalling] = useState(false);
  const { activeTask, instanceError, clearInstanceError } = controller;

  useEffect(() => {
    let stale = false;
    setError("");
    setLoading(true);
    setCatalog(undefined);
    void getMinecraftVersionCatalog(revision > 0).then(result => {
      if (stale) return;
      if (!result.versions.length) throw Error("游戏版本目录为空");
      setCatalog(result);
      setGame(previous => result.versions.some(v => v.id === previous)
        ? previous : result.latestRelease ?? result.versions[0].id);
    }).catch(e => { if (!stale) { setLoading(false); setError(errorMessage(e)); } });
    return () => { stale = true; };
  }, [revision]);

  useEffect(() => {
    if (!catalog || !game) return;
    let stale = false;
    setError("");
    setBuild("");
    setVersions([]);
    if (kind === "vanilla") { setLoading(false); return; }
    setLoading(true);
    void getLoaderVersions(kind, game).then(rows => {
      if (stale) return;
      if (!rows.length) throw Error("此游戏版本没有可用的 " + LOADER_LABELS[kind] + "，请切换加载器或游戏版本。");
      setVersions(rows);
      const original = source.minecraftVersion === game && kind === source.loader?.kind
        ? rows.find(v => v.version === source.loader?.version) : undefined;
      setBuild((original ?? rows.find(v => v.recommended && v.stable) ?? rows.find(v => v.stable) ?? rows[0]).version);
    }).catch(e => { if (!stale) setError(errorMessage(e)); })
      .finally(() => { if (!stale) setLoading(false); });
    return () => { stale = true; };
  }, [catalog, game, kind, source]);

  const loader = kind === "vanilla" ? null : { kind, version: build };
  const unchanged = source.minecraftVersion === game && (source.loader?.kind ?? "vanilla") === kind &&
    (!loader || source.loader?.version === build);
  const suffix = " · " + game + " " + (kind === "vanilla" ? "原版" : LOADER_LABELS[kind]) +
    (source.minecraftVersion === game && source.loader?.kind === kind ? " " + build : "");
  const suggested = Array.from(Array.from(source.name).slice(0, Math.max(1, 40 - suffix.length)).join("") + suffix).slice(0, 40).join("");
  const name = (customName ?? suggested).trim();
  const valid = !!catalog && !!name && !!game && !loading && !unchanged && (!loader || !!build);
  const preview = plan?.preview;
  const report = preview?.report;
  const progress = installing && activeTask ? taskProgress(activeTask) : null;

  useEffect(() => {
    const major = preview?.javaMajor;
    if (!major) return;
    let stale = false;
    void getJavaMatch(major).then(match => {
      if (!stale) setJava("Java " + major + (match.found ? " 已匹配" : " 未找到"));
    }).catch(() => { if (!stale) setJava("Java " + major + " 待检测"); });
    return () => { stale = true; };
  }, [preview]);

  async function check() {
    if (!valid || checking) return;
    clearInstanceError();
    setError("");
    setChecking(true);
    const selection = { sourceId: source.id, game, loader, mods, config, resources };
    try {
      const preview = await previewRuntimeChange(selection);
      setJava(preview.javaMajor ? "正在匹配 Java " + preview.javaMajor : "安装时检测 Java");
      setDisable(preview.forceDisabled);
      setPlan({ selection, preview });
    } catch (e) { setError(errorMessage(e)); }
    finally { setChecking(false); }
  }

  async function install() {
    if (!plan || installing) return;
    setInstalling(true);
    const { selection, preview } = plan;
    const created = await controller.handleCreateGameInstance({
      name, minecraftVersion: selection.game, loader: selection.loader,
      isolation: "modded", server: "", autoJoin: false,
      migration: { selection, fingerprint: preview.fingerprint, disableMods: preview.forceDisabled || disable },
    });
    if (created) { onSuccess(created); return; }
    setInstalling(false);
    setPlan(undefined);
  }

  return <Modal open onClose={onClose} title={plan ? "确认切换环境" : "切换版本与加载器"}
    size="medium" closeDisabled={installing || checking}
    dirty={!installing && (!!plan || customName != null || config || resources || !mods || (!loading && !unchanged && !!game))}
    footer={installing || checking ? <>
      <div className="install-meter" role="status">
        <strong>{checking ? "正在检查兼容性" : activeTask ? taskPhaseLabel(activeTask.phase) : "正在创建副本"}</strong>
        {progress && <><span>{progress.detail}</span><ProgressBar value={progress.value} label="切换进度" /></>}
      </div>
      <button type="button" className="button button-secondary" disabled={!activeTask || activeTask.status === "cancelling"}
        onClick={() => void controller.cancelActiveTask()}>{checking ? "取消检查" : "取消任务"}</button>
    </> : <>
      <button type="button" className="button button-secondary" onClick={plan ? () => setPlan(undefined) : onClose}>
        {plan ? "返回修改" : "取消"}
      </button>
      <button type="button" className="button button-primary" disabled={checking || !valid || controller.derived.instanceActionsLocked}
        onClick={() => void (plan ? install() : check())}>
        {plan ? "安装副本并切换" : "检查兼容性"}
      </button>
    </>}>
    <div className="runtime-change" key={plan ? "review" : "setup"}>
      <div className="runtime-origin">
        <strong>{source.name}</strong><span>{describe(source.minecraftVersion, source.loader)}</span>
      </div>
      {!plan ? <>
        <p>新环境使用独立游戏目录。原实例和存档保持原样，随时可在实例列表切回。</p>
        <fieldset disabled={checking}>
          <Field label="目标 Minecraft 版本">
            <select value={game} disabled={!catalog} onChange={e => setGame(e.target.value)}>
              {!catalog && <option value={game}>{loading ? "正在读取版本目录…" : "目录不可用"}</option>}
              {catalog?.versions.filter(v => all || v.versionType === "release" || v.id === game).map(v =>
                <option key={v.id} value={v.id}>{v.id}{v.installed ? " · 已下载" : ""}</option>)}
            </select>
          </Field>
          <label className="checkbox"><input type="checkbox" checked={all} onChange={e => setAll(e.target.checked)} />显示快照和历史版本</label>
          <div className="runtime-loader">
            <Field label="目标加载器">
              <select value={kind} onChange={e => setKind(e.target.value as LoaderKind)}>
                {kinds.map(k => <option key={k} value={k}>{k === "vanilla" ? "原版" : LOADER_LABELS[k]}</option>)}
              </select>
            </Field>
            {loader && <Field label="加载器版本">
              <select value={build} disabled={loading || !versions.length} onChange={e => setBuild(e.target.value)}>
                {!versions.length && <option value="">{loading ? "正在匹配…" : "暂无版本"}</option>}
                {versions.map(v => <option key={v.version} value={v.version}>{v.version}{v.recommended ? " · 推荐" : !v.stable ? " · 测试版" : ""}</option>)}
              </select>
            </Field>}
          </div>
          <Field label="新实例名称"><input type="text" value={customName ?? suggested} maxLength={40}
            onChange={e => setCustomName(e.target.value)}/></Field>
          <strong>复制到新实例</strong>
          <div className="runtime-options">
            <label className="checkbox"><input type="checkbox" checked={mods} onChange={e => setMods(e.target.checked)} />模组</label>
            <label className="checkbox"><input type="checkbox" checked={config} onChange={e => setConfig(e.target.checked)} />配置文件</label>
            <label className="checkbox"><input type="checkbox" checked={resources} onChange={e => setResources(e.target.checked)} />资源包与光影</label>
          </div>
          {source.isolation === "shared" && <p>原实例使用共享目录，选中项会从共享游戏目录复制。</p>}
          {unchanged && !loading && <p>请选择不同的游戏版本、加载器或加载器版本。</p>}
          {checking && <p role="status"><Spinner/> 正在核对选中文件与模组依赖，大型整合包可能需要一些时间。</p>}
          {error && <Notice tone="warning" title="无法完成检查" action={<button type="button" className="text-button"
            onClick={() => refresh(v => v + 1)}>刷新目录</button>}>{error}</Notice>}
          {instanceError && <Notice tone="danger" title="切换未完成">{instanceError}</Notice>}
        </fieldset>
      </> : <>
        <div className="runtime-origin is-target"><strong>{name}</strong>
          <span>{describe(plan.selection.game, plan.selection.loader)}</span>
        </div>
        <p>预计复制 {plan.preview.files} 个文件 · {formatBytes(plan.preview.bytes)}，不含游戏运行文件。</p>
        <p>{java} · {memory.memoryMode === "manual" ? "沿用 " + memory.memoryMb + " MB 内存设置" :
          memory.memoryMode === "auto" ? "自动分配内存" : "内存跟随全局设置"}。
          {loader && ["neoForge","forge"].includes(loader.kind) && "缺少合适的 Java 时可能下载便携 Java。"}
        </p>
        {report && <Notice title={preview?.forceDisabled ? "模组将在副本中全部禁用" : "模组兼容性检查"}
          tone={preview?.forceDisabled || report.warningCount ? "warning" : "info"}>
          <p>原来启用 {plan.preview.enabled} 个 · 错误 {report.errorCount} · 警告 {report.warningCount} · 未知 {report.unknownCount}</p>
          {preview?.forceDisabled && <p>{!loader ? "原版不能加载模组。" : "有冲突或无法确认兼容性的模组。"}可在新实例中逐个检查和启用。</p>}
          {!!report.issues.length && <details><summary>查看 {report.issues.length} 项检查结果</summary>
            <ul>{report.issues.map((issue,i) => <li key={i}>{issue.modName} · {issue.message}</li>)}</ul></details>}
          {!preview?.forceDisabled && <label className="checkbox"><input type="checkbox" disabled={installing}
            checked={disable} onChange={e => setDisable(e.target.checked)} />先禁用副本中的全部模组</label>}
        </Notice>}
        <p>不复制存档、游戏选项、启动参数或服务器绑定。副本不继承整合包更新记录。检查依据模组元数据，实际兼容性以游戏运行为准。</p>
      </>}
    </div>
  </Modal>;
}
