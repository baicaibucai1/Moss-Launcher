import { useState, type FormEvent } from "react";
import type { GameInstance } from "../api";
import type { LauncherController } from "../hooks/useLauncherState";
import { useViewState } from "../hooks/useWorkspace";
import { Field, Notice } from "./Primitives";

type Draft = { address: string; autoJoin: boolean; original: string; originalJoin: boolean };

export function ServerBinding({ controller }: { controller: LauncherController }) {
  const instance = controller.activeInstance;
  if (!instance) return <Notice tone="info">先选择一个实例，再设置服务器。</Notice>;
  return <BindingForm key={instance.id} instance={instance} controller={controller} />;
}

function BindingForm({ instance, controller }: { instance: GameInstance; controller: LauncherController }) {
  const [draft, setDraft] = useViewState<Draft | null>("server." + instance.id, null);
  const [saving, setSaving] = useState(false);
  const [result, setResult] = useState<"failed" | "saved" | null>(null);
  const form = draft ?? { address: instance.server, autoJoin: instance.autoJoin,
    original: instance.server, originalJoin: instance.autoJoin };
  const address = form.address.trim();
  const autoJoin = !!address && form.autoJoin;
  const dirty = address !== instance.server || autoJoin !== (!!instance.server && instance.autoJoin);
  const stale = !!draft && (draft.original !== instance.server || draft.originalJoin !== instance.autoJoin);
  const invalid = /\s|[/?#@\\]/.test(address);
  const locked = saving || controller.derived.instanceActionsLocked;
  function edit(fields: Partial<Draft>) {
    setResult(null);
    const next = { ...form, ...fields };
    setDraft(next.address === instance.server && next.autoJoin === instance.autoJoin ? null : next);
  }
  async function submit(event: FormEvent) {
    event.preventDefault();
    if (!dirty || invalid || stale || locked) return;
    setSaving(true);
    setResult(null);
    try {
      const ok = await controller.handleUpdateInstanceServer(instance.id, address, autoJoin);
      if (ok) setDraft(current => current === draft ? null : current);
      setResult(ok ? "saved" : "failed");
    } finally { setSaving(false); }
  }
  return <form className="binding-form" onSubmit={submit}>
    <Field label="服务器地址" hint={"仅修改「" + instance.name + "」。留空并保存可解除绑定。"}
      error={invalid ? "请填写主机名或 IP，可加端口。请去掉协议、路径和空格。" : null}>
      <input type="text" value={form.address} maxLength={255} placeholder="play.example.com:25565"
        autoComplete="off" spellCheck={false} disabled={saving}
        onChange={e => edit({ address: e.target.value, autoJoin: !!e.target.value.trim() && form.autoJoin })} />
    </Field>
    <label className="checkbox">
      <input type="checkbox" disabled={!address || saving} checked={autoJoin}
        onChange={e => edit({ autoJoin: e.target.checked })} />
      <span>启动后自动加入此服务器</span>
    </label>
    {stale ? <Notice tone="warning">服务器设置已变化，请放弃旧草稿后重新编辑。</Notice>
      : result === "failed" && <Notice tone="danger">{controller.instanceError || "保存失败，请重试。"}</Notice>}
    <div className="binding-actions">
      <span role="status">{saving ? "正在保存…" : locked ? "游戏或任务结束后可保存" :
        dirty ? "草稿尚未生效" : result === "saved" ? "已保存" : ""}</span>
      {draft && <button type="button" className="button button-secondary" disabled={saving}
        onClick={() => { setDraft(null); setResult(null); }}>放弃修改</button>}
      <button type="submit" className="button button-primary" disabled={!dirty || invalid || stale || locked}>
        {!address && instance.server ? "解除绑定" : "保存地址"}
      </button>
    </div>
  </form>;
}
