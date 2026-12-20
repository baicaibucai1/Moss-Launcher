import { useSyncExternalStore } from "react";
import { imageStore } from "./imageStore";
import { scenes } from "./postcards";

export const modes = [
  { id: "light", label: "浅色" },
  { id: "dark", label: "深色" },
  { id: "system", label: "跟随系统" },
] as const;

export const accents = [
  { id: "orange", label: "熔岩橙", color: "#ff5000" },
  { id: "green", label: "苔藓绿", color: "#279766" },
  { id: "blue", label: "湖水蓝", color: "#357eee" },
  { id: "violet", label: "紫水晶", color: "#9161db" },
  { id: "rose", label: "杜鹃粉", color: "#dc5279" },
] as const;

interface Preferences {
  mode: (typeof modes)[number]["id"];
  accent: (typeof accents)[number]["id"];
  background: "none" | "custom" | (typeof scenes)[number]["id"];
  intensity: number;
}

const storageKey = "mossbridge.appearance.v1";
const defaults: Preferences = { mode: "light", accent: "orange", background: "none", intensity: 10 };
const systemDark = window.matchMedia("(prefers-color-scheme: dark)");

function readPreferences(): Preferences {
  try {
    const data = JSON.parse(localStorage.getItem(storageKey) ?? "{}");
    return {
      mode: modes.find(item => item.id === data.mode)?.id ?? defaults.mode,
      accent: accents.find(item => item.id === data.accent)?.id ?? defaults.accent,
      background: data.background === "custom" ? "custom" :
        scenes.find(scene => scene.id === data.background)?.id ?? defaults.background,
      intensity: Number.isInteger(data.intensity) && data.intensity >= 3 && data.intensity <= 20
        ? data.intensity : defaults.intensity,
    };
  } catch {
    return defaults;
  }
}

let state = { preferences: readPreferences(), photo: "", busy: false, error: "" };
const listeners = new Set<() => void>();

function render() {
  const { preferences: { mode, accent, background, intensity }, photo } = state;
  const root = document.documentElement;
  root.dataset.theme = mode === "system" ? (systemDark.matches ? "dark" : "light") : mode;
  root.style.setProperty("--orange", accents.find(item => item.id === accent)!.color);
  const url = background === "custom" ? photo : scenes.find(scene => scene.id === background)?.image;
  root.style.setProperty("--wallpaper", url ? 'url("' + url + '")' : "none");
  root.style.setProperty("--wallpaper-opacity", String(intensity / 100));
  root.toggleAttribute("data-wallpaper", !!url);
}

function update(changes: Partial<typeof state>) {
  state = { ...state, ...changes };
  render();
  listeners.forEach(listener => listener());
}

function subscribe(listener: () => void) {
  listeners.add(listener);
  return () => { listeners.delete(listener); };
}

export function useAppearance() {
  return useSyncExternalStore(subscribe, () => state);
}

export function setAppearance(changes: Partial<Preferences>) {
  const preferences = { ...state.preferences, ...changes };
  let error = "";
  try {
    localStorage.setItem(storageKey, JSON.stringify(preferences));
  } catch {
    error = "无法保存外观设置，本次更改仅在当前窗口生效。";
  }
  update({ preferences, error });
}

function wallpaper(change?: Blob | null) {
  return imageStore<Blob>("mossbridge-appearance", "images", "background", change);
}

export function initializeAppearance() {
  systemDark.addEventListener("change", render);
  update({ busy: true });
  void wallpaper().then(blob => {
    if (blob instanceof Blob) {
      update({ photo: URL.createObjectURL(blob), busy: false });
    } else {
      update({ busy: false });
      if (state.preferences.background === "custom") setAppearance({ background: "none" });
    }
  }).catch(() => update({ busy: false, error: "本地背景读取失败，请重新选择图片。" }));
}

async function resize(file: File) {
  const image = await createImageBitmap(file);
  try {
    const canvas = document.createElement("canvas");
    const scale = Math.min(1, 2560 / Math.max(image.width, image.height));
    canvas.width = Math.max(1, Math.round(image.width * scale));
    canvas.height = Math.max(1, Math.round(image.height * scale));
    const context = canvas.getContext("2d");
    if (!context) throw new Error("Canvas unavailable");
    context.drawImage(image, 0, 0, canvas.width, canvas.height);
    return await new Promise<Blob>((resolve, reject) =>
      canvas.toBlob(blob => blob ? resolve(blob) : reject(), "image/webp", 0.9));
  } finally {
    image.close();
  }
}

export async function changeWallpaper(file: File | null, reset = false) {
  if (state.busy) return;
  if (reset && !state.photo && state.preferences.background !== "custom") {
    setAppearance(defaults);
    return;
  }
  if (file && (!["image/jpeg", "image/png", "image/webp"].includes(file.type) || file.size > 10 * 1024 * 1024)) {
    update({ error: "请选择不超过 10 MB 的 JPEG、PNG 或 WebP 图片。" });
    return;
  }
  update({ busy: true, error: "" });
  try {
    const blob = file ? await resize(file) : null;
    await wallpaper(blob);
    if (state.photo) URL.revokeObjectURL(state.photo);
    update({ photo: blob ? URL.createObjectURL(blob) : "" });
    setAppearance(reset ? defaults : { background: blob ? "custom" : "none" });
  } catch {
    update({ error: file ? "无法读取或保存图片，请检查文件和可用空间。" : "清除本地背景失败，请重试。" });
  } finally {
    update({ busy: false });
  }
}
