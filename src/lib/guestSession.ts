import type { MossServerDescriptor, TrustedServerSource } from "../api";

export type GuestRequest =
  | { action: "status" | "logout" }
  | { action: "login"; playerName: string; requestId: string }
  | { action: "cancel"; requestId: string };

export type GuestSummary =
  | { status: "signedOut" | "signingIn" | "expired" | "signingOut" | "loggedOut" | "logoutUnconfirmed" }
  | { status: "signedIn"; playerName: string; expiresAt: number };

export const unavailable = "服务器尚未开放 V2 玩家会话";
export const guestPurpose = "仅在本次启动器运行期间保留短期游客会话。不会加入游戏、下载或更新文件。";

export function guestEligibility(origin: string | null, server: MossServerDescriptor, trusted?: TrustedServerSource) {
  if (!server.capabilities.includes("sessions")) return unavailable;
  if (server.admission?.offline !== "open") return "服务器未开放离线游客登录。";
  if (!origin || !trusted || trusted.origin !== origin || trusted.serverId !== server.serverId) {
    return "请先确认并记住此来源和服务器身份。";
  }
  return origin.startsWith("https://") ? null : "游客会话需要 HTTPS 服务地址。";
}

export function guestConfirmation(source: TrustedServerSource, name: string) {
  return ["确认以游客身份登录？", source.origin, source.serverId, "玩家名：" + name, guestPurpose].join("\n");
}

export function guestError(reason: unknown) {
  switch (reason) {
    case "source": return "来源记录不可用，请检查已记住的来源。";
    case "identity": return "服务器身份已变化，已停止登录。请向服主核实。";
    case "unavailable": return unavailable;
    case "policy": return "服务器未开放离线游客登录。";
    case "name": return "请输入 3–16 位英文字母、数字或下划线。";
    case "busy": return "会话正在使用或操作过于频繁，请刷新状态。";
    case "cancelled": return "登录已取消，请重新检测来源。";
    case "rejected": return "服务器拒绝了游客登录，请检查玩家名与准入要求。";
    case "invalid": return "服务器返回的会话无效或已过期。";
    default: return "无法确认会话状态，请检查网络并重试。";
  }
}

export function guestStatus(summary: GuestSummary) {
  switch (summary.status) {
    case "signedIn": return summary.playerName + " 已登录 · 到期时间 " + new Date(summary.expiresAt * 1000).toLocaleString();
    case "signingIn": return "正在登录…";
    case "signingOut": return "本机已清除，正在确认远端注销…";
    case "loggedOut": return "服务器已注销";
    case "logoutUnconfirmed": return "本机已清除，远端注销未确认";
    case "expired": return "游客会话已到期";
    case "signedOut": return "未登录";
  }
}

// One operation at a time per mounted source. A new mount never owns an old reply.
export function guestRequests() {
  let pending: GuestRequest | null = null;
  return {
    begin(request: GuestRequest) {
      // An automatic local refresh must never swallow the player's logout.
      if (pending && !(pending.action === "status" && request.action === "logout")) return false;
      pending = request;
      return true;
    },
    finish(request: GuestRequest) {
      if (pending !== request) return false;
      pending = null;
      return true;
    },
    reset() {
      const cancel = pending?.action === "login" ? pending.requestId : null;
      pending = null;
      return cancel;
    },
  };
}
