import type { MouseEvent } from "react";
import { getCurrentWindow } from "@tauri-apps/api/window";
import type { LauncherController } from "../hooks/useLauncherState";
import type { PageId } from "../types";
import { Brand } from "./Brand";
import { DownloadIcon, GearIcon, HomeIcon, LayersIcon, PlayersIcon } from "./Icons";
import type { AccountBook } from "../hooks/useAccounts";
import { SkinFace } from "./SkinPreview";
import { UserIcon } from "./Icons";
import { WindowControls } from "./WindowControls";

const navigation = [
  { id: "instances", label: "实例列表", icon: LayersIcon },
  { id: "friends", label: "好友联机", icon: PlayersIcon },
  { id: "activity", label: "下载与任务", icon: DownloadIcon },
  { id: "settings", label: "设置", icon: GearIcon },
] as const;

export function LauncherHeader({ controller, accountBook, page, onNavigate }: {
  controller: LauncherController;
  accountBook: AccountBook;
  page: PageId;
  onNavigate: (page: PageId) => void;
}) {
  const { tauriRuntime, activeTaskCount, updateInfo } = controller;
  const { current, skinFor } = accountBook;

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
        <button className="home-link" type="button" onClick={() => onNavigate("overview")}
          aria-label="Moss 启动器首页" title="返回首页" aria-current={page === "overview" ? "page" : undefined}>
          <Brand />
        </button>
        <nav className="top-nav" aria-label="主导航">
          {page !== "overview" && (
            <button type="button" className="nav-item" title="首页" aria-label="首页" onClick={() => onNavigate("overview")}>
              <HomeIcon />
            </button>
          )}
          {navigation.map(({ id, label, icon: Icon }) => (
            <button className="nav-item" key={id} type="button" aria-label={label} title={label}
              aria-current={page === id ? "page" : undefined} onClick={() => onNavigate(id)}>
              <Icon />
              {(id === "instances" || id === "friends") && <span className="nav-label">{label}</span>}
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
