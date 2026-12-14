import { useEffect, useState } from "react";
import pine from "../assets/pine.png";
import valley from "../assets/valley.png";
import birch from "../assets/birch.png";
import bridge from "../assets/bridge.png";

export const bridgeArt = bridge;
export const scenes = [
  { id: "pine", label: "松林", image: pine, focus: "40% 52%", title: "Pine Creek", note: "沿河往上走，我在木屋等你。" },
  { id: "valley", label: "河谷", image: valley, focus: "50% 47%", title: "River Vale", note: "桥上最后一盏灯，留给你来挂。" },
  { id: "birch", label: "白桦", image: birch, focus: "62% 59%", title: "Birch Meadow", note: "带上蜂箱，白桦林的花开了。" },
  { id: "bridge", label: "浮岛线稿", image: bridge, focus: "center", title: "", note: "" },
] as const;

export interface Postcard {
  mode?: "server" | "custom" | "card";
  html?: string;
  scene: (typeof scenes)[number]["id"];
  title: string;
  note: string;
  photo?: Blob;
}

export function defaultCard(index: number): Postcard {
  const { id, title, note } = scenes[index];
  return { scene: id, title, note };
}

function preset(id: string): Postcard {
  if (!id) return defaultCard(3);
  if (id === "default") return defaultCard(0);
  if (id === "preview-valley") return defaultCard(1);
  if (id === "preview-birch") return defaultCard(2);
  return defaultCard(Array.from(id).reduce((hash, c) => (hash * 31 + c.charCodeAt(0)) >>> 0, 0) % 3);
}

function cardStore(id: string, change?: Postcard | null): Promise<Postcard | undefined> {
  return new Promise((resolve, reject) => {
    const open = indexedDB.open("mossbridge-postcards", 1);
    open.onerror = () => reject(open.error);
    open.onupgradeneeded = () => open.result.createObjectStore("covers");
    open.onsuccess = () => {
      const database = open.result;
      const transaction = database.transaction("covers", change === undefined ? "readonly" : "readwrite");
      const store = transaction.objectStore("covers");
      const request = change === undefined ? store.get(id) : change ? store.put(change, id) : store.delete(id);
      transaction.oncomplete = () => resolve(change === undefined ? request.result : undefined);
      transaction.onabort = () => reject(transaction.error);
      database.close();
    };
  });
}

export async function savePostcard(id: string, card: Postcard | null) {
  await cardStore(id, card);
  window.dispatchEvent(new CustomEvent("postcard-change", { detail: id }));
}

export function usePostcard(id: string) {
  const [saved, setSaved] = useState<{ id: string; card: Postcard }>();
  useEffect(() => {
    if (!id) return;
    let revision = 0;
    async function load() {
      const current = ++revision;
      const card = await cardStore(id).catch(() => undefined);
      if (revision === current) setSaved({ id, card: card ?? { ...preset(id), mode: "server" } });
    }
    function refresh(event: Event) {
      if ((event as CustomEvent<string>).detail === id) void load();
    }
    void load();
    window.addEventListener("postcard-change", refresh);
    return () => {
      revision++;
      window.removeEventListener("postcard-change", refresh);
    };
  }, [id]);
  return saved?.id === id ? saved.card : preset(id);
}

export function useCardImage(card: Postcard) {
  const scene = scenes.find((item) => item.id === card.scene) ?? scenes[3];
  const [custom, setCustom] = useState<{ photo: Blob; url: string }>();
  useEffect(() => {
    const photo = card.photo;
    if (!photo) return;
    const url = URL.createObjectURL(photo);
    setCustom({ photo, url });
    return () => URL.revokeObjectURL(url);
  }, [card.photo]);
  return {
    src: card.photo ? (custom?.photo === card.photo ? custom.url : undefined) : scene.image,
    focus: card.photo ? "center" : scene.focus,
    isLineArt: !card.photo && scene.id === "bridge",
  };
}
