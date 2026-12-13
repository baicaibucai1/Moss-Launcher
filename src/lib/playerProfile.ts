import { md5 } from "js-md5";

export function offlineUuid(name: string) {
  const bytes = md5.array(`OfflinePlayer:${name}`);
  bytes[6] = (bytes[6] & 0x0f) | 0x30;
  bytes[8] = (bytes[8] & 0x3f) | 0x80;
  const hex = bytes.map((byte) => byte.toString(16).padStart(2, "0")).join("");
  return hex.replace(/^(\w{8})(\w{4})(\w{4})(\w{4})(\w{12})$/, "$1-$2-$3-$4-$5");
}

export interface PlayRecord {
  lastPlayed: number;
  duration: number;
}

export function readPlayRecord(id: string): PlayRecord | undefined {
  try {
    const value = JSON.parse(localStorage.getItem(`mossbridge.play.${id}`) ?? "null");
    if (Number.isFinite(value?.lastPlayed) && Number.isFinite(value?.duration)) return value;
  } catch {
    return undefined;
  }
}

export function trackSession(id: string) {
  const lastPlayed = Date.now();
  const previous = readPlayRecord(id)?.duration ?? 0;
  const start = performance.now();
  const save = () => {
    const duration = previous + Math.round(performance.now() - start);
    try {
      localStorage.setItem(`mossbridge.play.${id}`, JSON.stringify({ lastPlayed, duration }));
    } catch {
      return;
    }
    window.dispatchEvent(new Event("mossbridge-playtime"));
  };
  save();
  const timer = window.setInterval(save, 30000);
  window.addEventListener("pagehide", save);
  return () => {
    window.clearInterval(timer);
    window.removeEventListener("pagehide", save);
    save();
  };
}
