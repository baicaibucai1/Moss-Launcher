const [migrator] = Object.values(import.meta.glob<string>("../assets/migrator-elytra.png", {
  eager: true, query: "?inline", import: "default",
}));

export type CapeMode = "cape" | "elytra";

export interface Cape {
  name: string;
  url: string;
  mode: CapeMode;
}

export const sampleCape: Cape | null = migrator ? { name: "迁移者 · 改良版", url: migrator, mode: "cape" } : null;

export interface CapeWardrobe {
  custom: Cape | null;
  equipped: "custom" | "sample" | null;
  mode: CapeMode;
}

export function equippedCape({ custom, equipped, mode }: CapeWardrobe): Cape | null {
  const item = equipped === "sample" ? sampleCape : equipped === "custom" ? custom : null;
  return item ? { ...item, mode } : null;
}

const capeStoragePrefix = "mossbridge.cape.v1:";
const maxCapeBytes = 512 * 1024;
const baseWidth = 64;
const baseHeight = 32;
const maxWidth = 1024;
const maxHeight = 512;
const pngSignature = [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a];

function storageKey(accountId: string) {
  return `${capeStoragePrefix}${accountId}`;
}

function readDimensions(buffer: ArrayBuffer) {
  if (buffer.byteLength < 24) throw new Error("请选择有效的 PNG 披风图片。");
  const bytes = new Uint8Array(buffer);
  if (pngSignature.some((value, index) => bytes[index] !== value)) {
    throw new Error("披风图片必须是 PNG 格式。");
  }
  const header = new DataView(buffer);
  if (header.getUint32(8) !== 13 || header.getUint32(12) !== 0x49484452) {
    throw new Error("披风 PNG 文件头无效。");
  }
  const width = header.getUint32(16);
  const height = header.getUint32(20);
  const scale = width / baseWidth;
  if (
    !Number.isInteger(scale) ||
    scale < 1 ||
    height !== scale * baseHeight ||
    width > maxWidth ||
    height > maxHeight
  ) {
    throw new Error("披风图片尺寸必须是 64 × 32 的整数倍，且不超过 1024 × 512。");
  }
  return { width, height };
}

function toPngDataUrl(buffer: ArrayBuffer) {
  const bytes = new Uint8Array(buffer);
  let binary = "";
  const chunkSize = 0x8000;
  for (let offset = 0; offset < bytes.length; offset += chunkSize) {
    binary += String.fromCharCode(...bytes.subarray(offset, offset + chunkSize));
  }
  return `data:image/png;base64,${btoa(binary)}`;
}

export async function readCape(file: File): Promise<Cape> {
  if (!file || file.size <= 0) throw new Error("请选择披风图片。");
  if (file.size > maxCapeBytes) throw new Error("披风图片大小不能超过 512 KiB。");

  let buffer: ArrayBuffer;
  try {
    buffer = await file.arrayBuffer();
  } catch {
    throw new Error("无法读取披风图片，请重试。");
  }
  const { width, height } = readDimensions(buffer);

  const bitmap = await createImageBitmap(new Blob([buffer], { type: "image/png" })).catch(() => {
    throw new Error("披风图片无法解码，请更换有效的 PNG 文件。");
  });
  try {
    if (bitmap.width !== width || bitmap.height !== height) {
      throw new Error("披风图片尺寸与解码结果不一致。");
    }
  } finally {
    if (typeof bitmap.close === "function") bitmap.close();
  }

  return { name: file.name, url: toPngDataUrl(buffer), mode: "cape" };
}

export function loadCape(accountId: string): CapeWardrobe {
  const empty: CapeWardrobe = { custom: null, equipped: null, mode: "cape" };
  try {
    const raw = localStorage.getItem(storageKey(accountId));
    if (!raw) return empty;
    const saved = JSON.parse(raw) as CapeWardrobe;
    const { custom, equipped, mode } = saved;
    if (mode !== "cape" && mode !== "elytra") return empty;
    if (equipped !== null && equipped !== "custom" && equipped !== "sample") return empty;
    if (equipped === "sample" && !sampleCape) saved.equipped = null;
    if (custom) {
      const prefix = "data:image/png;base64,";
      if (typeof custom.name !== "string" || typeof custom.url !== "string" ||
        !custom.url.startsWith(prefix) || custom.url.length > prefix.length + Math.ceil(maxCapeBytes / 3) * 4 ||
        !/^[A-Za-z0-9+/]+=*$/.test(custom.url.slice(prefix.length))) return empty;
      const bytes = Uint8Array.from(atob(custom.url.slice(prefix.length, prefix.length + 32)), c => c.charCodeAt(0));
      readDimensions(bytes.buffer);
    }
    return { custom, equipped: saved.equipped, mode };
  } catch {
    return empty;
  }
}

export function saveCape(accountId: string, cape: CapeWardrobe | null): void {
  const key = storageKey(accountId);
  if (cape === null) {
    try {
      localStorage.removeItem(key);
    } catch {
      throw new Error("无法移除披风数据，请检查本地存储是否可用。");
    }
    return;
  }
  try {
    localStorage.setItem(key, JSON.stringify(cape));
  } catch {
    throw new Error("无法保存披风数据，请检查本地存储空间是否充足。");
  }
}
