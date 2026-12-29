import { useEffect, useLayoutEffect, useRef, useState } from "react";
import { matchingSourceOrigin } from "../lib/serverDiscoveryRequest";
import { chooseServerReleaseManifest, getInstances, previewLocalServerRelease, type GameInstance, type ServerReleasePreview, type TrustedServerSource } from "../api";
import type { PackSourceController } from "../hooks/usePackSource";
import { RefreshIcon, Spinner } from "./Icons";
import { Field, Notice, StatusBadge } from "./Primitives";
import { GuestSessionPanel } from "./GuestSessionPanel";
import { guestEligibility } from "../lib/guestSession";

const admissionLabels: Record<string, string> = {
  disabled: "关闭",
  open: "开放",
  invite: "需要邀请",
  allowlist: "允许名单",
};

export function ServerPackConnection({ source }: { source: PackSourceController }) {
  const [legacy, setLegacy] = useState(false);
  const code = source.accessKey.trim();
  const invalid = !legacy && !!code && !/^mbi_[a-f0-9]{64}$/i.test(code);
  const registering = !legacy && !!code && !source.boundName;
  const securityFailure = source.discoveryError?.code === "identityMismatch" || source.discoveryError?.code === "security";
  const currentOrigin = matchingSourceOrigin(source.cliUrl);
  const trusted = source.trustedSources.find((item) => item.origin === currentOrigin);
  const guestHint = source.discovery && guestEligibility(source.discoveryOrigin, source.discovery, trusted);

  return (
    <>
      <div className="form-grid">
        <Field label="Moss Service 地址" hint="这是整合包目录与玩家账户服务地址。公网使用 HTTPS，无需填写游戏端口。">
          <input
            value={source.cliUrl}
            placeholder="play.example.com:35386"
            maxLength={512}
            autoComplete="off"
            spellCheck={false}
            disabled={source.busy}
            onChange={(event) => source.setCliUrl(event.target.value)}
          />
        </Field>
        <Field
          label={legacy ? "访问密钥" : "一次性邀请码"}
          hint={invalid ? "请粘贴以 mbi_ 开头的完整邀请码" : legacy || source.boundName
            ? "已绑定或开放的服务器可留空"
            : "填入邀请码后可自定义游戏名，已绑定可留空"}
        >
          <input
            type="password"
            value={source.accessKey}
            placeholder={legacy ? "旧版服务器访问密钥" : "mbi_…"}
            autoComplete="off"
            maxLength={512}
            aria-invalid={invalid}
            disabled={source.busy}
            onChange={(event) => source.setAccessKey(event.target.value)}
          />
        </Field>
      </div>
      {registering && (
        <Field
          label="游戏名"
          hint="首次注册时使用，可直接修改。已绑定的账户会保留原名。"
          error={source.gameNameError}
        >
          <input
            type="text"
            value={source.gameName}
            placeholder="3–16 位英文字母、数字或下划线"
            autoComplete="off"
            spellCheck={false}
            disabled={source.busy}
            aria-invalid={!!source.gameNameError}
            onFocus={(event) => event.currentTarget.select()}
            onChange={(event) => source.setGameName(event.target.value)}
          />
        </Field>
      )}
      <div className="section-actions">
        <button
          className="button button-secondary"
          type="button"
          disabled={source.discoveryBusy || !source.cliUrl.trim()}
          onClick={() => void source.detectServer()}
        >
          {source.discoveryBusy ? <Spinner /> : <RefreshIcon />}
          {source.discoveryBusy ? "正在检测" : "检测服务器"}
        </button>
        <button
          className="button button-secondary"
          type="button"
          disabled={source.busy || !source.cliUrl.trim() || invalid || (registering && !!source.gameNameError)}
          onClick={() => void source.scanCatalog()}
        >
          {source.catalogBusy ? <Spinner /> : <RefreshIcon />}
          {source.catalogBusy ? "正在连接" : code && !legacy ? "绑定并获取整合包" : "获取整合包"}
        </button>
        {source.catalog ? (
          <StatusBadge
            tone={source.catalog.packs.length ? "success" : "warning"}
            label={`${source.catalog.packs.length} 个整合包`}
          />
        ) : (
          <button
            type="button"
            className="text-button"
            disabled={source.busy}
            onClick={() => {
              source.setAccessKey("");
              setLegacy(!legacy);
            }}
          >
            {legacy ? "使用邀请码" : "使用旧版访问密钥"}
          </button>
        )}
      </div>
      {source.discoveryBusy && <p className="field-hint" role="status">正在读取公开的 Moss Service 信息，不会绑定账户或更改实例。</p>}
      {source.discoveryError && (
        <Notice tone={securityFailure ? "danger" : "warning"}
          title={securityFailure ? "请先核实服务器身份" : "未能获取 V2 检测信息"}>
          {source.discoveryError.message}
        </Notice>
      )}
      {source.discovery && (
        <Notice tone="info" title="服务器检测信息">
          <dl className="server-discovery-details">
            <div><dt>服务来源</dt><dd><code>{source.discoveryOrigin}</code></dd></div>
            <div><dt>服务器名称</dt><dd>{source.discovery.name}</dd></div>
            <div><dt>协议版本</dt><dd>V{source.discovery.protocolVersion}</dd></div>
            <div><dt>Minecraft 游戏地址</dt><dd>{source.discovery.gameAddress}</dd></div>
            <div><dt>服务器身份</dt><dd><code>{source.discovery.serverId}</code></dd></div>
            <div><dt>已声明能力</dt><dd>{source.discovery.capabilities.length
              ? source.discovery.capabilities.map((capability) => capability === "sessions"
                ? "玩家会话（sessions）"
                : `能力代码：${capability}`).join("、")
              : "未声明"}</dd></div>
            <div><dt>玩家准入策略</dt><dd>{source.discovery.admission
              ? `离线玩家：${admissionLabels[source.discovery.admission.offline] ?? "未知"}，正版玩家：${admissionLabels[source.discovery.admission.official] ?? "未知"}`
              : "未提供"}</dd></div>
          </dl>
          <p>检测信息只用于查看。整合包来源、账户绑定和自动加入设置需分别操作。</p>
          {guestHint && <p>{guestHint}</p>}
          <div className="section-actions">
            <button className="button button-primary" type="button" disabled={source.trustBusy || !source.discoveryConfirmable} onClick={() => { if (window.confirm(`确认记住来源 ${source.discoveryOrigin} 与服务器身份 ${source.discovery?.serverId}？`)) void source.rememberSource(); }}>
              {source.trustBusy ? "正在确认" : "记住这个来源"}
            </button>
          </div>
          <p>记住来源只保留服务地址与服务器身份，不订阅发布渠道，不同步或启动游戏。</p>
        </Notice>
      )}
      {source.trustError && <Notice tone="danger" title="来源记录操作失败">{source.trustError}</Notice>}
      {source.trustedSources.length > 0 && (
        <Notice tone="info" title="本机已记住的来源">
          <ul>{source.trustedSources.map((item) => <li key={item.origin}>
            <code>{item.origin}</code><br />
            <code>{item.serverId}</code>
            <button className="text-button" type="button" disabled={source.trustBusy} onClick={() => { if (window.confirm(`撤销 ${item.origin} 的来源记录？`)) void source.revokeSource(item.origin); }}>撤销来源记录</button>
          </li>)}</ul>
          <p>撤销会移除来源记录并清除本机游客会话，不影响账户、实例或游戏文件。</p>
        </Notice>
      )}
      {trusted && !securityFailure && trusted.origin.startsWith("https://") && (
        <GuestSessionPanel key={trusted.origin + "/" + trusted.serverId + "/" + !!source.discovery} source={trusted}
          releasesAvailable={!!source.discovery?.capabilities.includes("releases") && !source.discoveryBusy}
          allowLogin={!!source.discovery && !guestHint && !source.trustBusy && !source.trustError} />
      )}
      {trusted && !source.trustBusy && !securityFailure && (
        <LocalReleasePreview key={trusted.origin + "/" + trusted.serverId} trusted={trusted} />
      )}
      {source.boundName && (
        <Notice tone="success" title={`已绑定 · ${source.boundName}`}>
          {source.recoveryCode ? (
            <details>
              <summary>请保存换绑码，换电脑时使用。关闭后不再显示</summary>
              <code style={{ userSelect: "all", overflowWrap: "anywhere" }}>{source.recoveryCode}</code>
            </details>
          ) : "已沿用本机账户，未消耗邀请码。可点击右上角头像，在账户页修改游戏名。"}
        </Notice>
      )}
    </>
  );
}

function LocalReleasePreview({ trusted }: { trusted: TrustedServerSource }) {
  const [instances, setInstances] = useState<GameInstance[]>([]);
  const [instanceId, setInstanceId] = useState("");
  const [manifestPath, setManifestPath] = useState("");
  const [channel, setChannel] = useState("");
  const [revision, setRevision] = useState("");
  const [preview, setPreview] = useState<ServerReleasePreview | null>(null);
  const [previewError, setPreviewError] = useState("");
  const [previewBusy, setPreviewBusy] = useState(false);
  useEffect(() => { void getInstances().then((list) => { setInstances(list.instances); setInstanceId(list.activeId); }).catch(() => setInstances([])); }, []);
  const generation = useRef(0);
  useLayoutEffect(() => {
    generation.current++;
    setPreview(null);
    setPreviewBusy(false);
    setPreviewError("");
    return () => { generation.current++; };
  }, [instanceId, manifestPath, channel, revision]);

  async function runPreview() {
    const id = ++generation.current;
    setPreviewBusy(true);
    setPreviewError("");
    setPreview(null);
    try {
      const result = await previewLocalServerRelease(trusted.origin, instanceId, manifestPath, channel, revision);
      if (id !== generation.current) return;
      if (result.origin !== trusted.origin || result.serverId !== trusted.serverId ||
          result.channel !== channel || result.revision !== revision) {
        setPreviewError("来源或发布信息已变化，请重新检测。");
        return;
      }
      setPreview(result);
    } catch (error) {
      if (id === generation.current) setPreviewError(String(error));
    } finally {
      if (id === generation.current) setPreviewBusy(false);
    }
  }

  return (
      <Notice tone="warning" title="本地发布清单差异预览">
        <p>需要已记住来源，并由你独立取得清单、渠道和完整 revision。清单不能证明自己的来源。本地预览，未验证远程发布。</p>
        <div className="form-grid">
          <Field label="目标实例"><select value={instanceId} onChange={(event) => setInstanceId(event.target.value)}><option value="">选择实例</option>{instances.map((item) => <option key={item.id} value={item.id}>{item.name}{item.active ? "（当前）" : ""}</option>)}</select></Field>
          <Field label="发布渠道" hint="由发布方独立提供，例如 stable"><input value={channel} maxLength={32} onChange={(event) => setChannel(event.target.value)} /></Field>
          <Field label="预期 revision" hint="64 位小写 SHA-256"><input value={revision} maxLength={64} spellCheck={false} onChange={(event) => setRevision(event.target.value)} /></Field>
          <Field label="本地清单"><div className="section-actions"><button className="button button-secondary" type="button" onClick={() => { void chooseServerReleaseManifest().then((path) => { if (path) setManifestPath(path); }).catch((error) => setPreviewError(String(error))); }}>选择 JSON 清单</button><span>{manifestPath ? manifestPath.split(/[\\/]/).pop() : "尚未选择"}</span></div></Field>
        </div>
        <button className="button button-primary" type="button" disabled={!instanceId || !manifestPath || !/^[a-z0-9][a-z0-9_-]{0,31}$/.test(channel) || !/^[a-f0-9]{64}$/.test(revision) || previewBusy} onClick={() => void runPreview()}>{previewBusy ? "正在生成只读预览" : "预览本地差异"}</button>
        {previewError && <p role="alert">{previewError}</p>}
        {preview && <div><p><strong>{instances.find((item) => item.id === instanceId)?.name}</strong> · <strong>{preview.origin}</strong> · {preview.serverId} · {preview.channel} · {preview.revision}</p><p>清单 SHA-256：<code>{preview.manifestSha256}</code></p><p>新增 {preview.counts.added} · 变化 {preview.counts.changed} · 删除 {preview.counts.deleted} · 玩家修改 {preview.counts.userModified} · 额外 {preview.counts.extra} · 冲突 {preview.counts.conflict} · 未变化 {preview.counts.unchanged}</p><p>{preview.needsReview ? "需要人工复核" : "未发现阻止项"}。{preview.note}</p>{preview.entriesTruncated && <p>明细超过 500 项，当前只列出前 500 项。上方分类计数为完整结果。</p>}<ul>{preview.entries.map((entry) => <li key={`${entry.change}:${entry.relativePath}`}><strong>{entry.change}</strong> · {entry.relativePath} — {entry.reason}</li>)}</ul></div>}
      </Notice>
  );
}
