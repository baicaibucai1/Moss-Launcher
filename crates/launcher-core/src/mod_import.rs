use crate::mod_cache::ModCache;
use crate::mod_metadata::ArchiveMetadata;
use crate::mods::{
    InstalledMod, MAX_LOCAL_MOD_BYTES, MODS_DIRECTORY, ModSource, ensure_game_root,
    ensure_mods_directory, fallback_mod_name, index_managed_records, managed_record_for_path,
    scan_instance_mods_with_cache, sha256_file, validate_local_jar_name,
};
use crate::ownership::{MANAGED_FILES_RELATIVE_PATH, ManagedFileStore};
use crate::paths::is_link_or_reparse;
use crate::task::CancelToken;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

pub const MAX_LOCAL_IMPORT_BATCH_FILES: usize = 256;
static IMPORT_TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExistingModMatch {
    pub relative_path: String,
    pub file_name: String,
    pub enabled: bool,
    pub sha256: String,
    pub version: String,
    pub mod_ids: Vec<String>,
    pub same_file_name: bool,
    pub same_mod_id: bool,
    pub same_version: bool,
    pub exact_content: bool,
    pub replaceable: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalModCandidate {
    pub source_path: String,
    pub file_name: String,
    pub size: u64,
    pub sha256: String,
    pub name: String,
    pub mod_id: String,
    pub mod_ids: Vec<String>,
    pub version: String,
    pub authors: Vec<String>,
    pub description: String,
    pub loaders: Vec<String>,
    pub minecraft_versions: Vec<String>,
    pub minecraft_dependency: Option<String>,
    pub loader_dependency: Option<String>,
    pub environment: Option<String>,
    pub icon_cache_key: Option<String>,
    pub icon_width: Option<u32>,
    pub icon_height: Option<u32>,
    pub already_installed: bool,
    pub duplicate_file: bool,
    pub duplicate_in_batch: bool,
    pub batch_conflicts: Vec<String>,
    pub same_mod_id_installed: bool,
    pub same_mod_id_versions: Vec<ExistingModMatch>,
    pub installed_matches: Vec<ExistingModMatch>,
    pub existing_relative_path: Option<String>,
    pub replace_targets: Vec<String>,
    pub safe_to_import: bool,
    pub can_import: bool,
    pub requires_confirmation: bool,
    pub error: Option<String>,
    pub warnings: Vec<String>,
    pub parse_error: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalModInspectionSummary {
    pub total: usize,
    pub safe_to_import: usize,
    pub can_import: usize,
    pub already_installed: usize,
    pub requires_confirmation: usize,
    pub duplicate_in_batch: usize,
    pub blocked: usize,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalModInspectionReport {
    pub mods_dir: PathBuf,
    pub items: Vec<LocalModCandidate>,
    pub summary: LocalModInspectionSummary,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalModImportOptions {
    #[serde(default)]
    pub replace_existing: bool,
    #[serde(default)]
    pub replace_paths: Vec<String>,
}

impl LocalModImportOptions {
    fn selects(&self, relative_path: &str) -> bool {
        self.replace_existing
            || self
                .replace_paths
                .iter()
                .any(|path| normalize_selected_path(path) == normalize_selected_path(relative_path))
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum LocalModImportStatus {
    Imported,
    Replaced,
    SkippedDuplicate,
    NeedsConfirmation,
    Conflict,
    Failed,
    Cancelled,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalModImportItem {
    pub source_path: String,
    pub file_name: String,
    pub sha256: String,
    pub name: String,
    pub mod_id: String,
    pub mod_ids: Vec<String>,
    pub version: String,
    pub icon_cache_key: Option<String>,
    pub status: LocalModImportStatus,
    pub relative_path: Option<String>,
    pub replaced_paths: Vec<String>,
    pub message: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalModImportReport {
    pub mods_dir: PathBuf,
    pub items: Vec<LocalModImportItem>,
    pub imported: usize,
    pub replaced: usize,
    pub skipped: usize,
    pub needs_confirmation: usize,
    pub conflicts: usize,
    pub failed: usize,
    pub cancelled: bool,
}

enum OwnershipState {
    Trusted(BTreeMap<String, crate::ownership::ManagedFileRecord>),
    Corrupt,
}

impl OwnershipState {
    fn load(game_root: &Path) -> Self {
        match ManagedFileStore::load(game_root) {
            Ok(store) => Self::Trusted(index_managed_records(store)),
            Err(_) => {
                let store_path = game_root.join(MANAGED_FILES_RELATIVE_PATH);
                if fs::symlink_metadata(&store_path).is_ok() {
                    Self::Corrupt
                } else {
                    Self::Trusted(BTreeMap::new())
                }
            }
        }
    }

    fn allows_replacement(&self, installed: &InstalledMod) -> bool {
        if installed.managed || !matches!(installed.source, ModSource::Player) {
            return false;
        }
        match self {
            Self::Trusted(records) => {
                managed_record_for_path(records, &installed.relative_path, &installed.file_name)
                    .is_none()
            }
            Self::Corrupt => false,
        }
    }
}

pub fn inspect_local_mods(
    game_root: &Path,
    cache: &mut ModCache,
    paths: &[String],
) -> Result<LocalModInspectionReport> {
    validate_batch(paths)?;
    ensure_game_root(game_root)?;
    let installed = scan_instance_mods_with_cache(game_root, cache)?;
    let ownership = OwnershipState::load(game_root);
    let mut seen_digests = HashMap::<String, String>::new();
    let mut seen_file_names = HashMap::<String, (String, String)>::new();
    let mut seen_mod_ids = HashMap::<String, (String, String)>::new();
    let mut items = Vec::with_capacity(paths.len());
    for path in paths {
        let mut candidate = inspect_one(path, &installed.mods, &ownership, cache);
        if !candidate.sha256.is_empty() {
            if let Some(previous) = seen_digests.get(&candidate.sha256).cloned() {
                candidate.duplicate_in_batch = true;
                candidate.can_import = false;
                candidate
                    .warnings
                    .push(format!("本批次中已存在相同内容的文件：{previous}"));
                candidate
                    .batch_conflicts
                    .push(format!("本批次中已存在相同内容的文件：{previous}"));
            } else {
                seen_digests.insert(candidate.sha256.clone(), candidate.source_path.clone());
                if candidate.safe_to_import {
                    if let Some((_, previous_source)) = seen_file_names
                        .get(&candidate.file_name.to_ascii_lowercase())
                        .filter(|(hash, _)| hash != &candidate.sha256)
                        .cloned()
                    {
                        candidate.can_import = false;
                        candidate.batch_conflicts.push(format!(
                            "本批次中的 {previous_source} 使用了相同文件名但内容不同"
                        ));
                    }
                    let conflicting_id = candidate.mod_ids.iter().find_map(|mod_id| {
                        seen_mod_ids
                            .get(&mod_id.to_ascii_lowercase())
                            .filter(|(hash, _)| hash != &candidate.sha256)
                            .map(|(_, source)| (mod_id.clone(), source.clone()))
                    });
                    if let Some((mod_id, previous_source)) = conflicting_id {
                        candidate.can_import = false;
                        candidate.batch_conflicts.push(format!(
                            "本批次中的 {previous_source} 已包含同一 Mod ID（{mod_id}）的其他版本"
                        ));
                    }
                    seen_file_names
                        .entry(candidate.file_name.to_ascii_lowercase())
                        .or_insert_with(|| {
                            (candidate.sha256.clone(), candidate.source_path.clone())
                        });
                    for mod_id in &candidate.mod_ids {
                        seen_mod_ids
                            .entry(mod_id.to_ascii_lowercase())
                            .or_insert_with(|| {
                                (candidate.sha256.clone(), candidate.source_path.clone())
                            });
                    }
                }
            }
        }
        candidate.batch_conflicts.sort();
        candidate.batch_conflicts.dedup();
        if !candidate.batch_conflicts.is_empty() {
            candidate.can_import = false;
            candidate
                .warnings
                .extend(candidate.batch_conflicts.iter().cloned());
        }
        items.push(candidate);
    }
    let summary = summarize_inspection(&items);
    Ok(LocalModInspectionReport {
        mods_dir: installed.mods_dir,
        items,
        summary,
    })
}

pub fn import_local_mods(
    game_root: &Path,
    cache: &mut ModCache,
    paths: &[String],
    options: &LocalModImportOptions,
    cancel: &CancelToken,
) -> Result<LocalModImportReport> {
    validate_batch(paths)?;
    ensure_game_root(game_root)?;
    let installed = scan_instance_mods_with_cache(game_root, cache)?;
    let mods_dir = installed.mods_dir.clone();
    let ownership = OwnershipState::load(game_root);
    let mut installed_mods = installed.mods;
    let mut items = Vec::with_capacity(paths.len());
    let mut seen_digests = HashMap::<String, String>::new();
    let mut batch_file_names = HashMap::<String, (String, String)>::new();
    let mut batch_mod_ids = HashMap::<String, (String, String)>::new();
    let mut cancelled = false;

    for (index, source_path) in paths.iter().enumerate() {
        if cancelled || cancel.is_cancelled() {
            cancelled = true;
            for remaining in &paths[index..] {
                items.push(cancelled_item(remaining));
            }
            break;
        }

        let candidate = inspect_one(source_path, &installed_mods, &ownership, cache);
        if cancel.is_cancelled() {
            cancelled = true;
            items.push(cancelled_item(source_path));
            for remaining in &paths[index + 1..] {
                items.push(cancelled_item(remaining));
            }
            break;
        }
        if !candidate.sha256.is_empty()
            && let Some(previous) = seen_digests.get(&candidate.sha256)
        {
            let previous = previous.clone();
            seen_digests.insert(candidate.sha256.clone(), previous.clone());
            items.push(import_item_from_candidate(
                &candidate,
                LocalModImportStatus::SkippedDuplicate,
                None,
                Vec::new(),
                format!("与本批次中的 {previous} 内容相同，已跳过"),
            ));
            continue;
        }

        if candidate.already_installed {
            seen_digests.insert(candidate.sha256.clone(), candidate.source_path.clone());
            items.push(import_item_from_candidate(
                &candidate,
                LocalModImportStatus::SkippedDuplicate,
                None,
                Vec::new(),
                format!(
                    "相同内容的模组已安装：{}",
                    candidate
                        .existing_relative_path
                        .as_deref()
                        .unwrap_or("mods/")
                ),
            ));
            continue;
        }

        if !candidate.safe_to_import {
            items.push(import_item_from_candidate(
                &candidate,
                LocalModImportStatus::Failed,
                None,
                Vec::new(),
                candidate
                    .error
                    .clone()
                    .unwrap_or_else(|| "无法安全读取该 JAR".to_string()),
            ));
            continue;
        }

        if let Some((previous_source, _)) = batch_file_names
            .get(&candidate.file_name.to_ascii_lowercase())
            .filter(|(previous_hash, _)| previous_hash != &candidate.sha256)
        {
            items.push(import_item_from_candidate(
                &candidate,
                LocalModImportStatus::Conflict,
                None,
                Vec::new(),
                format!("本批次中的 {previous_source} 使用了相同文件名但内容不同，已拒绝覆盖"),
            ));
            continue;
        }
        if let Some(conflicting_id) = candidate.mod_ids.iter().find(|mod_id| {
            batch_mod_ids
                .get(&mod_id.to_ascii_lowercase())
                .is_some_and(|(previous_hash, _)| previous_hash != &candidate.sha256)
        }) {
            let previous_source = batch_mod_ids
                .get(&conflicting_id.to_ascii_lowercase())
                .map(|(_, source)| source.as_str())
                .unwrap_or("本批次中的其他文件");
            items.push(import_item_from_candidate(
                &candidate,
                LocalModImportStatus::Conflict,
                None,
                Vec::new(),
                format!(
                    "本批次中的 {previous_source} 已包含同一 Mod ID（{conflicting_id}）的其他版本"
                ),
            ));
            continue;
        }

        if !candidate.can_import {
            let status = if candidate.requires_confirmation {
                LocalModImportStatus::NeedsConfirmation
            } else {
                LocalModImportStatus::Conflict
            };
            items.push(import_item_from_candidate(
                &candidate,
                status,
                None,
                Vec::new(),
                candidate
                    .error
                    .clone()
                    .unwrap_or_else(|| "已有模组冲突，无法安全导入".to_string()),
            ));
            continue;
        }

        if candidate.requires_confirmation
            && !candidate
                .replace_targets
                .iter()
                .all(|target| options.selects(target))
        {
            items.push(import_item_from_candidate(
                &candidate,
                LocalModImportStatus::NeedsConfirmation,
                None,
                Vec::new(),
                format!(
                    "需要确认替换已有模组：{}",
                    candidate.replace_targets.join("、")
                ),
            ));
            continue;
        }

        let directory = match ensure_mods_directory(game_root) {
            Ok(directory) => directory,
            Err(error) => {
                items.push(import_item_from_candidate(
                    &candidate,
                    LocalModImportStatus::Failed,
                    None,
                    Vec::new(),
                    format!("无法准备模组目录：{error:#}"),
                ));
                continue;
            }
        };
        let staged = match stage_source_copy(
            &directory,
            Path::new(&candidate.source_path),
            &candidate.sha256,
            cancel,
        ) {
            Ok(staged) => staged,
            Err(_) if cancel.is_cancelled() => {
                cancelled = true;
                items.push(import_item_from_candidate(
                    &candidate,
                    LocalModImportStatus::Cancelled,
                    None,
                    Vec::new(),
                    "导入已取消".to_string(),
                ));
                for remaining in &paths[index + 1..] {
                    items.push(cancelled_item(remaining));
                }
                break;
            }
            Err(error) => {
                items.push(import_item_from_candidate(
                    &candidate,
                    LocalModImportStatus::Failed,
                    None,
                    Vec::new(),
                    format!("复制模组文件失败：{error:#}"),
                ));
                continue;
            }
        };
        if cancel.is_cancelled() {
            let _ = fs::remove_file(&staged.path);
            cancelled = true;
            items.push(import_item_from_candidate(
                &candidate,
                LocalModImportStatus::Cancelled,
                None,
                Vec::new(),
                "导入已取消".to_string(),
            ));
            for remaining in &paths[index + 1..] {
                items.push(cancelled_item(remaining));
            }
            break;
        }
        match ensure_mods_directory(game_root) {
            Ok(directory) if directory == mods_dir => {}
            Ok(_) => {
                let _ = fs::remove_file(&staged.path);
                items.push(import_item_from_candidate(
                    &candidate,
                    LocalModImportStatus::Conflict,
                    None,
                    Vec::new(),
                    "模组目录在导入期间发生变化".to_string(),
                ));
                continue;
            }
            Err(error) => {
                let _ = fs::remove_file(&staged.path);
                items.push(import_item_from_candidate(
                    &candidate,
                    LocalModImportStatus::Failed,
                    None,
                    Vec::new(),
                    format!("模组目录在导入期间变得不可用：{error:#}"),
                ));
                continue;
            }
        }

        let targets = resolve_replace_targets(&mods_dir, &candidate, &mut installed_mods);
        let targets = match targets {
            Ok(targets) => targets,
            Err(error) => {
                let _ = fs::remove_file(&staged.path);
                items.push(import_item_from_candidate(
                    &candidate,
                    LocalModImportStatus::Conflict,
                    None,
                    Vec::new(),
                    format!("替换目标已发生变化：{error:#}"),
                ));
                continue;
            }
        };
        let ownership_now = OwnershipState::load(game_root);
        if targets
            .iter()
            .any(|target| !target.replaceable_now(&ownership_now, &installed_mods))
        {
            let _ = fs::remove_file(&staged.path);
            items.push(import_item_from_candidate(
                &candidate,
                LocalModImportStatus::Conflict,
                None,
                Vec::new(),
                "已有模组受管理文件保护，拒绝替换".to_string(),
            ));
            continue;
        }

        match commit_staged_mod(&mods_dir, &staged, &candidate.file_name, &targets) {
            Ok(()) => {
                let relative_path = format!("{MODS_DIRECTORY}/{}", candidate.file_name);
                let replaced_paths = targets
                    .iter()
                    .map(|target| target.relative_path.clone())
                    .collect::<Vec<_>>();
                let replaced = !replaced_paths.is_empty();
                let status = if replaced {
                    LocalModImportStatus::Replaced
                } else {
                    LocalModImportStatus::Imported
                };
                let message = if replaced {
                    format!(
                        "已替换 {}，新文件为 {relative_path}",
                        replaced_paths.join("、")
                    )
                } else {
                    format!("已导入到 {relative_path}")
                };
                let replaced_set = replaced_paths
                    .iter()
                    .map(|path| path.to_ascii_lowercase())
                    .collect::<HashSet<_>>();
                installed_mods.retain(|installed| {
                    !replaced_set.contains(&installed.relative_path.to_ascii_lowercase())
                });
                seen_digests.insert(candidate.sha256.clone(), candidate.source_path.clone());
                batch_file_names.insert(
                    candidate.file_name.to_ascii_lowercase(),
                    (candidate.sha256.clone(), candidate.source_path.clone()),
                );
                for mod_id in &candidate.mod_ids {
                    batch_mod_ids.insert(
                        mod_id.to_ascii_lowercase(),
                        (candidate.sha256.clone(), candidate.source_path.clone()),
                    );
                }
                items.push(import_item_from_candidate(
                    &candidate,
                    status,
                    Some(relative_path),
                    replaced_paths,
                    message,
                ));
            }
            Err(error) => {
                let _ = fs::remove_file(&staged.path);
                items.push(import_item_from_candidate(
                    &candidate,
                    LocalModImportStatus::Failed,
                    None,
                    Vec::new(),
                    format!("提交模组文件失败：{error:#}"),
                ));
            }
        }
    }

    Ok(summarize_import(&mods_dir, items, cancelled))
}

fn validate_batch(paths: &[String]) -> Result<()> {
    if paths.is_empty() {
        bail!("请至少选择一个本地 JAR 文件");
    }
    if paths.len() > MAX_LOCAL_IMPORT_BATCH_FILES {
        bail!("单次最多导入 {MAX_LOCAL_IMPORT_BATCH_FILES} 个模组文件");
    }
    Ok(())
}

fn inspect_one(
    source_path: &str,
    installed: &[InstalledMod],
    ownership: &OwnershipState,
    cache: &mut ModCache,
) -> LocalModCandidate {
    let source = match validate_source_path(source_path) {
        Ok(source) => source,
        Err(error) => return failed_candidate(source_path, error),
    };
    let metadata = match fs::symlink_metadata(&source) {
        Ok(metadata) => metadata,
        Err(error) => return failed_candidate(source_path, format!("无法检查源文件：{error}")),
    };
    let file_name = source
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_string();
    let sha256 = match sha256_file(&source) {
        Ok(sha256) => sha256,
        Err(error) => return failed_candidate(source_path, format!("无法计算文件摘要：{error:#}")),
    };
    let outcome = cache.load_or_analyze(&source, &sha256);
    let analysis = outcome.analysis;
    build_candidate(
        source_path,
        &file_name,
        metadata.len(),
        sha256,
        analysis.metadata,
        analysis.safe_to_import,
        analysis.safety_error,
        analysis.parse_error,
        analysis.warning,
        analysis.icon,
        installed,
        ownership,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_candidate(
    source_path: &str,
    file_name: &str,
    size: u64,
    sha256: String,
    metadata: ArchiveMetadata,
    safe_to_import: bool,
    safety_error: Option<String>,
    parse_error: Option<String>,
    warning: Option<String>,
    icon: Option<crate::mod_icons::ModIconRef>,
    installed: &[InstalledMod],
    ownership: &OwnershipState,
) -> LocalModCandidate {
    let fallback = fallback_mod_name(file_name);
    let name = metadata.name.unwrap_or_else(|| fallback.clone());
    let mut mod_ids = metadata.mod_ids;
    let mod_id = metadata
        .mod_id
        .unwrap_or_else(|| mod_ids.first().cloned().unwrap_or_else(|| fallback.clone()));
    if mod_ids.is_empty() {
        mod_ids.push(mod_id.clone());
    } else if !mod_ids
        .iter()
        .any(|existing| existing.eq_ignore_ascii_case(&mod_id))
    {
        mod_ids.insert(0, mod_id.clone());
    }
    let version = metadata.version.unwrap_or_default();
    let incoming_ids = mod_ids
        .iter()
        .map(|mod_id| mod_id.to_ascii_lowercase())
        .collect::<HashSet<_>>();
    let mut installed_matches = Vec::new();
    let mut same_mod_id_versions = Vec::new();
    let mut exact_match = None;
    let mut same_file_match = None;
    let mut same_id_match = None;
    let mut all_conflicts_replaceable = true;
    for existing in installed {
        let exact_content = !sha256.is_empty() && existing.sha256.eq_ignore_ascii_case(&sha256);
        let same_file_name = existing.file_name.eq_ignore_ascii_case(file_name);
        let same_mod_id = existing
            .mod_ids
            .iter()
            .chain(std::iter::once(&existing.mod_id))
            .any(|mod_id| incoming_ids.contains(&mod_id.to_ascii_lowercase()));
        if !exact_content && !same_file_name && !same_mod_id {
            continue;
        }
        let same_version = !version.is_empty() && existing.version.eq_ignore_ascii_case(&version);
        let replaceable = ownership.allows_replacement(existing);
        let existing_match = ExistingModMatch {
            relative_path: existing.relative_path.clone(),
            file_name: existing.file_name.clone(),
            enabled: existing.enabled,
            sha256: existing.sha256.clone(),
            version: existing.version.clone(),
            mod_ids: existing.mod_ids.clone(),
            same_file_name,
            same_mod_id,
            same_version,
            exact_content,
            replaceable,
        };
        if exact_content && exact_match.is_none() {
            exact_match = Some(existing.relative_path.clone());
        } else if !exact_content {
            if same_file_name && same_file_match.is_none() {
                same_file_match = Some(existing.relative_path.clone());
            }
            if same_mod_id && same_id_match.is_none() {
                same_id_match = Some(existing.relative_path.clone());
            }
            if !replaceable {
                all_conflicts_replaceable = false;
            }
        }
        if same_mod_id && !same_version && !exact_content {
            same_mod_id_versions.push(existing_match.clone());
        }
        installed_matches.push(existing_match);
    }
    let already_installed = exact_match.is_some();
    let duplicate_file = already_installed;
    let same_mod_id_installed = !same_mod_id_versions.is_empty();
    let conflicts = installed_matches
        .iter()
        .filter(|item| !item.exact_content)
        .collect::<Vec<_>>();
    let replace_targets = if already_installed || !all_conflicts_replaceable {
        Vec::new()
    } else {
        conflicts
            .iter()
            .map(|item| item.relative_path.clone())
            .collect::<Vec<_>>()
    };
    let requires_confirmation =
        !already_installed && !conflicts.is_empty() && all_conflicts_replaceable;
    let mut error = None;
    if !safe_to_import {
        error = safety_error.or_else(|| Some("JAR 无法安全导入".to_string()));
    } else if !already_installed && !conflicts.is_empty() && !all_conflicts_replaceable {
        error =
            Some("已有模组来自受管理来源（整合包、服务器或受保护文件），无法安全替换".to_string());
    }
    let can_import =
        safe_to_import && !already_installed && (conflicts.is_empty() || all_conflicts_replaceable);
    let mut warnings = Vec::new();
    if let Some(warning) = warning {
        warnings.push(warning);
    }
    if already_installed {
        warnings.push("相同内容的模组已安装，导入时会跳过".to_string());
    }
    if !conflicts.is_empty() && all_conflicts_replaceable {
        warnings.push(format!(
            "存在 {} 个同名或同 Mod ID 的已安装文件，需要确认替换",
            conflicts.len()
        ));
    }
    let existing_relative_path = exact_match
        .or(same_file_match)
        .or(same_id_match)
        .or_else(|| conflicts.first().map(|item| item.relative_path.clone()));
    LocalModCandidate {
        source_path: source_path.to_string(),
        file_name: file_name.to_string(),
        size,
        sha256,
        name,
        mod_id,
        mod_ids,
        version,
        authors: metadata.authors,
        description: metadata.description,
        loaders: metadata.loaders,
        minecraft_versions: metadata.minecraft_versions,
        minecraft_dependency: metadata.minecraft_dependency,
        loader_dependency: metadata.loader_dependency,
        environment: metadata.environment,
        icon_cache_key: icon.as_ref().map(|icon| icon.key.clone()),
        icon_width: icon.as_ref().map(|icon| icon.width),
        icon_height: icon.as_ref().map(|icon| icon.height),
        already_installed,
        duplicate_file,
        duplicate_in_batch: false,
        batch_conflicts: Vec::new(),
        same_mod_id_installed,
        same_mod_id_versions,
        installed_matches,
        existing_relative_path,
        replace_targets,
        safe_to_import,
        can_import,
        requires_confirmation,
        error,
        warnings,
        parse_error,
    }
}

fn failed_candidate(source_path: &str, error: String) -> LocalModCandidate {
    let fallback = Path::new(source_path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(source_path);
    let name = fallback_mod_name(fallback);
    LocalModCandidate {
        source_path: source_path.to_string(),
        file_name: fallback.to_string(),
        size: 0,
        sha256: String::new(),
        name: name.clone(),
        mod_id: name.clone(),
        mod_ids: vec![name],
        version: String::new(),
        authors: Vec::new(),
        description: String::new(),
        loaders: Vec::new(),
        minecraft_versions: Vec::new(),
        minecraft_dependency: None,
        loader_dependency: None,
        environment: None,
        icon_cache_key: None,
        icon_width: None,
        icon_height: None,
        already_installed: false,
        duplicate_file: false,
        duplicate_in_batch: false,
        batch_conflicts: Vec::new(),
        same_mod_id_installed: false,
        same_mod_id_versions: Vec::new(),
        installed_matches: Vec::new(),
        existing_relative_path: None,
        replace_targets: Vec::new(),
        safe_to_import: false,
        can_import: false,
        requires_confirmation: false,
        error: Some(error),
        warnings: Vec::new(),
        parse_error: None,
    }
}

fn validate_source_path(source_path: &str) -> std::result::Result<PathBuf, String> {
    if source_path.trim().is_empty()
        || source_path.chars().count() > 4096
        || source_path.contains('\0')
    {
        return Err("本地模组路径为空或格式非法".to_string());
    }
    let path = PathBuf::from(source_path);
    if !path.is_absolute() {
        return Err(format!("本地模组路径必须是绝对路径：{source_path}"));
    }
    let mut current = PathBuf::new();
    let components = path.components().collect::<Vec<_>>();
    for (index, component) in components.iter().enumerate() {
        match component {
            Component::Prefix(_) | Component::RootDir => current.push(component.as_os_str()),
            Component::Normal(segment) => {
                current.push(segment);
                let metadata = fs::symlink_metadata(&current).map_err(|error| {
                    format!("无法检查本地模组路径 {}：{error}", current.display())
                })?;
                if is_link_or_reparse(&metadata) {
                    return Err(format!(
                        "本地模组路径包含符号链接或重解析点：{}",
                        current.display()
                    ));
                }
                let is_last = index + 1 == components.len();
                if is_last {
                    if !metadata.is_file() {
                        return Err(format!("本地模组不是普通文件：{}", current.display()));
                    }
                    if metadata.len() > MAX_LOCAL_MOD_BYTES {
                        return Err(format!(
                            "本地模组过大：{} 字节，上限为 {MAX_LOCAL_MOD_BYTES}",
                            metadata.len()
                        ));
                    }
                } else if !metadata.is_dir() {
                    return Err(format!(
                        "本地模组路径中的父级不是目录：{}",
                        current.display()
                    ));
                }
            }
            Component::CurDir | Component::ParentDir => {
                return Err(format!("本地模组路径包含非法组件：{source_path}"));
            }
        }
    }
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| "本地模组文件名不是有效 UTF-8".to_string())?;
    validate_local_jar_name(file_name).map_err(|error| format!("{error:#}"))?;
    Ok(path)
}

fn normalize_selected_path(value: &str) -> String {
    let normalized = value.trim().replace('\\', "/").to_ascii_lowercase();
    normalized
        .strip_prefix("mods/")
        .unwrap_or(&normalized)
        .to_string()
}

fn summarize_inspection(items: &[LocalModCandidate]) -> LocalModInspectionSummary {
    LocalModInspectionSummary {
        total: items.len(),
        safe_to_import: items.iter().filter(|item| item.safe_to_import).count(),
        can_import: items.iter().filter(|item| item.can_import).count(),
        already_installed: items.iter().filter(|item| item.already_installed).count(),
        requires_confirmation: items
            .iter()
            .filter(|item| item.requires_confirmation)
            .count(),
        duplicate_in_batch: items.iter().filter(|item| item.duplicate_in_batch).count(),
        blocked: items
            .iter()
            .filter(|item| !item.can_import && !item.already_installed && !item.duplicate_in_batch)
            .count(),
    }
}

fn import_item_from_candidate(
    candidate: &LocalModCandidate,
    status: LocalModImportStatus,
    relative_path: Option<String>,
    replaced_paths: Vec<String>,
    message: String,
) -> LocalModImportItem {
    LocalModImportItem {
        source_path: candidate.source_path.clone(),
        file_name: candidate.file_name.clone(),
        sha256: candidate.sha256.clone(),
        name: candidate.name.clone(),
        mod_id: candidate.mod_id.clone(),
        mod_ids: candidate.mod_ids.clone(),
        version: candidate.version.clone(),
        icon_cache_key: candidate.icon_cache_key.clone(),
        status,
        relative_path,
        replaced_paths,
        message,
    }
}

fn cancelled_item(source_path: &str) -> LocalModImportItem {
    let fallback = Path::new(source_path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(source_path)
        .to_string();
    let name = fallback_mod_name(&fallback);
    LocalModImportItem {
        source_path: source_path.to_string(),
        file_name: fallback,
        sha256: String::new(),
        name: name.clone(),
        mod_id: name.clone(),
        mod_ids: vec![name],
        version: String::new(),
        icon_cache_key: None,
        status: LocalModImportStatus::Cancelled,
        relative_path: None,
        replaced_paths: Vec::new(),
        message: "导入已取消".to_string(),
    }
}

fn summarize_import(
    mods_dir: &Path,
    items: Vec<LocalModImportItem>,
    cancelled: bool,
) -> LocalModImportReport {
    let count = |status| items.iter().filter(|item| item.status == status).count();
    LocalModImportReport {
        mods_dir: mods_dir.to_path_buf(),
        imported: count(LocalModImportStatus::Imported),
        replaced: count(LocalModImportStatus::Replaced),
        skipped: count(LocalModImportStatus::SkippedDuplicate),
        needs_confirmation: count(LocalModImportStatus::NeedsConfirmation),
        conflicts: count(LocalModImportStatus::Conflict),
        failed: count(LocalModImportStatus::Failed),
        items,
        cancelled,
    }
}

struct ReplaceTarget {
    relative_path: String,
    destination: PathBuf,
    expected_sha256: String,
}

impl ReplaceTarget {
    fn replaceable_now(&self, ownership: &OwnershipState, installed: &[InstalledMod]) -> bool {
        let Some(record) = installed
            .iter()
            .find(|item| item.relative_path.eq_ignore_ascii_case(&self.relative_path))
        else {
            return false;
        };
        ownership.allows_replacement(record)
    }
}

fn resolve_replace_targets(
    mods_dir: &Path,
    candidate: &LocalModCandidate,
    installed: &mut [InstalledMod],
) -> Result<Vec<ReplaceTarget>> {
    let mut targets = Vec::new();
    for relative_path in &candidate.replace_targets {
        let Some(installed_mod) = installed
            .iter_mut()
            .find(|item| item.relative_path.eq_ignore_ascii_case(relative_path))
        else {
            bail!("待替换模组不存在：{relative_path}");
        };
        let destination = mods_dir.join(&installed_mod.file_name);
        let metadata = fs::symlink_metadata(&destination)
            .with_context(|| format!("检查待替换模组 {} 失败", destination.display()))?;
        if is_link_or_reparse(&metadata) || !metadata.is_file() {
            bail!("待替换模组不是普通文件：{}", destination.display());
        }
        let current_hash = sha256_file(&destination)?;
        if !current_hash.eq_ignore_ascii_case(&installed_mod.sha256) {
            bail!("待替换模组内容已发生变化：{relative_path}");
        }
        installed_mod.sha256 = current_hash.clone();
        targets.push(ReplaceTarget {
            relative_path: installed_mod.relative_path.clone(),
            destination,
            expected_sha256: current_hash,
        });
    }
    Ok(targets)
}

struct StagedMod {
    path: PathBuf,
    size: u64,
}

fn stage_source_copy(
    mods_dir: &Path,
    source: &Path,
    expected_sha256: &str,
    cancel: &CancelToken,
) -> Result<StagedMod> {
    let source = validate_source_path(source.to_str().context("本地模组源路径不是有效 UTF-8")?)
        .map_err(anyhow::Error::msg)?;
    let source_metadata = fs::symlink_metadata(&source)
        .with_context(|| format!("检查本地模组 {} 失败", source.display()))?;
    if is_link_or_reparse(&source_metadata) || !source_metadata.is_file() {
        bail!("本地模组源不是普通文件：{}", source.display());
    }
    if source_metadata.len() > MAX_LOCAL_MOD_BYTES {
        bail!("本地模组超过大小限制");
    }
    let (temporary_path, mut temporary_file) = create_import_temp_file(mods_dir)?;
    let result = (|| -> Result<u64> {
        let mut source_file = File::open(&source)
            .with_context(|| format!("打开本地模组 {} 失败", source.display()))?;
        let mut hasher = Sha256::new();
        let mut buffer = [0_u8; 64 * 1024];
        let mut copied = 0_u64;
        loop {
            if cancel.is_cancelled() {
                bail!("本地模组导入已取消");
            }
            let read = source_file
                .read(&mut buffer)
                .with_context(|| format!("读取本地模组 {} 失败", source.display()))?;
            if read == 0 {
                break;
            }
            copied = copied.saturating_add(read as u64);
            if copied > MAX_LOCAL_MOD_BYTES {
                bail!("本地模组在复制期间超过大小限制");
            }
            hasher.update(&buffer[..read]);
            temporary_file
                .write_all(&buffer[..read])
                .context("写入模组临时文件失败")?;
        }
        let actual_sha256 = hex::encode(hasher.finalize());
        if !actual_sha256.eq_ignore_ascii_case(expected_sha256) {
            bail!("源文件在检查后发生变化，请重新检查后再导入");
        }
        temporary_file.sync_all().context("同步模组临时文件失败")?;
        Ok(copied)
    })();
    drop(temporary_file);
    match result {
        Ok(size) => Ok(StagedMod {
            path: temporary_path,
            size,
        }),
        Err(error) => {
            let _ = fs::remove_file(&temporary_path);
            Err(error)
        }
    }
}

fn create_import_temp_file(directory: &Path) -> Result<(PathBuf, File)> {
    let unique = unix_nanos();
    let counter = IMPORT_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    for attempt in 0..32_u32 {
        let path = directory.join(format!(
            ".mossbridge-import-{}-{unique}-{counter}-{attempt}.tmp",
            std::process::id()
        ));
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("创建模组导入临时文件 {} 失败", path.display()));
            }
        }
    }
    bail!("无法在 {} 分配唯一的导入临时文件", directory.display())
}

fn commit_staged_mod(
    mods_dir: &Path,
    staged: &StagedMod,
    file_name: &str,
    targets: &[ReplaceTarget],
) -> Result<()> {
    validate_local_jar_name(file_name)?;
    let staged_metadata = fs::symlink_metadata(&staged.path)
        .with_context(|| format!("检查模组临时文件 {} 失败", staged.path.display()))?;
    if is_link_or_reparse(&staged_metadata)
        || !staged_metadata.is_file()
        || staged_metadata.len() != staged.size
    {
        bail!("模组临时文件不安全或大小不一致");
    }
    let destination = mods_dir.join(file_name);
    let normalized_targets = targets
        .iter()
        .map(|target| {
            let metadata = fs::symlink_metadata(&target.destination)
                .with_context(|| format!("检查替换目标 {} 失败", target.destination.display()))?;
            if is_link_or_reparse(&metadata) || !metadata.is_file() {
                bail!("替换目标不是普通文件：{}", target.destination.display());
            }
            let current_hash = sha256_file(&target.destination)?;
            if !current_hash.eq_ignore_ascii_case(&target.expected_sha256) {
                bail!("替换目标内容已发生变化：{}", target.relative_path);
            }
            Ok(())
        })
        .collect::<Result<Vec<_>>>();
    normalized_targets?;
    if fs::symlink_metadata(&destination).is_ok()
        && !targets
            .iter()
            .any(|target| target.destination == destination)
    {
        bail!("目标文件在导入期间出现：{}", destination.display());
    }

    let mut backups = Vec::<(PathBuf, PathBuf)>::new();
    for target in targets {
        let backup = unique_backup_path(mods_dir)?;
        if let Err(error) = fs::rename(&target.destination, &backup) {
            for (original, backup) in backups.iter().rev() {
                let _ = fs::rename(backup, original);
            }
            return Err(error)
                .with_context(|| format!("备份已有模组 {} 失败", target.destination.display()));
        }
        backups.push((target.destination.clone(), backup));
    }
    if fs::symlink_metadata(&destination).is_ok() {
        for (original, backup) in backups.iter().rev() {
            let _ = fs::rename(backup, original);
        }
        bail!("目标文件在导入期间出现：{}", destination.display());
    }
    match fs::rename(&staged.path, &destination) {
        Ok(()) => {}
        Err(error) => {
            for (original, backup) in backups.iter().rev() {
                let _ = fs::rename(backup, original);
            }
            let _ = fs::remove_file(&staged.path);
            return Err(error)
                .with_context(|| format!("安装模组到 {} 失败", destination.display()));
        }
    }
    for (_, backup) in backups {
        let _ = fs::remove_file(backup);
    }
    Ok(())
}

fn unique_backup_path(mods_dir: &Path) -> Result<PathBuf> {
    let unique = unix_nanos();
    let counter = IMPORT_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    for attempt in 0..32_u32 {
        let path = mods_dir.join(format!(
            ".mossbridge-import-backup-{}-{unique}-{counter}-{attempt}.tmp",
            std::process::id()
        ));
        if fs::symlink_metadata(&path).is_err() {
            return Ok(path);
        }
    }
    bail!("无法在 {} 分配模组替换备份文件", mods_dir.display())
}

fn unix_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::{
        LocalModImportOptions, LocalModImportStatus, import_local_mods, inspect_local_mods,
        stage_source_copy,
    };
    use crate::mod_cache::ModCache;
    use crate::mod_icons::test_png;
    use crate::mod_test_support::{TestDirectory, fabric_jar, write_jar_entries};
    use crate::mods::{scan_instance_mods_with_cache, sha256_file};
    use crate::ownership::{FileProtection, ManagedFileRecord, ManagedFileStore};
    use crate::task::CancelToken;
    use serde_json::json;
    use std::fs;

    fn cache_for(temp: &TestDirectory) -> ModCache {
        ModCache::new(temp.cache_root())
    }

    #[test]
    fn inspects_and_imports_fabric_mod_with_real_icon_cache() {
        let temp = TestDirectory::new("import-single");
        let game_root = temp.game_root();
        let source = temp.path.join("downloads/example-mod.jar");
        let icon = test_png(128, 128);
        fabric_jar(
            &source,
            "example_mod",
            "Example Mod",
            "1.2.3",
            Some(("assets/example/icon.png", &icon)),
        );
        let mut cache = cache_for(&temp);
        let inspection = inspect_local_mods(
            &game_root,
            &mut cache,
            &[source.to_string_lossy().into_owned()],
        )
        .unwrap();
        assert_eq!(inspection.summary.total, 1);
        assert_eq!(inspection.summary.can_import, 1);
        let candidate = &inspection.items[0];
        assert_eq!(candidate.name, "Example Mod");
        assert_eq!(candidate.mod_id, "example_mod");
        assert_eq!(candidate.mod_ids, ["example_mod"]);
        assert_eq!(candidate.version, "1.2.3");
        assert_eq!(candidate.authors, ["Alice", "Bob"]);
        assert_eq!(candidate.loaders, ["fabric"]);
        assert_eq!(candidate.minecraft_versions, ["1.21.x"]);
        assert!(candidate.safe_to_import);
        assert!(candidate.can_import);
        assert!(!candidate.requires_confirmation);
        assert_eq!(candidate.icon_width, Some(128));
        assert_eq!(candidate.icon_height, Some(128));
        let icon_key = candidate.icon_cache_key.clone().expect("icon key");
        assert!(cache.get_icon_payload(&icon_key).unwrap().is_some());
        assert_eq!(fs::read_dir(game_root.join("mods")).unwrap().count(), 0);

        let report = import_local_mods(
            &game_root,
            &mut cache,
            &[source.to_string_lossy().into_owned()],
            &LocalModImportOptions::default(),
            &CancelToken::new(),
        )
        .unwrap();
        assert_eq!(report.imported, 1);
        assert_eq!(report.failed, 0);
        assert_eq!(report.items[0].status, LocalModImportStatus::Imported);
        assert_eq!(
            report.items[0].relative_path.as_deref(),
            Some("mods/example-mod.jar")
        );
        assert!(
            source.is_file(),
            "source jar must never be moved or deleted"
        );
        assert_eq!(
            fs::read(game_root.join("mods/example-mod.jar")).unwrap(),
            fs::read(&source).unwrap()
        );
        let installed = scan_instance_mods_with_cache(&game_root, &mut cache).unwrap();
        assert_eq!(installed.cache_hits, 1);
        assert_eq!(
            installed
                .find("mods/example-mod.jar")
                .unwrap()
                .icon_cache_key
                .as_deref(),
            Some(icon_key.as_str())
        );
    }

    #[test]
    fn fabric_multi_size_icons_choose_highest_valid_resolution() {
        let temp = TestDirectory::new("import-multi-icon");
        let game_root = temp.game_root();
        let source = temp.path.join("downloads/multi-size.jar");
        let metadata = serde_json::to_vec(&json!({
            "id": "multi_icon",
            "version": "1.0.0",
            "name": "Multi Icon",
            "icon": {
                "32": "assets/icon32.png",
                "128": "assets/icon128.png",
                "64": "assets/icon64.png"
            }
        }))
        .unwrap();
        let icon_32 = test_png(32, 32);
        let icon_64 = test_png(64, 64);
        let icon_128 = test_png(128, 128);
        write_jar_entries(
            &source,
            &[
                ("fabric.mod.json", &metadata),
                ("assets/icon32.png", &icon_32),
                ("assets/icon64.png", &icon_64),
                ("assets/icon128.png", &icon_128),
            ],
        );
        let mut cache = cache_for(&temp);
        let inspection =
            inspect_local_mods(&game_root, &mut cache, &[source.to_string_lossy().into()]).unwrap();
        let candidate = &inspection.items[0];
        assert_eq!(candidate.icon_width, Some(128));
        assert_eq!(candidate.icon_height, Some(128));
        let payload = cache
            .get_icon_payload(candidate.icon_cache_key.as_deref().unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(payload.bytes as usize, icon_128.len());
    }

    #[test]
    fn forge_and_neoforge_metadata_and_icon_failures_are_isolated() {
        let temp = TestDirectory::new("import-forge-neoforge");
        let game_root = temp.game_root();
        let downloads = temp.path.join("downloads");
        fs::create_dir_all(&downloads).unwrap();
        let forge = downloads.join("forge.jar");
        let forge_toml = br#"
[[mods]]
modId = "forge_one"
displayName = "Forge One"
version = "3.1.0"
authors = ["Dave"]
logoFile = "forge-logo.png"
[[dependencies.forge_one]]
modId = "minecraft"
versionRange = "[1.21,1.22)"
"#;
        let forge_icon = test_png(96, 96);
        write_jar_entries(
            &forge,
            &[
                ("META-INF/mods.toml", forge_toml.as_slice()),
                ("forge-logo.png", &forge_icon),
            ],
        );
        let neoforge = downloads.join("neoforge.jar");
        let neoforge_toml = br#"
[[mods]]
modId = "neo_one"
displayName = "Neo One"
version = "4.0.0"
logoFile = "assets/broken.png"
"#;
        write_jar_entries(
            &neoforge,
            &[
                ("META-INF/neoforge.mods.toml", neoforge_toml.as_slice()),
                ("assets/broken.png", b"not a png"),
            ],
        );
        let missing_icon = downloads.join("missing-icon.jar");
        fabric_jar(&missing_icon, "missing_icon", "Missing Icon", "1.0.0", None);
        let mut cache = cache_for(&temp);
        let paths = [
            forge.to_string_lossy().into_owned(),
            neoforge.to_string_lossy().into_owned(),
            missing_icon.to_string_lossy().into_owned(),
        ];
        let inspection = inspect_local_mods(&game_root, &mut cache, &paths).unwrap();
        assert_eq!(inspection.items.len(), 3);
        assert_eq!(inspection.items[0].mod_id, "forge_one");
        assert_eq!(inspection.items[0].loaders, ["forge"]);
        assert_eq!(inspection.items[0].minecraft_versions, ["[1.21,1.22)"]);
        assert_eq!(inspection.items[0].icon_width, Some(96));
        assert!(inspection.items[0].icon_cache_key.is_some());

        assert_eq!(inspection.items[1].mod_id, "neo_one");
        assert_eq!(inspection.items[1].loaders, ["neoforge"]);
        assert!(inspection.items[1].safe_to_import);
        assert!(inspection.items[1].can_import);
        assert!(inspection.items[1].icon_cache_key.is_none());
        assert!(inspection.items[1].icon_width.is_none());

        assert!(inspection.items[2].safe_to_import);
        assert!(inspection.items[2].icon_cache_key.is_none());
    }

    #[test]
    fn batch_import_reports_duplicates_partial_failures_and_unsafe_archives() {
        let temp = TestDirectory::new("import-batch");
        let game_root = temp.game_root();
        let downloads = temp.path.join("downloads");
        fs::create_dir_all(&downloads).unwrap();
        let first = downloads.join("first.jar");
        let second = downloads.join("second.jar");
        let duplicate = downloads.join("first-copy.jar");
        let invalid = downloads.join("invalid.jar");
        let traversal = downloads.join("traversal.jar");
        let icon = test_png(32, 32);
        fabric_jar(
            &first,
            "batch_first",
            "First",
            "1.0.0",
            Some(("icon.png", &icon)),
        );
        fabric_jar(&second, "batch_second", "Second", "1.0.0", None);
        fs::copy(&first, &duplicate).unwrap();
        fs::write(&invalid, b"not a zip archive").unwrap();
        write_jar_entries(
            &traversal,
            &[
                (
                    "fabric.mod.json",
                    br#"{"id":"evil","version":"1.0.0"}"#.as_slice(),
                ),
                ("../outside.txt", b"escape".as_slice()),
            ],
        );
        let paths = [
            first.to_string_lossy().into_owned(),
            second.to_string_lossy().into_owned(),
            duplicate.to_string_lossy().into_owned(),
            invalid.to_string_lossy().into_owned(),
            traversal.to_string_lossy().into_owned(),
        ];
        let mut cache = cache_for(&temp);
        let inspection = inspect_local_mods(&game_root, &mut cache, &paths).unwrap();
        assert_eq!(inspection.summary.total, 5);
        assert_eq!(inspection.summary.safe_to_import, 3);
        assert_eq!(inspection.summary.duplicate_in_batch, 1);
        assert!(inspection.items[2].duplicate_in_batch);
        assert!(inspection.items[3].error.is_some());
        assert!(
            inspection.items[4]
                .error
                .as_deref()
                .unwrap()
                .contains("目录穿越")
        );

        let report = import_local_mods(
            &game_root,
            &mut cache,
            &paths,
            &LocalModImportOptions::default(),
            &CancelToken::new(),
        )
        .unwrap();
        assert_eq!(report.imported, 2);
        assert_eq!(report.skipped, 1);
        assert_eq!(report.failed, 2);
        assert_eq!(report.conflicts, 0);
        assert_eq!(
            report
                .items
                .iter()
                .map(|item| item.status)
                .collect::<Vec<_>>(),
            vec![
                LocalModImportStatus::Imported,
                LocalModImportStatus::Imported,
                LocalModImportStatus::SkippedDuplicate,
                LocalModImportStatus::Failed,
                LocalModImportStatus::Failed,
            ]
        );
        assert!(first.is_file() && second.is_file() && duplicate.is_file());
        assert!(game_root.join("mods/first.jar").is_file());
        assert!(game_root.join("mods/second.jar").is_file());
        assert!(!game_root.join("mods/invalid.jar").exists());
        assert!(!game_root.join("mods/traversal.jar").exists());
    }

    #[test]
    fn existing_versions_require_confirmation_and_replace_old_files() {
        let temp = TestDirectory::new("import-replace");
        let game_root = temp.game_root();
        let downloads = temp.path.join("downloads");
        fs::create_dir_all(&downloads).unwrap();
        let old_source = downloads.join("demo-1.0.jar");
        let new_source = downloads.join("demo-2.0.jar");
        let old_icon = test_png(48, 48);
        let new_icon = test_png(128, 128);
        fabric_jar(
            &old_source,
            "demo_mod",
            "Demo",
            "1.0.0",
            Some(("icon.png", &old_icon)),
        );
        fabric_jar(
            &new_source,
            "demo_mod",
            "Demo",
            "2.0.0",
            Some(("icon.png", &new_icon)),
        );
        let mut cache = cache_for(&temp);
        let first = import_local_mods(
            &game_root,
            &mut cache,
            &[old_source.to_string_lossy().into_owned()],
            &LocalModImportOptions::default(),
            &CancelToken::new(),
        )
        .unwrap();
        assert_eq!(first.imported, 1);
        assert!(game_root.join("mods/demo-1.0.jar").is_file());

        let new_path = new_source.to_string_lossy().into_owned();
        let inspection =
            inspect_local_mods(&game_root, &mut cache, std::slice::from_ref(&new_path)).unwrap();
        let candidate = &inspection.items[0];
        assert!(candidate.same_mod_id_installed);
        assert_eq!(candidate.same_mod_id_versions.len(), 1);
        assert!(candidate.requires_confirmation);
        assert!(candidate.can_import);
        assert_eq!(candidate.replace_targets, ["mods/demo-1.0.jar"]);

        let confirmation = import_local_mods(
            &game_root,
            &mut cache,
            std::slice::from_ref(&new_path),
            &LocalModImportOptions::default(),
            &CancelToken::new(),
        )
        .unwrap();
        assert_eq!(confirmation.needs_confirmation, 1);
        assert!(game_root.join("mods/demo-1.0.jar").is_file());
        assert!(!game_root.join("mods/demo-2.0.jar").exists());

        let replaced = import_local_mods(
            &game_root,
            &mut cache,
            std::slice::from_ref(&new_path),
            &LocalModImportOptions {
                replace_existing: false,
                replace_paths: vec!["demo-1.0.jar".to_string()],
            },
            &CancelToken::new(),
        )
        .unwrap();
        assert_eq!(replaced.replaced, 1);
        assert_eq!(replaced.items[0].status, LocalModImportStatus::Replaced);
        assert_eq!(replaced.items[0].replaced_paths, ["mods/demo-1.0.jar"]);
        assert!(!game_root.join("mods/demo-1.0.jar").exists());
        assert!(game_root.join("mods/demo-2.0.jar").is_file());
        assert!(new_source.is_file());
        let installed = scan_instance_mods_with_cache(&game_root, &mut cache).unwrap();
        assert_eq!(
            installed.find("mods/demo-2.0.jar").unwrap().version,
            "2.0.0"
        );
        let leftovers = fs::read_dir(game_root.join("mods"))
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(leftovers, vec!["demo-2.0.jar".to_string()]);

        let duplicate = import_local_mods(
            &game_root,
            &mut cache,
            &[new_path],
            &LocalModImportOptions::default(),
            &CancelToken::new(),
        )
        .unwrap();
        assert_eq!(duplicate.skipped, 1);
        assert_eq!(
            duplicate.items[0].status,
            LocalModImportStatus::SkippedDuplicate
        );

        let same_name_source = downloads.join("demo-2.0.jar");
        fabric_jar(
            &same_name_source,
            "different_mod",
            "Different",
            "9.0.0",
            None,
        );
        let same_name_path = same_name_source.to_string_lossy().into_owned();
        let same_name_inspection = inspect_local_mods(
            &game_root,
            &mut cache,
            std::slice::from_ref(&same_name_path),
        )
        .unwrap();
        assert!(same_name_inspection.items[0].requires_confirmation);
        assert!(
            same_name_inspection.items[0]
                .installed_matches
                .iter()
                .any(|item| item.same_file_name)
        );
        let confirmed = import_local_mods(
            &game_root,
            &mut cache,
            &[same_name_path],
            &LocalModImportOptions {
                replace_existing: true,
                replace_paths: Vec::new(),
            },
            &CancelToken::new(),
        )
        .unwrap();
        assert_eq!(confirmed.replaced, 1);
        let installed = scan_instance_mods_with_cache(&game_root, &mut cache).unwrap();
        assert_eq!(
            installed.find("mods/demo-2.0.jar").unwrap().mod_id,
            "different_mod"
        );
        assert!(same_name_source.is_file());
    }

    #[test]
    fn same_batch_mod_versions_conflict_without_last_write_wins() {
        let temp = TestDirectory::new("import-batch-versions");
        let game_root = temp.game_root();
        let downloads = temp.path.join("downloads");
        fs::create_dir_all(&downloads).unwrap();
        let version_one = downloads.join("same-1.jar");
        let version_two = downloads.join("same-2.jar");
        fabric_jar(&version_one, "same_mod", "Same", "1.0.0", None);
        fabric_jar(&version_two, "same_mod", "Same", "2.0.0", None);
        let paths = [
            version_one.to_string_lossy().into_owned(),
            version_two.to_string_lossy().into_owned(),
        ];
        let mut cache = cache_for(&temp);
        let inspection = inspect_local_mods(&game_root, &mut cache, &paths).unwrap();
        assert!(inspection.items[0].can_import);
        assert!(!inspection.items[1].can_import);
        assert!(
            inspection.items[1]
                .batch_conflicts
                .iter()
                .any(|message| message.contains("同一 Mod ID"))
        );
        let report = import_local_mods(
            &game_root,
            &mut cache,
            &paths,
            &LocalModImportOptions {
                replace_existing: true,
                replace_paths: Vec::new(),
            },
            &CancelToken::new(),
        )
        .unwrap();
        assert_eq!(report.imported, 1);
        assert_eq!(report.conflicts, 1);
        assert_eq!(report.items[1].status, LocalModImportStatus::Conflict);
        assert!(report.items[1].message.contains("同一 Mod ID"));
        assert!(game_root.join("mods/same-1.jar").is_file());
        assert!(!game_root.join("mods/same-2.jar").exists());
        assert!(version_one.is_file() && version_two.is_file());
    }

    #[test]
    fn illegal_paths_and_managed_files_cannot_be_replaced() {
        let temp = TestDirectory::new("import-safety");
        let game_root = temp.game_root();
        let downloads = temp.path.join("downloads");
        fs::create_dir_all(&downloads).unwrap();
        let valid = downloads.join("managed.jar");
        fabric_jar(&valid, "managed_mod", "Managed", "1.0.0", None);
        let mut cache = cache_for(&temp);
        for illegal in [
            "../outside.jar".to_string(),
            downloads
                .join("not-a-jar.zip")
                .to_string_lossy()
                .into_owned(),
            downloads.to_string_lossy().into_owned(),
            "relative.jar".to_string(),
        ] {
            let inspection = inspect_local_mods(&game_root, &mut cache, &[illegal]).unwrap();
            assert!(!inspection.items[0].safe_to_import);
            assert!(!inspection.items[0].can_import);
            assert!(inspection.items[0].error.is_some());
        }
        let linked_source = downloads.join("linked.jar");
        if create_file_link(&valid, &linked_source).is_ok() {
            let inspection = inspect_local_mods(
                &game_root,
                &mut cache,
                &[linked_source.to_string_lossy().into_owned()],
            )
            .unwrap();
            assert!(!inspection.items[0].safe_to_import);
            assert!(
                inspection.items[0]
                    .error
                    .as_deref()
                    .unwrap()
                    .contains("重解析点")
                    || inspection.items[0]
                        .error
                        .as_deref()
                        .unwrap()
                        .contains("符号链接")
            );
        }
        import_local_mods(
            &game_root,
            &mut cache,
            &[valid.to_string_lossy().into_owned()],
            &LocalModImportOptions::default(),
            &CancelToken::new(),
        )
        .unwrap();
        let installed_path = game_root.join("mods/managed.jar");
        let installed_hash = sha256_file(&installed_path).unwrap();
        let mut store = ManagedFileStore {
            files: vec![ManagedFileRecord {
                relative_path: "mods/managed.jar".to_string(),
                source: "test".to_string(),
                owner: "pack:test-pack".to_string(),
                expected_sha256: installed_hash.clone(),
                applied_sha256: installed_hash,
                updated_at: 0,
                protection: FileProtection::Managed,
            }],
            ..ManagedFileStore::default()
        };
        store.persist(&game_root).unwrap();
        let replacement_source = downloads.join("managed.jar");
        let existing_bytes = fs::read(&valid).unwrap();
        fabric_jar(&replacement_source, "managed_mod", "Managed", "2.0.0", None);
        let replacement_path = replacement_source.to_string_lossy().into_owned();
        let inspection = inspect_local_mods(
            &game_root,
            &mut cache,
            std::slice::from_ref(&replacement_path),
        )
        .unwrap();
        assert!(!inspection.items[0].can_import);
        assert!(inspection.items[0].error.is_some());
        let report = import_local_mods(
            &game_root,
            &mut cache,
            &[replacement_path],
            &LocalModImportOptions {
                replace_existing: true,
                replace_paths: Vec::new(),
            },
            &CancelToken::new(),
        )
        .unwrap();
        assert_eq!(report.conflicts, 1);
        assert_eq!(report.items[0].status, LocalModImportStatus::Conflict);
        assert_eq!(
            fs::read(game_root.join("mods/managed.jar")).unwrap(),
            existing_bytes
        );
        assert!(replacement_source.is_file());
    }

    #[test]
    fn cancelled_import_does_not_copy_or_modify_files() {
        let temp = TestDirectory::new("import-cancel");
        let game_root = temp.game_root();
        let valid = temp.path.join("downloads/cancel.jar");
        fabric_jar(&valid, "cancel_mod", "Cancel", "1.0.0", None);
        let mut cache = cache_for(&temp);
        let cancel = CancelToken::new();
        cancel.cancel();
        let report = import_local_mods(
            &game_root,
            &mut cache,
            &[valid.to_string_lossy().into_owned()],
            &LocalModImportOptions::default(),
            &cancel,
        )
        .unwrap();
        assert!(report.cancelled);
        assert_eq!(report.items.len(), 1);
        assert_eq!(report.items[0].status, LocalModImportStatus::Cancelled);
        assert_eq!(fs::read_dir(game_root.join("mods")).unwrap().count(), 0);
        assert!(valid.is_file());
    }

    #[test]
    fn cancelled_staging_copy_removes_its_temporary_file() {
        let temp = TestDirectory::new("import-cancel-staging");
        let game_root = temp.game_root();
        let mods_dir = game_root.join("mods");
        let source = temp.path.join("downloads/cancel-staging.jar");
        fabric_jar(&source, "cancel_staging", "Cancel Staging", "1.0.0", None);
        let sha256 = sha256_file(&source).unwrap();
        let cancel = CancelToken::new();
        cancel.cancel();
        assert!(stage_source_copy(&mods_dir, &source, &sha256, &cancel).is_err());
        assert_eq!(fs::read_dir(&mods_dir).unwrap().count(), 0);
        assert!(source.is_file());
    }

    #[test]
    fn import_statuses_serialize_for_typescript_consumers() {
        assert_eq!(
            serde_json::to_value(LocalModImportStatus::SkippedDuplicate).unwrap(),
            serde_json::json!("skippedDuplicate")
        );
        assert_eq!(
            serde_json::to_value(LocalModImportStatus::NeedsConfirmation).unwrap(),
            serde_json::json!("needsConfirmation")
        );
        assert_eq!(
            serde_json::to_value(LocalModImportOptions::default()).unwrap(),
            serde_json::json!({"replaceExisting": false, "replacePaths": []})
        );
    }

    #[cfg(unix)]
    fn create_file_link(
        source: &std::path::Path,
        destination: &std::path::Path,
    ) -> std::io::Result<()> {
        std::os::unix::fs::symlink(source, destination)
    }

    #[cfg(windows)]
    fn create_file_link(
        source: &std::path::Path,
        destination: &std::path::Path,
    ) -> std::io::Result<()> {
        std::os::windows::fs::symlink_file(source, destination)
    }

    #[cfg(not(any(unix, windows)))]
    fn create_file_link(
        _source: &std::path::Path,
        _destination: &std::path::Path,
    ) -> std::io::Result<()> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "symlinks unsupported",
        ))
    }
}
