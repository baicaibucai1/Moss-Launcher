import { defaultDisplay, normalizeDisplay } from "./launchDisplay";
import {
  DEFAULT_SETTINGS,
  GAME_LANGUAGE_OPTIONS,
  LEGACY_SETTINGS_KEY,
  SETTINGS_KEY,
  type GameLanguage,
  type Settings,
} from "../types";

export function isGameLanguage(value: unknown): value is GameLanguage {
  return GAME_LANGUAGE_OPTIONS.some((option) => option.value === value);
}

export function loadUnitPreference(value: unknown, fallback: number): number {
  return typeof value === "number" && Number.isFinite(value)
    ? Math.min(1, Math.max(0, value))
    : fallback;
}

function estimatedTotalMemoryMb(): number {
  if (typeof navigator === "undefined") {
    return 8 * 1024;
  }
  const reported = (navigator as Navigator & { deviceMemory?: number })
    .deviceMemory;
  return typeof reported === "number" && Number.isFinite(reported)
    ? Math.max(1, reported) * 1024
    : 8 * 1024;
}

export function recommendedMemoryRangeMb(
  totalMemoryMb?: number | null,
  availableMemoryMb?: number | null,
): { minMb: number; maxMb: number } {
  const total = totalMemoryMb ?? estimatedTotalMemoryMb();
  let minMb = 1024;
  let maxMb = 2048;

  if (total >= 30 * 1024) {
    minMb = 6144;
    maxMb = 8192;
  } else if (total >= 14 * 1024) {
    minMb = 4096;
    maxMb = 6144;
  } else if (total >= 7 * 1024) {
    minMb = 3072;
    maxMb = 4096;
  } else if (total >= 3.5 * 1024) {
    minMb = 2048;
    maxMb = 3072;
  }

  if (availableMemoryMb != null) {
    const reserveMb = Math.min(2048, Math.floor(availableMemoryMb / 4));
    const availableCap =
      Math.floor(Math.max(1024, availableMemoryMb - reserveMb) / 512) * 512;
    maxMb = Math.min(maxMb, availableCap);
  }
  maxMb = Math.max(1024, Math.min(8192, maxMb));
  minMb = Math.max(1024, Math.min(minMb, maxMb));
  return { minMb, maxMb };
}

export function detectAutomaticMemoryMb(
  totalMemoryMb?: number | null,
  availableMemoryMb?: number | null,
): number {
  return recommendedMemoryRangeMb(totalMemoryMb, availableMemoryMb).minMb;
}

export function resolveMemoryMb(
  settings: Pick<Settings, "memoryMode" | "memoryMb">,
  totalMemoryMb?: number | null,
  availableMemoryMb?: number | null,
): number {
  return settings.memoryMode === "auto"
    ? detectAutomaticMemoryMb(totalMemoryMb, availableMemoryMb)
    : Math.min(16384, Math.max(512, settings.memoryMb));
}

export function loadSettings(): Settings {
  try {
    const raw =
      localStorage.getItem(SETTINGS_KEY) ??
      localStorage.getItem(LEGACY_SETTINGS_KEY);
    if (!raw) {
      return DEFAULT_SETTINGS;
    }

    const saved = JSON.parse(raw) as Partial<Settings>;
    return {
      ...defaultDisplay,
      ...normalizeDisplay(saved),
      username:
        typeof saved.username === "string"
          ? saved.username.slice(0, 16)
          : DEFAULT_SETTINGS.username,
      lightweight: saved.lightweight !== false,
      memoryMode:
        saved.memoryMode === "manual" || saved.memoryMode === "auto"
          ? saved.memoryMode
          : DEFAULT_SETTINGS.memoryMode,
      memoryMb:
        typeof saved.memoryMb === "number" && Number.isFinite(saved.memoryMb)
          ? Math.min(16384, Math.max(512, saved.memoryMb))
          : DEFAULT_SETTINGS.memoryMb,
      server:
        typeof saved.server === "string"
          ? saved.server
          : DEFAULT_SETTINGS.server,
      oauthClientId:
        typeof saved.oauthClientId === "string"
          ? saved.oauthClientId.slice(0, 128)
          : DEFAULT_SETTINGS.oauthClientId,
      language: isGameLanguage(saved.language)
        ? saved.language
        : DEFAULT_SETTINGS.language,
      mouseSensitivity: loadUnitPreference(
        saved.mouseSensitivity,
        DEFAULT_SETTINGS.mouseSensitivity,
      ),
      masterVolume: loadUnitPreference(
        saved.masterVolume,
        DEFAULT_SETTINGS.masterVolume,
      ),
    };
  } catch {
    return DEFAULT_SETTINGS;
  }
}

export function persistSettings(settings: Settings): boolean {
  try {
    localStorage.setItem(SETTINGS_KEY, JSON.stringify(settings));
    return true;
  } catch {
    return false;
  }
}
