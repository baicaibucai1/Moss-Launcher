import { useMemo, useRef, useState } from "react";
import type { GameInstance } from "../api";
import { defaultCard, savePostcard, scenes, useCardImage, usePostcard, type Postcard } from "../lib/postcards";
import { Field, Modal, Notice } from "./Primitives";
import { homeByteLimit, homeDocument, HomeFrame } from "./Homepage";

const modes = [["server", "跟随服务器"], ["custom", "自定义网页"], ["card", "明信片"]] as const;
const starter = `<style>
  body { margin: 0; padding: 9vh 7vw; background: #f5f4ef; color: #222; }
  h1 { font-size: min(6vw, 20vh); margin: 0 0 6vh; }
  strong { color: #ed4b10; }
  summary { cursor: pointer; }
</style>
<h1>我的世界<strong>.</strong></h1>
<details open>
  <summary>本周计划</summary>
  <p>沿河修一条铁路，把村庄和家连起来。</p>
</details>`;

export function InstanceThumbnail({ id }: { id: string }) {
  const { src, isLineArt } = useCardImage(usePostcard(id));
  return <img className={`instance-thumbnail${isLineArt ? " is-line" : ""}`} src={src} alt="" loading="lazy" />;
}

export function PostcardEditor({ instance, onClose }: { instance: GameInstance; onClose: () => void }) {
  const saved = usePostcard(instance.id);
  const [draft, setDraft] = useState<Postcard>();
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  const picker = useRef<HTMLInputElement>(null);
  const htmlPicker = useRef<HTMLInputElement>(null);
  const card = draft ?? saved;
  const mode = card.mode ?? "card";
  const preview = useMemo(() => mode === "custom" ? homeDocument(card.html ?? "") : null, [mode, card.html]);
  const { src, isLineArt } = useCardImage(card);

  async function chooseHtml(file: File) {
    if (file.size > homeByteLimit) {
      setError("网页不能超过 1 MB。");
      return;
    }
    setBusy(true);
    try {
      const html = new TextDecoder("utf-8", { fatal: true }).decode(await file.arrayBuffer());
      if (!homeDocument(html)) {
        setError("没有找到可显示的文字或图片，请检查网页内容。");
        return;
      }
      setDraft({ ...card, html });
      setError("");
    } catch {
      setError("无法读取网页，请选择 UTF-8 编码的 HTML 文件。");
    } finally {
      setBusy(false);
    }
  }

  async function choosePhoto(file: File) {
    setError("");
    if (!["image/jpeg", "image/png", "image/webp"].includes(file.type) || file.size > 10 * 1024 * 1024) {
      setError("请选择 10 MB 以内的 JPG、PNG 或 WebP 图片。");
      return;
    }
    setBusy(true);
    try {
      const image = await createImageBitmap(file);
      image.close();
      setDraft({ ...card, photo: file, scene: isLineArt ? "pine" : card.scene,
        title: isLineArt ? instance.name.slice(0, 24) : card.title });
    } catch {
      setError("无法读取这张图片，请换一张。");
    } finally {
      setBusy(false);
    }
  }

  async function save() {
    setBusy(true);
    try {
      const html = mode === "custom" ? card.html : saved.html;
      await savePostcard(instance.id, { ...card, mode, html, title: card.title.trim(), note: card.note.trim() });
      onClose();
    } catch {
      setError("无法在本机保存首页，请检查可用空间后重试。");
      setBusy(false);
    }
  }

  return (
    <Modal open onClose={onClose} title="编辑首页" description={`${instance.name} · 仅保存在本机`} closeDisabled={busy}
      footer={<>
        <button type="button" className="button" disabled={busy} onClick={onClose}>取消</button>
        <button type="button" className="button button-primary" disabled={busy || !draft || (mode === "custom" && !preview)} onClick={() => void save()}>保存首页</button>
      </>}>
      <div className="home-modes" role="group" aria-label="首页来源">
        {modes.map(([value, label]) => <button type="button" key={value} disabled={busy} aria-pressed={mode === value}
          onClick={() => {
            setError("");
            setDraft({ ...card, mode: value, html: value === "custom" ? card.html ?? starter : card.html });
          }}>{label}</button>)}
      </div>
      {mode === "server" && <div className="home-description">
        <p>显示服务器发布的网页。服务器未提供首页或暂时无法连接时，显示此实例的明信片。</p>
        <p>可在「明信片」中更换备用封面，再切回「跟随服务器」保存。</p>
      </div>}
      {mode === "custom" && <>
        <div className="home-preview">
          {preview ? <HomeFrame page={preview} title="自定义首页预览" /> : <span>请填写包含文字或内嵌图片的 HTML，大小不超过 1 MB。</span>}
        </div>
        <div className="home-tools">
          <label htmlFor="home-html">HTML 源码</label>
          <input ref={htmlPicker} hidden type="file" accept=".html,.htm,text/html" onChange={(event) => {
            const file = event.currentTarget.files?.[0];
            event.currentTarget.value = "";
            if (file) void chooseHtml(file);
          }} />
          <button className="text-button" type="button" disabled={busy} onClick={() => htmlPicker.current?.click()}>导入 HTML</button>
        </div>
        <textarea id="home-html" className="home-source" spellCheck={false} disabled={busy} value={card.html ?? ""}
          onChange={(event) => { setError(""); setDraft({ ...card, html: event.target.value }); }} />
        <p className="home-description">支持 1 MB 以内的单文件网页、内联 CSS 和内嵌图片。脚本、外部资源及跳转已禁用。</p>
      </>}
      {mode === "card" && <>
      <div className="cover-options">
        {scenes.map((scene, index) => (
          <button type="button" key={scene.id} disabled={busy} aria-pressed={!card.photo && scene.id === card.scene}
            onClick={() => { setDraft({ ...defaultCard(index), mode, html: card.html }); setError(""); }}>
            <img src={scene.image} alt="" />{scene.label}
          </button>
        ))}
      </div>
      <input type="file" hidden ref={picker} accept="image/png,image/jpeg,image/webp" onChange={(event) => {
        const file = event.currentTarget.files?.[0];
        event.currentTarget.value = "";
        if (file) void choosePhoto(file);
      }} />
      <button type="button" className="button" disabled={busy} onClick={() => picker.current?.click()}>
        {card.photo ? "更换本地图片" : "使用本地图片"}
      </button>
      {card.photo && src && <img src={src} className="custom-cover-preview" alt="本地封面预览" />}
      {!isLineArt && <>
        <Field label="封面标题">
          <input value={card.title} maxLength={24} disabled={busy} onChange={(event) => setDraft({ ...card, title: event.target.value })} />
        </Field>
        <Field label="寄语" hint="标题和寄语都留空时只显示图片。">
          <input value={card.note} maxLength={48} disabled={busy} onChange={(event) => setDraft({ ...card, note: event.target.value })} />
        </Field>
      </>}
      </>}
      {error && <Notice tone="danger">{error}</Notice>}
    </Modal>
  );
}
