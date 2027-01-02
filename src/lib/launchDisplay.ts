export const windowSizes = ["1280×720", "1600×900", "1920×1080", "2560×1440"] as const;
export const priorities = {
  low: "低",
  belowNormal: "低于正常",
  normal: "正常",
  aboveNormal: "高于正常",
  high: "高",
} as const;
export type GamePriority = keyof typeof priorities;
export const visibilityModes = {
  keep: "保持现状",
  minimize: "最小化",
  tray: "收至托盘",
  trayAndRestore: "收至托盘，退出游戏后恢复",
} as const;
export type LauncherVisibility = keyof typeof visibilityModes;

export interface LaunchDisplay {
  windowSize: string;
  fullscreen?: boolean;
  priority: GamePriority;
  launcherVisibility: LauncherVisibility;
}

export const defaultDisplay: LaunchDisplay = {
  windowSize: windowSizes[0],
  priority: "normal",
  launcherVisibility: "keep",
};

export function validSize(size: unknown): size is string {
  if (typeof size !== "string" || !/^[1-9]\d{2,3}×[1-9]\d{2,3}$/.test(size)) return false;
  const [width, height] = size.split("×").map(Number);
  return width >= 854 && width <= 7680 && height >= 480 && height <= 4320;
}

export function normalizeDisplay(prefs: Partial<LaunchDisplay>): Partial<LaunchDisplay> {
  const result: Partial<LaunchDisplay> = {};
  if (validSize(prefs.windowSize)) result.windowSize = prefs.windowSize;
  if (typeof prefs.fullscreen === "boolean") result.fullscreen = prefs.fullscreen;
  if (typeof prefs.launcherVisibility === "string" && Object.hasOwn(visibilityModes, prefs.launcherVisibility)) {
    result.launcherVisibility = prefs.launcherVisibility;
  }
  if (typeof prefs.priority === "string" && Object.hasOwn(priorities, prefs.priority)) {
    result.priority = prefs.priority;
  }
  return result;
}

export function resolveDisplay(settings: LaunchDisplay, prefs: Partial<LaunchDisplay>) {
  const display = { ...defaultDisplay, ...normalizeDisplay(settings), ...normalizeDisplay(prefs) };
  const [width, height] = display.windowSize.split("×").map(Number);
  return { width, height, fullscreen: display.fullscreen, priority: display.priority, launcherVisibility: display.launcherVisibility };
}
