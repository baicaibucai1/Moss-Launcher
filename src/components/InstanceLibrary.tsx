import { PendingPackFiles } from "./PackError";
import type { TaskSnapshot } from "../api";
import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { choosePackFile, inspectPack, type GameInstance, type PackInspection } from "../api";
import { errorMessage, formatBytes, LOADER_LABELS } from "../lib/format";
import { Modal, Notice } from "./Primitives";
import { Spinner } from "./Icons";
import { readPreferencesSnapshot, writePreferences, type InstancePreferences } from "../lib/instancePreferences";
import "./instance-library.css";

interface Backup {
  id: string;
  world: string | null;
  kind: "world" | "snapshot" | "mods";
  reason: "manual" | "restore" | "auto" | "update";
  bytes: number;
  reused?: number;
  packFiles?: boolean;
  preferences?: InstancePreferences;
  created: number;
}

const partNames = { all: "全部快照文件", mods: "模组", config: "配置与脚本", graphics: "画质六项", resources: "资源包与光影", pack: "其他整合包文件", launch: "启动偏好" };
type Part = keyof typeof partNames;
interface Difference {
  token: string | null;
  groups: { part: Exclude<Part, "all" | "launch">; add: number; remove: number; change: number; examples: string[]; fields: string[] }[];
  launch: string[];
  ownership: boolean;
}
interface Preview { id: string; compare: string; data: Difference }

interface Library {
  warnings: string[];
  worlds: string[];
  backups: Backup[];
  invalid: number;
  automatic: boolean;
  pack: string | null;
}

type Operation =
  | { type: "backup"; world: string }
  | { type: "snapshot"; preferences?: InstancePreferences }
  | { type: "automatic"; enabled: boolean }
  | { type: "copy"; target: string; mods: boolean; config: boolean }
  | { type: "update"; path: string; preferences?: InstancePreferences }
  | { type: "restore" | "delete"; id: string; selection?: { part: Part; token: string; preferences: InstancePreferences } };

const labels = { manual: "手动", restore: "恢复前", auto: "自动", update: "更新前" };
const tabs = ["世界存档", "快照与回退", "跨实例复制", "整合包更新"];

export function InstanceLibrary({ instance, instances, onClose, onPreferences, task, cancel }: {
  task?: TaskSnapshot | null;
  cancel: () => void;
  instance: GameInstance;
  instances: GameInstance[];
  onClose: () => void;
  onPreferences: () => Promise<void>;
}) {
  const [tab, setTab] = useState(0);
  const [data, setData] = useState<Library>();
  const [busy, setBusy] = useState("");
  const [error, setError] = useState("");
  const [message, setMessage] = useState("");
  const [preview, setPreview] = useState<Preview>();
  const [part, setPart] = useState<Part>("all");
  const [confirmation, setConfirmation] = useState<{ type: "restore" | "delete"; id: string }>();
  const [target, setTarget] = useState("");
  const [mods, setMods] = useState(true);
  const [config, setConfig] = useState(false);
  const [pack, setPack] = useState<PackInspection>();
  const instanceId = instance.id;
  const targets = instances.filter(i => i.id !== instanceId && i.isolation !== "shared" &&
    i.gameRoot !== instance.gameRoot && i.minecraftVersion && i.minecraftVersion === instance.minecraftVersion &&
    i.loader?.kind === instance.loader?.kind);
  const compatible = pack?.installSupported && pack.gameVersion === instance.minecraftVersion &&
    pack.loader?.kind === instance.loader?.kind && pack.loader?.version === instance.loader?.version;
  const load = () => invoke<Library>("instance_library", { instanceId });

  useEffect(() => {
    let active = true;
    load().then(value => { if (active) setData(value); })
      .catch(e => { if (active) setError(errorMessage(e)); });
    return () => { active = false; };
  }, [instanceId]);

  async function run(operation: Operation, status: string) {
    setBusy(status);
    setError("");
    setMessage("");
    setConfirmation(undefined);
    setPreview(undefined);
    try {
      if (operation.type === "snapshot" || operation.type === "update") {
        operation.preferences = readPreferencesSnapshot(instanceId).preferences;
      }
      const launch = operation.type === "restore" && operation.selection?.part === "launch" ?
        data?.backups.find(b => b.id === operation.id)?.preferences : undefined;
      const initial = launch && readPreferencesSnapshot(instanceId).raw;
      const result = await invoke<string>("manage_instance_files", { instanceId, operation });
      if (launch) {
        if (readPreferencesSnapshot(instanceId).raw !== initial) throw Error("启动偏好已变化，已停止写入。请重新预览。");
        writePreferences(instanceId, launch);
        await onPreferences();
      }
      setMessage(result);
      if (operation.type === "update") setPack(undefined);
      setData(await load());
    } catch (e) {
      setError(errorMessage(e));
      await load().then(setData).catch(() => undefined);
    } finally { setBusy(""); }
  }

  async function showPreview(backup: Backup, compare = "") {
    setBusy("正在校验并比较文件");
    setConfirmation(undefined);
    setError("");
    setMessage("");
    try {
      const data = await invoke<Difference>("preview_snapshot", {
        instanceId, id: backup.id, compare: compare || null, preferences: readPreferencesSnapshot(instanceId).preferences,
      });
      setPreview({ id: backup.id, compare, data });
      setPart(backup.kind === "mods" ? "mods" : "all");
    } catch (e) { setPreview(undefined); setError(errorMessage(e)); }
    finally { setBusy(""); }
  }

  function restorePart(b: Backup, token: string) {
    try {
      void run({ type: "restore", id: b.id, selection: { part, token, preferences: readPreferencesSnapshot(instanceId).preferences } },
        "正在保留当前内容并恢复" + partNames[part]);
    } catch (e) { setError(errorMessage(e)); }
  }

  async function choose() {
    setError("");
    setMessage("");
    setPack(undefined);
    setBusy("正在读取整合包");
    try {
      const path = await choosePackFile();
      if (path) setPack(await inspectPack(path));
    } catch (e) { setError(errorMessage(e)); }
    finally { setBusy(""); }
  }

  const backups = data?.backups.filter(b => (b.kind === "world") === (tab === 0)) ?? [];
  const shared = instance.isolation === "shared";
  return (
    <Modal open title="实例维护" description={instance.name} onClose={onClose} closeDisabled={!!busy}
      footer={<div className="library-result" role="status">
        {busy ? <><Spinner /> {busy}</> : error ? <Notice tone="danger">{error}</Notice> : message ||
          (data ? "备份保存在本机，恢复前会保留当前内容。" : "正在读取实例…")}
      </div>}>
      <div className="library-tabs" role="group" aria-label="维护项目">
        {tabs.map((name, index) => <button key={name} type="button" aria-pressed={tab === index}
          disabled={!!busy} onClick={() => {
            setTab(index); setMessage(""); setError(""); setConfirmation(undefined); setPreview(undefined);
          }}>{name}</button>)}
      </div>
      {busy && task?.kind === "instance-files" && task.pendingFiles?.length ? <>
        <PendingPackFiles task={task} />
        <button type="button" className="text-button" disabled={task.status === "cancelling"} onClick={cancel}>取消更新</button>
      </> : null}
      {data && <fieldset className="library-body" disabled={!!busy}>
        {data.warnings?.map(w => <Notice key={w} tone="warning">{w}</Notice>)}
        {shared && <Notice tone="warning">此实例使用共享游戏目录，恢复会影响共用此目录的其他实例。</Notice>}
        {tab === 0 && <>
          <label className="library-toggle"><input type="checkbox" checked={data.automatic}
            onChange={e => void run({ type: "automatic", enabled: e.target.checked }, "正在保存设置")} />
            启动游戏前自动备份全部世界</label>
          <p>每个世界保留最近 5 份自动备份。手动备份会一直保留。大型世界会增加启动时间和磁盘占用。</p>
          {data.worlds.length === 0 && !data.warnings?.length && <p>还没有本地世界。创建单人世界并退出游戏后，可在这里备份。</p>}
          {data.worlds.map(world => <div key={world} className="library-row">
            <strong>{world}</strong>
            <button className="button button-secondary button-compact"
              onClick={() => void run({ type: "backup", world }, "正在备份世界")}>备份存档</button>
          </div>)}
        </>}
        {tab === 1 && <>
          <div className="library-row"><strong>实例快照</strong>
            <button className="button button-primary button-compact"
              onClick={() => void run({ type: "snapshot" }, "正在创建实例快照")}>创建快照</button></div>
          <p>快照包含模组、配置、脚本、资源包、光影、游戏选项和其他由整合包管理的文件。相同内容可复用近期快照。模组变更和整合包更新前各保留最近 5 份回退点。世界存档独立备份。</p>
        </>}
        {tab < 2 && <>
          <strong>备份记录 · {backups.length} 份 · 逻辑大小 {formatBytes(backups.reduce((n,b) => n + b.bytes, 0))}</strong>
          {!!data.invalid && <Notice tone="warning">有 {data.invalid} 条备份记录损坏，已跳过。</Notice>}
          {backups.map(b => <div key={b.id} className="library-record">
            <div className="library-row">
              <div><strong>{b.world ?? (b.kind === "mods" ? "仅模组" : "实例快照")} · {labels[b.reason]}</strong>
                <p>{new Date(b.created).toLocaleString("zh-CN")} · {formatBytes(b.bytes)}
                  {!!b.reused && " · 创建时复用 " + formatBytes(b.reused)}</p></div>
              {b.kind === "world" ? <button className="text-button" onClick={() => setConfirmation({ type: "restore", id: b.id })}>恢复</button>
                : <button className="text-button" aria-expanded={preview?.id === b.id} onClick={() =>
                  preview?.id === b.id ? setPreview(undefined) : void showPreview(b)}>{preview?.id === b.id ? "收起" : "比较与恢复"}</button>}
              <button className="text-button text-button-danger" onClick={() => { setPreview(undefined); setConfirmation({ type: "delete", id: b.id }); }}>删除</button>
            </div>
            {preview?.id === b.id && <div className="snapshot-diff">
              <label>对比基准<select aria-label="对比基准" value={preview.compare} onChange={e => void showPreview(b, e.target.value)}>
                <option value="">当前实例</option>
                {backups.filter(other => other.id !== b.id && other.kind === b.kind).map(other =>
                  <option key={other.id} value={other.id}>{new Date(other.created).toLocaleString("zh-CN")} · {labels[other.reason]} · {other.id.slice(0,6)}</option>)}
              </select></label>
              <p>以下变化从对比基准指向所选快照。展开分类可检查文件路径，每类最多显示 60 条。</p>
              {b.kind === "snapshot" && !b.packFiles && <p>旧版快照只覆盖原有目录和游戏选项，无法回退其他目录中的整合包文件。</p>}
              {b.packFiles && preview.compare && !backups.find(other => other.id === preview.compare)?.packFiles &&
                <p>对比基准是旧版快照，已略过其他整合包文件。</p>}
              {preview.data.groups.map(g => <details key={g.part}>
                <summary>{g.part === "graphics" ? "游戏选项" : partNames[g.part]} · 补回 {g.add} · 替换 {g.change} · 移除 {g.remove}</summary>
                <div>{[...g.examples, ...g.fields].map(text => <p key={text}>{text}</p>)}
                  {!g.examples.length && <p>文件内容一致</p>}</div>
              </details>)}
              {preview.data.ownership && <p>文件管理记录有变化。恢复文件时会同步所选范围的归属记录。</p>}
              {!!preview.data.launch.length && <details><summary>启动偏好 · {preview.data.launch.length} 项变化</summary>
                {preview.data.launch.map(v => <p key={v}>{v}</p>)}</details>}
              {preview.data.token ? <>
                <label>恢复范围<select aria-label="恢复范围" value={part} onChange={e => setPart(e.target.value as Part)}>
                  {b.kind === "snapshot" && <option value="all">全部快照文件</option>}
                  {preview.data.groups.map(g => <option key={g.part} value={g.part}>{partNames[g.part]}</option>)}
                  {b.preferences && <option value="launch">启动偏好</option>}
                </select></label>
                <p>{part === "graphics" ? "只恢复视距、模拟距离、帧率、图像品质、粒子与阴影。保留键位和音量。" :
                  part === "pack" ? "仅回退常规目录之外由整合包管理的文件。遇到本地修改或同名文件时停止恢复。" :
                  part === "launch" ? "只恢复实例的内存、窗口、语言、音量和鼠标偏好。未覆盖的设置随全局默认值。" :
                  "将替换所选范围并移除新增文件。" + (part === "all" ? "包括整个 options.txt。启动偏好需单独恢复。" : "")}
                  恢复前保留回退点，世界存档不受影响。</p>
                <button className="button button-primary button-compact" onClick={() => restorePart(b, preview.data.token!)}>
                  确认恢复{partNames[part]}</button>
              </> : <p>正在比较两份快照。切回「当前实例」后才能恢复。</p>}
            </div>}
            {confirmation?.id === b.id && <div className="library-row library-confirm">
              <span>{confirmation.type === "delete" ? "永久删除这份备份？" :
                "将替换" + (b.world ? "这个世界的当前进度" : b.kind === "mods" ? "全部模组" : "快照范围内的全部文件") + "，新增文件也会移除。继续？"}</span>
              <button className="text-button" onClick={() => setConfirmation(undefined)}>取消</button>
              <button className="button button-secondary button-compact"
                onClick={() => void run(confirmation, confirmation.type === "delete" ? "正在删除" : "正在校验并恢复")}>
                {confirmation.type === "delete" ? "确认删除" : "确认恢复"}</button>
            </div>}
          </div>)}
        </>}
        {tab === 2 && <>
          <strong>从「{instance.name}」复制到</strong>
          <select aria-label="目标实例" value={target} onChange={e => setTarget(e.target.value)}>
            <option value="">选择独立实例</option>
            {targets.map(i => <option key={i.id} value={i.id}>{i.name}</option>)}
          </select>
          <p>{targets.length ? "只添加缺失文件，跳过同名文件和重复模组。复制完成后请检查依赖。" :
            "暂无游戏版本和加载器类型相同的独立实例。"}</p>
          <label className="library-toggle"><input type="checkbox" checked={mods} onChange={e => setMods(e.target.checked)} />模组（保留启用状态）</label>
          <label className="library-toggle"><input type="checkbox" checked={config} onChange={e => setConfig(e.target.checked)} />配置与脚本（config、defaultconfigs、kubejs、scripts）</label>
          <button className="button button-primary" disabled={!target || (!mods && !config)}
            onClick={() => void run({ type: "copy", target, mods, config }, "正在复制文件")}>复制到目标实例</button>
        </>}
        {tab === 3 && (shared || !data.pack ? <p>仅支持有唯一整合包来源记录的独立实例。可在创建实例时导入整合包。</p> : <>
          <strong>当前整合包 · {data.pack}</strong>
          <p>选择同一项目的新版本文件。仅更新受管内容，保留本地修改。新版移除的原包文件会同步移除。</p>
          <button className="button button-secondary" onClick={() => void choose()}>选择新版整合包</button>
          {pack && <>
            <strong>{pack.name} · {pack.version}</strong>
            <p>Minecraft {pack.gameVersion} · {pack.loader ? LOADER_LABELS[pack.loader.kind] + " " + pack.loader.version : "原版"} · {pack.fileName}</p>
            {pack.warnings.map((w,index) => <p key={index}>{w}</p>)}
            {compatible ? <Notice tone="warning">请确认这是原包的可信新版。部分整合包没有项目编号，无法自动核实来源。比对后如有需要应用的变更，会先保留实例快照。</Notice>
              : <Notice tone="danger">{pack.installBlockedReason || "游戏或加载器版本不一致，请导入为新实例。"}</Notice>}
            <button className="button button-primary" disabled={!compatible}
              onClick={() => void run({ type: "update", path: pack.path }, "正在备份并增量更新")}>确认同一项目并更新</button>
          </>}
        </>)}
      </fieldset>}
    </Modal>
  );
}
