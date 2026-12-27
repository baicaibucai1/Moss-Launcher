import { useState } from "react";
import type { PackSourceController } from "../hooks/usePackSource";
import { RefreshIcon, Spinner } from "./Icons";
import { Field, Notice, StatusBadge } from "./Primitives";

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
          {!source.discovery.capabilities.includes("sessions") && (
            <p>当前未声明玩家账户会话能力。服务器账户绑定仍是独立的 V1 操作。</p>
          )}
        </Notice>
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
