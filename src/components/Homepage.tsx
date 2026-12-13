import { useEffect, useMemo, useState } from "react";
import { getServerHomepage, isTauriRuntime } from "../api";
import type { Postcard } from "../lib/postcards";
import sampleHome from "../../docs/home.html?raw";

export const homeByteLimit = 1024 * 1024;
const tags = new Set(`style main header footer nav section article aside div span p br hr h1 h2 h3 h4 h5 h6
  strong em b i u s small mark sub sup code pre kbd blockquote q cite time address a img figure figcaption
  ul ol li dl dt dd table caption thead tbody tfoot tr th td details summary`.split(/\s+/));
const attributes = new Set("class id style title lang dir alt width height colspan rowspan open hidden role aria-label".split(" "));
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
      if (attributes.has(name) || (tag === "details" && name === "name")) continue;
      if (tag === "img" && name === "src" && /^data:image\/(png|jpeg|webp|gif);base64,/i.test(value)) continue;
      element.removeAttribute(name);
    }
  }
  const styles = Array.from(template.content.querySelectorAll("style"), (style) => {
    style.remove();
    return style.outerHTML;
  });
  if (!template.content.textContent.trim() && !template.content.querySelector("img[src]")) return null;
  return `<!doctype html><html lang="zh-CN"><head><meta charset="utf-8">
    <meta http-equiv="Content-Security-Policy" content="${policy}">
    <style>body{font-family:system-ui,sans-serif;overflow-wrap:anywhere}img{max-width:100%}</style>
    ${styles.join("")}</head><body>${template.innerHTML}</body></html>`;
}

export function HomeFrame({ page, title }: { page: string; title: string }) {
  return <iframe className="home-frame" sandbox="" referrerPolicy="no-referrer" title={title} srcDoc={page} />;
}

export function useHomePage(card: Postcard, id: string, address: string, manifestUrl: string | null, refresh: number) {
  const [remote, setRemote] = useState<{ key: string; html: string | null }>();
  const key = JSON.stringify([id, address, manifestUrl]);
  useEffect(() => {
    if (!id || !address || card.mode !== "server" || !isTauriRuntime()) return;
    let active = true;
    async function load() {
      const html = await getServerHomepage(address, manifestUrl).catch(() => null);
      if (active) setRemote({ key, html });
    }
    void load();
    const timer = window.setInterval(load, 300_000);
    return () => { active = false; window.clearInterval(timer); };
  }, [id, address, manifestUrl, key, card.mode, refresh]);
  const serverHtml = isTauriRuntime() ? (remote?.key === key ? remote.html : null) : (id === "default" ? sampleHome : null);
  const html = card.mode === "custom" ? card.html : card.mode === "server" ? serverHtml : null;
  return useMemo(() => html ? homeDocument(html) : null, [html]);
}
