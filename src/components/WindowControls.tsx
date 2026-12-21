import { getCurrentWindow } from "@tauri-apps/api/window";

type WindowAction = "minimize" | "maximize" | "close";

export function WindowControls({ enabled }: { enabled: boolean }) {
  const handleWindowAction = async (action: WindowAction) => {
    if (!enabled) {
      return;
    }

    const appWindow = getCurrentWindow();
    try {
      if (action === "minimize") {
        await appWindow.minimize();
      } else if (action === "maximize") {
        await appWindow.toggleMaximize();
      } else {
        await appWindow.close();
      }
    } catch (reason) {
      console.error("窗口操作失败", reason);
    }
  };

  return (
    <div className="window-controls" data-tauri-drag-region="false" role="group" aria-label="窗口控制">
      <button
        className="window-control"
        type="button"
        aria-label="最小化"
        title="最小化"
        disabled={!enabled}
        onClick={() => void handleWindowAction("minimize")}
      >
        <svg viewBox="0 0 12 12" aria-hidden="true">
          <path d="M2 6h8" />
        </svg>
      </button>
      <button
        className="window-control"
        type="button"
        aria-label="最大化或还原"
        title="最大化或还原"
        disabled={!enabled}
        onClick={() => void handleWindowAction("maximize")}
      >
        <svg viewBox="0 0 12 12" aria-hidden="true">
          <rect x="2.5" y="2.5" width="7" height="7" rx=".5" />
        </svg>
      </button>
      <button
        className="window-control window-control-close"
        type="button"
        aria-label="关闭"
        title="关闭"
        disabled={!enabled}
        onClick={() => void handleWindowAction("close")}
      >
        <svg viewBox="0 0 12 12" aria-hidden="true">
          <path d="m2.2 2.2 7.6 7.6M9.8 2.2 2.2 9.8" />
        </svg>
      </button>
    </div>
  );
}
