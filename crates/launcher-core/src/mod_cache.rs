use crate::mod_icons::{
    ExtractedIcon, MAX_ICON_BYTES, ModIconPayload, cache_key_for_icon, validate_icon,
};
use crate::mod_metadata::{ArchiveAnalysis, analyze_archive};
use crate::paths::{is_link_or_reparse, safe_absolute_directory};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

pub const MOD_CACHE_SCHEMA_VERSION: u32 = 1;
pub const MOD_CACHE_PARSER_VERSION: u32 = 1;
pub const DEFAULT_MOD_CACHE_BYTES: u64 = 64 * 1024 * 1024;
pub const DEFAULT_MOD_CACHE_METADATA_ENTRIES: usize = 2048;
pub const DEFAULT_MOD_CACHE_ICON_ENTRIES: usize = 512;
const MAX_CACHE_RECORD_BYTES: u64 = 256 * 1024;
const CACHE_VERSION_DIR: &str = "v1";
const METADATA_DIR: &str = "metadata";
const ICONS_DIR: &str = "icons";
const ICON_FILE_EXTENSIONS: [&str; 3] = ["png", "jpg", "webp"];
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ModCacheLimits {
    pub max_total_bytes: u64,
    pub max_metadata_entries: usize,
    pub max_icon_entries: usize,
}

impl Default for ModCacheLimits {
    fn default() -> Self {
        Self {
            max_total_bytes: DEFAULT_MOD_CACHE_BYTES,
            max_metadata_entries: DEFAULT_MOD_CACHE_METADATA_ENTRIES,
            max_icon_entries: DEFAULT_MOD_CACHE_ICON_ENTRIES,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModCacheStats {
    pub cache_dir: PathBuf,
    pub metadata_entries: usize,
    pub icon_entries: usize,
    pub total_bytes: u64,
    pub max_total_bytes: u64,
    pub max_metadata_entries: usize,
    pub max_icon_entries: usize,
}

#[derive(Clone, Debug)]
pub struct ModAnalysisOutcome {
    pub analysis: ArchiveAnalysis,
    pub cache_hit: bool,
    pub icon_data_url: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct CacheRecord {
    schema_version: u32,
    parser_version: u32,
    file_sha256: String,
    analysis: ArchiveAnalysis,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CacheKind {
    Metadata,
    Icon,
}

#[derive(Clone, Debug)]
struct CacheEntry {
    kind: CacheKind,
    path: PathBuf,
    size: u64,
    modified: SystemTime,
}

#[derive(Clone, Copy, Debug, Default)]
struct CacheBudget {
    metadata_entries: usize,
    icon_entries: usize,
    total_bytes: u64,
}

pub struct ModCache {
    root: PathBuf,
    limits: ModCacheLimits,
    budget: Option<CacheBudget>,
}

impl ModCache {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        let root = std::path::absolute(&root).unwrap_or(root);
        Self {
            root,
            limits: ModCacheLimits::default(),
            budget: None,
        }
    }

    pub fn with_limits(root: impl Into<PathBuf>, limits: ModCacheLimits) -> Self {
        let mut cache = Self::new(root);
        cache.limits = limits;
        cache
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn load_or_analyze(&mut self, path: &Path, file_sha256: &str) -> ModAnalysisOutcome {
        if let Some(analysis) = self.load_analysis(file_sha256) {
            return ModAnalysisOutcome {
                analysis,
                cache_hit: true,
                icon_data_url: None,
            };
        }

        let analyzed = analyze_archive(path);
        let mut analysis = analyzed.analysis;
        let mut cache_analysis = true;
        if let Some(icon) = analyzed.icon.as_ref() {
            let reference = icon.reference();
            match self.store_icon(icon) {
                Ok(()) if self.icon_is_present(&reference) => {
                    analysis.icon = Some(reference);
                }
                _ => {
                    analysis.icon = None;
                    cache_analysis = false;
                }
            }
        }
        if cache_analysis {
            let _ = self.store_analysis(file_sha256, &analysis);
            if analysis
                .icon
                .as_ref()
                .is_some_and(|icon| !self.icon_is_present(icon))
            {
                analysis.icon = None;
            }
        }
        let icon_data_url = if analysis.icon.is_none() {
            analyzed.icon.as_ref().map(ExtractedIcon::data_url)
        } else {
            None
        };
        ModAnalysisOutcome {
            analysis,
            cache_hit: false,
            icon_data_url,
        }
    }

    pub fn analyze_without_cache(path: &Path) -> ModAnalysisOutcome {
        let analyzed = analyze_archive(path);
        let icon_data_url = analyzed.icon.as_ref().map(ExtractedIcon::data_url);
        ModAnalysisOutcome {
            analysis: analyzed.analysis,
            cache_hit: false,
            icon_data_url,
        }
    }

    pub fn get_icon_payload(&mut self, cache_key: &str) -> Result<Option<ModIconPayload>> {
        let key = normalize_cache_key(cache_key)?;
        self.existing_cache_dirs()?;
        let Some(icon) = self.read_cached_icon(&key)? else {
            return Ok(None);
        };
        Ok(Some(icon.payload(key)))
    }

    pub fn stats(&self) -> Result<ModCacheStats> {
        let entries = self.collect_entries()?;
        let metadata_entries = entries
            .iter()
            .filter(|entry| entry.kind == CacheKind::Metadata)
            .count();
        let icon_entries = entries
            .iter()
            .filter(|entry| entry.kind == CacheKind::Icon)
            .count();
        let total_bytes = entries
            .iter()
            .fold(0_u64, |total, entry| total.saturating_add(entry.size));
        Ok(ModCacheStats {
            cache_dir: self.root.clone(),
            metadata_entries,
            icon_entries,
            total_bytes,
            max_total_bytes: self.limits.max_total_bytes,
            max_metadata_entries: self.limits.max_metadata_entries,
            max_icon_entries: self.limits.max_icon_entries,
        })
    }

    pub fn clear(&mut self) -> Result<ModCacheStats> {
        let entries = self.collect_entries()?;
        for entry in entries {
            match fs::remove_file(&entry.path) {
                Ok(()) => {}
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!("清理模组缓存文件 {} 失败", entry.path.display())
                    });
                }
            }
        }
        self.budget = Some(CacheBudget::default());
        self.stats()
    }

    fn load_analysis(&mut self, file_sha256: &str) -> Option<ArchiveAnalysis> {
        let file_sha256 = normalize_cache_key(file_sha256).ok()?;
        self.existing_cache_dirs().ok()?;
        let path = self.metadata_path(&file_sha256);
        let metadata = fs::symlink_metadata(&path).ok()?;
        if is_link_or_reparse(&metadata)
            || !metadata.is_file()
            || metadata.len() > MAX_CACHE_RECORD_BYTES
        {
            return None;
        }
        let bytes = fs::read(&path).ok()?;
        let record: CacheRecord = serde_json::from_slice(&bytes).ok()?;
        if record.schema_version != MOD_CACHE_SCHEMA_VERSION
            || record.parser_version != MOD_CACHE_PARSER_VERSION
            || record.file_sha256 != file_sha256
        {
            return None;
        }
        if let Some(icon) = &record.analysis.icon
            && !self.icon_is_present(icon)
        {
            return None;
        }
        Some(record.analysis)
    }

    fn store_analysis(&mut self, file_sha256: &str, analysis: &ArchiveAnalysis) -> Result<()> {
        let file_sha256 = normalize_cache_key(file_sha256)?;
        let record = CacheRecord {
            schema_version: MOD_CACHE_SCHEMA_VERSION,
            parser_version: MOD_CACHE_PARSER_VERSION,
            file_sha256: file_sha256.clone(),
            analysis: analysis.clone(),
        };
        let bytes = serde_json::to_vec_pretty(&record).context("序列化模组元数据缓存失败")?;
        if bytes.len() as u64 > MAX_CACHE_RECORD_BYTES {
            bail!("模组元数据缓存记录超出大小限制");
        }
        self.ensure_cache_directory(METADATA_DIR)?;
        let path = self.metadata_path(&file_sha256);
        let existed = regular_file_size(&path)?;
        atomic_write_file(&path, &bytes)?;
        self.note_write(CacheKind::Metadata, &path, bytes.len() as u64, existed)?;
        Ok(())
    }

    fn store_icon(&mut self, icon: &ExtractedIcon) -> Result<()> {
        let key = cache_key_for_icon(&icon.bytes);
        if key != icon.sha256 {
            bail!("模组图标摘要不一致");
        }
        validate_icon(&icon.bytes)?;
        let directory = self.ensure_cache_directory(ICONS_DIR)?;
        let path = directory.join(format!("{key}.{}", icon.file_extension()));
        if read_regular_file_bounded(&path, MAX_ICON_BYTES)
            .ok()
            .flatten()
            .is_some_and(|bytes| bytes == icon.bytes)
        {
            return Ok(());
        }
        let existed = regular_file_size(&path)?;
        atomic_write_file(&path, &icon.bytes)?;
        self.note_write(CacheKind::Icon, &path, icon.bytes.len() as u64, existed)?;
        Ok(())
    }

    fn icon_is_present(&self, icon: &crate::mod_icons::ModIconRef) -> bool {
        let Ok(key) = normalize_cache_key(&icon.key) else {
            return false;
        };
        self.read_cached_icon(&key)
            .ok()
            .flatten()
            .is_some_and(|cached| {
                cached.bytes.len() as u64 == icon.bytes
                    && cached.width == icon.width
                    && cached.height == icon.height
            })
    }

    fn read_cached_icon(&self, key: &str) -> Result<Option<ExtractedIcon>> {
        let Ok(key) = normalize_cache_key(key) else {
            return Ok(None);
        };
        for path in self.icon_paths(&key) {
            let Some(bytes) = read_regular_file_bounded(&path, MAX_ICON_BYTES)? else {
                continue;
            };
            if bytes.len() as u64 > MAX_ICON_BYTES || cache_key_for_icon(&bytes) != key {
                continue;
            }
            if let Ok(icon) = ExtractedIcon::from_bytes(bytes) {
                return Ok(Some(icon));
            }
        }
        Ok(None)
    }

    fn note_write(
        &mut self,
        kind: CacheKind,
        path: &Path,
        new_size: u64,
        previous_size: Option<u64>,
    ) -> Result<()> {
        if self.budget.is_none() {
            self.budget = Some(self.scan_budget()?);
            return self.enforce_limits();
        }
        if let Some(budget) = self.budget.as_mut() {
            match (kind, previous_size) {
                (CacheKind::Metadata, Some(old)) => {
                    budget.total_bytes = budget.total_bytes.saturating_sub(old);
                    budget.total_bytes = budget.total_bytes.saturating_add(new_size);
                }
                (CacheKind::Metadata, None) => {
                    budget.metadata_entries += 1;
                    budget.total_bytes = budget.total_bytes.saturating_add(new_size);
                }
                (CacheKind::Icon, Some(old)) => {
                    budget.total_bytes = budget.total_bytes.saturating_sub(old);
                    budget.total_bytes = budget.total_bytes.saturating_add(new_size);
                }
                (CacheKind::Icon, None) => {
                    budget.icon_entries += 1;
                    budget.total_bytes = budget.total_bytes.saturating_add(new_size);
                }
            }
        }
        let _ = path;
        self.enforce_limits()
    }

    fn enforce_limits(&mut self) -> Result<()> {
        let Some(budget) = self.budget else {
            return Ok(());
        };
        if budget.total_bytes <= self.limits.max_total_bytes
            && budget.metadata_entries <= self.limits.max_metadata_entries
            && budget.icon_entries <= self.limits.max_icon_entries
        {
            return Ok(());
        }
        let mut entries = self.collect_entries()?;
        entries.sort_by(|left, right| {
            left.modified
                .cmp(&right.modified)
                .then_with(|| left.path.cmp(&right.path))
        });
        let mut metadata_entries = entries
            .iter()
            .filter(|entry| entry.kind == CacheKind::Metadata)
            .count();
        let mut icon_entries = entries
            .iter()
            .filter(|entry| entry.kind == CacheKind::Icon)
            .count();
        let mut total_bytes = entries
            .iter()
            .fold(0_u64, |total, entry| total.saturating_add(entry.size));
        for entry in entries {
            let over_total = total_bytes > self.limits.max_total_bytes;
            let over_metadata = entry.kind == CacheKind::Metadata
                && metadata_entries > self.limits.max_metadata_entries;
            let over_icon =
                entry.kind == CacheKind::Icon && icon_entries > self.limits.max_icon_entries;
            if over_total || over_metadata || over_icon {
                match fs::remove_file(&entry.path) {
                    Ok(()) => {}
                    Err(error) if error.kind() == ErrorKind::NotFound => {}
                    Err(error) => {
                        return Err(error).with_context(|| {
                            format!("清理过期模组缓存 {} 失败", entry.path.display())
                        });
                    }
                }
                total_bytes = total_bytes.saturating_sub(entry.size);
                match entry.kind {
                    CacheKind::Metadata => metadata_entries = metadata_entries.saturating_sub(1),
                    CacheKind::Icon => icon_entries = icon_entries.saturating_sub(1),
                }
            }
        }
        self.budget = Some(CacheBudget {
            metadata_entries,
            icon_entries,
            total_bytes,
        });
        Ok(())
    }

    fn scan_budget(&self) -> Result<CacheBudget> {
        let entries = self.collect_entries()?;
        Ok(CacheBudget {
            metadata_entries: entries
                .iter()
                .filter(|entry| entry.kind == CacheKind::Metadata)
                .count(),
            icon_entries: entries
                .iter()
                .filter(|entry| entry.kind == CacheKind::Icon)
                .count(),
            total_bytes: entries
                .iter()
                .fold(0_u64, |total, entry| total.saturating_add(entry.size)),
        })
    }

    fn collect_entries(&self) -> Result<Vec<CacheEntry>> {
        let mut entries = Vec::new();
        let Some(directories) = self.existing_cache_dirs()? else {
            return Ok(entries);
        };
        for (kind, directory) in [
            (CacheKind::Metadata, directories.0),
            (CacheKind::Icon, directories.1),
        ] {
            let metadata = match fs::symlink_metadata(&directory) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("检查模组缓存目录 {} 失败", directory.display()));
                }
            };
            if is_link_or_reparse(&metadata) || !metadata.is_dir() {
                bail!("模组缓存目录不是安全目录：{}", directory.display());
            }
            let extensions: &[&str] = match kind {
                CacheKind::Metadata => &["json"],
                CacheKind::Icon => &ICON_FILE_EXTENSIONS,
            };
            for entry in fs::read_dir(&directory)
                .with_context(|| format!("读取模组缓存目录 {} 失败", directory.display()))?
            {
                let entry = entry
                    .with_context(|| format!("读取模组缓存目录项 {} 失败", directory.display()))?;
                let path = entry.path();
                let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
                    continue;
                };
                if !is_cache_file_name(file_name, extensions) {
                    continue;
                }
                let metadata = match fs::symlink_metadata(&path) {
                    Ok(metadata) => metadata,
                    Err(error) if error.kind() == ErrorKind::NotFound => continue,
                    Err(error) => {
                        return Err(error)
                            .with_context(|| format!("检查模组缓存 {} 失败", path.display()));
                    }
                };
                if is_link_or_reparse(&metadata) || !metadata.is_file() {
                    continue;
                }
                entries.push(CacheEntry {
                    kind,
                    path,
                    size: metadata.len(),
                    modified: metadata.modified().unwrap_or(UNIX_EPOCH),
                });
            }
        }
        Ok(entries)
    }

    fn ensure_cache_directory(&self, child: &str) -> Result<PathBuf> {
        if !self.root.is_absolute() {
            bail!("模组缓存根目录必须是绝对路径：{}", self.root.display());
        }
        let version_root = self.root.join(CACHE_VERSION_DIR);
        safe_absolute_directory(&version_root)
            .with_context(|| format!("创建模组缓存目录 {} 失败", version_root.display()))?;
        let directory = version_root.join(child);
        safe_absolute_directory(&directory)
            .with_context(|| format!("创建模组缓存目录 {} 失败", directory.display()))?;
        Ok(directory)
    }

    fn existing_cache_dirs(&self) -> Result<Option<(PathBuf, PathBuf)>> {
        if !self.root.is_absolute() {
            bail!("模组缓存根目录必须是绝对路径：{}", self.root.display());
        }
        safe_absolute_directory(&self.root)
            .with_context(|| format!("检查模组缓存目录 {} 失败", self.root.display()))?;
        let version_root = self.root.join(CACHE_VERSION_DIR);
        match fs::symlink_metadata(&version_root) {
            Ok(metadata) if is_link_or_reparse(&metadata) || !metadata.is_dir() => {
                bail!("模组缓存版本目录不安全：{}", version_root.display());
            }
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("检查模组缓存目录 {} 失败", version_root.display()));
            }
        }
        let metadata_dir = version_root.join(METADATA_DIR);
        let icons_dir = version_root.join(ICONS_DIR);
        for directory in [&metadata_dir, &icons_dir] {
            match fs::symlink_metadata(directory) {
                Ok(metadata) if is_link_or_reparse(&metadata) || !metadata.is_dir() => {
                    bail!("模组缓存子目录不安全：{}", directory.display());
                }
                Ok(_) => {}
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("检查模组缓存目录 {} 失败", directory.display()));
                }
            }
        }
        Ok(Some((metadata_dir, icons_dir)))
    }

    fn metadata_dir(&self) -> PathBuf {
        self.root.join(CACHE_VERSION_DIR).join(METADATA_DIR)
    }

    fn icons_dir(&self) -> PathBuf {
        self.root.join(CACHE_VERSION_DIR).join(ICONS_DIR)
    }

    fn metadata_path(&self, sha256: &str) -> PathBuf {
        self.metadata_dir().join(format!("{sha256}.json"))
    }

    fn icon_paths(&self, key: &str) -> [PathBuf; 3] {
        let directory = self.icons_dir();
        ICON_FILE_EXTENSIONS.map(|extension| directory.join(format!("{key}.{extension}")))
    }
}

fn normalize_cache_key(value: &str) -> Result<String> {
    let value = value.trim().to_ascii_lowercase();
    if !is_hex_digest(&value) {
        bail!("无效的模组图标或文件缓存键：必须为 64 位 SHA-256 十六进制");
    }
    Ok(value)
}

fn is_hex_digest(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn is_cache_file_name(file_name: &str, extensions: &[&str]) -> bool {
    for extension in extensions {
        if let Some(stem) = file_name.strip_suffix(&format!(".{extension}"))
            && is_hex_digest(stem)
        {
            return true;
        }
    }
    file_name.starts_with('.') && (file_name.contains(".tmp-") || file_name.contains(".previous-"))
}

fn read_regular_file_bounded(path: &Path, max_bytes: u64) -> Result<Option<Vec<u8>>> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("检查模组缓存 {} 失败", path.display()));
        }
    };
    if is_link_or_reparse(&metadata) || !metadata.is_file() || metadata.len() > max_bytes {
        return Ok(None);
    }
    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("读取模组缓存 {} 失败", path.display()));
        }
    };
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .with_context(|| format!("读取模组缓存 {} 失败", path.display()))?;
    if bytes.len() as u64 > max_bytes {
        return Ok(None);
    }
    Ok(Some(bytes))
}

fn regular_file_size(path: &Path) -> Result<Option<u64>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if is_link_or_reparse(&metadata) => {
            bail!("缓存目标是符号链接或重解析点：{}", path.display())
        }
        Ok(metadata) if metadata.is_file() => Ok(Some(metadata.len())),
        Ok(metadata) if metadata.is_dir() => {
            bail!("缓存目标是目录：{}", path.display())
        }
        Ok(_) => Ok(None),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("检查缓存目标 {} 失败", path.display())),
    }
}

fn atomic_write_file(destination: &Path, bytes: &[u8]) -> Result<()> {
    let directory = destination
        .parent()
        .context("cache destination has no parent directory")?;
    let file_name = destination
        .file_name()
        .and_then(|name| name.to_str())
        .context("cache destination has no valid filename")?;
    let unique = unix_nanos();
    let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temporary = directory.join(format!(
        ".{file_name}.tmp-{}-{unique}-{counter}",
        std::process::id()
    ));
    let result = (|| -> Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
            .with_context(|| format!("创建模组缓存临时文件 {} 失败", temporary.display()))?;
        file.write_all(bytes)
            .with_context(|| format!("写入模组缓存临时文件 {} 失败", temporary.display()))?;
        file.sync_all()
            .with_context(|| format!("同步模组缓存临时文件 {} 失败", temporary.display()))?;
        drop(file);
        replace_file(&temporary, destination)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

fn replace_file(temporary: &Path, destination: &Path) -> Result<()> {
    match fs::rename(temporary, destination) {
        Ok(()) => return Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => return Err(error.into()),
        Err(_) => {}
    }
    let metadata = fs::symlink_metadata(destination)
        .with_context(|| format!("检查已有模组缓存 {} 失败", destination.display()))?;
    if is_link_or_reparse(&metadata) || metadata.is_dir() {
        bail!("拒绝覆盖不安全的模组缓存：{}", destination.display());
    }
    let backup_name = format!(
        ".{}.previous-{}-{}",
        destination
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("cache"),
        std::process::id(),
        unix_nanos()
    );
    let backup = destination.with_file_name(backup_name);
    fs::rename(destination, &backup)
        .with_context(|| format!("备份已有模组缓存 {} 失败", destination.display()))?;
    match fs::rename(temporary, destination) {
        Ok(()) => {
            let _ = fs::remove_file(backup);
            Ok(())
        }
        Err(error) => {
            let _ = fs::rename(&backup, destination);
            Err(error).with_context(|| format!("替换模组缓存 {} 失败", destination.display()))
        }
    }
}

fn unix_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::{ModCache, ModCacheLimits};
    use crate::mod_icons::{test_png, test_webp};
    use crate::mod_test_support::{TestDirectory, fabric_jar};
    use crate::mods::scan_instance_mods_with_cache;
    use std::fs;
    use std::thread;
    use std::time::{Duration, Instant};

    #[test]
    fn cache_hits_survive_restart_and_invalidate_on_content_change() {
        let temp = TestDirectory::new("cache-round-trip");
        let game_root = temp.game_root();
        let jar_path = game_root.join("mods/sample.jar");
        let icon_128 = test_png(128, 128);
        fabric_jar(
            &jar_path,
            "cache_mod",
            "Cache Mod",
            "1.0.0",
            Some(("assets/icon.png", &icon_128)),
        );
        let cache_root = temp.cache_root();
        let mut cache = ModCache::new(&cache_root);
        let cold = scan_instance_mods_with_cache(&game_root, &mut cache).unwrap();
        assert_eq!(cold.cache_misses, 1);
        assert_eq!(cold.cache_hits, 0);
        let first = cold.find("mods/sample.jar").unwrap();
        assert_eq!(first.version, "1.0.0");
        assert_eq!(first.mod_ids, ["cache_mod"]);
        assert_eq!(first.minecraft_versions, ["1.21.x"]);
        assert!(first.icon.is_none());
        let first_key = first.icon_cache_key.clone().expect("cached icon key");
        let payload = cache.get_icon_payload(&first_key).unwrap().unwrap();
        assert_eq!(payload.width, 128);
        assert_eq!(payload.height, 128);
        assert!(payload.data_url.starts_with("data:image/png;base64,"));
        assert!(payload.bytes > 0);
        let mods_entries = fs::read_dir(game_root.join("mods")).unwrap().count();
        assert_eq!(mods_entries, 1, "cache must not live in mods");
        assert!(
            cache_root
                .join("v1/metadata")
                .read_dir()
                .unwrap()
                .next()
                .is_some()
        );
        assert!(
            cache_root
                .join("v1/icons")
                .read_dir()
                .unwrap()
                .next()
                .is_some()
        );

        drop(cache);
        let mut cache = ModCache::new(&cache_root);
        let warm = scan_instance_mods_with_cache(&game_root, &mut cache).unwrap();
        assert_eq!(warm.cache_hits, 1);
        assert_eq!(warm.cache_misses, 0);
        assert_eq!(
            warm.find("mods/sample.jar")
                .unwrap()
                .icon_cache_key
                .as_deref(),
            Some(first_key.as_str())
        );

        let icon_64 = test_png(64, 64);
        fabric_jar(
            &jar_path,
            "cache_mod",
            "Cache Mod",
            "2.0.0",
            Some(("assets/icon.png", &icon_64)),
        );
        drop(cache);
        let mut cache = ModCache::new(&cache_root);
        let updated = scan_instance_mods_with_cache(&game_root, &mut cache).unwrap();
        assert_eq!(updated.cache_hits, 0);
        assert_eq!(updated.cache_misses, 1);
        let second = updated.find("mods/sample.jar").unwrap();
        assert_eq!(second.version, "2.0.0");
        let second_key = second.icon_cache_key.clone().expect("updated icon key");
        assert_ne!(first_key, second_key);
        let payload = cache.get_icon_payload(&second_key).unwrap().unwrap();
        assert_eq!(payload.width, 64);

        let metadata_cache_file = cache_root
            .join("v1/metadata")
            .join(format!("{}.json", second.sha256));
        fs::write(&metadata_cache_file, b"{ corrupt").unwrap();
        drop(cache);
        let mut cache = ModCache::new(&cache_root);
        let recovered = scan_instance_mods_with_cache(&game_root, &mut cache).unwrap();
        assert_eq!(recovered.cache_hits, 0);
        assert_eq!(recovered.cache_misses, 1);
        assert_eq!(recovered.find("mods/sample.jar").unwrap().version, "2.0.0");

        let stats = cache.clear().unwrap();
        assert_eq!(stats.metadata_entries, 0);
        assert_eq!(stats.icon_entries, 0);
        assert_eq!(stats.total_bytes, 0);
        assert!(cache.get_icon_payload(&second_key).unwrap().is_none());
        let after_clear = scan_instance_mods_with_cache(&game_root, &mut cache).unwrap();
        assert_eq!(after_clear.cache_misses, 1);
    }

    #[test]
    fn cache_limits_evict_old_entries_and_reject_arbitrary_keys() {
        let temp = TestDirectory::new("cache-limits");
        let game_root = temp.game_root();
        let first_path = game_root.join("mods/first.jar");
        let second_path = game_root.join("mods/second.jar");
        let icon_first = test_png(64, 64);
        let icon_second = test_png(65, 64);
        fabric_jar(
            &first_path,
            "first_mod",
            "First",
            "1.0.0",
            Some(("icon.png", &icon_first)),
        );
        fabric_jar(
            &second_path,
            "second_mod",
            "Second",
            "1.0.0",
            Some(("icon.png", &icon_second)),
        );
        let cache_root = temp.cache_root();
        let limits = ModCacheLimits {
            max_total_bytes: 1024 * 1024,
            max_metadata_entries: 1,
            max_icon_entries: 1,
        };
        let mut cache = ModCache::with_limits(&cache_root, limits);
        let first_report = scan_instance_mods_with_cache(&game_root, &mut cache).unwrap();
        let first_key = first_report
            .find("mods/first.jar")
            .unwrap()
            .icon_cache_key
            .clone()
            .unwrap();
        thread::sleep(Duration::from_millis(25));
        let second_report = scan_instance_mods_with_cache(&game_root, &mut cache).unwrap();
        let second_key = second_report
            .find("mods/second.jar")
            .unwrap()
            .icon_cache_key
            .clone()
            .unwrap();
        assert_ne!(first_key, second_key);
        let stats = cache.stats().unwrap();
        assert!(stats.metadata_entries <= 1);
        assert!(stats.icon_entries <= 1);
        assert!(stats.total_bytes <= limits.max_total_bytes);
        assert!(cache.get_icon_payload(&first_key).unwrap().is_none());
        assert!(cache.get_icon_payload(&second_key).unwrap().is_some());
        assert!(cache.get_icon_payload("../outside.png").is_err());
        assert!(cache.get_icon_payload("not-a-digest").is_err());

        let tiny_root = temp.path.join("tiny-cache");
        let mut tiny = ModCache::with_limits(
            &tiny_root,
            ModCacheLimits {
                max_total_bytes: 1,
                max_metadata_entries: 1,
                max_icon_entries: 1,
            },
        );
        let outcome = tiny.load_or_analyze(&second_path, "a".repeat(64).as_str());
        assert!(!outcome.cache_hit);
        assert!(outcome.analysis.icon.is_none());
        assert!(
            outcome
                .icon_data_url
                .as_deref()
                .is_some_and(|url| url.starts_with("data:image/png;base64,"))
        );
        let tiny_stats = tiny.stats().unwrap();
        assert_eq!(tiny_stats.total_bytes, 0);
    }

    #[test]
    fn webp_archive_icon_roundtrips_across_restart_and_repairs_corrupt_cache() {
        let temp = TestDirectory::new("cache-webp-repair");
        let game_root = temp.game_root();
        let jar_path = game_root.join("mods/webp.jar");
        let webp = test_webp(96, 48);
        fabric_jar(
            &jar_path,
            "webp_mod",
            "WebP Mod",
            "1.0.0",
            Some(("assets/icon.webp", &webp)),
        );
        let cache_root = temp.cache_root();
        let mut cache = ModCache::new(&cache_root);
        let cold = scan_instance_mods_with_cache(&game_root, &mut cache).unwrap();
        let key = cold
            .find("mods/webp.jar")
            .unwrap()
            .icon_cache_key
            .clone()
            .expect("WebP icon cache key");
        let payload = cache.get_icon_payload(&key).unwrap().unwrap();
        assert_eq!(payload.mime_type, "image/webp");
        assert_eq!(payload.width, 96);
        assert_eq!(payload.height, 48);
        assert!(payload.data_url.starts_with("data:image/webp;base64,"));
        assert_eq!(payload.bytes as usize, webp.len());
        assert!(
            cache
                .get_icon_payload(&key.to_ascii_uppercase())
                .unwrap()
                .is_some()
        );

        drop(cache);
        let mut cache = ModCache::new(&cache_root);
        let warm = scan_instance_mods_with_cache(&game_root, &mut cache).unwrap();
        assert_eq!(warm.cache_hits, 1);
        assert_eq!(
            warm.find("mods/webp.jar")
                .unwrap()
                .icon_cache_key
                .as_deref(),
            Some(key.as_str())
        );

        let cached_file = cache_root.join("v1/icons").join(format!("{key}.webp"));
        fs::write(&cached_file, b"corrupt image").unwrap();
        assert!(cache.get_icon_payload(&key).unwrap().is_none());
        drop(cache);
        let mut cache = ModCache::new(&cache_root);
        let repaired = scan_instance_mods_with_cache(&game_root, &mut cache).unwrap();
        assert_eq!(repaired.cache_misses, 1);
        let repaired_key = repaired
            .find("mods/webp.jar")
            .unwrap()
            .icon_cache_key
            .as_deref()
            .expect("repaired icon key");
        assert_eq!(repaired_key, key);
        assert!(cache.get_icon_payload(repaired_key).unwrap().is_some());
    }

    #[test]
    fn identical_content_reuses_cache_across_instances() {
        let temp = TestDirectory::new("cache-cross-instance");
        let first_root = temp.path.join("instance-a");
        let second_root = temp.path.join("instance-b");
        fs::create_dir_all(first_root.join("mods")).unwrap();
        fs::create_dir_all(second_root.join("mods")).unwrap();
        let icon = test_png(64, 64);
        fabric_jar(
            &first_root.join("mods/shared.jar"),
            "shared_mod",
            "Shared",
            "1.0.0",
            Some(("icon.png", &icon)),
        );
        fs::copy(
            first_root.join("mods/shared.jar"),
            second_root.join("mods/renamed.jar"),
        )
        .unwrap();
        let mut cache = ModCache::new(temp.cache_root());
        let first = scan_instance_mods_with_cache(&first_root, &mut cache).unwrap();
        assert_eq!(first.cache_misses, 1);
        let second = scan_instance_mods_with_cache(&second_root, &mut cache).unwrap();
        assert_eq!(second.cache_hits, 1);
        assert_eq!(second.cache_misses, 0);
        assert_eq!(
            first.find("mods/shared.jar").unwrap().icon_cache_key,
            second.find("mods/renamed.jar").unwrap().icon_cache_key
        );
    }

    #[test]
    fn cached_batch_scan_scales_and_reports_measurements() {
        let temp = TestDirectory::new("cache-performance");
        let game_root = temp.game_root();
        let icon = test_png(32, 32);
        let count = 64_usize;
        for index in 0..count {
            fabric_jar(
                &game_root.join(format!("mods/mod-{index:03}.jar")),
                &format!("batch_mod_{index}"),
                &format!("Batch Mod {index}"),
                "1.0.0",
                Some(("assets/icon.png", &icon)),
            );
        }
        let mut cache = ModCache::new(temp.cache_root());
        let cold_started = Instant::now();
        let cold = scan_instance_mods_with_cache(&game_root, &mut cache).unwrap();
        let cold_elapsed = cold_started.elapsed();
        assert_eq!(cold.mods.len(), count);
        assert_eq!(cold.cache_misses, count);
        assert_eq!(cold.cache_hits, 0);

        let warm_started = Instant::now();
        let warm = scan_instance_mods_with_cache(&game_root, &mut cache).unwrap();
        let warm_elapsed = warm_started.elapsed();
        assert_eq!(warm.mods.len(), count);
        assert_eq!(warm.cache_hits, count);
        assert_eq!(warm.cache_misses, 0);
        eprintln!(
            "cached batch scan of {count} mods: cold={cold_elapsed:?}, warm={warm_elapsed:?}"
        );
        assert!(warm_elapsed < Duration::from_secs(5));
    }
}
