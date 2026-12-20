export const DEFAULT_SERVER_ADDRESS = "play.example.com:25565";

export const BOOT_MIN_DURATION_MS = 300;
export const SERVER_REFRESH_INTERVAL_MS = 60_000;
export const SERVER_SYNC_REFRESH_INTERVAL_MS = 5 * 60_000;
export const SERVER_ADDRESS_DEBOUNCE_MS = 650;

const LOADING_MESSAGES_STORAGE_KEY = "mossbridge-loading-messages";

export const DEFAULT_LOADING_MESSAGES = [
  "正在挖掘泥土",
  "正在问苏打今天有没有冒泡",
  "正在检查末影人的行李箱",
  "正在给苦力怕系安全带",
  "正在寻找丢失的土豆",
  "正在数清楚每一块苔藓",
  "正在和村民讨论今天的天气",
  "正在给工作台掸灰",
  "正在等熔炉慢慢热起来",
];

export function loadLoadingMessages(): string[] {
  if (typeof window === "undefined") {
    return DEFAULT_LOADING_MESSAGES;
  }

  try {
    const raw = window.localStorage.getItem(LOADING_MESSAGES_STORAGE_KEY);
    if (!raw) {
      return DEFAULT_LOADING_MESSAGES;
    }

    const parsed = JSON.parse(raw) as unknown;
    if (!Array.isArray(parsed)) {
      return DEFAULT_LOADING_MESSAGES;
    }

    const messages = parsed
      .filter((message): message is string => typeof message === "string")
      .map((message) => message.trim())
      .filter(Boolean);
    return messages.length > 0 ? messages : DEFAULT_LOADING_MESSAGES;
  } catch {
    return DEFAULT_LOADING_MESSAGES;
  }
}
