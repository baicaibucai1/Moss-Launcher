import { useRef, useState } from "react";
import { readCape, saveCape, sampleCape, type CapeWardrobe } from "../lib/capes";
import { errorMessage } from "../lib/format";
import { CheckIcon, UploadIcon } from "./Icons";

export function CapeSettings({ accountId, wardrobe, onChange, disabled }: {
  accountId: string;
  wardrobe: CapeWardrobe;
  onChange: (value: CapeWardrobe) => void;
  disabled: boolean;
}) {
  const picker = useRef<HTMLInputElement>(null);
  const [error, setError] = useState("");
  const [loading, setLoading] = useState(false);
  const locked = disabled || loading;
  const choices = [wardrobe.custom, sampleCape].filter((item) => item !== null);

  function update(change: Partial<CapeWardrobe>) {
    const next = { ...wardrobe, ...change };
    try {
      saveCape(accountId, next);
      setError("");
      onChange(next);
    } catch (reason) {
      setError(errorMessage(reason));
    }
  }

  async function importFile(file: File) {
    setLoading(true);
    try {
      const next = await readCape(file);
      if (next.url === sampleCape?.url) update({ equipped: "sample" });
      else update({ custom: next, equipped: "custom" });
    } catch (reason) {
      setError(errorMessage(reason));
    } finally {
      setLoading(false);
    }
  }

  return (
    <section className="cape-settings" aria-label="披风设置">
      <div className="cape-heading">
        <h3>披风材质</h3>
        {wardrobe.custom && (
          <button type="button" className="cape-remove" disabled={locked}
            title="仅移除本机保存的披风，不会删除原文件"
            onClick={() => update({ custom: null, equipped: wardrobe.equipped === "custom" ? null : wardrobe.equipped })}>
            移除自定义
          </button>
        )}
        {wardrobe.equipped && <button type="button" disabled={locked} onClick={() => update({ equipped: null })}>卸下</button>}
      </div>
      {choices.map((item) => {
        const key = item === sampleCape ? "sample" : "custom";
        const equipped = wardrobe.equipped === key;
        return (
          <button className="cape-swatch" type="button" key={key}
            disabled={locked} aria-pressed={equipped} onClick={() => update({ equipped: key })}>
            <span className="cape-thumbnail" aria-hidden="true" style={{ backgroundImage: `url("${item.url}")` }} />
            <span><strong title={item.name}>{item.name}</strong><small>{equipped ? "已穿戴" : "点击试穿"}</small></span>
            {equipped && <CheckIcon />}
          </button>
        );
      })}
      <div className="account-segment" role="group" aria-label="背部装备">
        {(["cape", "elytra"] as const).map((mode) => (
          <button type="button" key={mode} disabled={locked || !wardrobe.equipped} aria-pressed={wardrobe.mode === mode}
            onClick={() => update({ mode })}>
            {mode === "cape" ? "披风" : "鞘翅"}
          </button>
        ))}
      </div>
      <input ref={picker} type="file" hidden accept="image/png,.png" aria-label="选择披风 PNG"
        onChange={(event) => {
          const file = event.currentTarget.files?.[0];
          event.currentTarget.value = "";
          if (file) void importFile(file);
        }} />
      <button className="button" type="button" disabled={locked} onClick={() => picker.current?.click()}>
        <UploadIcon />{loading ? "正在读取" : wardrobe.custom ? "替换自定义披风" : "导入披风"}
      </button>
      {error && <p className="field-error" role="alert">{error}</p>}
      <p className="account-caption">PNG · 64 × 32 或等比整数倍，最大 512 KiB<br />仅在本机预览，不改变游戏内外观。</p>
    </section>
  );
}
