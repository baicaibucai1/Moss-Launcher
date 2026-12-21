import { visiblePoll } from "../lib/visiblePoll";
import { useEffect, useMemo, useRef, useState } from "react";
import { getServerHomepage, isTauriRuntime, type HomeFeedback } from "../api";
import { useCardImage, usePostcard } from "../lib/postcards";

export const homeByteLimit = 1024 * 1024;
const tags = new Set(`style main header footer nav section article aside div span p br hr h1 h2 h3 h4 h5 h6 button
  strong em b i u s small mark sub sup code pre kbd blockquote q cite time address a img figure figcaption
  ul ol li dl dt dd table caption thead tbody tfoot tr th td details summary`.split(/\s+/));
const attributes = new Set("class id style title lang dir alt width height colspan rowspan open hidden role aria-label aria-live aria-pressed".split(" "));
const policy = "default-src 'none'; style-src 'unsafe-inline'; img-src data:; base-uri 'none'; form-action 'none'";

export function homeDocument(html: string) {
  if (!html.trim() || new Blob([html]).size > homeByteLimit) return null;
  const template = document.createElement("template");
  template.innerHTML = html;
  const elements = template.content.querySelectorAll("*");
  if (elements.length > 5000) return null;
  for (const element of elements) {
    const tag = element.localName;
    if (!tags.has(tag) || element.namespaceURI !== "http://www.w3.org/1999/xhtml") {
      element.remove();
      continue;
    }
    for (const { name, value } of Array.from(element.attributes)) {
      if (tag === "button" && name === "disabled") continue;
      if (tag === "button" && (name === "data-action" || name === "data-show") && identifier.test(value)) continue;
      if (name === "data-view" && identifier.test(value)) continue;
      if (name === "data-feedback" && (!value || identifier.test(value))) continue;
      if (name === "style" && /url\s*\(|expression\s*\(|-moz-binding|behavior\s*:/i.test(value)) {
        element.removeAttribute(name);
        continue;
      }
      if (attributes.has(name) || (tag === "details" && name === "name")) continue;
      if (tag === "img" && name === "src" && /^data:image\/(png|jpeg|webp|gif);base64,/i.test(value)) continue;
      element.removeAttribute(name);
    }
  }
  const styles = Array.from(template.content.querySelectorAll("style"), (style) => {
    const css = style.textContent ?? "";
    style.remove();
    if (/@import|expression\s*\(|-moz-binding|behavior\s*:/i.test(css)) return "";
    return `<style>${css.replaceAll("<", "\\3c ")}</style>`;
  });
  if (!template.content.textContent.trim() && !template.content.querySelector("img[src]")) return null;
  return `<!doctype html><html lang="zh-CN"><head><meta charset="utf-8">
    <meta http-equiv="Content-Security-Policy" content="${policy}">
    <style>body{font-family:system-ui,sans-serif;overflow-wrap:anywhere}img{max-width:100%}[hidden]{display:none!important}</style>
    ${styles.join("")}</head><body>${template.innerHTML}</body></html>`;
}

const identifier = /^[a-z][a-z0-9_-]{0,47}$/;

function showView(doc: Document, name: string) {
  const target = doc.querySelector<HTMLElement>(`[data-view="${name}"]`);
  if (!target?.parentElement) return;
  for (const panel of target.parentElement.querySelectorAll<HTMLElement>(":scope > [data-view]")) {
    panel.hidden = panel !== target;
  }
  for (const tab of doc.querySelectorAll<HTMLButtonElement>("button[aria-pressed][data-show]")) {
    const view = doc.querySelector(`[data-view="${tab.dataset.show}"]`);
    if (view?.parentElement === target.parentElement) {
      tab.setAttribute("aria-pressed", String(view === target));
    }
  }
}

function displayFeedback(doc: Document, button: HTMLButtonElement, reply: HomeFeedback) {
  if (reply.label) button.textContent = reply.label;
  if (reply.disabled != null) button.disabled = reply.disabled;
  const output = doc.querySelector<HTMLElement>(`[data-feedback="${button.dataset.action}"]`)
    ?? doc.querySelector<HTMLElement>('[data-feedback=""]');
  if (output && reply.message != null) output.textContent = reply.message;
}

export function HomeFrame({ page, title, onAction, status }: {
  page: string;
  title: string;
  onAction?: (action: string) => Promise<HomeFeedback>;
  status?: HomeFeedback;
}) {
  const [doc, setDoc] = useState<Document | null>(null);
  const pending = useRef(new Set<string>());

  useEffect(() => {
    if (!doc || !status) return;
    for (const button of doc.querySelectorAll<HTMLButtonElement>('button[data-action="check-in"]')) {
      button.dataset.originalLabel ??= button.textContent ?? "";
      if (status.disabled === false && !status.label) button.textContent = button.dataset.originalLabel;
      displayFeedback(doc, button, status);
    }
  }, [doc, status]);

  useEffect(() => {
    if (!doc || !onAction) return;
    const handle = (event: MouseEvent) => {
      // Elements in the iframe belong to a different JS realm.
      if (!event.isTrusted || !doc.defaultView || !(event.target instanceof doc.defaultView.Element)) return;
      const button = event.target.closest<HTMLButtonElement>("button[data-action],button[data-show]");
      if (!button || button.disabled || button.closest("[hidden]")) return;
      event.preventDefault();
      const { show, action } = button.dataset;
      if (show && identifier.test(show)) showView(doc, show);
      if (!action || !identifier.test(action)) return;
      if (show && action !== "check-in") {
        // Navigation is local. Each click is independent, even if an earlier reply is slow.
        void onAction(action).then(reply => displayFeedback(doc, button, reply)).catch(() => {});
        return;
      }
      if (pending.current.has(action)) return;
      button.dataset.originalLabel ??= button.textContent ?? "";
      pending.current.add(action);
      button.setAttribute("aria-busy", "true");
      void onAction(action).then(reply => {
        displayFeedback(doc, button, reply);
      }).catch(() => {
        if (!show) displayFeedback(doc, button, { message: "连接失败，请重试" });
      }).finally(() => {
        pending.current.delete(action);
        button.removeAttribute("aria-busy");
      });
    };
    doc.addEventListener("click", handle);
    return () => doc.removeEventListener("click", handle);
  }, [doc, onAction]);

  // Only the launcher can install listeners. The frame never receives script permission.
  return <iframe className="home-frame" sandbox={onAction ? "allow-same-origin" : ""}
    onLoad={event => setDoc(event.currentTarget.contentDocument)}
    referrerPolicy="no-referrer" title={title} srcDoc={page} />;
}

export function useInstanceCover(id: string, address = "", manifestUrl: string | null = null, refresh = 0) {
  const card = usePostcard(id);
  const { src, focus, fallback } = useCardImage(card);
  const [failed, setFailed] = useState<string>();
  const image = !src || src === failed ? fallback : src;
  const [remote, setRemote] = useState<{ key: string; html: string | null }>();
  const key = JSON.stringify([id, address, manifestUrl]);
  useEffect(() => {
    if (!id || !address || card.mode !== "server" || !isTauriRuntime()) {
      setRemote(undefined);
      return;
    }
    let active = true;
    async function load() {
      try {
        const html = await getServerHomepage(address, manifestUrl);
        if (active) setRemote({ key, html });
      } catch {
        // Keep the current page usable during a temporary connection loss.
      }
    }
    const stop = visiblePoll(load, 300000);
    return () => { active = false; stop(); };
  }, [id, address, manifestUrl, key, card.mode, refresh]);
  const serverHtml = remote?.key === key ? remote.html : null;
  const html = card.mode === "custom" ? card.html : card.mode === "server" ? serverHtml : null;
  const page = useMemo(() => html ? homeDocument(html) : null, [html]);
  return { card, page, image, focus, onError: () => setFailed(image) };
}

export type InstanceCover = ReturnType<typeof useInstanceCover>;

export function CoverThumbnail({ cover }: { cover: InstanceCover }) {
  if (!cover.page) {
    return <img className="instance-thumbnail" style={{ objectPosition: cover.focus }}
      src={cover.image} onError={cover.onError} alt="" loading="lazy" />;
  }
  // Render the already sanitized document at desktop size without an action bridge.
  return <span className="instance-thumbnail web-thumbnail" aria-hidden="true" inert>
    <iframe title="首页缩略图" tabIndex={-1} sandbox="" referrerPolicy="no-referrer"
      loading="lazy" srcDoc={cover.page} />
  </span>;
}

export function InstanceThumbnail({ id }: { id: string }) {
  const cover = useInstanceCover(id);
  return <CoverThumbnail cover={cover} />;
}
