import { useState } from "react";
import {
  priorities, validSize, windowSizes, type GamePriority, type LaunchDisplay,
  visibilityModes, type LauncherVisibility,
} from "../lib/launchDisplay";
import { Field } from "./Primitives";
import "./launch-display.css";

interface Props {
  value: Partial<LaunchDisplay>;
  inherited?: LaunchDisplay;
  onChange: (patch: Partial<LaunchDisplay>) => void;
}

export function LaunchDisplayFields({ value, inherited, onChange }: Props) {
  const [editing, setEditing] = useState(false);
  // Global settings are saved immediately. Keep incomplete input local to the editor.
  const [invalidGlobal, setInvalidGlobal] = useState<string>();
  const size = invalidGlobal ?? value.windowSize;
  const custom = size !== undefined && (editing || !windowSizes.some(item => item === size));
  const [width, height] = (size ?? "").split("×");
  const invalid = size !== undefined && !validSize(size);
  function resize(next: string) {
    if (!inherited && !validSize(next)) {
      setInvalidGlobal(next);
      return;
    }
    setInvalidGlobal(undefined);
    onChange({ windowSize: next });
  }

  function row(label: string, control: React.ReactElement) {
    return inherited ? <label className="pref-line">{label}{control}</label>
      : <Field label={label}>{control}</Field>;
  }

  return <>
    {row("启动窗口", <select aria-label="启动窗口" value={custom ? "custom" : size ?? ""}
      onChange={({ target }) => {
        const next = target.value;
        setEditing(next === "custom");
        setInvalidGlobal(undefined);
        onChange({ windowSize: next === "custom" ? value.windowSize ?? inherited?.windowSize : next || undefined });
      }}>
      {inherited && <option value="">跟随全局 · {inherited.windowSize}</option>}
      {windowSizes.map(item => <option key={item} value={item}>{item}</option>)}
      <option value="custom">自定义尺寸</option>
    </select>)}
    {custom && <div className="launch-size">
      <div>
        <label>宽度<input inputMode="numeric" aria-invalid={invalid} maxLength={4} value={width}
          onChange={e => resize(e.target.value.replace(/\D/g, "") + "×" + height)} /></label>
        <span aria-hidden="true">×</span>
        <label>高度<input inputMode="numeric" aria-invalid={invalid} maxLength={4} value={height}
          onChange={e => resize(width + "×" + e.target.value.replace(/\D/g, ""))} /></label>
      </div>
      <small role={invalid ? "alert" : undefined}>宽度 854–7680，高度 480–4320，单位为像素。{invalid && "当前尺寸无效，尚未保存。"}</small>
    </div>}
    {row("全屏启动", <select aria-label="全屏启动" value={value.fullscreen === undefined ? "" : String(value.fullscreen)}
      onChange={e => onChange({ fullscreen: e.target.value === "" ? undefined : e.target.value === "true" })}>
      <option value="">{!inherited ? "保留游戏设置" :
        "跟随全局 · " + (inherited.fullscreen === undefined ? "保留游戏设置" : inherited.fullscreen ? "开启" : "关闭")}</option>
      <option value="false">关闭</option>
      <option value="true">开启</option>
    </select>)}
    {row("游戏进程优先级", <select aria-label="游戏进程优先级" value={value.priority ?? ""}
      onChange={e => onChange({ priority: (e.target.value || undefined) as GamePriority | undefined })}>
      {inherited && <option value="">跟随全局 · {priorities[inherited.priority]}</option>}
      {Object.entries(priorities).map(([id, name]) => <option value={id} key={id}>{name}</option>)}
    </select>)}
    {(value.priority ?? inherited?.priority) === "high" &&
      <small className="priority-warning">高优先级可能影响其他应用的响应速度，日常游戏建议使用正常优先级。</small>}
    {row("游戏启动后", <select aria-label="游戏启动后" value={value.launcherVisibility ?? ""}
      onChange={e => onChange({ launcherVisibility: (e.target.value || undefined) as LauncherVisibility | undefined })}>
      {inherited && <option value="">跟随全局 · {visibilityModes[inherited.launcherVisibility]}</option>}
      {Object.entries(visibilityModes).map(([id, name]) => <option value={id} key={id}>{name}</option>)}
    </select>)}
  </>;
}
