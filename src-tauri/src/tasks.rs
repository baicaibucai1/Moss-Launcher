use crate::{AppState, mark_idle, try_mark_busy};
use launcher_core::{TaskContext, TaskHandle, TaskId, TaskRun, TaskSnapshot, classify_task_error};

pub(crate) struct AppTask {
    state: AppState,
    run: Option<TaskRun>,
}

impl AppTask {
    pub(crate) fn begin(state: &AppState, kind: &str) -> Result<Self, String> {
        if !try_mark_busy(state) {
            return Err("已有任务正在进行，请等待当前操作结束".to_string());
        }
        let run = state.tasks.start(kind);
        // Exit may have been confirmed between acquiring busy and registering the task.
        if state
            .exit_requested
            .load(std::sync::atomic::Ordering::Acquire)
        {
            run.cancelled();
            mark_idle(state);
            return Err("启动器正在退出".to_string());
        }
        Ok(Self {
            state: state.clone(),
            run: Some(run),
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

    pub(crate) fn complete(mut self) -> TaskSnapshot {
        let handle = self.handle();
        if let Some(run) = self.run.take() {
            run.complete();
        }
        mark_idle(&self.state);
        handle.snapshot()
    }

    pub(crate) fn cancel(mut self) -> TaskSnapshot {
        let handle = self.handle();
        if let Some(run) = self.run.take() {
            run.cancelled();
        }
        mark_idle(&self.state);
        handle.snapshot()
    }

    pub(crate) fn fail_from_error(mut self, error: &anyhow::Error) -> TaskSnapshot {
        let code = classify_task_error(error);
        let message = format!("{error:#}");
        let handle = self.handle();
        if let Some(run) = self.run.take() {
            run.fail(code, message);
        }
        mark_idle(&self.state);
        handle.snapshot()
    }
}

impl Drop for AppTask {
    fn drop(&mut self) {
        let unsettled = self.run.is_some();
        drop(self.run.take());
        if unsettled {
            mark_idle(&self.state);
        }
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
