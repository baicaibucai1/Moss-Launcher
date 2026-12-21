import { lazy, Suspense, useEffect, useRef, useState } from "react";
import { useLauncherState } from "./hooks/useLauncherState";
import { useAccounts } from "./hooks/useAccounts";
import { loadLoadingMessages } from "./launcher-config";
import { LauncherHeader } from "./components/Shell";
import { BootScreen } from "./components/BootScreen";
import { DeviceCodeDialog } from "./components/DeviceCodeDialog";
import { UpdateBanner } from "./components/UpdateBanner";
import { OverviewPage } from "./pages/OverviewPage";
import { Spinner } from "./components/Icons";
import { pageTitles, useNavigation, WorkspaceContext } from "./hooks/useWorkspace";
import { isTerminalTask, taskTitle } from "./lib/tasks";
import { BOOT_MIN_DURATION_MS } from "./launcher-config";

const CrashDialog = lazy(() => import("./components/CrashDialog").then(m => ({ default: m.CrashDialog })));
const ModDiagnosisDialog = lazy(() => import("./components/ModDiagnosisDialog"));
const InstancesPage = lazy(() => import("./pages/InstancesPage").then(m => ({ default: m.InstancesPage })));
const ActivityPage = lazy(() => import("./pages/ActivityPage").then(m => ({ default: m.ActivityPage })));
const SettingsPage = lazy(() => import("./pages/SettingsPage").then(m => ({ default: m.SettingsPage })));
const AccountPage = lazy(() => import("./pages/AccountPage").then(m => ({ default: m.AccountPage })));
const FriendsPage = lazy(() => import("./pages/FriendsPage").then(m => ({ default: m.FriendsPage })));

export default function App() {
  const controller = useLauncherState();
  const accountBook = useAccounts(controller);
  const { page, workspace, mainRef, navigate: handleNavigate, pickingForRoom, previous, next, feedback, dismiss } =
    useNavigation(!controller.tauriRuntime);
  const [bootReady, setBootReady] = useState(false);
  const [bootMounted, setBootMounted] = useState(true);
  const bootStartedAt = useRef(performance.now());
  const [loadingMessages] = useState(loadLoadingMessages);
  const observedTasks = useRef(new Set<string>());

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

  useEffect(() => {
    const running = observedTasks.current;
    const ended = controller.tasks.filter(task => running.has(task.id) && isTerminalTask(task));
    observedTasks.current = new Set(controller.tasks.filter(task => !isTerminalTask(task)).map(task => task.id));
    if (page === "activity" || !ended.length || !controller.tauriRuntime) return;
    const task = ended.find(item => item.status === "failed") ?? ended[0];
    const failed = task.status === "failed";
    const result = failed ? "失败" : task.status === "cancelled" ? "已取消" : "已完成";
    workspace.notify(taskTitle(task.kind) + result, failed ? "danger" : "info", "activity");
  }, [controller.tasks, controller.tauriRuntime, page, workspace]);

  return (
    <WorkspaceContext.Provider value={workspace}>
    <div
      className={`app-shell${bootReady ? "" : " app-booting"}`}
      aria-busy={!bootReady || busy !== null}
    >
      <div className="app-body">
        <LauncherHeader controller={controller} accountBook={accountBook} page={page} onNavigate={handleNavigate}
          previous={previous} next={next} />
        <main tabIndex={-1} aria-label={pageTitles[page]} className={`app-main${page === "overview" ? " is-home" : page === "account" ? " is-accounts" : ""}`} ref={mainRef} aria-busy={busy !== null}>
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
              {page === "friends" && <FriendsPage controller={controller}
                onNavigate={target => handleNavigate(target, undefined, target === "instances")} />}
              {page === "instances" ? (
                <InstancesPage accountId={accountBook.current?.id} controller={controller} onNavigate={handleNavigate}
                  onReturnToRoom={pickingForRoom && previous === "friends" ? () => handleNavigate(-1) : undefined} />
              ) : null}
              {page === "activity" ? <ActivityPage controller={controller} onNavigate={handleNavigate} /> : null}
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

      {feedback && <div className={"workspace-feedback is-" + feedback.tone} role={feedback.tone === "danger" ? "alert" : "status"}>
        <span>{feedback.text}</span>
        {feedback.page && feedback.page !== page && <button type="button" onClick={() => {
          if (feedback.page === "activity") workspace.values.set("tasks.filter", feedback.tone === "danger" ? "failed" : "all");
          handleNavigate(feedback.page!);
        }}>
          {feedback.page === "activity" ? "查看任务" : "前往" + pageTitles[feedback.page]}
        </button>}
        <button type="button" onClick={dismiss} aria-label="关闭提示">×</button>
      </div>}
      <DeviceCodeDialog
        prompt={controller.devicePrompt}
        onClose={controller.dismissDevicePrompt}
      />

      {controller.diagnosis && controller.activeInstance?.id === controller.diagnosis.instanceId && (
        <Suspense fallback={<div role="status">正在加载模组检查…</div>}>
          <ModDiagnosisDialog controller={controller} session={controller.diagnosis} instance={controller.activeInstance} />
        </Suspense>
      )}
      {controller.gameCrash && (
        <Suspense fallback={<div role="status">正在加载崩溃报告…</div>}>
          <CrashDialog
            key={controller.gameCrash.startedAt}
            name={controller.gameCrash.instanceName}
            instance={controller.instanceList?.instances.find(i => i.id === controller.gameCrash?.instanceId)}
            report={controller.gameCrash.crash}
            code={controller.gameCrash.code}
            trialFolder={controller.gameCrash.trialFolder}
            onDiagnose={controller.activeInstance?.id === controller.gameCrash.instanceId ? () => {
              controller.dismissCrash();
              void controller.inspectMods(controller.gameCrash?.crash);
            } : undefined}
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
    </WorkspaceContext.Provider>
  );
}
