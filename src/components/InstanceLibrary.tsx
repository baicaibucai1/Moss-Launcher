import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { choosePackFile, inspectPack, type GameInstance, type PackInspection } from "../api";
import { errorMessage, formatBytes, LOADER_LABELS } from "../lib/format";
import { Modal, Notice } from "./Primitives";
import { Spinner } from "./Icons";
import "./instance-library.css";

interface Backup {
  id: string;
  world: string | null;
  kind: "world" | "snapshot" | "mods";
  reason: "manual" | "restore" | "auto" | "update";
  bytes: number;
  created: number;
}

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
  | { type: "snapshot" }
  | { type: "automatic"; enabled: boolean }
  | { type: "copy"; target: string; mods: boolean; config: boolean }
  | { type: "update"; path: string }
  | { type: "restore" | "delete"; id: string };

const labels = { manual: "手动", restore: "恢复前", auto: "自动", update: "更新前" };
const tabs = ["世界存档", "快照与回退", "跨实例复制", "整合包更新"];

export function InstanceLibrary({ instance, instances, onClose }: {
  instance: GameInstance;
  instances: GameInstance[];
  onClose: () => void;
}) {
  const [tab, setTab] = useState(0);
  const [data, setData] = useState<Library>();
  const [busy, setBusy] = useState("");
  const [error, setError] = useState("");
  const [message, setMessage] = useState("");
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
    try {
      const result = await invoke<string>("manage_instance_files", { instanceId, operation });
      setMessage(result);
      if (operation.type === "update") setPack(undefined);
      setData(await load());
    } catch (e) {
      setError(errorMessage(e));
      await load().then(setData).catch(() => undefined);
    } finally { setBusy(""); }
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
            setTab(index); setMessage(""); setError(""); setConfirmation(undefined);
          }}>{name}</button>)}
      </div>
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
          <p>保存模组、配置、脚本、资源包、光影和游戏选项。世界存档单独备份。替换模组和更新整合包前会分别保留最近 5 份回退点。</p>
        </>}
        {tab < 2 && <>
          <strong>备份记录 · {backups.length} 份 · {formatBytes(backups.reduce((n,b) => n + b.bytes, 0))}</strong>
          {!!data.invalid && <Notice tone="warning">有 {data.invalid} 条备份记录损坏，已跳过。</Notice>}
          {backups.map(b => <div key={b.id} className="library-record">
            <div className="library-row">
              <div><strong>{b.world ?? (b.kind === "mods" ? "仅模组" : "实例快照")} · {labels[b.reason]}</strong>
                <p>{new Date(b.created).toLocaleString("zh-CN")} · {formatBytes(b.bytes)}</p></div>
              <button className="text-button" onClick={() => setConfirmation({ type: "restore", id: b.id })}>恢复</button>
              <button className="text-button text-button-danger" onClick={() => setConfirmation({ type: "delete", id: b.id })}>删除</button>
            </div>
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
            {compatible ? <Notice tone="warning">请确认这是原包的可信新版。部分整合包没有项目编号，无法自动核实来源。更新前将创建实例快照。</Notice>
              : <Notice tone="danger">{pack.installBlockedReason || "游戏或加载器版本不一致，请导入为新实例。"}</Notice>}
            <button className="button button-primary" disabled={!compatible}
              onClick={() => void run({ type: "update", path: pack.path }, "正在备份并增量更新")}>确认同一项目并更新</button>
          </>}
        </>)}
      </fieldset>}
    </Modal>
  );
}
