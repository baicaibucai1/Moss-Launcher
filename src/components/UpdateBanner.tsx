import type { Update } from "@tauri-apps/plugin-updater";
import type { UpdateStatus } from "../types";
import { DownloadIcon, RefreshIcon } from "./Icons";
import { Notice, StatusBadge } from "./Primitives";
import { Spinner } from "./Icons";

export function UpdateBanner({
  update,
  status,
  message,
  onInstall,
  onDismiss,
}: {
  update: Update | null;
  status: UpdateStatus;
  message: string | null;
  onInstall: () => void;
  onDismiss: () => void;
}) {
  if (!update) {
    return null;
  }

  const installing = status === "installing";

  return (
    <Notice
      tone={status === "error" ? "danger" : "info"}
      title={`Moss 启动器 ${update.version} 已发布`}
      role="status"
      action={
        <div className="banner-actions">
          <button
            className="button button-primary"
            type="button"
            disabled={installing || status === "checking"}
            onClick={onInstall}
          >
            {installing ? (
              <>
                <Spinner />
                正在更新
              </>
            ) : (
              <>
                <DownloadIcon />
                立即更新
              </>
            )}
          </button>
          <button
            className="text-button"
            type="button"
            disabled={installing}
            onClick={onDismiss}
          >
            稍后
          </button>
        </div>
      }
    >
      {installing
        ? (message ?? "正在下载并安装更新…")
        : status === "error"
          ? (message ?? "更新失败，请稍后重试")
          : (message ?? "安装后会保留实例、账户和游戏文件。")}
      {status === "checking" ? (
        <span className="banner-status">
          <RefreshIcon />
          正在检查更新
        </span>
      ) : null}
      <StatusBadge tone="warning" label={`v${update.version}`} />
    </Notice>
  );
}
