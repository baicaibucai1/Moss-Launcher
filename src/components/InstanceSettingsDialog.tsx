import { useEffect, useRef, useState } from "react";
import type { GameInstance } from "../api";
import type { LauncherController } from "../hooks/useLauncherState";
import { errorMessage, formatMemoryMb, LOADER_LABELS } from "../lib/format";
import {
  effectivePreferences,
  isolationLabels,
  preferencesEqual,
  windowSizes,
  type InstancePreferences,
  type InstancePreferencesSaveResult,
} from "../lib/instancePreferences";
import { MemorySummary } from "./MemorySummary";
import { resolveMemoryMb } from "../lib/settings";
import { GAME_LANGUAGE_OPTIONS, type GameLanguage } from "../types";
import { CoverThumbnail, type InstanceCover } from "./Homepage";
import { Modal, Notice } from "./Primitives";
import { MemoryIcon, GearIcon, LayersIcon, CheckIcon } from "./Icons";
import "./instance-settings.css";

const sections = [
  ["memory", "运行内存", MemoryIcon],
  ["game", "游戏偏好", GearIcon],
  ["storage", "实例隔离", LayersIcon],
] as const;

interface SaveFeedback {
  tone: "success" | "warning" | "danger";
  title: string;
  message: string;
  canRetryRefresh?: boolean;
}

function feedbackFromResult(
  result: InstancePreferencesSaveResult,
): SaveFeedback | null {
  if (result.status === "saved") {
    return null;
  }
  return {
    tone:
      result.status === "partial" ||
      result.status === "saved_with_warning" ||
      result.status === "refresh_failed"
        ? "warning"
        : "danger",
    title:
      result.title ??
      (result.status === "partial"
        ? "设置仅部分保存"
        : result.status === "rejected"
          ? "实例隔离修改被拒绝"
          : "无法保存实例设置"),
    message: result.message ?? "请稍后重试。",
    canRetryRefresh: result.canRetryRefresh,
  };
}

export function InstanceSettingsDialog({
  instance,
  cover,
  controller,
  onClose,
}: {
  instance: GameInstance;
  cover: InstanceCover;
  controller: LauncherController;
  onClose: () => void;
}) {
  const { settings, systemMemory, instancePreferences, tauriRuntime, derived } = controller;
  const [section, setSection] = useState<(typeof sections)[number][0]>("memory");
  const [draft, setDraft] = useState(instancePreferences);
  const [mode, setMode] = useState(instance.isolation);
  const [saving, setSaving] = useState(false);
  const [refreshing, setRefreshing] = useState(false);
  const [feedback, setFeedback] = useState<SaveFeedback | null>(null);
  const dirtyRef = useRef(false);
  const savingRef = useRef(false);
  const refreshRef = useRef(controller.refreshInstanceState);
  refreshRef.current = controller.refreshInstanceState;
  const effective = effectivePreferences(settings, draft);
  const memory = resolveMemoryMb(effective, systemMemory?.totalMb, systemMemory?.availableMb);
  const choices = tauriRuntime
    ? (instance.isolationOptions ?? [])
    : (["modded", "full"] as GameInstance["isolation"][]);
  const changed =
    mode !== instance.isolation ||
    !preferencesEqual(draft, instancePreferences);
  const busy = saving || refreshing;

  useEffect(() => {
    if (!tauriRuntime) {
      return;
    }
    let active = true;
    queueMicrotask(() => {
      if (!active) {
        return;
      }
      setRefreshing(true);
      void refreshRef.current(instance.id)
        .then((result) => {
          if (!active) {
            return;
          }
          if (!dirtyRef.current) {
            if (result.instance) {
              setMode(result.instance.isolation);
            }
            if (result.preferences) {
              setDraft(result.preferences);
            }
          }
          if (result.ok) {
            return;
          }
          setFeedback({
            tone: "warning",
            title: "刷新实例状态失败",
            message: `状态刷新未完全成功，当前显示可确认的最新设置。${result.error ? `刷新失败原因：${result.error}` : "请稍后重试刷新。"}`,
            canRetryRefresh: true,
          });
        })
        .catch((reason) => {
          if (active) {
            setFeedback({
              tone: "danger",
              title: "刷新实例状态失败",
              message: `当前显示的是上次确认的设置。${errorMessage(reason)}`,
              canRetryRefresh: true,
            });
          }
        })
        .finally(() => {
          if (active) {
            setRefreshing(false);
          }
        });
    });
    return () => {
      active = false;
    };
  }, [instance.id, tauriRuntime]);

  function patch(values: InstancePreferences) {
    dirtyRef.current = true;
    setFeedback(null);
    setDraft((prev) => ({ ...prev, ...values }));
  }

  function selectIsolation(value: GameInstance["isolation"]) {
    if (value === mode) {
      return;
    }
    dirtyRef.current = true;
    setFeedback(null);
    setMode(value);
  }

  async function save() {
    if (savingRef.current || busy) {
      return;
    }
    savingRef.current = true;
    setSaving(true);
    setFeedback(null);
    try {
      const result = await controller.saveInstancePreferences(
        instance.id,
        draft,
        mode,
      );
      if (result.status === "saved") {
        onClose();
        return;
      }
      setFeedback(feedbackFromResult(result));
    } catch (reason) {
      setFeedback({
        tone: "danger",
        title: "无法保存实例设置",
        message: errorMessage(reason),
      });
    } finally {
      savingRef.current = false;
      setSaving(false);
    }
  }

  async function retryRefresh() {
    if (busy) {
      return;
    }
    setRefreshing(true);
    try {
      const result = await controller.refreshInstanceState(instance.id);
      const nextMode = dirtyRef.current
        ? mode
        : (result.instance?.isolation ?? mode);
      const nextDraft = dirtyRef.current
        ? draft
        : (result.preferences ?? draft);
      const baselineMode = result.instance?.isolation ?? instance.isolation;
      const baselineDraft = result.preferences ?? instancePreferences;
      const draftStillUnsaved =
        nextMode !== baselineMode ||
        !preferencesEqual(nextDraft, baselineDraft);
      if (!dirtyRef.current) {
        if (result.instance) {
          setMode(result.instance.isolation);
        }
        if (result.preferences) {
          setDraft(result.preferences);
        }
      }
      if (!result.ok) {
        setFeedback({
          tone: "warning",
          title: "状态刷新仍失败",
          message: result.error ?? "请稍后重试刷新。",
          canRetryRefresh: true,
        });
        return;
      }
      setFeedback({
        tone: "success",
        title: "状态已刷新",
        message: draftStillUnsaved
          ? "已重新读取实例与启动器状态，未保存的草稿已保留。"
          : "已重新读取实例与启动器状态，当前显示的是真实设置。",
      });
    } catch (reason) {
      setFeedback({
        tone: "danger",
        title: "状态刷新失败",
        message: errorMessage(reason),
        canRetryRefresh: true,
      });
    } finally {
      setRefreshing(false);
    }
  }

  return (
    <Modal
      open
      title="实例管理"
      onClose={onClose}
      closeDisabled={busy}
      footer={
        <>
          <button
            type="button"
            className="text-button instance-reset"
            disabled={busy}
            onClick={() => {
              dirtyRef.current = true;
              setDraft({});
              setFeedback(null);
            }}
          >
            恢复全局偏好
          </button>
          <button type="button" className="button button-secondary" disabled={busy} onClick={onClose}>
            取消
          </button>
          <button
            type="button"
            className="button button-primary"
            disabled={!changed || busy || derived.instanceActionsLocked}
            onClick={() => void save()}
          >
            {saving ? "保存中…" : refreshing ? "刷新中…" : "保存设置"}
          </button>
        </>
      }
    >
      <div className="instance-settings">
        <div className="instance-profile">
          <CoverThumbnail cover={cover} />
          <div>
            <strong>{instance.name}</strong>
            <small>
              Minecraft {instance.minecraftVersion ?? "未知"} ·{" "}
              {instance.loader
                ? LOADER_LABELS[instance.loader.kind] + " " + instance.loader.version
                : "原版"}
            </small>
          </div>
          <span>当前实例</span>
        </div>
        <nav aria-label="当前实例设置">
          {sections.map(([id, title, Icon]) => (
            <button key={id} type="button" aria-pressed={section === id} onClick={() => setSection(id)}>
              <Icon />
              {title}
            </button>
          ))}
        </nav>
        <fieldset disabled={busy}>
          {section === "memory" && (
            <>
              <MemorySummary system={systemMemory} allocated={memory} preview={!tauriRuntime}
                inherited={draft.memoryMode ? undefined : settings.memoryMode} />
              <div className="pref-modes">
                {(["inherit", "auto", "manual"] as const).map((value, i) => (
                  <button
                    type="button"
                    key={value}
                    aria-pressed={(draft.memoryMode ?? "inherit") === value}
                    onClick={() =>
                      patch({
                        memoryMode: value === "inherit" ? undefined : value,
                        memoryMb: value === "manual" ? (draft.memoryMb ?? memory) : undefined,
                      })
                    }
                  >
                    {["跟随全局", "自动分配", "手动设置"][i]}
                  </button>
                ))}
              </div>
              {draft.memoryMode === "manual" && (
                <div>
                  <input
                    type="range"
                    min={512}
                    max={16384}
                    step={512}
                    value={memory}
                    aria-label="最大内存"
                    aria-valuetext={formatMemoryMb(memory)}
                    onChange={(e) => patch({ memoryMb: Number(e.target.value) })}
                  />
                  <div className="pref-scale">
                    <span>512 MB</span>
                    <span>8 GB</span>
                    <span>上限 16 GB</span>
                  </div>
                </div>
              )}
            </>
          )}
          {section === "game" && (
            <>
              <label className="pref-line">
                游戏语言
                <select
                  value={draft.language ?? ""}
                  onChange={(e) =>
                    patch({ language: (e.target.value || undefined) as GameLanguage | undefined })
                  }
                >
                  <option value="">
                    跟随全局 ·{" "}
                    {GAME_LANGUAGE_OPTIONS.find((item) => item.value === settings.language)?.label}
                  </option>
                  {GAME_LANGUAGE_OPTIONS.map((item) => (
                    <option key={item.value} value={item.value}>
                      {item.label}
                    </option>
                  ))}
                </select>
              </label>
              <label className="pref-line">
                启动窗口
                <select
                  value={draft.windowSize ?? ""}
                  onChange={(e) =>
                    patch({
                      windowSize: (e.target.value || undefined) as InstancePreferences["windowSize"],
                    })
                  }
                >
                  {windowSizes.map((size, i) => (
                    <option key={size} value={i === 0 ? "" : size}>
                      {i === 0 ? "默认 · " : ""}
                      {size}
                    </option>
                  ))}
                </select>
              </label>
              {(["masterVolume", "mouseSensitivity"] as const).map((key, i) => {
                const value = Math.round(effective[key] * 100);
                const title = i === 0 ? "主音量" : "鼠标灵敏度";
                return (
                  <div key={key} className="pref-adjust">
                    <div className="pref-line">
                      <label htmlFor={key}>
                        {title} · {value}%
                      </label>
                      <button
                        type="button"
                        disabled={draft[key] === undefined}
                        onClick={() => patch({ [key]: undefined })}
                      >
                        {draft[key] === undefined ? "跟随全局" : "恢复跟随"}
                      </button>
                    </div>
                    <input
                      id={key}
                      type="range"
                      value={value}
                      aria-valuetext={value + "%"}
                      min={0}
                      max={100}
                      onChange={(e) => patch({ [key]: Number(e.target.value) / 100 })}
                    />
                  </div>
                );
              })}
            </>
          )}
          {section === "storage" && (
            <>
              {(Object.keys(isolationLabels) as GameInstance["isolation"][]).map((key) => (
                <button
                  type="button"
                  className="pref-storage pref-line"
                  key={key}
                  aria-pressed={mode === key}
                  disabled={key !== instance.isolation && !choices.includes(key)}
                  onClick={() => selectIsolation(key)}
                >
                  <span>
                    <strong>{isolationLabels[key].label}</strong>
                    <small>{isolationLabels[key].hint}</small>
                  </span>
                  {mode === key && <CheckIcon />}
                </button>
              ))}
              {!tauriRuntime ? (
                <p>网页预览仅模拟隔离设置，不会移动文件。</p>
              ) : !choices.some((key) => key !== instance.isolation) ? (
                <p>
                  {instance.id === "default"
                    ? "默认实例固定使用共享目录。"
                    : instance.isolation === "shared"
                      ? "共享目录包含存档和模组，暂不支持直接切换为独立目录。"
                      : instance.manifestError || "当前实例暂时无法切换隔离模式，请检查实例文件和未完成的任务。"}
                </p>
              ) : (
                mode !== instance.isolation && <p>切换后可能需要重新安装运行文件，原有资源会保留。</p>
              )}
              <details>
                <summary>查看当前目录</summary>
                <p>游戏目录 · {instance.gameRoot}</p>
                <p>运行目录 · {instance.runtimeRoot}</p>
              </details>
            </>
          )}
        </fieldset>
        {feedback && (
          <Notice
            tone={feedback.tone}
            title={feedback.title}
            role={
              feedback.tone === "danger" ||
              feedback.title === "设置仅部分保存"
                ? "alert"
                : undefined
            }
            action={
              feedback.canRetryRefresh ? (
                <button
                  type="button"
                  className="text-button"
                  disabled={busy}
                  onClick={() => void retryRefresh()}
                >
                  {refreshing ? "刷新中…" : "重试刷新"}
                </button>
              ) : undefined
            }
          >
            {feedback.message}
          </Notice>
        )}
      </div>
    </Modal>
  );
}
