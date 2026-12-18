import { useMemo, useRef, useState } from "react";
import type { GameInstance } from "../api";
import { savePostcard, scenes, useCardImage, usePostcard, type Postcard } from "../lib/postcards";
import { Field, Modal, Notice } from "./Primitives";
import { homeByteLimit, homeDocument, HomeFrame } from "./Homepage";

const modes = [["server", "跟随服务器"], ["custom", "自定义网页"], ["card", "壁纸"]] as const;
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
  const { src, focus } = useCardImage(usePostcard(id));
  return <img className="instance-thumbnail" style={{ objectPosition: focus }} src={src} alt="" loading="lazy" />;
}

export function PostcardEditor({ instance, accounts = [], onClose }: { instance: GameInstance; accounts?: Array<{ id: string; name: string }>; onClose: () => void }) {
  const saved = usePostcard(instance.id);
  const [draft, setDraft] = useState<Postcard>();
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  const picker = useRef<HTMLInputElement>(null);
  const htmlPicker = useRef<HTMLInputElement>(null);
  const statsPicker = useRef<HTMLInputElement>(null);
  const card = draft ?? saved;
  const mode = card.mode ?? "card";
  const preview = useMemo(() => mode === "custom" ? homeDocument(card.html ?? "") : null, [mode, card.html]);
  const { src } = useCardImage(card);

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
      setDraft({ ...card, photo: file });
    } catch {
      setError("无法读取这张图片，请换一张。");
    } finally {
      setBusy(false);
    }
  }

  async function chooseStats(file: File) {
    setError("");
    if (file.size > 5 * 1024 * 1024 || !file.name.toLowerCase().endsWith(".json")) {
      setError("请选择 5 MB 以内的 Minecraft Java 成就进度文件。");
      return;
    }
    setBusy(true);
    try {
      const data: unknown = JSON.parse(await file.text());
      if (!data || typeof data !== "object" || Array.isArray(data)) throw new Error();
      const advancements = data as Record<string, unknown>;
      const unlocked = Object.values(advancements).filter((value) =>
        typeof value === "object" && value !== null && (value as { done?: unknown }).done === true,
      ).length;
      if (!Object.keys(advancements).length) throw new Error();
      setDraft({
        ...card,
        achievementAccountId: card.achievementAccountId ?? accounts[0]?.id,
        achievementSummary: { unlocked, player: file.name.replace(/\.json$/i, "") },
      });
    } catch {
      setError("文件格式无效，请选择存档 advancements/<UUID>.json 成就进度文件。");
    } finally {
      setBusy(false);
    }
  }

  async function save() {
    setBusy(true);
    try {
      const html = mode === "custom" ? card.html : saved.html;
      await savePostcard(instance.id, { ...card, mode, html });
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
        <p>显示服务器发布的网页。服务器未提供首页或暂时无法连接时，显示此实例的壁纸，默认随机选取一张。</p>
        <p>可在「壁纸」中更换备用封面，再切回「跟随服务器」保存。</p>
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
      {accounts.length > 1 && <Field label="关联玩家">
        <select value={card.achievementAccountId ?? accounts[0].id} disabled={busy}
          onChange={(event) => setDraft({ ...card, achievementAccountId: event.target.value })}>
          {accounts.map(({ id, name }) => <option key={id} value={id}>{name}</option>)}
        </select>
      </Field>}
      <button type="button" className="text-button" disabled={busy} onClick={() => setDraft({
        ...card, achievementAccountId: undefined, achievementSummary: undefined,
      })}>隐藏成就</button>
      <div className="home-tools">
        <span>选择本地存档 advancements/&lt;UUID&gt;.json</span>
        <button type="button" className="text-button" disabled={busy} onClick={() => statsPicker.current?.click()}>导入统计</button>
        <input ref={statsPicker} hidden type="file" accept=".json,application/json" onChange={(event) => {
          const file = event.currentTarget.files?.[0];
          event.currentTarget.value = "";
          if (file) void chooseStats(file);
        }} />
      </div>
      {card.achievementSummary && <p className="home-description">已导入 {card.achievementSummary.unlocked} 项成就 · {card.achievementSummary.player}</p>}
      <div className="cover-options">
        {scenes.map((scene) => (
          <button type="button" key={scene.id} disabled={busy} aria-pressed={!card.photo && scene.id === card.scene}
            onClick={() => { setDraft({ scene: scene.id, mode, html: card.html }); setError(""); }}>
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
      </>}
      {error && <Notice tone="danger">{error}</Notice>}
    </Modal>
  );
}
