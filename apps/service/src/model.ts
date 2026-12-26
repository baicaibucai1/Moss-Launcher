export type Target = {
  host: string;
  port: number;
  user: string;
  identity: string;
  game: string;
  update: string;
  rconPort: number;
};
export type Profile = Target & { id: string; name: string };
export type Unit = { state: string; detail: string; pid: number | null; memoryBytes: number | null };
export type Sample = {
  cpu: number | null;
  kernel: string;
  uptime: number;
  memoryKib: number;
  availableKib: number;
  diskKib: number;
  usedKib: number;
  freeKib: number;
  dependent: boolean | null;
  game: Unit;
  update: Unit;
};
export type Reading = Sample & { at: number };

export const storage = "moss.service.profiles.v1";
export const defaults: Profile = {
  id: "",
  name: "",
  host: "",
  user: "",
  port: 22,
  identity: "",
  game: "minecraft.service",
  update: "mossbridge-update.service",
  rconPort: 25575,
};

export function parseProfile(value: unknown): Profile {
  if (!value || typeof value !== "object") throw Error();
  const p = value as Record<string, unknown>;
  const word = (key: string, limit = 128) => {
    const text = p[key];
    if (typeof text !== "string" || text.length > limit || /[\r\n]/.test(text)) throw Error();
    return text.trim();
  };
  const profile = {
    id: word("id", 48),
    name: word("name", 36),
    host: word("host", 253),
    user: word("user"),
    port: Number(p.port),
    identity: word("identity"),
    game: word("game"),
    update: word("update"),
    rconPort: p.rconPort === undefined ? 25575 : Number(p.rconPort),
  };
  if (
    !profile.name ||
    !profile.host ||
    !profile.user ||
    !Number.isInteger(profile.port) ||
    profile.port < 1 ||
    profile.port > 65535 ||
    !Number.isInteger(profile.rconPort) || profile.rconPort < 1 || profile.rconPort > 65535 ||
    !/^[a-zA-Z0-9.:-]+$/.test(profile.host) ||
    !/^[\w.-]+$/.test(profile.user) ||
    !/^[\w.-]*$/.test(profile.identity) ||
    profile.identity.endsWith(".pub") ||
    ![profile.update, profile.game].every((s) => /^[\w.@-]+\.service$/.test(s)) ||
    profile.game === profile.update
  )
    throw Error();
  return profile;
}

export function loadProfiles(): Profile[] {
  const raw = JSON.parse(localStorage.getItem(storage) ?? "[]") as unknown[];
  const list = raw.map(parseProfile);
  if (list.some((p) => !p.id) || new Set(list.map((p) => p.id)).size !== list.length) throw Error();
  return list;
}

export const clock = (ms: number) => new Date(ms).toLocaleTimeString("zh-CN", { hour12: false });
export function duration(seconds: number) {
  const d = Math.floor(seconds / 86400);
  return (
    (d ? d + " 天 " : "") +
    (Math.floor(seconds / 3600) % 24) +
    " 小时 " +
    (Math.floor(seconds / 60) % 60) +
    " 分"
  );
}
export function size(kib: number) {
  return kib < 1024 * 1024 ? Math.round(kib / 1024) + " MiB" : (kib / 1048576).toFixed(2) + " GiB";
}
