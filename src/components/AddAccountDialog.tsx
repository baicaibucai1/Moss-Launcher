import { useState, type FormEvent } from "react";
import {
  connectServerAccount, enrollServerAccount, rebindServerAccount,
  type ServerAccountConnection,
} from "../api";
import type { AccountBook, AccountKind } from "../hooks/useAccounts";
import type { LauncherController } from "../hooks/useLauncherState";
import { errorMessage } from "../lib/format";
import { CheckIcon, ChevronRightIcon, CopyIcon, GlobeIcon, KeyIcon, ServerIcon, Spinner, UserIcon } from "./Icons";
import { Field, Modal, Notice } from "./Primitives";

const methods = [
  { id: "server", title: "服务器账户", hint: "使用游戏地址连接，通过邀请码注册或换绑", icon: ServerIcon },
  { id: "offline", title: "离线账户", hint: "使用本地游戏名", icon: UserIcon },
  { id: "thirdParty", title: "第三方授权", hint: "LittleSkin", icon: GlobeIcon },
  { id: "microsoft", title: "正版账户", hint: "使用微软账户登录 Minecraft", icon: KeyIcon },
] as const;

export function AddAccountDialog({ controller, book, onClose, onSelect, forCheckIn = false }: {
  forCheckIn?: boolean;
  controller: LauncherController;
  book: AccountBook;
  onClose: () => void;
  onSelect: (id: string | null) => void;
}) {
  const [method, setMethod] = useState<AccountKind | undefined>(forCheckIn ? "server" : undefined);
  const [name, setName] = useState("");
  const [url, setUrl] = useState(controller.activeServerAddress);
  const [invite, setInvite] = useState("");
  const [accessKey, setAccessKey] = useState("");
  const [connection, setConnection] = useState<ServerAccountConnection>();
  const [rebind, setRebind] = useState(false);
  const [code, setCode] = useState("");
  const [issued, setIssued] = useState("");
  const [copied, setCopied] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const { tauriRuntime, settings, updateSettings, derived, accountStatus, accountBusy } = controller;
  const locked = busy || accountBusy || derived.instanceActionsLocked;
  const title = methods.find((entry) => entry.id === method)?.title;
  const existing = connection?.existingAccount;

  function back() {
    setMethod(undefined);
    setConnection(undefined);
    setName("");
    setAccessKey("");
    setCode("");
    setInvite("");
    setError("");
    setRebind(false);
    book.setStorageError("");
  }

  async function submit(event: FormEvent) {
    event.preventDefault();
    if (locked || !method) return;
    setError("");
    if (method === "offline") {
      const value = name.trim();
      if (!value) return setError("请填写游戏名。");
      if (book.accounts.some((item) => item.kind === "offline" && item.name.toLowerCase() === value.toLowerCase())) {
        return setError("已有同名离线账户。");
      }
      const id = book.setOfflineName(value);
      if (id) { onSelect(id); onClose(); }
      return;
    }
    if (!tauriRuntime) return;
    if (method === "microsoft") {
      onSelect(null);
      onClose();
      void controller.handleMicrosoftSignIn();
      return;
    }
    if (method !== "server") return;
    setBusy(true);
    try {
      if (!connection) {
        const result = await connectServerAccount(url.trim(), accessKey.trim() || null);
        setConnection(result);
        setAccessKey("");
        return;
      }
      if (existing && !rebind) {
        onSelect(`server:${existing.cliUrl}`);
        onClose();
        return;
      }
      if (rebind) {
        const result = await rebindServerAccount(connection.cliUrl, code.trim());
        await controller.refreshServerAccounts();
        onSelect(`server:${result.cliUrl}`);
        onClose();
      } else {
        const result = await enrollServerAccount(connection.cliUrl, name.trim(), null, invite.trim() || null);
        setInvite("");
        setIssued(result.recoveryCode);
        await controller.refreshServerAccounts();
        onSelect(`server:${result.account.cliUrl}`);
      }
    } catch (reason) {
      setError(errorMessage(reason));
    } finally {
      setBusy(false);
    }
  }

  return (
    <Modal open onClose={onClose} closeDisabled={busy || !!issued} size="small"
      dirty={!!(name.trim() || invite.trim() || accessKey.trim() || url !== controller.activeServerAddress)}
      title={issued ? "保存换绑码" : forCheckIn ? "绑定服务器账户" : title ?? "添加账户"}
      description={forCheckIn && !issued ? "签到记录保存在服务器。绑定完成后，回到首页点击签到。" : undefined}>
      {!method ? (
        <div className="login-methods">
          {methods.map(({ id, icon: Icon, title, hint }) => (
            <button key={id} type="button" onClick={() => setMethod(id)}>
              <Icon /><span><strong>{title}</strong><small>{hint}</small></span><ChevronRightIcon />
            </button>
          ))}
        </div>
      ) : issued ? (
        <div className="account-form">
          <p>换绑码只显示一次。请妥善保存，换设备时需要用它恢复账户。</p>
          <div className="device-code-row">
            <code className="device-code-value">{issued}</code>
            <button className="button" type="button" onClick={async () => {
              try { await navigator.clipboard.writeText(issued); setCopied(true); }
              catch { setError("复制失败，请手动记录换绑码。"); }
            }}>{copied ? <CheckIcon /> : <CopyIcon />}{copied ? "已复制" : "复制"}</button>
          </div>
          {error && <Notice tone="danger">{error}</Notice>}
          <button type="button" className="button button-primary" disabled={busy} onClick={onClose}>已保存，完成</button>
        </div>
      ) : (
        <form className="account-form" onSubmit={submit}>
          {method === "offline" && <Field label="游戏名" hint="最多 16 个字符，仅保存在本机。">
            <input type="text" autoComplete="off" maxLength={16} value={name} placeholder="输入游戏名"
              onChange={(event) => setName(event.target.value)} />
          </Field>}
          {method === "server" && (!connection ? <>
            <Field label="游戏服务器地址" hint="填写游戏地址即可自动查找账户服务，也可直接填写 HTTPS 地址。">
              <input type="text" required disabled={busy} maxLength={512} placeholder="mc.example.com:25565"
                autoComplete="off" value={url} onChange={(event) => setUrl(event.target.value)} />
            </Field>
            <details><summary>高级选项 · 长期访问密钥</summary>
            <Field label="访问密钥" hint="仅在服主明确提供长期密钥时填写。一次性邀请码在下一步输入。">
              <input type="password" disabled={busy || !tauriRuntime} maxLength={512} placeholder="可留空"
                autoComplete="off" value={accessKey} onChange={(event) => setAccessKey(event.target.value)} />
            </Field></details>
          </> : <>
            <p className="account-caption">{connection.config.server || url}<br />{connection.cliUrl}</p>
            <div className="account-segment">
              <button type="button" disabled={busy} aria-pressed={!rebind} onClick={() => setRebind(false)}>
                {existing ? "已绑定账户" : "创建账户"}
              </button>
              <button type="button" disabled={busy} aria-pressed={rebind} onClick={() => setRebind(true)}>使用换绑码</button>
            </div>
            {rebind ? <Field label="6 位换绑码" hint="换绑后，原设备的登录凭证将失效。">
              <input type="text" disabled={busy} required maxLength={6} pattern="[A-Za-z0-9]{6}"
                value={code} onChange={(event) => setCode(event.target.value)} />
            </Field> : existing ? <p>本机已绑定 {existing.account.playerName}</p> :
              <Field label="游戏名" hint="3–16 位字母、数字或下划线。">
                <input type="text" disabled={busy} required pattern="[A-Za-z0-9_]{3,16}" maxLength={16}
                  value={name} onChange={(event) => setName(event.target.value)} />
              </Field>}
            {!rebind && !existing && connection.config.enrollmentRequiresKey && (
              <Field label="一次性邀请码" hint={connection.accessKeyConfigured ? "留空可沿用已保存的访问密钥。" : "向服主获取。注册成功后失效，不会保存在本机。"}>
                <input type="password" disabled={busy || !tauriRuntime} maxLength={512} required={!connection.accessKeyConfigured}
                  autoComplete="off" placeholder="mbi_…" value={invite} onChange={(event) => setInvite(event.target.value)} />
              </Field>
            )}
          </>)}
          {method === "microsoft" && <>
            <p>{accountStatus.profile ? `当前已登录 ${accountStatus.profile.name}。更换正版账户前，请先退出该账户。` : "通过微软设备码授权，使用 Minecraft Java 版角色。"}</p>
            <Field label="Azure 应用 ID" hint="使用公开的应用 ID，已内置时可留空。">
              <input type="text" maxLength={128} value={settings.oauthClientId} autoComplete="off"
                onChange={(event) => updateSettings({ oauthClientId: event.target.value.trim() })} />
            </Field>
          </>}
          {method === "thirdParty" && <div className="provider-note">
            <strong>LittleSkin</strong>
            <p>第三方登录尚未接入。你可以先使用离线账户，上传已有的 PNG 皮肤进行预览。</p>
          </div>}
          {!tauriRuntime && (method === "server" || method === "microsoft") && (
            <p className="account-caption">此操作需要在桌面启动器中完成。</p>
          )}
          {(error || book.storageError) && <Notice tone="danger">{error || book.storageError}</Notice>}
          <div className="account-form-actions">
            <button type="button" className="button" disabled={busy} onClick={forCheckIn ? onClose : back}>{forCheckIn ? "取消" : "返回"}</button>
            {method === "thirdParty" ? (
              <button type="button" className="button button-primary" onClick={() => setMethod("offline")}>添加离线账户</button>
            ) : (
              <button className="button button-primary" type="submit" disabled={locked ||
                (method !== "offline" && !tauriRuntime) ||
                (method === "microsoft" && (!derived.microsoftConfigured || !!accountStatus.profile)) ||
                (method === "server" && !url.trim()) || (method === "offline" && !name.trim())}>
                {busy && <Spinner />}
                {method === "offline" ? "添加账户" : method === "microsoft" ? "微软登录" :
                  !connection ? "连接服务器" : rebind ? "换绑到此设备" : existing ? "查看账户" : "创建账户"}
              </button>
            )}
          </div>
        </form>
      )}
    </Modal>
  );
}
