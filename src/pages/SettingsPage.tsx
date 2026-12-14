import { useEffect, useState } from "react";
import {
  clearCurseForgeApiKey,
  getGameSource,
  setGameSource,
  type GameSource,
  setCurseForgeApiKey,
} from "../api";
import type { LauncherController } from "../hooks/useLauncherState";
import { errorMessage, formatMemoryMb } from "../lib/format";
import { GAME_LANGUAGE_OPTIONS } from "../types";
import {
  isGameLanguage,
  recommendedMemoryRangeMb,
  resolveMemoryMb,
} from "../lib/settings";
import {
  FolderIcon,
  GearIcon,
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

type SettingsGroup =
  | "server"
  | "preferences"
  | "curseforge"
  | "update"
  | "memory"
  | "environment";

const GROUPS: Array<{
  id: SettingsGroup;
  label: string;
  description: string;
  icon: typeof ServerIcon;
}> = [
  {
    id: "server",
    label: "服务器",
    description: "当前实例的服务器地址",
    icon: ServerIcon,
  },
  {
    id: "preferences",
    label: "游戏偏好",
    description: "语言、鼠标灵敏度与音量",
    icon: GearIcon,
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
    description: "分配给 Minecraft 的内存",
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
    handleUpdateInstanceServer,
    busy,
    phase,
    instanceBusy,
    javaInstallProgress,
    javaInstallError,
    systemMemory,
    setCurseForgeConfigured,
  } = controller;

  const [group, setGroup] = useState<SettingsGroup>("server");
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

  const curseforgeConfigured = status?.curseforgeKeyConfigured ?? false;
  const javaInstallLocked = busy !== null || instanceBusy || phase !== "idle";
  const memoryRange = recommendedMemoryRangeMb(
    systemMemory?.totalMb,
    systemMemory?.availableMb,
  );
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
        description="更改会自动保存，并在下次启动时生效。"
      />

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
                    onClick={() => setGroup(item.id)}
                  >
                    <span className="settings-nav-icon">
                      <Icon />
                    </span>
                    <span className="settings-nav-copy">
                      <strong>{item.label}</strong>
                      <small>{item.description}</small>
                    </span>
                  </button>
                </li>
              );
            })}
          </ul>
        </nav>

        <div className="settings-panel">
          <SectionCard
            title={activeGroup.label}
            description={activeGroup.description}
            icon={<activeGroup.icon />}
          >
            {group === "server" ? (
              <div className="settings-section">
                <Field
                  label="服务器地址"
                  hint="切换实例时会保留各自的服务器地址与游戏文件。"
                >
                  <input
                    type="text"
                    value={settings.server}
                    maxLength={255}
                    placeholder="play.example.com:25565"
                    autoComplete="off"
                    spellCheck={false}
                    onChange={(event) =>
                      updateSettings({ server: event.target.value })
                    }
                  />
                </Field>
                {activeInstance && settings.server.trim() ? (
                  <label className="checkbox">
                    <input
                      type="checkbox"
                      checked={activeInstance.autoJoin}
                      disabled={javaInstallLocked}
                      onChange={(event) =>
                        void handleUpdateInstanceServer(
                          activeInstance.id,
                          settings.server,
                          event.target.checked,
                        )
                      }
                    />
                    <span>启动后自动加入服务器；关闭后仅保留服务器绑定</span>
                  </label>
                ) : null}
                {activeInstance ? (
                  <Notice tone="info" title="仅影响当前实例">
                    当前实例「{activeInstance.name}」的地址会在停止输入后自动保存；
                    清空地址会同时关闭自动加入。
                  </Notice>
                ) : null}
              </div>
            ) : null}

            {group === "preferences" ? (
              <div className="settings-section">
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
                  这些偏好对所有实例统一生效；不会覆盖画面、按键等其他设置。
                </p>
              </div>
            ) : null}

            {group === "curseforge" ? (
              <div className="settings-section">
                <Field
                  label="Minecraft 下载源"
                  hint="用于版本清单、游戏本体、运行库和资源文件。自动模式优先使用官方源，失败时切换到国内镜像。加载器、Java 和模组仍使用各自的下载渠道。"
                >
                  <select
                    value={source}
                    disabled={!tauriRuntime || sourceBusy}
                    onChange={(event) => void changeSource(event.target.value as GameSource)}
                  >
                    <option value="auto">自动选择（推荐）</option>
                    <option value="bmclapi">国内镜像优先 · BMCLAPI（失败时使用官方源）</option>
                    <option value="official">仅使用官方源 · Mojang</option>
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
                      onChange={(event) => setCurseforgeKey(event.target.value)}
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
                      onClick={() => void handleClearCurseForgeKey()}
                    >
                      {curseforgeBusy === "clear" ? "清除中" : "清除"}
                    </button>
                  </div>
                </Field>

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
                      void (updateInfo ? installUpdate() : checkUpdates(true))
                    }
                  >
                    {updateStatus === "checking" ? <Spinner /> : null}
                    {updateStatus === "installing"
                      ? "正在更新"
                      : updateInfo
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

                  {settings.memoryMode === "auto" ? (
                    <>
                      <div className="memory-device">
                        <span>
                          <span>机器内存</span>
                          <strong>
                            {systemMemory
                              ? `${formatMemoryMb(systemMemory.availableMb)} 可用 / ${formatMemoryMb(systemMemory.totalMb)}`
                              : "正在读取"}
                          </strong>
                        </span>
                        <span>
                          <span>推荐范围</span>
                          <strong>
                            {formatMemoryMb(memoryRange.minMb)} –{" "}
                            {formatMemoryMb(memoryRange.maxMb)}
                          </strong>
                        </span>
                      </div>
                      <div className="memory-auto-note">
                        <span>当前自动分配</span>
                        <strong>{formatMemoryMb(effectiveMemoryMb)}</strong>
                      </div>
                    </>
                  ) : (
                    <>
                      <div className="memory-device">
                        <span>
                          <span>机器内存</span>
                          <strong>
                            {systemMemory
                              ? `${formatMemoryMb(systemMemory.availableMb)} 可用 / ${formatMemoryMb(systemMemory.totalMb)}`
                              : "正在读取"}
                          </strong>
                        </span>
                        <span>
                          <span>推荐范围</span>
                          <strong>
                            {formatMemoryMb(memoryRange.minMb)} –{" "}
                            {formatMemoryMb(memoryRange.maxMb)}
                          </strong>
                        </span>
                      </div>
                      <Field
                        label="手动内存"
                        hint={`当前 ${formatMemoryMb(effectiveMemoryMb)} · 启动时自动限制在 512 MB – 16 GB`}
                      >
                        <input
                          className="range"
                          type="range"
                          min={512}
                          max={8192}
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
                        <span>8 GB</span>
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
