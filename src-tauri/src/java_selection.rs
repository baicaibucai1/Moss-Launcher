use crate::{
    AppState, BusyGuard,
    commands::{java_roots, selected_instance_java_major},
};
use anyhow::{Context, Result, ensure};
use launcher_core::{InstanceJavaConfig, JavaRuntime, inspect_java, java::selectable_java_paths};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use tauri::State;

#[derive(Serialize)]
pub(crate) struct Runtime {
    id: String,
    path: String,
    version: String,
    major: u32,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Catalog {
    required_major: u32,
    runtimes: Vec<Runtime>,
    failed: usize,
}

fn candidates(state: &AppState) -> Result<Vec<PathBuf>> {
    let games: Vec<_> = state
        .list_instances()?
        .instances
        .into_iter()
        .map(|i| PathBuf::from(i.game_root))
        .collect();
    Ok(selectable_java_paths(&java_roots(state), &games))
}

fn runtime_id(path: &Path) -> String {
    hex::encode(Sha256::digest(path.as_os_str().as_encoded_bytes()))
}

fn select(
    paths: &[PathBuf],
    id: &str,
    major: u32,
    inspect: impl FnOnce(&Path) -> Result<JavaRuntime>,
) -> Result<InstanceJavaConfig> {
    let path = paths
        .iter()
        .find(|path| runtime_id(path) == id)
        .context("Java 已移动或不再可用，请重新检测")?;
    let runtime = inspect(path)?;
    ensure!(
        runtime.major == major,
        "当前实例需要 Java {major}，请重新选择"
    );
    Ok(InstanceJavaConfig {
        path: Some(path.to_str().context("Java 路径编码无效")?.into()),
        major: Some(major),
    })
}

#[tauri::command]
pub(crate) async fn list_java_runtimes(
    state: State<'_, AppState>,
    instance_id: String,
) -> Result<Catalog, String> {
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || -> Result<Catalog> {
        let instance = state.active_instance()?;
        ensure!(instance.id == instance_id, "当前实例已切换");
        let required_major = selected_instance_java_major(&state, &instance)?;
        let mut runtimes = Vec::new();
        let mut failed = 0;
        for path in candidates(&state)? {
            if state
                .exit_requested
                .load(std::sync::atomic::Ordering::Acquire)
            {
                anyhow::bail!("启动器正在退出，已停止检测");
            }
            match inspect_java(&path) {
                Ok(runtime) => runtimes.push(Runtime {
                    id: runtime_id(&path),
                    path: path.to_string_lossy().into_owned(),
                    version: runtime.version,
                    major: runtime.major,
                }),
                Err(_) => failed += 1,
            }
        }
        ensure!(state.active_instance()?.id == instance_id, "当前实例已切换");
        Ok(Catalog {
            required_major,
            runtimes,
            failed,
        })
    })
    .await
    .map_err(|_| "Java 检测任务中断".to_owned())?
    .map_err(|e| format!("{e:#}"))
}

#[tauri::command]
pub(crate) async fn select_java_runtime(
    state: State<'_, AppState>,
    instance_id: String,
    expected: InstanceJavaConfig,
    runtime_id: Option<String>,
) -> Result<(), String> {
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || -> Result<()> {
        let _busy = BusyGuard::acquire(&state).context("已有任务正在进行，请稍后重试")?;
        ensure!(
            state.active_launch()?.is_none(),
            "游戏运行中，暂时无法切换 Java"
        );
        let active = state.active_instance()?;
        ensure!(
            active.id == instance_id && active.java == expected,
            "实例或 Java 已变化，请刷新后重试"
        );
        // Only use paths discovered again by the native backend. 'expected' is for comparison only.
        let next = match runtime_id {
            None => InstanceJavaConfig::default(),
            Some(id) => {
                let required = selected_instance_java_major(&state, &active)?;
                select(&candidates(&state)?, &id, required, inspect_java)?
            }
        };
        state
            .instances
            .write()
            .map_err(|_| anyhow::anyhow!("实例状态不可用"))?
            .update_active_java(&instance_id, &expected, next)
    })
    .await
    .map_err(|_| "切换 Java 的任务中断".to_owned())?
    .map_err(|e| format!("{e:#}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_rechecked_compatible_catalog_members_can_be_pinned() {
        let paths = [PathBuf::from("recognized/bin/java.exe")];
        let id = runtime_id(&paths[0]);
        let probe = |path: &Path| {
            Ok(JavaRuntime {
                path: path.into(),
                version: "21.0.6".into(),
                major: 21,
            })
        };
        assert!(select(&paths, "other/java.exe", 21, |_| panic!("untrusted path")).is_err());
        assert!(select(&[], &id, 21, |_| panic!("missing candidate")).is_err());
        assert!(select(&paths, &id, 17, probe).is_err());
        let config = select(&paths, &id, 21, probe).unwrap();
        assert_eq!(config.major, Some(21));
        assert_eq!(config.path.as_deref(), paths[0].to_str());
    }
}
