import { md5 } from "js-md5";
import { defaultSkin, type Skin } from "./skins";

export interface Outfit {
  key: string;
  name: string;
  favorite: boolean;
  skin: Skin;
}

export function outfitKey(skin: Skin) {
  return md5(skin.url);
}

export function makeOutfit(skin: Skin, name: string): Outfit {
  return { key: outfitKey(skin), name, skin, favorite: false };
}

export function listOutfits(saved: Outfit[], equipped: Skin, localDefaults: Outfit[] = []) {
  const presets = localDefaults.length ? localDefaults
    : ["橙光", "松林", "雾蓝"].map((name, index) => makeOutfit(defaultSkin(index), name));
  const items = new Map(presets.map((item) => [item.key, item]));
  for (const item of saved) items.set(item.key, item);
  const current = makeOutfit(equipped, "我的皮肤");
  items.set(current.key, { ...(items.get(current.key) ?? current), skin: equipped });
  return [...items.values()].sort((left, right) => Number(right.favorite) - Number(left.favorite));
}

export function rememberOutfit(saved: Outfit[], item: Outfit) {
  const index = saved.findIndex((entry) => entry.key === item.key);
  if (index === -1) return [...saved, item];
  return saved.map((entry, position) => position === index ? item : entry);
}
