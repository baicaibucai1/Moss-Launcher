import { useEffect, useState } from "react";
import { getLocalDefaultSkins, getServerAccountSkin, type ServerAccountView } from "../api";
import { saveCape } from "../lib/capes";
import { defaultSkin, readSkin, type Skin } from "../lib/skins";
import { trackSession } from "../lib/playerProfile";
import { makeOutfit, outfitKey, rememberOutfit, type Outfit } from "../lib/wardrobe";
import type { LauncherController } from "./useLauncherState";

export const accountTypes = {
  server: "服务器账户",
  offline: "离线账户",
  thirdParty: "第三方授权",
  microsoft: "正版账户",
};
export type AccountKind = keyof typeof accountTypes;

interface LocalAccount {
  id: string;
  name: string;
  variant: number;
}

export interface PlayerAccount extends LocalAccount {
  kind: AccountKind;
  server?: ServerAccountView;
  uuid?: string;
  sample?: string;
}

interface LocalData {
  offline: LocalAccount[];
  skins: Record<string, Skin>;
  wardrobes: Record<string, Outfit[]>;
  removedOutfits: Record<string, string[]>;
}

const storageKey = "mossbridge.player-library.v1";

function loadAccounts(username: string): LocalData {
  const initial: LocalData = { offline: [], skins: {}, wardrobes: {}, removedOutfits: {} };
  try {
    const saved = JSON.parse(localStorage.getItem(storageKey) ?? "null");
    if (Array.isArray(saved?.offline)) {
      initial.offline = saved.offline.filter((item: LocalAccount) =>
        typeof item?.id === "string" && item.id.startsWith("offline:") &&
        typeof item.name === "string" && Number.isInteger(item.variant) && item.variant >= 0);
      for (const [id, skin] of Object.entries<Skin>(saved.skins ?? {})) {
        if (typeof skin?.url !== "string" || !skin.url.startsWith("data:image/png;base64,")) continue;
        initial.skins[id] = { ...skin, autoDetect: skin.autoDetect ?? (skin.height === 64 && skin.model === "classic") };
      }
      for (const [id, outfits] of Object.entries(saved.wardrobes ?? {})) {
        if (!Array.isArray(outfits)) continue;
        initial.wardrobes[id] = outfits.filter((item) => typeof item?.name === "string" &&
          typeof item.skin?.url === "string" && item.skin.url.startsWith("data:image/png;base64,") &&
          item.key === outfitKey(item.skin));
      }
      for (const [id, keys] of Object.entries(saved.removedOutfits ?? {})) {
        if (Array.isArray(keys)) initial.removedOutfits[id] = keys.filter((key) => typeof key === "string");
      }
    }
  } catch {
    return { ...initial, offline: username ? [{ id: "offline:original", name: username, variant: 0 }] : [] };
  }
  if (username && !initial.offline.some((item) => item.name === username)) {
    initial.offline.unshift({ id: "offline:original", name: username, variant: 0 });
  }
  return initial;
}

const examples: PlayerAccount[] = [
  { id: "demo:server", kind: "server", name: "Rowan", sample: "松林生存服", variant: 1 },
  { id: "demo:microsoft", kind: "microsoft", name: "Yuki", sample: "Minecraft Java", variant: 2 },
];

export function useAccounts(controller: LauncherController) {
  const { settings, updateSettings, serverAccounts, serverAccount, accountStatus, tauriRuntime } = controller;
  const [data, setData] = useState(() => loadAccounts(settings.username.trim()));
  const [localDefaults, setLocalDefaults] = useState<Outfit[]>([]);
  const [remote, setRemote] = useState<Record<string, Skin>>({});
  const [failed, setFailed] = useState<string[]>([]);
  const [storageError, setStorageError] = useState("");
  const profile = accountStatus.profile;
  const offline = data.offline.find((item) => item.name === settings.username.trim());
  const currentId = serverAccount ? `server:${serverAccount.cliUrl}` : profile ? `microsoft:${profile.id}` : offline?.id;
  const accounts: PlayerAccount[] = [
    ...data.offline.map((item) => ({ ...item, kind: "offline" as const })),
    ...serverAccounts.accounts.map((server) => ({
      id: `server:${server.cliUrl}`, kind: "server" as const, name: server.account.playerName,
      uuid: server.account.playerUuid, variant: 1, server,
    })),
  ];
  if (profile) accounts.push({ id: `microsoft:${profile.id}`, kind: "microsoft", name: profile.name, uuid: profile.id, variant: 2 });
  if (!tauriRuntime) accounts.push(...examples);

  const playing = tauriRuntime && controller.derived.isRunning && controller.pid !== null;
  useEffect(() => {
    if (!tauriRuntime) return;
    let disposed = false;
    async function loadDefaults() {
      const files = await getLocalDefaultSkins();
      const decoded = await Promise.allSettled(files.map(async ({ name, bytes }) => {
        const skin = await readSkin(new Blob([new Uint8Array(bytes)], { type: "image/png" }));
        return makeOutfit(skin, name.replace(/^\d+\s+-\s+/, "") || name);
      }));
      if (!disposed) {
        setLocalDefaults(decoded.flatMap((result) => result.status === "fulfilled" ? [result.value] : []));
      }
    }
    void loadDefaults().catch(() => {
      if (!disposed) setStorageError("本机默认皮肤读取失败，已使用内置皮肤。");
    });
    return () => { disposed = true; };
  }, [tauriRuntime]);

  useEffect(() => {
    if (playing && currentId) return trackSession(currentId);
  }, [playing, controller.pid, currentId]);

  useEffect(() => {
    let disposed = false;
    setFailed([]);
    for (const server of serverAccounts.accounts) {
      const skin = server.account.skin;
      if (!skin) continue;
      getServerAccountSkin(server.cliUrl)
        .then((bytes) => readSkin(new Blob([new Uint8Array(bytes)], { type: "image/png" }), skin.model))
        .then((result) => {
          if (!disposed) setRemote((current) => ({ ...current, [skin.hash]: result }));
        })
        .catch(() => {
          if (!disposed) setFailed((current) => [...current, skin.hash]);
        });
    }
    return () => { disposed = true; };
  }, [serverAccounts]);

  function save(next: LocalData) {
    try {
      localStorage.setItem(storageKey, JSON.stringify(next));
      setData(next);
      setStorageError("");
      return true;
    } catch {
      setStorageError("无法保存本机账户，请检查可用存储空间。");
      return false;
    }
  }

  function setOfflineName(name: string, existing?: PlayerAccount) {
    const id = existing?.id ?? `offline:${crypto.randomUUID()}`;
    const next = existing
      ? data.offline.map((item) => item.id === id ? { ...item, name } : item)
      : [...data.offline, { name, id, variant: data.offline.length % 3 }];
    if (!save({ ...data, offline: next })) return;
    if (!offline || offline.id === id) updateSettings({ username: name });
    return id;
  }

  function removeOffline(id: string) {
    const next = data.offline.filter((item) => item.id !== id);
    const skins = { ...data.skins };
    const wardrobes = { ...data.wardrobes };
    const removedOutfits = { ...data.removedOutfits };
    delete skins[id];
    delete wardrobes[id];
    delete removedOutfits[id];
    if (!save({ offline: next, skins, wardrobes, removedOutfits })) return false;
    if (id === offline?.id) updateSettings({ username: next[0]?.name ?? "" });
    try {
      saveCape(id, null);
    } catch {
      setStorageError("账户已移除，但无法清理其披风数据，请检查本地存储。");
    }
    return true;
  }

  function skinFor(item: PlayerAccount): Skin {
    const serverSkin = item.server?.account.skin;
    if (serverSkin && remote[serverSkin.hash]) return { ...remote[serverSkin.hash], model: serverSkin.model };
    const saved = data.skins[item.id];
    if (typeof saved?.url === "string" && saved.url.startsWith("data:image/png;base64,")) return saved;
    const hidden = data.removedOutfits[item.id];
    return localDefaults.find((outfit) => !hidden?.includes(outfit.key))?.skin ?? defaultSkin(item.variant);
  }

  function updateWardrobe(id: string, entries: Outfit[], skins = data.skins) {
    const removed = (data.removedOutfits[id] ?? []).filter((key) => !entries.some((entry) => entry.key === key));
    return save({ ...data, skins, wardrobes: { ...data.wardrobes, [id]: entries },
      removedOutfits: { ...data.removedOutfits, [id]: removed } });
  }

  function removeOutfit(id: string, key: string) {
    const remaining = (data.wardrobes[id] ?? []).filter((item) => item.key !== key);
    return save({
      ...data,
      wardrobes: { ...data.wardrobes, [id]: remaining },
      removedOutfits: { ...data.removedOutfits, [id]: [...(data.removedOutfits[id] ?? []), key] },
    });
  }

  function changeSkin(id: string, skin: Skin, filename?: string) {
    let entries = data.wardrobes[id] ?? [];
    const previous = data.skins[id];
    if (previous) {
      const prior = makeOutfit(previous, "我的皮肤");
      if (!data.removedOutfits[id]?.includes(prior.key) && !entries.some((item) => item.key === prior.key)) {
        entries = rememberOutfit(entries, prior);
      }
    }
    const key = outfitKey(skin);
    const matching = entries.find((entry) => entry.key === key);
    if (matching) entries = rememberOutfit(entries, { ...matching, skin });
    else if (filename) entries = rememberOutfit(entries, makeOutfit(skin, filename));
    return updateWardrobe(id, entries, { ...data.skins, [id]: skin });
  }

  return {
    accounts, current: accounts.find((item) => item.id === currentId), offline, skinFor, localDefaults,
    changeSkin, removeOffline, setOfflineName, storageError, setStorageError, updateWardrobe,
    wardrobes: data.wardrobes, removedOutfits: data.removedOutfits, removeOutfit,
    hasSkin: (item: PlayerAccount) => Boolean(item.server?.account.skin || data.skins[item.id] || localDefaults.length),
    failedSkin: (item: PlayerAccount) => failed.includes(item.server?.account.skin?.hash ?? ""),
  };
}

export type AccountBook = ReturnType<typeof useAccounts>;
