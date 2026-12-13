import { useEffect, useRef, useState } from "react";
import type { SkinViewer } from "skinview3d";
import { CheckIcon, DownloadIcon, EditIcon, PlusIcon, StarIcon, TrashIcon } from "./Icons";
import { Field, Modal } from "./Primitives";
import { SkinFace } from "./SkinPreview";
import type { Outfit } from "../lib/wardrobe";

function useThumbnails(entries: Outfit[]) {
  const [images, setImages] = useState<Record<string, string>>({});
  const smallViewer = useRef<SkinViewer | null>(null);
  useEffect(() => () => {
    smallViewer.current?.dispose();
    smallViewer.current?.renderer.forceContextLoss();
    smallViewer.current = null;
  }, []);
  useEffect(() => {
    let cancelled = false;
    async function draw() {
      const { SkinViewer } = await import("skinview3d");
      if (cancelled) return;
      const view = smallViewer.current ??= new SkinViewer({
        width: 90, height: 128, renderPaused: true, enableControls: false, pixelRatio: 1, fov: 24, zoom: .92,
      });
      const next: Record<string, string> = {};
      for (const entry of entries) {
        const image = new Image();
        image.src = entry.skin.url;
        try { await image.decode(); } catch { continue; }
        if (cancelled) return;
        view.loadSkin(image, { model: entry.skin.autoDetect ? "auto-detect" : entry.skin.model === "slim" ? "slim" : "default" });
        view.playerWrapper.rotation.y = -.34;
        view.playerObject.skin.leftArm.rotation.z = .1;
        view.playerObject.skin.rightArm.rotation.z = -.1;
        view.playerObject.skin.head.outerLayer.scale.setScalar(.91);
        view.render();
        next[entry.key] = view.canvas.toDataURL();
      }
      if (!cancelled) setImages(next);
    }
    void draw().catch(() => { if (!cancelled) setImages({}); });
    return () => { cancelled = true; };
  }, [entries]);
  return images;
}

export function Wardrobe({ entries, equipped, disabled, onPreview, onWear, onImport, onChange, onRemove }: {
  entries: Outfit[];
  equipped: string;
  disabled: boolean;
  onPreview: (item: Outfit | null) => void;
  onWear: (item: Outfit) => void;
  onImport: () => void;
  onChange: (entry: Outfit) => boolean;
  onRemove: (key: string) => boolean;
}) {
  const images = useThumbnails(entries);
  const [manage, setManage] = useState(false);
  const [rename, setRename] = useState<Outfit>();
  const [removing, setRemoving] = useState<string>();
  const [draft, setDraft] = useState("");
  const [failed, setFailed] = useState(false);
  const rack = useRef<HTMLDivElement>(null);
  useEffect(() => {
    const selected = rack.current?.querySelector<HTMLButtonElement>('[aria-pressed="true"]');
    if (selected && rack.current) rack.current.scrollLeft = selected.offsetLeft - (rack.current.clientWidth - selected.offsetWidth) / 2;
  }, [equipped, entries]);

  return (
    <section className="wardrobe" aria-label="皮肤衣橱">
      <header>
        <h3>皮肤衣橱</h3>
        {entries.length > 0 && <button type="button" className="wardrobe-manage" disabled={disabled}
          onClick={() => { onPreview(null); setManage(true); setFailed(false); }}>管理</button>}
        <button type="button" className="account-icon" title="导入皮肤到衣橱" aria-label="导入皮肤到衣橱"
          disabled={disabled} onClick={onImport}><PlusIcon /></button>
      </header>
      {entries.length === 0 ? <button type="button" className="wardrobe-empty" disabled={disabled} onClick={onImport}>
        <PlusIcon />导入皮肤
      </button> : <div ref={rack} className="wardrobe-rack" onMouseLeave={() => onPreview(null)}>
        {entries.map((item) => (
          <button key={item.key} type="button" className="outfit" aria-label={`穿戴 ${item.name}`} title={item.name}
            aria-pressed={item.key === equipped} disabled={disabled}
            onMouseEnter={() => onPreview(item.key === equipped ? null : item)}
            onFocus={(event) => { if (event.currentTarget.matches(":focus-visible")) onPreview(item.key === equipped ? null : item); }}
            onBlur={() => onPreview(null)} onClick={() => { onPreview(null); if (item.key !== equipped) onWear(item); }}>
            {images[item.key] ? <img draggable={false} src={images[item.key]} alt="" /> : <SkinFace skin={item.skin} />}
            {item.favorite && <StarIcon className="favorite-mark" />}
            {item.key === equipped && <CheckIcon className="worn-mark" />}
          </button>
        ))}
      </div>}
      <Modal open={manage} title="管理衣橱" size="small" onClose={() => {
        setManage(false); setRename(undefined); setRemoving(undefined);
      }}>
        {entries.length === 0 && <p className="account-caption" role="status">衣橱已空，当前穿戴不变。</p>}
        {entries.map((item) => (
          <div className="outfit-row" key={item.key}>
            <SkinFace skin={item.skin} />
            <strong title={item.name}>{item.name}</strong>
            {removing === item.key ? <>
              <button type="button" className="text-button" onClick={() => setRemoving(undefined)}>取消</button>
              <button type="button" className="text-button text-button-danger" disabled={disabled} onClick={() => {
                const ok = onRemove(item.key);
                setFailed(!ok);
                if (ok) setRemoving(undefined);
              }}>确认移除</button>
              <small className="account-caption">仅从本机衣橱移除{item.key === equipped ? "，当前穿戴不变" : ""}。</small>
            </> : <>
            <button className="account-icon" type="button" aria-pressed={item.favorite}
              aria-label={`${item.favorite ? "取消收藏" : "收藏"} ${item.name}`} title={item.favorite ? "取消收藏" : "收藏"}
              onClick={() => setFailed(!onChange({ ...item, favorite: !item.favorite }))}><StarIcon /></button>
            <button type="button" className="account-icon" aria-label={`重命名 ${item.name}`} title="重命名"
              onClick={() => { setRemoving(undefined); setRename(item); setDraft(item.name); }}><EditIcon /></button>
            <a className="account-icon" title="导出 PNG" aria-label={`导出 ${item.name}`} download={`${item.name}.png`} href={item.skin.url}>
              <DownloadIcon />
            </a>
            <button type="button" className="account-icon outfit-remove" title="从衣橱移除" disabled={disabled}
              aria-label={`移除 ${item.name}`} onClick={() => { setRename(undefined); setRemoving(item.key); }}>
              <TrashIcon />
            </button>
            </>}
          </div>
        ))}
        {rename && <form className="wardrobe-rename" onSubmit={(event) => {
          event.preventDefault();
          const item = entries.find((entry) => entry.key === rename.key);
          if (!item || !draft.trim()) return;
          const ok = onChange({ ...item, name: draft.trim() });
          setFailed(!ok);
          if (ok) setRename(undefined);
        }}>
          <Field label="皮肤名称"><input type="text" required maxLength={32} value={draft} onChange={(event) => setDraft(event.target.value)} /></Field>
          <button type="submit" className="button button-primary" disabled={!draft.trim()}>保存</button>
        </form>}
        {failed && <span role="alert" className="field-error">衣橱保存失败，请检查本机存储空间。</span>}
      </Modal>
    </section>
  );
}
