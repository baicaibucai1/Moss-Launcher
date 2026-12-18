import { invoke } from "@tauri-apps/api/core";
import type {
  GameInstance,
  LoaderKind,
  ModrinthPlan,
  ModrinthInstallReport,
  ModrinthReplacement,
} from "../api";

export interface PlannedMod {
  projectId: string;
  versionId: string;
  title: string;
  version: string;
  gameVersion: string;
  loader: LoaderKind;
  includeBeta: boolean;
  includeAlpha: boolean;
  iconUrl?: string | null;
  size: number;
}

export const MAX_PLAN_MODS = 32;

function key(id: string) {
  return "mossbridge:mod-plan:v1:" + encodeURIComponent(id);
}

export function readPlan(id: string): PlannedMod[] {
  const stored = localStorage.getItem(key(id));
  if (stored === null) return [];
  let items: unknown;
  try {
    items = JSON.parse(stored);
  } catch {
    throw new Error("下载计划格式异常，原数据已保留。");
  }
  if (
    !Array.isArray(items) ||
    items.some(
      (i) =>
        !i ||
        ![i.projectId, i.versionId, i.title, i.version, i.gameVersion, i.loader].every(
          (s) => typeof s === "string" && s.length,
        ) ||
        typeof i.includeBeta !== "boolean" ||
        typeof i.includeAlpha !== "boolean" ||
        !Number.isFinite(i.size) ||
        (i.iconUrl != null && typeof i.iconUrl !== "string"),
    )
  )
    throw new Error("下载计划格式异常，原数据已保留。");
  return items;
}

export function savePlan(id: string, items: PlannedMod[]) {
  localStorage.setItem(key(id), JSON.stringify(items));
}

export function matchesInstance(item: PlannedMod, instance: GameInstance) {
  return item.gameVersion === instance.minecraftVersion && item.loader === instance.loader?.kind;
}

function requests(items: PlannedMod[]) {
  return items.map(({ projectId, versionId, includeBeta, includeAlpha }) => ({
    projectId,
    versionId,
    includeBeta,
    includeAlpha,
  }));
}
export const planBatch = (instanceId: string, items: PlannedMod[]) =>
  invoke<ModrinthPlan>("plan_mod_batch", { instanceId, items: requests(items) });

export const installBatch = (
  instanceId: string,
  items: PlannedMod[],
  planToken: string,
  replacementConfirmations: ModrinthReplacement[],
) =>
  invoke<ModrinthInstallReport>("install_mod_batch", {
    instanceId,
    items: requests(items),
    planToken,
    replacementConfirmations,
  });
