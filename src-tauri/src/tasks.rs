use crate::{AppState, BusyGuard};
use launcher_core::{TaskContext, TaskHandle, TaskId, TaskRun, TaskSnapshot, classify_task_error};

pub(crate) fn is_background_query(kind: &str) -> bool {
    matches!(
        kind,
        "mod-recommendation"
            | "mod-install-resolve"
            | "mod-recommendation-preview"
            | "mod-batch-plan"
            | "mod-identify"
            | "mod-update-check"
            | "mod-version-list"
    )
}

pub(crate) struct AppTask {
    // Drop the run before releasing the exclusive guard, including on panic.
    run: Option<TaskRun>,
    busy: Option<BusyGuard>,
}

impl AppTask {
    pub(crate) fn begin(state: &AppState, kind: &str) -> Result<Self, String> {
        let busy = if is_background_query(kind) {
            None
        } else {
            Some(BusyGuard::acquire(state).ok_or("已有任务正在进行，请等待当前操作结束")?)
        };
        // Register under the exit gate so cancel_all cannot miss a new query.
        let _gate = state
            .busy_guard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state
            .exit_requested
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Err("启动器正在退出".to_string());
        }
        Ok(Self {
            run: Some(state.tasks.start(kind)),
            busy,
        })
    }

    pub(crate) fn id(&self) -> TaskId {
        self.handle().id().clone()
    }

    pub(crate) fn handle(&self) -> TaskHandle {
        self.run
            .as_ref()
            .expect("settled task cannot expose a handle")
            .task()
            .clone()
    }

    pub(crate) fn context(&self) -> TaskContext {
        self.run
            .as_ref()
            .expect("settled task cannot expose a context")
            .context()
    }

    // A successful launch finishes its progress task, but Minecraft still
    // owns the instance until the process watcher observes its exit.
    pub(crate) fn take_launch_guard(&mut self) -> BusyGuard {
        self.busy.take().expect("launch must hold the writer guard")
    }

    pub(crate) fn complete(mut self) -> TaskSnapshot {
        let handle = self.handle();
        if let Some(run) = self.run.take() {
            run.complete();
        }
        handle.snapshot()
    }

    pub(crate) fn cancel(mut self) -> TaskSnapshot {
        let handle = self.handle();
        if let Some(run) = self.run.take() {
            run.cancelled();
        }
        handle.snapshot()
    }

    pub(crate) fn fail_from_error(mut self, error: &anyhow::Error) -> TaskSnapshot {
        let code = classify_task_error(error);
        let message = format!("{error:#}");
        let handle = self.handle();
        if let Some(run) = self.run.take() {
            run.fail(code, message);
        }
        handle.snapshot()
    }
}

#[cfg(test)]
mod tests {
    use super::AppTask;
    use crate::instances::{DEFAULT_SERVER_ADDRESS, InstanceManager};
    use crate::{ActiveLaunch, AppState, try_mark_busy};
    use launcher_core::{ServerAccountStore, TaskErrorCode, TaskStatus};
    use std::fs;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn test_state(label: &str) -> (AppState, PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "mossbridge-app-task-{label}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let install_root = root.join("minecraft");
        fs::create_dir_all(&install_root).unwrap();
        let manager = InstanceManager::load(install_root.clone(), DEFAULT_SERVER_ADDRESS).unwrap();
        let accounts = ServerAccountStore::load(root.join("server-accounts.json")).unwrap();
        let state = AppState::new(install_root, root.join("java"), manager, accounts);
        (state, root)
    }

    #[test]
    fn launch_transfers_exclusive_access_only_on_success() {
        let (state, root) = test_state("launch-guard");
        let cancelled = AppTask::begin(&state, "game-launch").unwrap();
        state.tasks.cancel(&cancelled.id());
        assert!(cancelled.context().check_cancelled().is_err());
        cancelled.cancel();
        let mut launch = AppTask::begin(&state, "game-launch").unwrap();
        let guard = launch.take_launch_guard();
        launch.complete();
        assert!(!state.tasks.has_active_tasks());
        assert!(AppTask::begin(&state, "game-install").is_err());
        drop(guard);
        AppTask::begin(&state, "game-install").unwrap().complete();
        drop(state);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn mod_queries_never_acquire_or_release_the_writer_guard() {
        let (state, root) = test_state("background");
        let query = AppTask::begin(&state, "mod-recommendation").unwrap();
        let writer = AppTask::begin(&state, "modrinth-install").unwrap();
        let other = AppTask::begin(&state, "mod-batch-plan").unwrap();
        query.complete();
        drop(other);
        assert!(AppTask::begin(&state, "game-install").is_err());
        writer.complete();
        let pending = AppTask::begin(&state, "mod-update-check").unwrap();
        assert!(state.tasks.has_active_tasks());
        state.tasks.cancel_all();
        assert!(pending.context().cancel_token().is_cancelled());
        pending.cancel();
        assert!(!state.tasks.has_active_tasks());
        state
            .exit_requested
            .store(true, std::sync::atomic::Ordering::Release);
        assert!(AppTask::begin(&state, "mod-recommendation").is_err());
        drop(state);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn dropping_an_unsettled_task_interrupts_it_and_releases_busy() {
        let (state, root) = test_state("drop");
        let task = AppTask::begin(&state, "drop-test").unwrap();
        let id = task.id();

        drop(task);

        let snapshot = state.tasks.snapshot(&id).unwrap();
        assert_eq!(snapshot.status, TaskStatus::Failed);
        assert_eq!(
            snapshot.error.as_ref().map(|error| error.code),
            Some(TaskErrorCode::Interrupted)
        );
        assert!(try_mark_busy(&state), "busy must be released after drop");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn launch_session_is_queryable_and_cleared_by_pid() {
        let (state, root) = test_state("launch-status");
        let pid = std::process::id();
        let launch = ActiveLaunch {
            pid,
            instance_id: "default".to_string(),
            instance_name: "好友服务器".to_string(),
            started_at: 1,
            process_created_at_100ns: crate::process_creation_time(pid),
        };
        state.set_active_launch(launch.clone()).unwrap();
        assert_eq!(state.active_launch().unwrap().unwrap().pid, pid);
        assert!(state.set_active_launch(launch).is_err());

        state.clear_active_launch(9999).unwrap();
        assert_eq!(state.active_launch().unwrap().unwrap().pid, pid);
        state.clear_active_launch(pid).unwrap();
        assert!(state.active_launch().unwrap().is_none());
        fs::remove_dir_all(root).unwrap();
    }
}
