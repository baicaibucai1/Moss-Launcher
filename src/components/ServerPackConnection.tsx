import { useState } from "react";
import type { PackSourceController } from "../hooks/usePackSource";
import { RefreshIcon, Spinner } from "./Icons";
import { Field, Notice, StatusBadge } from "./Primitives";

export function ServerPackConnection({ source }: { source: PackSourceController }) {
  const [legacy, setLegacy] = useState(false);
  const code = source.accessKey.trim();
  const invalid = !legacy && !!code && !/^mbi_[a-f0-9]{64}$/i.test(code);
  const registering = !legacy && !!code && !source.boundName;

  return (
    <>
      <div className="form-grid">
        <Field label="CLI 地址" hint="公网默认使用 HTTPS，无需填写游戏端口">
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
