import type { MouseEvent } from "react";
import { getCurrentWindow } from "@tauri-apps/api/window";
import type { LauncherController } from "../hooks/useLauncherState";
import type { PageId } from "../types";
import { Brand } from "./Brand";
import { ChevronRightIcon, DownloadIcon, GearIcon, HomeIcon, LayersIcon, PlayersIcon } from "./Icons";
import { pageTitles, type SettingsGroup } from "../hooks/useWorkspace";
import { taskPhaseLabel, taskProgress } from "../lib/tasks";
import type { AccountBook } from "../hooks/useAccounts";
import { SkinFace } from "./SkinPreview";
import { UserIcon } from "./Icons";
import { WindowControls } from "./WindowControls";

const navigation = [
  { id: "overview", label: "首页", icon: HomeIcon },
  { id: "instances", label: "实例列表", icon: LayersIcon },
  { id: "friends", label: "好友联机", icon: PlayersIcon },
  { id: "activity", label: "下载与任务", icon: DownloadIcon },
  { id: "settings", label: "设置", icon: GearIcon },
] as const;

export function LauncherHeader({ controller, accountBook, page, onNavigate, previous, next }: {
  controller: LauncherController;
  accountBook: AccountBook;
  page: PageId;
  previous?: PageId;
  next?: PageId;
  onNavigate: (page: PageId | number, group?: SettingsGroup) => void;
}) {
  const { tauriRuntime, activeTaskCount, updateInfo } = controller;
  const { current, skinFor } = accountBook;
  const progress = controller.activeTask ? taskProgress(controller.activeTask).value : null;
  const taskHint = controller.activeTask
    ? taskPhaseLabel(controller.activeTask.phase) + (progress == null ? "" : " · " + Math.floor(progress) + "%")
    : "";

  function drag(event: MouseEvent<HTMLElement>) {
    if (!tauriRuntime || event.button !== 0 ||
      (event.target instanceof Element && event.target.closest("button, [data-no-drag-region]"))) return;
    event.preventDefault();
    const window = getCurrentWindow();
    if (event.detail === 2) void window.toggleMaximize();
    else void window.startDragging();
  }

  return (
    <header className="app-header" onMouseDown={drag}>
      {tauriRuntime && <WindowControls enabled />}
      <div className="header-content">
        <div className="workspace-start">
        <button className="home-link" type="button" onClick={() => onNavigate("overview")}
          aria-label="Moss 启动器首页" title="返回首页" aria-current={page === "overview" ? "page" : undefined}>
          <Brand />
        </button>
        <div className="workspace-history" role="group" aria-label="页面历史">
          <button type="button" aria-label="后退" title={previous ? "返回" + pageTitles[previous] + " (Alt + ←)" : "后退"}
            disabled={!previous} onClick={() => onNavigate(-1)}><ChevronRightIcon /></button>
          <button type="button" aria-label="前进" title={next ? "前往" + pageTitles[next] + " (Alt + →)" : "前进"}
            disabled={!next} onClick={() => onNavigate(1)}><ChevronRightIcon /></button>
        </div>
        </div>
        <nav className="top-nav" aria-label="主导航">
          {navigation.map(({ id, label, icon: Icon }) => (
            <button className="nav-item" key={id} type="button" aria-label={label}
              title={id === "activity" && taskHint ? taskHint : label}
              aria-current={page === id ? "page" : undefined} onClick={() => onNavigate(id)}>
              <Icon />
              <span className="nav-label">{id === "activity" ? "任务" : label}</span>
              {id === "activity" && progress != null && <span className="nav-progress" aria-hidden="true">{Math.floor(progress)}%</span>}
              {id === "activity" && activeTaskCount > 0 && <span className="nav-count">{activeTaskCount}</span>}
              {id === "settings" && updateInfo && <span className="nav-dot" title="有可用更新" />}
            </button>
          ))}
          <button className="nav-item account-link" type="button" onClick={() => onNavigate("account")}
            aria-label="账户" title={`账户 · ${current?.name ?? "未选择账户"}`} aria-current={page === "account" ? "page" : undefined}>
            {current ? <SkinFace skin={skinFor(current)} /> : <UserIcon />}
            <span className="player-name">{current?.name ?? "账户"}</span>
          </button>
        </nav>
      </div>
    </header>
  );
}
