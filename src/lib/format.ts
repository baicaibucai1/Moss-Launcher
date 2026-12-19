import type { LoaderKind, PackFormat, PackInspection } from "../api";

export const LOADER_LABELS: Record<LoaderKind, string> = {
  vanilla: "Vanilla",
  fabric: "Fabric",
  quilt: "Quilt",
  forge: "Forge",
  neoForge: "NeoForge",
};

export const FORMAT_LABELS: Record<PackFormat, string> = {
  modrinth: "Modrinth .mrpack",
  curseForge: "CurseForge 整合包",
  multiMc: "MultiMC / Prism 实例",
  completeZip: "完整实例 ZIP",
};

export function currentTime(): string {
  return new Intl.DateTimeFormat("zh-CN", {
    hour: "2-digit",
    minute: "2-digit",
    second: "2-digit",
    hour12: false,
  }).format(new Date());
}

export function errorMessage(error: unknown): string {
  if (typeof error === "string") {
    return error;
  }
  if (error && typeof error === "object" && "message" in error && typeof error.message === "string") {
    return error.message;
  }
  return "发生未知错误";
}

export function shortPath(path: string | null): string {
  if (!path) {
    return "尚未找到";
  }
  if (path.length <= 48) {
    return path;
  }
  return `…${path.slice(-46)}`;
}

export function formatBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes <= 0) {
    return "0 B";
  }

  const units = ["B", "KiB", "MiB", "GiB", "TiB"];
  let value = bytes;
  let unitIndex = 0;
  while (value >= 1024 && unitIndex < units.length - 1) {
    value /= 1024;
    unitIndex += 1;
  }

  const digits = value >= 100 ? 0 : value >= 10 ? 1 : 2;
  return `${value.toFixed(digits)} ${units[unitIndex]}`;
}

export function formatMemoryMb(memoryMb: number): string {
  if (memoryMb >= 1024) {
    const gigabytes = memoryMb / 1024;
    return `${Number.isInteger(gigabytes) ? gigabytes : gigabytes.toFixed(1)} GB`;
  }
  return `${memoryMb} MB`;
}

export function isPackFilePath(path: string): boolean {
  const lower = path.toLowerCase();
  return lower.endsWith(".mrpack") || lower.endsWith(".zip");
}

export function packLoaderLabel(inspection: PackInspection): string {
  if (inspection.loader) {
    return `${LOADER_LABELS[inspection.loader.kind]} ${inspection.loader.version}`;
  }
  if (inspection.missing.includes("loader")) {
    return "加载器未识别";
  }
  return "Vanilla";
}

export function missingPackFieldLabel(item: string): string {
  switch (item) {
    case "dependencies.minecraft":
    case "minecraftVersion":
      return "Minecraft 版本";
    case "loader":
      return "加载器";
    case "packVersion":
      return "整合包版本";
    case "name":
      return "整合包名称";
    case "minecraft.libraries":
      return "额外运行库";
    default:
      return item;
  }
}

export function serverPackErrorMessage(reason: unknown): string {
  const message = errorMessage(reason);
  if (/401|403|鉴权|unauthor|forbidden/i.test(message)) {
    return "无法验证身份。首次连接请检查邀请码是否过期或已使用，已有账户请检查设备绑定。";
  }
  if (/404|not found|没有提供|目录不存在/i.test(message)) {
    return "服务器 CLI 没有提供可用的整合包目录";
  }
  if (/connect|connection|timeout|timed out|网络|连接/i.test(message)) {
    return "无法连接服务器 CLI，请检查地址与端口";
  }
  if (/pack fileName|must end with \.mrpack/i.test(message)) {
    return "服务器 CLI 目录目前只接受 .mrpack；本地 .zip 可直接拖入识别";
  }
  return message;
}

export function instanceInitial(name: string | null | undefined): string {
  return (
    (name ?? "")
      .trim()
      .slice(0, 1)
      .toUpperCase() || "M"
  );
}
