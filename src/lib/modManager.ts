import { invoke } from "@tauri-apps/api/core";

export interface ModIssue {
  severity: "error" | "warning" | "info" | "unknown";
  blocking: boolean;
  modId: string;
  relatedModId?: string;
  relatedModName?: string;
  suggestedAction: string;
  message: string;
  affectedFiles: string[];
}

export interface Candidate {
  sourcePath: string;
  fileName: string;
  name: string;
  version: string;
  iconCacheKey: string | null;
  canImport: boolean;
  requiresConfirmation: boolean;
  replaceTargets: string[];
  warnings: string[];
  error: string | null;
  parseError: string | null;
}

type Change = { kind: "delete" | "disable"; relativePath: string } | { kind: "add"; sourcePath: string };

export const getIcon = (cacheKey: string) =>
  invoke<{ dataUrl: string } | null>("get_mod_icon", { cacheKey });

export const analyze = (instanceId: string) =>
  invoke<{ issues: ModIssue[] }>("analyze_instance_mods", { instanceId });

export const preview = (instanceId: string, operations: Change[]) =>
  invoke<{ introducedIssues: ModIssue[] }>("preview_mod_changes", { instanceId, operations });

export const inspect = (instanceId: string, paths: string[]) =>
  invoke<{ items: Candidate[] }>("inspect_local_mods", { instanceId, paths });

export const importFiles = (instanceId: string, selected: Candidate[]) =>
  invoke<{
    imported: number;
    replaced: number;
    cancelled: boolean;
    items: { fileName: string; message: string; status: string }[];
  }>("import_local_mods", {
    instanceId,
    paths: selected.map((item) => item.sourcePath),
    replaceExisting: false,
    replacePaths: selected.flatMap((item) => item.replaceTargets),
  });
