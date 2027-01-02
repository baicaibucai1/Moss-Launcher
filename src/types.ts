import type {
  GameInstance,
  LauncherStatus,
  PackInspection,
  ServerStatus,
  ServerSyncStatus,
  StageKind,
  StageLevel,
} from "./api";
import { DEFAULT_SERVER_ADDRESS } from "./launcher-config";
import { defaultDisplay } from "./lib/launchDisplay";

export const SETTINGS_KEY = "mossbridge-settings";
export const LEGACY_SETTINGS_KEY = "mc-launcher-settings";

export const GAME_LANGUAGE_OPTIONS = [
  { value: "zh_cn", label: "简体中文" },
  { value: "en_us", label: "English" },
] as const;

export type GameLanguage = (typeof GAME_LANGUAGE_OPTIONS)[number]["value"];
export type MemoryMode = "auto" | "manual";

export const DEFAULT_SETTINGS = {
  ...defaultDisplay,
  username: "Player",
  memoryMode: "auto" as MemoryMode,
  lightweight: true,
  memoryMb: 2048,
  server: DEFAULT_SERVER_ADDRESS,
  oauthClientId: "",
  language: "zh_cn" as GameLanguage,
  mouseSensitivity: 0.5,
  masterVolume: 1,
};

export type Settings = typeof DEFAULT_SETTINGS;

export type PageId =
  | "overview"
  | "account"
  | "instances"
  | "friends"
  | "activity"
  | "settings";

export type BusyState =
  | "updating"
  | "preparing"
  | "launching"
  | "syncing"
  | "installingJava"
  | null;

export type GamePhase = "idle" | "checking" | "launching" | "running";

export type ServerStatusPhase =
  | "idle"
  | "loading"
  | "online"
  | "offline"
  | "unsupported";

export interface ServerStatusState {
  phase: ServerStatusPhase;
  data: ServerStatus | null;
  error: string | null;
  checkedAt: number | null;
}

export type ServerSyncPhase =
  | "probing"
  | "unsupported"
  | "current"
  | "update"
  | "error";

export interface ServerSyncState {
  phase: ServerSyncPhase;
  data: ServerSyncStatus | null;
  error: string | null;
}

export interface ActivityEntry {
  id: number;
  time: string;
  stage: StageKind;
  message: string;
  level: StageLevel;
}

export type UpdateStatus =
  | "idle"
  | "checking"
  | "available"
  | "current"
  | "installing"
  | "error";

export type JavaInstallPhase = "metadata" | "downloading" | "complete";

export interface JavaInstallProgress {
  major: number;
  taskId?: string;
  phase: JavaInstallPhase;
  message: string;
  downloadedBytes: number | null;
  totalBytes: number | null;
}

export interface SelectedPack {
  path: string;
  inspection: PackInspection;
  ownerId?: string | null;
}
