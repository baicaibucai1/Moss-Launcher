import { useState } from "react";
import { listJavaRuntimes, type GameInstance, type JavaCatalog } from "../api";
import { errorMessage } from "../lib/format";
import { Field, Notice } from "./Primitives";
import "./java-picker.css";

export function JavaPicker({ instance, locked, onApply }: {
  instance: GameInstance;
  locked: boolean;
  onApply: (instance: GameInstance, runtimeId: string | null) => Promise<void>;
}) {
  const [catalog, setCatalog] = useState<JavaCatalog>();
  const [choice, setChoice] = useState("");
  const [working, setWorking] = useState<"scan" | "apply">();
  const [error, setError] = useState("");
  const [saved, setSaved] = useState(false);
  const selected = catalog?.runtimes.find(item => item.id === choice);
  const manual = !!instance.java.path || !!instance.java.major;
  const disabled = !!working || locked;

  async function scan() {
    if (disabled) return;
    setWorking("scan");
    setError("");
    setSaved(false);
    try {
      const result = await listJavaRuntimes(instance.id);
      setCatalog(result);
      setChoice(result.runtimes.find(item => item.path === instance.java.path &&
        item.major === result.requiredMajor)?.id ?? "");
    } catch (reason) {
      setCatalog(undefined);
      setError(errorMessage(reason));
    } finally {
      setWorking(undefined);
    }
  }

  async function apply(id: string | null) {
    if (disabled) return;
    setWorking("apply");
    setSaved(false);
    setError("");
    try {
      await onApply(instance, id);
      setSaved(true);
      if (!id) setChoice("");
    } catch (reason) {
      setError(errorMessage(reason));
    } finally {
      setWorking(undefined);
    }
  }

  return <div className="java-picker">
    <strong>实例 Java · {instance.name}</strong>
    <small>{instance.java.path ? "固定使用 " + instance.java.path :
      instance.java.major ? "按 Java " + instance.java.major + " 自动匹配" : "随游戏版本自动匹配"}</small>
    <div>
      <button className="button button-secondary button-compact" disabled={disabled} onClick={() => void scan()}>
        {working === "scan" ? "正在检测…" : "检测本机 Java"}
      </button>
      {manual && <button className="text-button" disabled={disabled} onClick={() => void apply(null)}>
        恢复自动匹配
      </button>}
    </div>
    {catalog && <>
      <Field label="可用运行时" hint={"此实例需要 Java " + catalog.requiredMajor + "。仅可固定匹配的主版本。"}>
        <select value={choice} disabled={disabled} onChange={e => {
          setChoice(e.target.value);
          setSaved(false);
          setError("");
        }}>
          <option value="">选择已检测的 Java</option>
          {catalog.runtimes.map(runtime => <option key={runtime.id} value={runtime.id}
            disabled={runtime.major !== catalog.requiredMajor}>
            Java {runtime.version} {runtime.major !== catalog.requiredMajor ? "（不兼容）" : ""} · {runtime.path}
          </option>)}
        </select>
      </Field>
      {catalog.failed > 0 && <small>{catalog.failed} 个候选未通过运行时检测。</small>}
      {!catalog.runtimes.some(item => item.major === catalog.requiredMajor) &&
        <small>未发现兼容的运行时。可安装对应的 Java 后重新检测。</small>}
      {selected && <>
        <small>{selected.path}</small>
        <button className="button button-primary button-compact"
          disabled={disabled || selected.major !== catalog.requiredMajor || selected.path === instance.java.path}
          onClick={() => void apply(selected.id)}>固定此 Java</button>
      </>}
    </>}
    {error && <Notice tone="danger">{error}</Notice>}
    {saved && <small role="status">已保存，下次启动游戏时生效。</small>}
  </div>;
}
