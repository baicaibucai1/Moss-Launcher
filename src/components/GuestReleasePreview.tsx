import { useEffect, useLayoutEffect, useState } from "react";
import {
  guestSession, previewGuestRelease, releaseTargets,
  type GuestRelease, type ReleaseTarget, type TrustedServerSource,
} from "../api";
import { Field } from "./Primitives";

type Props = {
  source: TrustedServerSource;
  generation?: string;
  expiresAt: number;
  refreshStatus: () => void;
};

export function GuestReleasePreview(props: Props) {
  const [targets, setTargets] = useState<ReleaseTarget[] | null>(null);
  const [instanceId, setInstanceId] = useState("");
  const [channel, setChannel] = useState("");
  const [expired, setExpired] = useState(() => Date.now() >= props.expiresAt * 1000);
  const [failed, setFailed] = useState(false);
  const { generation, expiresAt } = props;
  useEffect(() => {
    if (!generation || expired) return;
    let current = true;
    void releaseTargets().then(list => { if (current) setTargets(list); })
      .catch(() => { if (current) setFailed(true); });
    const timer = window.setTimeout(() => setExpired(true), Math.max(0, expiresAt * 1000 - Date.now()));
    return () => { current = false; window.clearTimeout(timer); };
  }, [generation, expired, expiresAt]);

  if (expired || Date.now() >= expiresAt * 1000) return null;
  if (!generation) return <p>当前会话无权预览服务器更新。</p>;
  const target = targets?.find(i => i.id === instanceId);
  const valid = validChannel(channel);
  return (
    <section aria-label="预览服务器更新">
      <p><strong>预览服务器更新</strong> · 只比较文件，不下载或修改实例。</p>
      {failed ? <p role="alert">无法读取实例列表。</p> : !targets ? <p>正在读取本地实例…</p> : !targets.length ? (
        <p>没有可预览的实例，请先检查本地游戏目录。</p>
      ) : <>
        <div className="form-grid">
          <Field label="对比实例">
            <select value={instanceId} onChange={event => setInstanceId(event.target.value)}>
              <option value="">选择本地实例</option>
              {targets.map(i => <option key={i.id} value={i.id}>{i.name}</option>)}
            </select>
          </Field>
          <Field label="发布渠道" hint="填写服主提供的渠道名，例如 stable">
            <input value={channel} maxLength={32} spellCheck={false} autoComplete="off"
              onChange={event => setChannel(event.target.value)} aria-invalid={!!channel && !valid} />
          </Field>
        </div>
        {channel && !valid && <p>请以小写字母或数字开头，后面可用小写字母、数字、短横线和下划线。</p>}
        <Comparison key={JSON.stringify([instanceId, channel])} {...props} generation={generation}
          target={target} channel={valid ? channel : ""} />
      </>}
    </section>
  );
}

export function validChannel(channel: string) {
  return /^[a-z0-9][a-z0-9_-]{0,31}$/.test(channel);
}

// A change of source, login, channel or instance unmounts this comparison.
// A cancelled reply must not finish a subsequent check on the same target.
export function releaseRequests() {
  let pending: string | null = null;
  return {
    begin() {
      if (pending) return null;
      pending = crypto.randomUUID();
      return pending;
    },
    finish(id: string) {
      if (pending !== id) return false;
      pending = null;
      return true;
    },
    cancel() {
      const id = pending;
      pending = null;
      return id;
    },
  };
}

export function Comparison({ source, generation, target, channel, expiresAt, refreshStatus }: Props & {
  generation: string; target?: ReleaseTarget; channel: string;
}) {
  const [requests] = useState(releaseRequests);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [result, setResult] = useState<GuestRelease | null>(null);
  function cancel() {
    const requestId = requests.cancel();
    if (requestId) void guestSession(source, { action: "cancelRelease", generation, requestId }).catch(() => undefined);
  }
  useLayoutEffect(() => cancel, [source, generation, requests]);
  async function compare() {
    if (!target || !validChannel(channel) || Date.now() >= expiresAt * 1000) return;
    const requestId = requests.begin();
    if (!requestId) return;
    setBusy(true);
    setError("");
    setResult(null);
    try {
      const data = await previewGuestRelease(source, { instanceId: target.id, channel, generation, requestId });
      if (!requests.finish(requestId)) return;
      setBusy(false);
      if (Date.now() >= expiresAt * 1000) return;
      if (data.channel === channel) setResult(data);
      else setError(releaseError("invalid"));
    } catch (reason) {
      if (!requests.finish(requestId)) return;
      setBusy(false);
      setError(releaseError(reason));
      if (["sessionExpired", "unauthorized", "policy", "identity", "source", "unavailable", "cancelled"].includes(String(reason))) refreshStatus();
    }
  }
  return <>
    <div className="section-actions">
      <button type="button" className="button button-secondary" disabled={!target || !validChannel(channel) || busy} onClick={() => void compare()}>
        {busy ? "正在核对文件…" : result ? "重新检查更新" : "预览服务器更新"}
      </button>
      {busy && <button type="button" className="text-button" onClick={() => { cancel(); setBusy(false); }}>取消检查</button>}
    </div>
    {error && <p role="alert">{error}</p>}
    {result && target && <ReleaseDetails data={result} instanceName={target.name} />}
  </>;
}

export function releaseError(reason: unknown) {
  switch (reason) {
    case "sessionExpired": return "会话已过期，请重新登录。";
    case "unauthorized": case "policy": case "unavailable": return "当前会话无权读取发布信息。";
    case "identity": case "source": return "服务器来源已变化，请重新检测。";
    case "noRelease": return "此渠道没有可见的发布，请核对渠道名和访问权限。";
    case "staleRelease": return "检查期间服务器已切换版本，请重新预览。";
    case "instance": return "实例已变化或目录不可用，请重新选择。";
    case "ownership": return "无法读取文件归属记录，已保留原文件。";
    case "inspection": return "无法核对本地文件，请检查目录和访问权限。";
    case "invalid": return "发布信息或清单校验失败，无法预览。";
    case "cancelled": return "本次检查已取消。";
    case "busy": return "已有检查正在进行，请稍后再试。";
    default: return "暂时无法连接服务器，请稍后重试。";
  }
}

const changes: Record<string, string> = {
  added: "新增", changed: "修改", deleted: "删除", conflict: "冲突", userModified: "玩家修改或受保护", extra: "额外文件",
};
export function ReleaseDetails({ data, instanceName }: { data: GuestRelease; instanceName: string }) {
  const c = data.counts;
  return <div style={{ overflowWrap: "anywhere" }}>
    <p><strong>{instanceName}</strong> · {data.channel} · 目标版本 {data.packVersion} · {data.maintenance ? "维护中" : "未开启维护"}</p>
    <p>服务器实际运行版本未知。</p>
    <p>Minecraft {data.minecraft} · {data.loader ? data.loader.kind + " " + data.loader.version : "原版"}</p>
    <p>新增 {c.added} · 修改 {c.changed} · 删除 {c.deleted} · 冲突 {c.conflict}</p>
    <p>玩家修改或受保护 {c.userModified} · 额外文件 {c.extra} · 未变化 {c.unchanged}</p>
    {data.needsReview && <p>存在冲突或已修改的模组，请人工核对。</p>}
    {data.entriesTruncated && <p>仅列出前 500 项差异，以上数量包含全部文件。</p>}
    {data.entries.length ? <ul style={{ maxHeight: "18rem", overflowY: "auto" }}>
      {data.entries.map(e => <li key={e.change + e.relativePath}><strong>{changes[e.change]}</strong> · <code>{e.relativePath}</code></li>)}
    </ul> : <p>受管文件没有差异。</p>}
  </div>;
}
