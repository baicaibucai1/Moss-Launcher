import { lazy, Suspense, useEffect, useLayoutEffect, useRef, useState } from "react";
import { useLauncherState } from "./hooks/useLauncherState";
import { useAccounts } from "./hooks/useAccounts";
import { loadLoadingMessages } from "./launcher-config";
import { LauncherHeader } from "./components/Shell";
import { BootScreen } from "./components/BootScreen";
import { DeviceCodeDialog } from "./components/DeviceCodeDialog";
import { UpdateBanner } from "./components/UpdateBanner";
import { OverviewPage } from "./pages/OverviewPage";
import { Spinner } from "./components/Icons";
import type { PageId } from "./types";
import { BOOT_MIN_DURATION_MS } from "./launcher-config";

const CrashDialog = lazy(() => import("./components/CrashDialog").then(m => ({ default: m.CrashDialog })));
const InstancesPage = lazy(() => import("./pages/InstancesPage").then(m => ({ default: m.InstancesPage })));
const ActivityPage = lazy(() => import("./pages/ActivityPage").then(m => ({ default: m.ActivityPage })));
const SettingsPage = lazy(() => import("./pages/SettingsPage").then(m => ({ default: m.SettingsPage })));
const AccountPage = lazy(() => import("./pages/AccountPage").then(m => ({ default: m.AccountPage })));
const FriendsPage = lazy(() => import("./pages/FriendsPage").then(m => ({ default: m.FriendsPage })));

export default function App() {
  const controller = useLauncherState();
  const accountBook = useAccounts(controller);
  const [page, setPage] = useState<PageId>(() => location.hash === "#account" ? "account" : "overview");
  const [bootReady, setBootReady] = useState(false);
  const [bootMounted, setBootMounted] = useState(true);
  const bootStartedAt = useRef(performance.now());
  const [loadingMessages] = useState(loadLoadingMessages);
  const mainRef = useRef<HTMLElement>(null);

  const {
    statusSettled,
    busy,
  } = controller;

  useEffect(() => {
    if (!statusSettled) {
      return;
    }

    let cancelled = false;
    const completeBoot = async () => {
      const elapsed = performance.now() - bootStartedAt.current;
      const remaining = window.matchMedia("(prefers-reduced-motion: reduce)").matches
        ? 0 : Math.max(0, BOOT_MIN_DURATION_MS - elapsed);
      if (remaining > 0) {
        await new Promise((resolve) => window.setTimeout(resolve, remaining));
      }
      try {
        await document.fonts?.ready;
      } catch {
        // Font readiness is best effort.
      }
      if (!cancelled) {
        setBootReady(true);
      }
    };
    void completeBoot();

    return () => {
      cancelled = true;
    };
  }, [statusSettled]);

  useEffect(() => {
    const timer = window.setTimeout(() => setBootReady(true), 5_000);
    return () => window.clearTimeout(timer);
  }, []);

  useEffect(() => {
    if (!bootReady) {
      return;
    }
    const timer = window.setTimeout(() => setBootMounted(false), 280);
    return () => window.clearTimeout(timer);
  }, [bootReady]);

  useLayoutEffect(() => {
    mainRef.current?.scrollTo({ top: 0 });
  }, [page]);

  const handleNavigate = (next: PageId) => {
    if (!controller.tauriRuntime) {
      const url = new URL(location.href);
      url.hash = next === "account" ? "account" : "";
      history.replaceState(history.state, "", url);
    }
    setPage(next);
  };

  return (
    <div
      className={`app-shell${bootReady ? "" : " app-booting"}`}
      aria-busy={!bootReady || busy !== null}
    >
      <div className="app-body">
        <LauncherHeader controller={controller} accountBook={accountBook} page={page} onNavigate={handleNavigate} />
        <main className={`app-main${page === "overview" ? " is-home" : page === "account" ? " is-accounts" : ""}`} ref={mainRef} aria-busy={busy !== null}>
          {controller.updateInfo && !controller.updateDismissed ? (
            <UpdateBanner
              update={controller.updateInfo}
              status={controller.updateStatus}
              message={controller.updateMessage}
              onInstall={() => void controller.installUpdate()}
              onDismiss={controller.dismissUpdate}
            />
          ) : null}

          <div className="page-transition" key={page}>
            {page === "overview" ? (
              <OverviewPage book={accountBook} controller={controller} onNavigate={handleNavigate} />
            ) : null}
            <Suspense fallback={<div className="loading-state" role="status"><Spinner /> 正在加载页面…</div>}>
              {page === "account" ? (
                <AccountPage controller={controller} book={accountBook} />
              ) : null}
              {page === "friends" && <FriendsPage controller={controller} onNavigate={handleNavigate} />}
              {page === "instances" ? (
                <InstancesPage accountId={accountBook.current?.id} controller={controller} onNavigate={handleNavigate} />
              ) : null}
              {page === "activity" ? <ActivityPage controller={controller} /> : null}
              {page === "settings" ? <SettingsPage controller={controller} /> : null}
            </Suspense>
          </div>

          {page !== "overview" && (
            <footer className="app-footer">
              {page === "account" && !controller.tauriRuntime && "Web 预览 · 含示例账户 · "}
              Moss 启动器 {controller.appVersion} · Minecraft 是 Mojang Studios 的商标，本项目与其无隶属关系。
            </footer>
          )}
        </main>
      </div>

      <DeviceCodeDialog
        prompt={controller.devicePrompt}
        onClose={controller.dismissDevicePrompt}
      />

      {controller.gameCrash && (
        <Suspense fallback={<div role="status">正在加载崩溃报告…</div>}>
          <CrashDialog
            key={controller.gameCrash.startedAt}
            name={controller.gameCrash.instanceName}
            instance={controller.instanceList?.instances.find(i => i.id === controller.gameCrash?.instanceId)}
            report={controller.gameCrash.crash}
            code={controller.gameCrash.code}
            onClose={controller.dismissCrash}
          />
        </Suspense>
      )}

      {bootMounted ? (
        <BootScreen
          messages={loadingMessages}
          settled={statusSettled}
          leaving={bootReady}
        />
      ) : null}
    </div>
  );
}
