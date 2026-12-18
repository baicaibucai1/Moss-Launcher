import { useEffect, useState } from "react";
import chaosCubed from "../assets/wallpapers/chaos_cubed_drop.jpg";
import deepFreeze from "../assets/wallpapers/deep_freeze_drop.jpg";
import bedrockEdition from "../assets/wallpapers/minecraft_bedrock_edition.jpg";
import javaEdition from "../assets/wallpapers/minecraft_java_edition.jpg";
import pcBundle from "../assets/wallpapers/minecraft_pc_bundle.jpg";
import mountsOfMayhem from "../assets/wallpapers/mounts_of_mayhem_drop.jpg";
import springToLife from "../assets/wallpapers/spring_to_life_update.jpg";
import copperAge from "../assets/wallpapers/the_copper_age_drop.jpg";
import wildernessBound from "../assets/wallpapers/wilderness_bound_drop.jpg";

export const scenes = [
  { id: "minecraft-java-edition", label: "Minecraft Java", image: javaEdition, focus: "center" },
  { id: "minecraft-pc-bundle", label: "Minecraft PC", image: pcBundle, focus: "center" },
  { id: "minecraft-bedrock-edition", label: "Minecraft Bedrock", image: bedrockEdition, focus: "center" },
  { id: "deep-freeze-drop", label: "冰封洞窟", image: deepFreeze, focus: "center" },
  { id: "wilderness-bound", label: "荒野边境", image: wildernessBound, focus: "center" },
  { id: "chaos-cubed", label: "混沌方块", image: chaosCubed, focus: "center" },
  { id: "mounts-of-mayhem", label: "狂暴坐骑", image: mountsOfMayhem, focus: "center" },
  { id: "the-copper-age", label: "铜器时代", image: copperAge, focus: "center" },
  { id: "spring-to-life", label: "春意盎然", image: springToLife, focus: "center" },
] as const;

export interface Postcard {
  mode?: "server" | "custom" | "card";
  html?: string;
  scene: (typeof scenes)[number]["id"];
  photo?: Blob;
  achievements?: Record<string, number>;
  achievementAccountId?: string;
  achievementSummary?: { unlocked: number; player: string };
}

// Each instance keeps its random wallpaper for the lifetime of the window.
const sessionOffset = Math.floor(Math.random() * scenes.length);
function preset(id: string): Postcard {
  const hash = Array.from(id).reduce((value, char) => (value * 31 + char.charCodeAt(0)) >>> 0, 0);
  return { mode: "server", scene: scenes[(sessionOffset + hash) % scenes.length].id };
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
      if (revision !== current) return;
      const fallback = preset(id);
      // Covers saved before the wallpaper library can still carry a photo or custom HTML.
      const scene = scenes.find((item) => item.id === card?.scene)?.id ?? fallback.scene;
      setSaved({ id, card: card ? { ...card, scene } : fallback });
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
  const scene = scenes.find((item) => item.id === card.scene) ?? scenes[0];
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
    fallback: scene.image,
  };
}
