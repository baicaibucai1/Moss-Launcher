import type { GameInstance } from "../api";
import type { GameLanguage, Settings } from "../types";
import { isGameLanguage, loadUnitPreference } from "./settings";

export const windowSizes = ["1280×720", "1600×900", "1920×1080", "2560×1440"] as const;
export type InstancePreferences = {
  memoryMode?: "auto" | "manual";
  memoryMb?: number;
  language?: GameLanguage;
  masterVolume?: number;
  mouseSensitivity?: number;
  windowSize?: (typeof windowSizes)[number];
};

export type InstancePreferencePart = "preferences" | "isolation";

export type InstancePreferencesSaveStatus =
  | "saved"
  | "saved_with_warning"
  | "refresh_failed"
  | "partial"
  | "rejected"
  | "failed";

export interface InstancePreferencesSaveResult {
  status: InstancePreferencesSaveStatus;
  title?: string;
  message?: string;
  saved: InstancePreferencePart[];
  pending: InstancePreferencePart[];
  canRetryRefresh?: boolean;
}

export interface InstanceStateRefreshResult {
  ok: boolean;
  error?: string;
  instance?: GameInstance;
  preferences?: InstancePreferences;
}

export const isolationLabels = {
  modded: { label: "标准隔离", hint: "模组、配置和存档独立，运行库与资源共用。" },
  full: { label: "完全隔离", hint: "游戏数据、版本、运行库和资源都保存在实例目录。" },
  shared: { label: "共享目录", hint: "与默认实例共用游戏目录，包括模组、配置和存档。" },
} as const;

function preferenceKey(id: string) {
  return "mossbridge-instance-preferences:" + id;
}

export function normalizePreferences(
  prefs: Partial<InstancePreferences> | null | undefined,
): InstancePreferences {
  const normalized: InstancePreferences = {};
  if (!prefs || typeof prefs !== "object") {
    return normalized;
  }
  if (prefs.memoryMode === "auto") {
    normalized.memoryMode = "auto";
  }
  if (prefs.memoryMode === "manual" && Number.isInteger(prefs.memoryMb)) {
    normalized.memoryMode = "manual";
    normalized.memoryMb = Math.min(16384, Math.max(512, prefs.memoryMb as number));
  }
  if (isGameLanguage(prefs.language)) normalized.language = prefs.language;
  for (const option of ["masterVolume", "mouseSensitivity"] as const) {
    if (Number.isFinite(prefs[option])) {
      normalized[option] = loadUnitPreference(prefs[option], 0);
    }
  }
  if (prefs.windowSize && windowSizes.includes(prefs.windowSize)) {
    normalized.windowSize = prefs.windowSize;
  }
  return normalized;
}

function parsePreferences(raw: string | null): InstancePreferences {
  if (raw === null) {
    return {};
  }
  try {
    const stored = JSON.parse(raw) as Partial<InstancePreferences> | null;
    return stored && typeof stored === "object" && !Array.isArray(stored)
      ? normalizePreferences(stored)
      : {};
  } catch {
    return {};
  }
}

export interface StoredPreferencesSnapshot {
  raw: string | null;
  preferences: InstancePreferences;
}

export function readPreferencesSnapshot(id: string): StoredPreferencesSnapshot {
  const raw = localStorage.getItem(preferenceKey(id));
  return { raw, preferences: parsePreferences(raw) };
}

export function preferencesSnapshot(
  prefs: InstancePreferences,
): StoredPreferencesSnapshot {
  const preferences = normalizePreferences(prefs);
  return {
    raw: Object.keys(preferences).length === 0 ? null : JSON.stringify(preferences),
    preferences,
  };
}

export function writePreferencesSnapshot(
  id: GameInstance["id"],
  snapshot: StoredPreferencesSnapshot,
): void {
  if (snapshot.raw === null) localStorage.removeItem(preferenceKey(id));
  else localStorage.setItem(preferenceKey(id), snapshot.raw);
}

export function preferencesEqual(
  left: InstancePreferences,
  right: InstancePreferences,
): boolean {
  const a = normalizePreferences(left);
  const b = normalizePreferences(right);
  return (
    a.memoryMode === b.memoryMode &&
    a.memoryMb === b.memoryMb &&
    a.language === b.language &&
    a.masterVolume === b.masterVolume &&
    a.mouseSensitivity === b.mouseSensitivity &&
    a.windowSize === b.windowSize
  );
}

export function readPreferences(id: string): InstancePreferences {
  try {
    return readPreferencesSnapshot(id).preferences;
  } catch {
    return {};
  }
}

export function writePreferences(id: GameInstance["id"], prefs: InstancePreferences) {
  writePreferencesSnapshot(id, preferencesSnapshot(prefs));
}

export function effectivePreferences(settings: Settings, prefs: InstancePreferences) {
  const [width, height] = (prefs.windowSize ?? windowSizes[0]).split("×").map(Number);
  return {
    width,
    height,
    memoryMode: prefs.memoryMode ?? settings.memoryMode,
    memoryMb: prefs.memoryMb ?? settings.memoryMb,
    language: prefs.language ?? settings.language,
    masterVolume: prefs.masterVolume ?? settings.masterVolume,
    mouseSensitivity: prefs.mouseSensitivity ?? settings.mouseSensitivity,
  };
}
