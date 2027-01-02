//! Per-instance launch checks. Only a clean exit of the original game can
//! update its reference set. A trial never renames files in the source instance.
use crate::{AppState, instances::ActiveInstance, library::compatibility_environment};
use anyhow::{Context, Result, ensure};
use launcher_core::{
    CancelToken,
    mod_compatibility::{LaunchIndex, ModCompatibilityIssue, ModCompatibilityIssueCode as Code},
    mods::scan_instance_mods,
    paths::{is_link_or_reparse, safe_destination, safe_destination_for_inspection as inspect},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{collections::HashSet, fs, path::PathBuf, sync::Arc, time::UNIX_EPOCH};
use tauri::State;

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
struct Entry {
    path: String,
    ids: Vec<String>,
    version: String,
    sha256: String,
}

#[derive(Serialize, Deserialize)]
struct Baseline {
    scope: String,
    started: u64,
    files: Vec<Entry>,
}

pub(crate) struct Index {
    key: String,
    scope: String,
    files: Vec<Entry>,
    incomplete: bool,
    analysis: LaunchIndex,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Selection {
    key: String,
    disabled: Option<Vec<String>>,
}

impl Selection {
    pub(crate) fn is_trial(&self) -> bool {
        self.disabled.is_some()
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Report {
    key: String,
    files: Vec<Entry>,
    incomplete: bool,
    issues: Vec<ModCompatibilityIssue>,
    rendering: Vec<Vec<String>>,
    baseline: Option<u64>,
    added: Vec<String>,
    changed: Vec<String>,
    removed: Vec<String>,
}

fn scope(i: &ActiveInstance) -> Result<String> {
    Ok(hex::encode(Sha256::digest(serde_json::to_vec(&(
        &i.id,
        &i.minecraft_version,
        &i.loader,
        i.isolation,
    ))?)))
}

// An inexpensive cache key. Never use this as a replacement for content
// verification when installing a mod or copying a file into a trial.
pub(crate) fn key(i: &ActiveInstance) -> Result<String> {
    let mut hash = Sha256::new();
    hash.update(scope(i)?);
    hash.update(serde_json::to_vec(&compatibility_environment(i))?);
    hash.update(i.game_root.as_os_str().as_encoded_bytes());
    let dir = inspect(&i.game_root, "mods")?;
    match fs::symlink_metadata(&dir) {
        Ok(m) => ensure!(
            !is_link_or_reparse(&m) && m.is_dir(),
            "模组目录不是普通目录"
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(hex::encode(hash.finalize()));
        }
        Err(e) => return Err(e.into()),
    }
    let mut rows = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| anyhow::anyhow!("模组文件名编码无效"))?;
        let lower = name.to_ascii_lowercase();
        if !lower.ends_with(".jar") && !lower.ends_with(".disabled") {
            continue;
        }
        let m = fs::symlink_metadata(entry.path())?;
        ensure!(
            !is_link_or_reparse(&m) && m.is_file(),
            "模组不是普通文件：{name}"
        );
        rows.push((
            name,
            m.len(),
            m.modified()?.duration_since(UNIX_EPOCH)?.as_nanos(),
        ));
        ensure!(rows.len() <= 8192, "模组文件过多，无法完整检查");
    }
    rows.sort_unstable();
    hash.update(serde_json::to_vec(&rows)?);
    Ok(hex::encode(hash.finalize()))
}

fn build(i: &ActiveInstance, stamp: String) -> Result<Index> {
    let scan = scan_instance_mods(&i.game_root)?;
    let analysis = LaunchIndex::from_scan(&i.game_root, &scan, compatibility_environment(i));
    let files: Vec<_> = scan
        .mods
        .into_iter()
        .filter(|m| m.enabled)
        .map(|m| Entry {
            path: m.relative_path,
            ids: m.mod_ids,
            version: m.version,
            sha256: m.sha256,
        })
        .collect();
    ensure!(stamp == key(i)?, "检查期间模组发生变化，请重新检查");
    Ok(Index {
        key: stamp,
        scope: scope(i)?,
        incomplete: scan.truncated
            || scan.skipped_entries > 0
            || files.iter().any(|f| f.sha256.is_empty()),
        files,
        analysis,
    })
}

fn reference_path(i: &ActiveInstance) -> Result<PathBuf> {
    safe_destination(&i.state_root, ".mossbridge/last-clean-mods.json")
}
fn reference(i: &ActiveInstance) -> Option<Baseline> {
    let path = inspect(&i.state_root, ".mossbridge/last-clean-mods.json").ok()?;
    let m = fs::symlink_metadata(&path).ok()?;
    if is_link_or_reparse(&m) || !m.is_file() || m.len() > 4 * 1024 * 1024 {
        return None;
    }
    let saved: Baseline = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
    (saved.scope == scope(i).ok()?).then_some(saved)
}

fn rendering(files: &[Entry]) -> Vec<Vec<String>> {
    let mut result = Vec::new();
    // Shared features alone (for example Iris with Sodium) are not conflicts.
    for group in [
        &["sodium", "embeddium", "rubidium", "optifine"][..],
        &["iris", "oculus", "optifine"][..],
    ] {
        let paths: Vec<_> = files
            .iter()
            .filter(|file| {
                file.ids
                    .iter()
                    .any(|id| group.iter().any(|known| known.eq_ignore_ascii_case(id)))
            })
            .map(|file| file.path.clone())
            .collect();
        if paths.len() > 1 && !result.contains(&paths) {
            result.push(paths);
        }
    }
    result
}

impl Index {
    fn report(&self, baseline: Option<Baseline>) -> Report {
        let mut report = Report {
            key: self.key.clone(),
            files: self.files.clone(),
            incomplete: self.incomplete,
            issues: self
                .analysis
                .report
                .issues
                .iter()
                .filter(|x| {
                    x.blocking
                        || matches!(
                            x.code,
                            Code::ServerOnlyModOnClient
                                | Code::IncompatibleLoader
                                | Code::IncompatibleMinecraftVersion
                                | Code::DuplicateMod
                                | Code::ExplicitIncompatible
                                | Code::ModConflict
                                | Code::IncompatibleJavaVersion
                                | Code::IncompatibleLoaderVersion
                                | Code::EmbeddedDependencyConflict
                                | Code::AnalysisIncomplete
                        )
                })
                .cloned()
                .collect(),
            rendering: rendering(&self.files),
            baseline: None,
            added: vec![],
            changed: vec![],
            removed: vec![],
        };
        if let Some(previous) = baseline {
            report.baseline = Some(previous.started);
            let mut old = previous.files;
            // Match equal content first, including renamed files and duplicates.
            let mut different = Vec::new();
            for current in &self.files {
                if let Some(pos) = old.iter().position(|f| f.sha256 == current.sha256) {
                    old.swap_remove(pos);
                } else {
                    different.push(current);
                }
            }
            for current in different {
                if let Some(pos) = old.iter().position(|f| {
                    f.path == current.path
                        || f.ids
                            .first()
                            .is_some_and(|id| Some(id) == current.ids.first())
                }) {
                    old.swap_remove(pos);
                    report.changed.push(current.path.clone());
                } else {
                    report.added.push(current.path.clone());
                }
            }
            report.removed = old.into_iter().map(|f| f.path).collect();
        }
        report
    }

    fn selection(&self, disabled: &[String]) -> Result<HashSet<String>> {
        ensure!(!self.incomplete, "模组清单不完整，暂不能建立副本");
        let known: HashSet<_> = self.files.iter().map(|f| &f.path).collect();
        let selected: HashSet<_> = disabled.iter().cloned().collect();
        ensure!(
            !selected.is_empty()
                && selected.len() == disabled.len()
                && selected.iter().all(|p| known.contains(p)),
            "选中的模组已变化，请重新检查"
        );
        Ok(selected)
    }
}

#[tauri::command]
pub(crate) async fn inspect_launch_mods(
    state: State<'_, AppState>,
    instance_id: String,
    refresh: bool,
) -> Result<Report, String> {
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || -> Result<Report> {
        let i = state.instance_by_id(&instance_id)?;
        let stamp = key(&i)?;
        let mut cache = state.diagnosis.lock().unwrap_or_else(|e| e.into_inner());
        if refresh || cache.as_ref().is_none_or(|r| r.key != stamp) {
            *cache = Some(Arc::new(build(&i, stamp)?));
        }
        Ok(cache
            .as_ref()
            .context("无法读取检查结果")?
            .report(reference(&i)))
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| format!("模组检查未完成：{e:#}"))
}

fn checked(state: &AppState, i: &ActiveInstance, stamp: &str) -> Result<Arc<Index>> {
    let value = state
        .diagnosis
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    value
        .filter(|v| v.key == stamp)
        .filter(|_| key(i).is_ok_and(|k| k == stamp))
        .context("实例或模组已变更，请重新检查后启动")
}

#[tauri::command]
pub(crate) async fn preview_mod_trial(
    state: State<'_, AppState>,
    instance_id: String,
    key: String,
    disabled: Vec<String>,
) -> Result<Vec<ModCompatibilityIssue>, String> {
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || -> Result<_> {
        let index = checked(&state, &state.instance_by_id(&instance_id)?, &key)?;
        Ok(index.analysis.trial_issues(&index.selection(&disabled)?))
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| format!("{e:#}"))
}

pub(crate) struct Run {
    stamp: String,
    baseline: Option<Baseline>,
    trial: Option<tempfile::TempDir>,
}
impl Run {
    fn from_index(index: &Index, trial: Option<tempfile::TempDir>) -> Self {
        Self {
            stamp: index.key.clone(),
            baseline: (!index.incomplete && trial.is_none()).then(|| Baseline {
                scope: index.scope.clone(),
                started: 0,
                files: index.files.clone(),
            }),
            trial,
        }
    }
    // Keep the full dependency graph only for the next diagnostic round.
    pub(crate) fn release_cache(&self, state: &AppState) {
        if !self.is_trial() {
            let mut cache = state.diagnosis.lock().unwrap_or_else(|e| e.into_inner());
            if cache.as_ref().is_some_and(|idx| idx.key == self.stamp) {
                *cache = None;
            }
        }
    }
    pub(crate) fn is_trial(&self) -> bool {
        self.trial.is_some()
    }
    pub(crate) fn prepare(
        state: &AppState,
        i: &mut ActiveInstance,
        selection: &Selection,
        cancel: &CancelToken,
    ) -> Result<Self> {
        let index = checked(state, i, &selection.key)?;
        let trial = if let Some(paths) = &selection.disabled {
            let skipped = index.selection(paths)?;
            let introduced = index.analysis.trial_issues(&skipped);
            ensure!(
                introduced.is_empty(),
                "临时停用会引入新的依赖问题，请调整范围后重试"
            );
            let temp = tempfile::Builder::new().prefix("moss-trial-").tempdir()?;
            crate::backups::copy_trial_files(
                &i.game_root,
                temp.path(),
                index
                    .files
                    .iter()
                    .filter(|f| !skipped.contains(&f.path))
                    .map(|f| (f.path.clone(), f.sha256.clone())),
                cancel,
            )?;
            ensure!(key(i)? == index.key, "复制期间模组已变化，请重新检查");
            i.game_root = temp.path().to_path_buf();
            i.state_root = i.game_root.clone();
            i.name.push_str(" · 排查副本");
            i.server.clear();
            i.auto_join = false;
            i.account = None;
            i.game_args.clear();
            i.jvm_args.clear();
            Some(temp)
        } else {
            None
        };
        Ok(Self::from_index(&index, trial))
    }

    pub(crate) fn finish(
        self,
        i: &ActiveInstance,
        started: u64,
        clean: bool,
    ) -> Result<Option<PathBuf>> {
        if let Some(temp) = self.trial {
            // Never erase a world the player created during a diagnostic run.
            if match temp.path().join("saves").read_dir() {
                Ok(mut entries) => entries.next().is_some(),
                Err(e) => e.kind() != std::io::ErrorKind::NotFound,
            } {
                let path = temp.keep();
                log::warn!("排查副本内有新存档，保留目录 {}", path.display());
                return Ok(Some(path));
            }
        } else if clean
            && let Some(mut data) = self.baseline
            && key(i)? == self.stamp
        {
            data.started = started;
            let bytes = serde_json::to_vec(&data)?;
            ensure!(bytes.len() <= 4 * 1024 * 1024, "模组基线文件过大");
            crate::instances::atomic_write_file(&reference_path(i)?, &bytes)?;
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests;
