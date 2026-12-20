import { useRef } from "react";
import { accents, changeWallpaper, modes, setAppearance, useAppearance } from "../lib/appearance";
import { scenes } from "../lib/postcards";
import { CheckIcon, RotateIcon, Spinner, UploadIcon } from "./Icons";

export function AppearanceSettings() {
  const { preferences, photo, busy, error } = useAppearance();
  const { mode, accent, background, intensity } = preferences;
  const picker = useRef<HTMLInputElement>(null);
  const selected = scenes.find(scene => scene.id === background);

  return (
    <div className="appearance-settings">
      <div className="appearance-colors">
        <div className="appearance-option" role="group" aria-label="显示模式">
          <strong>显示模式</strong>
          <div className="appearance-modes">
            {modes.map(item => (
              <button key={item.id} type="button" aria-pressed={mode === item.id}
                onClick={() => setAppearance({ mode: item.id })}>
                <span className={`mode-icon mode-${item.id}`} />
                {item.label}
              </button>
            ))}
          </div>
        </div>
        <div className="appearance-option" role="group" aria-label="强调色">
          <strong>强调色</strong>
          <div className="appearance-swatches">
            {accents.map(item => (
              <button key={item.id} type="button" title={item.label} aria-label={item.label}
                style={{ backgroundColor: item.color }} aria-pressed={accent === item.id}
                onClick={() => setAppearance({ accent: item.id })}>
                {accent === item.id && <CheckIcon />}
              </button>
            ))}
          </div>
        </div>
      </div>

      <div className="appearance-option" role="group" aria-label="启动器背景">
        <div className="appearance-row">
          <strong>启动器背景</strong>
          <span aria-live="polite">{busy ? "正在处理…" : selected?.label ?? (background === "custom" ? "本地图片" : "纯色")}</span>
          <button type="button" className="text-button" disabled={busy} onClick={() => picker.current?.click()}>
            {busy ? <Spinner /> : <UploadIcon />} {photo ? "更换图片" : "选择本地图片"}
          </button>
          <input ref={picker} type="file" hidden accept="image/jpeg,image/png,image/webp"
            onChange={event => {
              const file = event.target.files?.[0];
              event.target.value = "";
              if (file) void changeWallpaper(file);
            }} />
        </div>
        <div className="appearance-scenes">
          <button type="button" aria-pressed={background === "none"}
            onClick={() => setAppearance({ background: "none" })}>纯色</button>
          {scenes.map(scene => (
            <button type="button" key={scene.id} title={scene.label} aria-pressed={background === scene.id}
              onClick={() => setAppearance({ background: scene.id })}>
              <img src={scene.image} alt={scene.label} loading="lazy" />
            </button>
          ))}
          {photo && <button type="button" aria-pressed={background === "custom"}
            onClick={() => setAppearance({ background: "custom" })}>
            <img src={photo} alt="本地图片" />
          </button>}
        </div>
        <span className="field-hint">支持 10 MB 以内的 JPEG、PNG、WebP。背景不会替换实例封面。</span>
        {error && <span className="field-error" role="alert">{error}</span>}
      </div>

      <div className="appearance-row">
        <label htmlFor="wallpaper-intensity">背景强度</label>
        <input id="wallpaper-intensity" type="range" min="3" max="20" value={intensity}
          disabled={background === "none"} aria-valuetext={intensity + "%"}
          onChange={event => setAppearance({ intensity: event.target.valueAsNumber })} />
        <output htmlFor="wallpaper-intensity">{intensity}%</output>
        <button type="button" className="button" disabled={busy}
          title="恢复浅色和默认橙色，清除保存的本地背景副本" onClick={() => void changeWallpaper(null, true)}>
          <RotateIcon /> 恢复默认
        </button>
      </div>
    </div>
  );
}
