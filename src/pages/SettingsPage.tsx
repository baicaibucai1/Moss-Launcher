import { useEffect, useState } from "react";
import {
  clearCurseForgeApiKey,
  getGameSource,
  setGameSource,
  type GameSource,
  setCurseForgeApiKey,
} from "../api";
import { MemorySummary } from "../components/MemorySummary";
import { LaunchDisplayFields } from "../components/LaunchDisplayFields";
import { JavaPicker } from "../components/JavaPicker";
import { AppearanceSettings } from "../components/AppearanceSettings";
import type { LauncherController } from "../hooks/useLauncherState";
import { errorMessage, formatMemoryMb } from "../lib/format";
import { GAME_LANGUAGE_OPTIONS } from "../types";
import {
  isGameLanguage,
  resolveMemoryMb,
} from "../lib/settings";
import {
  FolderIcon,
  GearIcon,
  LayersIcon,
  JavaIcon,
  KeyIcon,
  MemoryIcon,
  RefreshIcon,
  ServerIcon,
} from "../components/Icons";
import {
  Field,
  KeyValueList,
  Notice,
  PageHeader,
  SectionCard,
  StatusBadge,
} from "../components/Primitives";
import { JavaInstallProgressView } from "../components/JavaInstallProgress";
import { Spinner } from "../components/Icons";

import { useViewState, type SettingsGroup } from "../hooks/useWorkspace";
import { ServerBinding } from "../components/ServerBinding";

const GROUPS: Array<{
  id: SettingsGroup;
  label: string;
  description: string;
  icon: typeof ServerIcon;
}> = [
  {
    id: "appearance",
    label: "外观",
    description: "主题和背景仅保存在本机，更改立即生效。",
    icon: LayersIcon,
  },
  {
    id: "preferences",
    label: "游戏偏好",
    description: "适用于跟随全局偏好的实例",
    icon: GearIcon,
  },
  {
    id: "server",
    label: "服务器",
    description: "只影响当前实例",
    icon: ServerIcon,
  },
  {
    id: "curseforge",
    label: "下载设置",
    description: "游戏下载源与 CurseForge",
    icon: KeyIcon,
  },
  {
    id: "update",
    label: "启动器更新",
    description: "检查与安装新版本",
    icon: RefreshIcon,
  },
  {
    id: "memory",
    label: "运行内存",
    description: "实例使用的默认内存上限",
    icon: MemoryIcon,
  },
  {
    id: "environment",
    label: "运行环境",
    description: "目录与 Java 检测",
    icon: JavaIcon,
  },
];

export function SettingsPage({ controller }: { controller: LauncherController }) {
  const {
    tauriRuntime,
    settings,
    updateSettings,
    activeInstance,
    status,
    appVersion,
    updateInfo,
    updateStatus,
    updateMessage,
    checkUpdates,
    installUpdate,
    handleInstallJava,
    busy,
    phase,
    instanceBusy,
    javaInstallProgress,
    javaInstallError,
    systemMemory,
    setCurseForgeConfigured,
  } = controller;

  const [group, setGroup] = useViewState<SettingsGroup>("settings.group", "appearance");
  const [source, setSource] = useState<GameSource>("auto");
  const [sourceBusy, setSourceBusy] = useState(tauriRuntime);
  const [sourceError, setSourceError] = useState("");
  useEffect(() => {
    if (!tauriRuntime) return;
    let active = true;
    getGameSource()
      .then((saved) => { if (active) setSource(saved); })
      .catch((error) => { if (active) setSourceError(errorMessage(error)); })
      .finally(() => { if (active) setSourceBusy(false); });
    return () => { active = false; };
  }, [tauriRuntime]);

  async function changeSource(next: GameSource) {
    setSourceBusy(true);
    setSourceError("");
    try {
      await setGameSource(next);
      setSource(next);
    } catch (error) {
      setSourceError(errorMessage(error));
    } finally {
      setSourceBusy(false);
    }
  }
  const [curseforgeKey, setCurseforgeKey] = useState("");
  const [curseforgeBusy, setCurseforgeBusy] = useState<"save" | "clear" | null>(
    null,
  );
  const [curseforgeMessage, setCurseforgeMessage] = useState<string | null>(
    null,
  );
  const [curseforgeError, setCurseforgeError] = useState<string | null>(null);
  const [leave, setLeave] = useState<(() => void) | null>(null);
  const [clearKey, setClearKey] = useState(false);
  useEffect(() => {
    if (!curseforgeKey && !curseforgeBusy) { setLeave(null); return; }
    function protect(event: Event) {
      event.preventDefault();
      setGroup("curseforge");
      setLeave(() => (event as CustomEvent<() => void>).detail);
      document.querySelector(".app-main")?.scrollTo(0, 0);
    }
    window.addEventListener("moss:leave", protect);
    return () => window.removeEventListener("moss:leave", protect);
  }, [curseforgeKey, curseforgeBusy, setGroup]);

  const curseforgeConfigured = status?.curseforgeKeyConfigured ?? false;
  const javaInstallLocked = busy !== null || instanceBusy || phase !== "idle";
  const effectiveMemoryMb = resolveMemoryMb(
    settings,
    systemMemory?.totalMb,
    systemMemory?.availableMb,
  );

  const handleSaveCurseForgeKey = async () => {
    if (curseforgeBusy || !curseforgeKey.trim()) {
      return;
    }

    setCurseforgeBusy("save");
    setCurseforgeMessage(null);
    setCurseforgeError(null);
    try {
      const next = await setCurseForgeApiKey(curseforgeKey.trim());
      setCurseforgeKey("");
      setCurseforgeMessage("API key 已保存到 Windows 凭据管理器");
      setCurseForgeConfigured(next.configured);
    } catch (reason) {
      setCurseforgeError(errorMessage(reason));
    } finally {
      setCurseforgeBusy(null);
    }
  };

  const handleClearCurseForgeKey = async () => {
    if (curseforgeBusy || !curseforgeConfigured) {
      return;
    }

    setCurseforgeBusy("clear");
    setCurseforgeMessage(null);
    setCurseforgeError(null);
    try {
      const next = await clearCurseForgeApiKey();
      setCurseforgeMessage("已删除保存的 CurseForge API key");
      setCurseForgeConfigured(next.configured);
    } catch (reason) {
      setCurseforgeError(errorMessage(reason));
    } finally {
      setCurseforgeBusy(null);
    }
  };

  const activeGroup = GROUPS.find((item) => item.id === group) ?? GROUPS[0];

  return (
    <div className="page page-settings">
      <PageHeader
        kicker="SETTINGS"
        title="设置"
        description="外观和游戏默认值自动保存。服务器地址与 API key 需要单独保存。"
      />

      {!controller.settingsSaved && <Notice tone="warning" title="本机保存失败">
        当前游戏默认值只在本次运行中有效。请检查本地存储空间，调整设置后将重新尝试保存。
      </Notice>}
      <div className="settings-layout">
        <nav className="settings-nav" aria-label="设置分组">
          <ul>
            {GROUPS.map((item) => {
              const Icon = item.icon;
              return (
                <li key={item.id}>
                  <button
                    className={`settings-nav-item${
                      group === item.id ? " is-active" : ""
                    }`}
                    type="button"
                    aria-label={item.label}
                    aria-current={group === item.id ? "true" : undefined}
                    onClick={event => {
                      setGroup(item.id);
                      event.currentTarget.closest("main")?.scrollTo(0, 0);
                    }}
                  >
                    <span className="settings-nav-icon">
                      <Icon />
                    </span>
                    <span className="settings-nav-copy">
                      <strong>{item.label}</strong>
                      {item.id === "curseforge" && curseforgeKey && <span title="密钥未保存"> ·</span>}
                      <small>{item.description}</small>
                    </span>
                  </button>
                </li>
              );
            })}
          </ul>
        </nav>

        <div className="settings-panel" key={group}>
          <SectionCard
            title={activeGroup.label}
            description={activeGroup.description}
            icon={<activeGroup.icon />}
          >
            {group === "appearance" && <AppearanceSettings />}
            {group === "server" && <ServerBinding controller={controller} />}

            {group === "preferences" ? (
              <div className="settings-section">
                <LaunchDisplayFields value={settings} onChange={updateSettings} />
                <Field label="游戏运行时轻量模式" hint="对所有实例生效。收起首页海报，暂停内存和服务器状态轮询。联机与游戏监控继续运行。">
                  <select aria-label="游戏运行时轻量模式" value={settings.lightweight ? "on" : "off"}
                    onChange={event => updateSettings({ lightweight: event.target.value === "on" })}>
                    <option value="on">自动启用</option>
                    <option value="off">关闭</option>
                  </select>
                </Field>
                <Field
                  label="Minecraft 显示语言"
                  hint="启动时同步到当前实例的 options.txt"
                >
                  <select
                    value={settings.language}
                    onChange={(event) => {
                      if (isGameLanguage(event.target.value)) {
                        updateSettings({ language: event.target.value });
                      }
                    }}
                  >
                    {GAME_LANGUAGE_OPTIONS.map((option) => (
                      <option key={option.value} value={option.value}>
                        {option.label}
                      </option>
                    ))}
                  </select>
                </Field>

                <Field
                  label="鼠标灵敏度"
                  hint={`当前 ${Math.round(settings.mouseSensitivity * 100)}%`}
                >
                  <input
                    className="range"
                    type="range"
                    min={0}
                    max={100}
                    step={1}
                    value={Math.round(settings.mouseSensitivity * 100)}
                    aria-valuetext={`${Math.round(settings.mouseSensitivity * 100)}%`}
                    onChange={(event) =>
                      updateSettings({
                        mouseSensitivity: Number(event.target.value) / 100,
                      })
                    }
                  />
                </Field>

                <Field
                  label="主音量"
                  hint={`当前 ${Math.round(settings.masterVolume * 100)}%`}
                >
                  <input
                    className="range"
                    type="range"
                    min={0}
                    max={100}
                    step={1}
                    value={Math.round(settings.masterVolume * 100)}
                    aria-valuetext={`${Math.round(settings.masterVolume * 100)}%`}
                    onChange={(event) =>
                      updateSettings({
                        masterVolume: Number(event.target.value) / 100,
                      })
                    }
                  />
                </Field>

                <p className="muted-note">
                  这里只更改默认值。单独设置过的实例会优先使用自己的偏好。
                </p>
              </div>
            ) : null}

            {group === "curseforge" ? (
              <div className="settings-section">
                {leave && <div className="discard-strip" role="alert">
                  <span>{curseforgeBusy ? "正在处理密钥，请稍候" : "输入的 API key 尚未保存"}</span>
                  {!curseforgeBusy && <button type="button" className="text-button text-button-danger" onClick={leave}>放弃并离开</button>}
                  <button type="button" className="button" onClick={() => setLeave(null)}>留在此页</button>
                </div>}
                <Field
                  label="Minecraft 下载源"
                  hint="自动模式根据耗时、速度与成功率分配官方源和 BMCLAPI 的下载请求。支持的文件可换源续传，完成后仍会校验完整文件。仅官方模式关闭镜像回退。"
                >
                  <select
                    value={source}
                    disabled={!tauriRuntime || sourceBusy}
                    onChange={(event) => void changeSource(event.target.value as GameSource)}
                  >
                    <option value="auto">自动选择（推荐）</option>
                    <option value="bmclapi">国内镜像优先 · BMCLAPI（失败时使用官方源）</option>
                    <option value="official">仅使用官方源</option>
                  </select>
                </Field>
                {sourceError && <Notice tone="danger" title="下载源设置失败">{sourceError}</Notice>}
                <div className="settings-status-row">
                  <StatusBadge
                    tone={curseforgeConfigured ? "success" : "warning"}
                    label={
                      curseforgeConfigured
                        ? "CurseForge 已配置"
                        : "CurseForge 未配置"
                    }
                  />
                </div>

                <Field
                  label="CurseForge API key"
                  hint="仅用于通过 CurseForge 官方 API 解析文件，保存在 Windows 凭据管理器，不会写入实例或设置文件。也可以设置环境变量 MOSSBRIDGE_CURSEFORGE_API_KEY。"
                >
                  <div className="secret-row">
                    <input
                      type="password"
                      value={curseforgeKey}
                      maxLength={256}
                      autoComplete="off"
                      spellCheck={false}
                      placeholder={
                        curseforgeConfigured
                          ? "已安全保存，输入新值可替换"
                          : "粘贴个人 CurseForge API key"
                      }
                      disabled={curseforgeBusy !== null}
                      onChange={(event) => {
                        setLeave(null);
                        setCurseforgeKey(event.target.value);
                        setCurseforgeMessage(null);
                        setCurseforgeError(null);
                        setClearKey(false);
                      }}
                      onKeyDown={(event) => {
                        if (event.key === "Enter") {
                          event.preventDefault();
                          void handleSaveCurseForgeKey();
                        }
                      }}
                    />
                    <button
                      className="button button-secondary"
                      type="button"
                      disabled={
                        curseforgeBusy !== null || !curseforgeKey.trim()
                      }
                      onClick={() => void handleSaveCurseForgeKey()}
                    >
                      {curseforgeBusy === "save" ? <Spinner /> : null}
                      保存
                    </button>
                    <button
                      className="text-button"
                      type="button"
                      disabled={
                        curseforgeBusy !== null || !curseforgeConfigured
                      }
                      onClick={() => setClearKey(true)}
                    >
                      {curseforgeBusy === "clear" ? "清除中" : "清除"}
                    </button>
                  </div>
                </Field>

                {clearKey && <div className="discard-strip" role="alert">
                  <span>从 Windows 凭据管理器移除已保存的密钥？</span>
                  <button type="button" className="button" onClick={() => setClearKey(false)}>取消</button>
                  <button type="button" className="text-button text-button-danger"
                    onClick={() => { setClearKey(false); void handleClearCurseForgeKey(); }}>确认清除</button>
                </div>}
                {curseforgeMessage ? (
                  <Notice tone="success" title="已保存">
                    {curseforgeMessage}
                  </Notice>
                ) : null}
                {curseforgeError ? (
                  <Notice tone="danger" title="操作失败">
                    {curseforgeError}
                  </Notice>
                ) : null}
              </div>
            ) : null}

            {group === "update" ? (
              <div className="settings-section">
                <div className="settings-status-row">
                  <StatusBadge
                    tone={
                      updateInfo
                        ? "warning"
                        : updateStatus === "current"
                          ? "success"
                          : updateStatus === "error"
                            ? "danger"
                            : "neutral"
                    }
                    label={
                      updateInfo
                        ? `发现新版本 ${updateInfo.version}`
                        : updateStatus === "current"
                          ? "已是最新版本"
                          : updateStatus === "checking"
                            ? "检查中"
                            : updateStatus === "error"
                              ? "检查失败"
                              : "自动检查已开启"
                    }
                  />
                  <span className="muted-note">当前版本 v{appVersion}</span>
                </div>

                <p className="muted-note">
                  更新从 GitHub Releases 下载并校验签名，不会影响实例、账户和游戏文件。
                </p>

                <div className="section-actions">
                  <button
                    className="button button-secondary"
                    type="button"
                    disabled={
                      !tauriRuntime ||
                      updateStatus === "checking" ||
                      updateStatus === "installing"
                    }
                    onClick={() =>
                      void (updateInfo && updateStatus !== "error" ? installUpdate() : checkUpdates(true))
                    }
                  >
                    {updateStatus === "checking" ? <Spinner /> : null}
                    {updateStatus === "installing"
                      ? "正在更新"
                      : updateInfo && updateStatus !== "error"
                        ? "安装更新"
                        : updateStatus === "checking"
                          ? "检查中"
                          : "检查更新"}
                  </button>
                </div>

                {updateMessage ? (
                  <Notice
                    tone={updateStatus === "error" ? "danger" : "info"}
                    title={updateStatus === "error" ? "更新失败" : "更新状态"}
                  >
                    {updateMessage}
                  </Notice>
                ) : null}
              </div>
            ) : null}

            {group === "memory" ? (
              <div className="settings-section">
                <div className="memory-setting">
                  <div className="memory-setting-head">
                    <div>
                      <strong>内存分配</strong>
                      <span>自动模式会根据设备内存选择，手动模式使用固定值。</span>
                    </div>
                    <div className="memory-mode" role="group" aria-label="内存分配模式">
                      <button
                        className={
                          settings.memoryMode === "auto" ? "is-active" : ""
                        }
                        type="button"
                        aria-pressed={settings.memoryMode === "auto"}
                        onClick={() => updateSettings({ memoryMode: "auto" })}
                      >
                        自动
                      </button>
                      <button
                        className={
                          settings.memoryMode === "manual" ? "is-active" : ""
                        }
                        type="button"
                        aria-pressed={settings.memoryMode === "manual"}
                        onClick={() => updateSettings({ memoryMode: "manual" })}
                      >
                        手动
                      </button>
                    </div>
                  </div>

                  <MemorySummary system={systemMemory} allocated={effectiveMemoryMb} preview={!tauriRuntime} />
                  {settings.memoryMode === "manual" && (
                    <>
                      <Field
                        label="手动内存"
                        hint={`当前 ${formatMemoryMb(effectiveMemoryMb)} · 启动时自动限制在 512 MB – 16 GB`}
                      >
                        <input
                          className="range"
                          type="range"
                          min={512}
                          max={16384}
                          step={512}
                          value={settings.memoryMb}
                          aria-valuetext={formatMemoryMb(settings.memoryMb)}
                          onChange={(event) =>
                            updateSettings({
                              memoryMb: Number(event.target.value),
                            })
                          }
                        />
                      </Field>
                      <div className="range-labels" aria-hidden="true">
                        <span>512 MB</span>
                        <span>上限 16 GB</span>
                      </div>
                    </>
                  )}
                </div>
              </div>
            ) : null}

            {group === "environment" ? (
              <div className="settings-section">
                <KeyValueList
                  items={[
                    {
                      label: "实例目录",
                      value: activeInstance?.gameRoot ?? status?.dataRoot ?? "尚未就绪",
                      title: activeInstance?.gameRoot ?? status?.dataRoot,
                    },
                    {
                      label: "共享文件",
                      value: status?.installRoot ?? "尚未就绪",
                      title: status?.installRoot,
                    },
                    {
                      label: "Java",
                      value:
                        status?.javaPath ??
                        (status?.javaRequiredMajor
                          ? `未检测到可用的 Java ${status.javaRequiredMajor}`
                          : "Java 要求未确认"),
                      title: status?.javaPath ?? undefined,
                    },
                    {
                      label: "游戏版本",
                      value: status?.gameVersion ?? "尚未就绪",
                    },
                  ]}
                />

                {tauriRuntime && activeInstance && <JavaPicker key={activeInstance.id}
                  instance={activeInstance} locked={controller.derived.instanceActionsLocked}
                  onApply={controller.setInstanceJava} />}
                {status && !status.javaPath ? (
                  <div className="java-install">
                    <p>
                      {status.javaRequiredMajor
                        ? status.javaInstallSupported
                          ? `安装器会下载与目标 Java ${status.javaRequiredMajor} 匹配的 Temurin JRE，并在解压后校验 SHA-256。`
                          : "自动安装当前仅支持 Windows x64；请手动配置匹配的 JAVA_HOME 或 MOSSBRIDGE_JAVA。"
                        : "无法读取目标 Java 要求；请检查版本元数据或手动配置兼容的 Java。"}
                    </p>
                    {status.javaInstallSupported && status.javaRequiredMajor ? (
                      <button
                        className="button button-secondary"
                        type="button"
                        disabled={javaInstallLocked}
                        onClick={() =>
                          void handleInstallJava(
                            status.javaRequiredMajor ?? undefined,
                          )
                        }
                      >
                        {busy === "installingJava" ? (
                          <>
                            <Spinner />
                            正在安装 Java{" "}
                            {javaInstallProgress?.major ??
                              status.javaRequiredMajor}
                          </>
                        ) : (
                          `下载便携 Java ${status.javaRequiredMajor}`
                        )}
                      </button>
                    ) : null}
                    {busy === "installingJava" ? (
                      <JavaInstallProgressView progress={javaInstallProgress} />
                    ) : null}
                    {javaInstallError ? (
                      <Notice tone="danger" title="安装失败">
                        {javaInstallError}
                      </Notice>
                    ) : null}
                  </div>
                ) : null}

                {status?.javaPath ? (
                  <Notice tone="success" title="Java 已就绪">
                    {status.javaVersion ? `Java ${status.javaVersion}` : "已检测到 Java"}
                    {" · "}
                    {status.javaPath}
                  </Notice>
                ) : null}

                <div className="env-foot">
                  <span className="env-foot-item">
                    <FolderIcon />
                    {status?.dataRoot ?? "尚未就绪"}
                  </span>
                </div>
              </div>
            ) : null}
          </SectionCard>
        </div>
      </div>
    </div>
  );
}
