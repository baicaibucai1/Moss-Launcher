import { useMemo, useRef, useState, type FormEvent } from "react";
import {
  deleteServerAccount, refreshServerAccount,
  renameServerAccount, setActiveServerAccount, uploadServerAccountSkin, type SkinModel,
} from "../api";
import { AddAccountDialog } from "../components/AddAccountDialog";
import { CheckIcon, EditIcon, PlusIcon, RefreshIcon, Spinner, TrashIcon, UploadIcon } from "../components/Icons";
import { Field, Modal, Notice } from "../components/Primitives";
import { SkinFace, SkinPreview } from "../components/SkinPreview";
import { CapeSettings } from "../components/CapeSettings";
import { ScrollingName } from "../components/ScrollingName";
import { equippedCape, loadCape } from "../lib/capes";
import { PlayerPassport } from "../components/PlayerPassport";
import { Wardrobe } from "../components/Wardrobe";
import { listOutfits, makeOutfit, outfitKey, rememberOutfit, type Outfit } from "../lib/wardrobe";
import { accountTypes, type AccountBook, type PlayerAccount } from "../hooks/useAccounts";
import type { LauncherController } from "../hooks/useLauncherState";
import { useServerLogos } from "../hooks/useServerLogos";
import { errorMessage } from "../lib/format";
import { readSkin } from "../lib/skins";
import { useViewState } from "../hooks/useWorkspace";

interface AccountProps {
  book: AccountBook;
  controller: LauncherController;
}

export function AccountPage({ controller, book }: AccountProps) {
  const [selectedId, select] = useViewState<string | null>("account.selected", null);
  const [adding, setAdding] = useState(false);
  const [working, setWorking] = useState(false);
  const [layered, setLayered] = useViewState("account.layered", true);
  const { accounts, current, skinFor } = book;
  const logos = useServerLogos(controller.serverAccounts.accounts);
  function serverBadge({ server }: PlayerAccount) {
    if (!server) return null;
    const src = logos.get(server.cliUrl);
    return src ? <img className="server-logo" src={src} alt="服务器标志"
      title={server.server || server.cliUrl} draggable={false} /> : null;
  }
  const selected = accounts.find((account) => account.id === selectedId) ?? current ?? accounts[0];

  function selectAccount(id: string | null) {
    book.setStorageError("");
    select(id);
  }

  return (
    <div className="account-library">
      <aside className="account-rail">
        <div className="account-heading">
          <h1 className="page-title">账户</h1>
          <span>{String(accounts.length).padStart(2, "0")}</span>
        </div>
        <ul aria-label="账户列表" className="account-list">
          {accounts.map((account) => (
            <li key={account.id}>
              <button type="button" className="account-entry" disabled={working}
                title={`${account.name} · ${accountTypes[account.kind]}`}
                aria-pressed={selected?.id === account.id} onClick={() => selectAccount(account.id)}>
                <SkinFace skin={skinFor(account)} />
                <span className="account-entry-copy">
                  <span className="account-entry-name">
                    <strong>{account.name}</strong>{serverBadge(account)}
                  </span>
                  <small>{accountTypes[account.kind]}</small>
                </span>
                {current?.id === account.id && <span className="account-check" title="当前启动账户">
                  <CheckIcon /><span className="visually-hidden">当前启动账户</span>
                </span>}
              </button>
            </li>
          ))}
        </ul>
        <div className="account-footer">
          <button type="button" className="button button-primary account-add" aria-label="添加账户"
            title="添加账户" aria-haspopup="dialog" disabled={working || controller.accountBusy}
            onClick={() => { book.setStorageError(""); setAdding(true); }}>
            <PlusIcon /><span>添加账户</span>
          </button>
        </div>
      </aside>
      <div className="account-workspace">
        {selected ? (
          <PlayerDetails key={selected.server ? `${selected.id}:${selected.server.account.accountId}` : selected.id} account={selected} book={book} controller={controller}
            badge={serverBadge(selected)} layered={layered} onToggle={() => setLayered((enabled) => !enabled)}
            working={working} setWorking={setWorking} onRemoved={() => selectAccount(null)} />
        ) : (
          <div className="account-empty">
            <strong>还没有账户</strong>
            <p>点击左侧栏底部的「添加账户」，创建你的第一个角色。</p>
          </div>
        )}
        {controller.accountError && <Notice tone="danger">{controller.accountError}</Notice>}
      </div>
      {adding && <AddAccountDialog controller={controller} book={book} onSelect={selectAccount}
        onClose={() => { setAdding(false); book.setStorageError(""); }} />}
    </div>
  );
}

function PlayerDetails({ account, badge, book, controller, working, setWorking, onRemoved, layered, onToggle }: AccountProps & {
  badge: React.ReactNode;
  layered: boolean;
  onToggle: () => void;
  account: PlayerAccount;
  working: boolean;
  setWorking: (busy: boolean) => void;
  onRemoved: () => void;
}) {
  const { server, name, sample, kind, id } = account;
  const capeOwner = server ? `${id}:${server.account.accountId}` : id;
  const [capes, setCapes] = useState(() => loadCape(capeOwner));
  const cape = useMemo(() => equippedCape(capes), [capes]);
  const [showCape, setShowCape] = useState(false);
  const { accountBusy, derived, updateSettings, refreshServerAccounts, handleMicrosoftSignOut } = controller;
  const skin = book.skinFor(account);
  const saved = book.wardrobes[id];
  const removed = book.removedOutfits[id];
  const outfits = useMemo(() => listOutfits(saved ?? [], skin, book.localDefaults).filter((item) => !removed?.includes(item.key)),
    [saved, removed, skin.url, skin.model, skin.autoDetect, book.localDefaults]);
  const [preview, setPreview] = useState<Outfit | null>(null);
  const [pending, setPending] = useState<Outfit | null>(null);
  const importOnly = useRef(false);
  const [model, setModel] = useState<SkinModel>();
  const [dialog, setDialog] = useState<"rename" | "remove" | "upload" | null>(null);
  const [draft, setDraft] = useState(name);
  const [error, setError] = useState("");
  const [message, setMessage] = useState("");
  const picker = useRef<HTMLInputElement>(null);
  const active = id === book.current?.id;
  const offline = kind === "offline";
  const locked = working || accountBusy || derived.instanceActionsLocked;
  const appliedModel = model ?? skin.model;
  const isServerSelected = server?.active && !active;
  const canActivate = !sample && !active && (offline ? book.offline?.id !== id : server && !server.active);

  function clearMessages() {
    setError("");
    setMessage("");
    book.setStorageError("");
  }

  async function run(action: () => Promise<void | false>, feedback = "") {
    if (locked) return;
    clearMessages();
    setWorking(true);
    try {
      if (await action() === false) return;
      if (server) await refreshServerAccounts();
      setMessage(feedback);
      setDialog(null);
    } catch (reason) {
      setError(errorMessage(reason));
    } finally {
      setWorking(false);
    }
  }

  function activate() {
    if (offline) updateSettings({ username: name });
    else if (server) void run(() => setActiveServerAccount(server.cliUrl));
  }

  function upload(onlyImport: boolean) {
    clearMessages();
    importOnly.current = onlyImport;
    picker.current?.click();
  }

  function wear(item: Outfit) {
    clearMessages();
    if (server) {
      setPending(item);
      setDialog("upload");
    } else if (book.changeSkin(id, item.skin, item.name)) {
      setModel(undefined);
    }
  }

  function saveOutfit(item: Outfit) {
    return book.updateWardrobe(id, rememberOutfit(saved ?? [], item));
  }

  async function importFile(file: File) {
    setWorking(true);
    try {
      const result = await readSkin(file);
      const item = makeOutfit(result, file.name.replace(/\.png$/i, "").slice(0, 32) || "我的皮肤");
      const existing = outfits.find((entry) => entry.key === item.key);
      if (importOnly.current) {
        if (existing) setMessage("这张皮肤已在衣橱中。");
        else if (saveOutfit(item)) setMessage("已加入衣橱。");
      } else wear(existing ?? item);
    } catch (reason) {
      setError(errorMessage(reason));
    } finally {
      setWorking(false);
    }
  }

  function chooseModel(value: SkinModel) {
    clearMessages();
    if (server) setModel(value);
    else if (book.hasSkin(account)) {
      if (book.changeSkin(id, { ...skin, model: value, autoDetect: false })) setModel(undefined);
    } else setModel(value);
  }

  function confirm(event: FormEvent) {
    event.preventDefault();
    if (locked) return;
    clearMessages();
    if (dialog === "upload" && server && pending) {
      void run(async () => {
        const encoded = pending.skin.url.split(",")[1];
        const bytes = Array.from(atob(encoded), (character) => character.charCodeAt(0));
        await uploadServerAccountSkin(server.cliUrl, bytes, pending.skin.model);
        let history = saved ?? [];
        if (server.account.skin && !book.failedSkin(account)) {
          const previous = outfits.find((item) => item.key === outfitKey(skin));
          if (previous) history = rememberOutfit(history, previous);
        }
        book.updateWardrobe(id, rememberOutfit(history, pending));
        setPending(null);
        setModel(undefined);
      }, "皮肤已上传到服务器。");
    } else if (dialog === "rename") {
      const next = draft.trim();
      if (!next || next === name) return;
      if (server) void run(async () => { await renameServerAccount(server.cliUrl, next); }, "游戏名已更新。");
      else if (book.accounts.some((item) => item.id !== id && item.kind === "offline" && item.name.toLowerCase() === next.toLowerCase())) {
        setError("已有同名离线账户。");
      } else if (book.setOfflineName(next, account)) setDialog(null);
    } else if (dialog === "remove") {
      if (server) void run(async () => { await deleteServerAccount(server.cliUrl); onRemoved(); });
      else if (offline) {
        if (book.removeOffline(id)) onRemoved();
      } else {
        setDialog(null);
        void handleMicrosoftSignOut();
      }
    }
  }

  const removeLabel = kind === "microsoft" ? "退出登录" : "移除账户";
  const err = error || book.storageError;
  const provider = sample ?? (server ? server.server || server.cliUrl : kind === "microsoft" ? "Minecraft Java" : "此设备");
  return (
    <div className="player-details">
      <SkinPreview name={name} skin={skin} preview={preview} model={appliedModel} onDetect={setModel}
        layered={layered} onToggle={onToggle} cape={cape} showBack={showCape} />
      <div className="player-info">
        <div className="player-passport">
        <div className="player-status">
          {active ? <><span className="active-marker" />当前启动账户</> : sample ? "示例账户" :
            isServerSelected ? "服务器首选账户" : offline && book.offline?.id === id ? "首选离线账户" : "账户详情"}
        </div>
        <div className="player-name-row">
          <h2 title={name}><ScrollingName name={name} /></h2>
          {badge}
          {!sample && (offline || server) && <button type="button" aria-label="修改游戏名" title="修改游戏名"
            className="account-icon" disabled={locked} onClick={() => { clearMessages(); setDraft(name); setDialog("rename"); }}>
            <EditIcon />
          </button>}
        </div>
        <div className="player-provider"><span>{accountTypes[kind]}</span><span title={provider}>{provider}</span></div>
        <PlayerPassport account={account} />
        </div>
        {canActivate && <button type="button" className="button button-primary activate-account" disabled={locked} onClick={activate}>
          {offline ? (controller.serverAccount || controller.accountStatus.profile ? "设为首选离线账户" : "设为当前账户") : "设为服务器首选"}
        </button>}
        {!active && canActivate && offline && <p className="account-caption">选择账户只预览角色，点击上方按钮才会更改启动偏好。</p>}
        {server && !active && <p className="account-caption">切换至对应服务器时使用此身份。</p>}
        <div className="appearance-tabs" role="group" aria-label="角色外观">
          <button type="button" aria-pressed={!showCape} onClick={() => setShowCape(false)}>皮肤</button>
          <button type="button" aria-pressed={showCape} onClick={() => { setPreview(null); setShowCape(true); }}>
            披风与鞘翅
          </button>
        </div>
        {showCape ? (
          <CapeSettings accountId={capeOwner} wardrobe={capes} onChange={setCapes} disabled={working} />
        ) : <>
        <Wardrobe entries={outfits} equipped={outfitKey(skin)} disabled={locked} onPreview={setPreview}
          onWear={wear} onImport={() => upload(true)} onChange={saveOutfit}
          onRemove={(key) => { clearMessages(); setPreview(null); return book.removeOutfit(id, key); }} />
        <div className="skin-settings">
          <h3>皮肤模型</h3>
          <div className="account-segment" role="group" aria-label="皮肤模型">
            <button type="button" disabled={locked} aria-pressed={appliedModel === "classic"} onClick={() => chooseModel("classic")}>标准臂</button>
            <button type="button" disabled={locked} aria-pressed={appliedModel === "slim"} onClick={() => chooseModel("slim")}>纤细臂</button>
          </div>
          <input ref={picker} type="file" hidden accept="image/png,.png" onChange={(event) => {
            const file = event.currentTarget.files?.[0];
            event.currentTarget.value = "";
            if (file) void importFile(file);
          }} />
          <div className="skin-actions">
            <button type="button" className="button upload-skin" disabled={locked} onClick={() => upload(false)}>
              {working ? <Spinner /> : <UploadIcon />}上传皮肤
            </button>
          </div>
          <p className="account-caption">PNG · 64 × 64 或 64 × 32<br />{server ? "上传至该服务器，供启动器预览。" : "仅用于本机头像与角色预览。"}</p>
        </div>
        </>}
        {book.failedSkin(account) && <p role="alert" className="field-error">未能读取皮肤，暂时显示默认角色。</p>}
        {!dialog && err && <p role="alert" className="field-error">{err}</p>}
        {message && <p role="status" className="account-caption">{message}</p>}
        {!sample && <div className="account-operations">
          {server && <button type="button" disabled={locked} onClick={() => void run(async () => {
            await refreshServerAccount(server.cliUrl); setModel(undefined);
          }, "资料已刷新。") }><RefreshIcon />刷新资料</button>}
          <button type="button" disabled={locked} onClick={() => { clearMessages(); setDialog("remove"); }}>
            <TrashIcon />{removeLabel}
          </button>
        </div>}
      </div>
      <Modal open={!!dialog} closeDisabled={working} dirty={dialog === "rename" && draft !== name} size="small" onClose={() => { clearMessages(); setDialog(null); }}
        title={dialog === "upload" ? "上传服务器皮肤" : dialog === "rename" ? "修改游戏名" : removeLabel}>
        <form className="account-form" onSubmit={confirm}>
          {dialog === "upload" && pending ? (
            <p>将「{pending.name}」上传到 {server?.cliUrl}，替换 {name} 的服务器皮肤？</p>
          ) : dialog === "rename" ? (
            <Field label="游戏名" hint={server ? "3–16 位字母、数字或下划线。" : "离线服务器可能会将新昵称识别为另一个玩家。"}>
              <input type="text" disabled={working} required maxLength={16} pattern={server ? "[A-Za-z0-9_]{3,16}" : undefined}
                value={draft} onChange={(event) => setDraft(event.target.value)} />
            </Field>
          ) : <p>{server ? `从本机移除「${name}」？服务器账户会保留，重新绑定需要换绑码。` :
              offline ? `从本机移除「${name}」及其皮肤？游戏存档会保留。` : `退出「${name}」的微软登录？`}</p>}
          {err && <Notice tone="danger">{err}</Notice>}
          <div className="account-form-actions">
            <button type="button" className="button" disabled={working} onClick={() => { clearMessages(); setDialog(null); }}>取消</button>
            <button type="submit" className={`button ${dialog === "rename" || dialog === "upload" ? "button-primary" : "button-danger"}`}
              disabled={locked || (dialog === "rename" && (!draft.trim() || draft.trim() === name))}>
              {working && <Spinner />}{dialog === "upload" ? "确认上传" : dialog === "rename" ? "保存" : removeLabel}
            </button>
          </div>
        </form>
      </Modal>
    </div>
  );
}
