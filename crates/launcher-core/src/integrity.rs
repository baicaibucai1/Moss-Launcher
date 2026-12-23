use crate::download::hash_file_sha256;
use crate::paths::is_link_or_reparse;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Process independent file checks in bounded chunks. Keep the original order
/// for deterministic tree hashes and commit the results only on the caller.
pub fn ordered_file_checks<T: Sync, R: Send, S>(
    items: &[T],
    init: impl Fn() -> S + Sync,
    check: impl Fn(&mut S, &T) -> Result<R> + Sync,
) -> Result<Vec<R>> {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;
    let workers = thread::available_parallelism()
        .map_or(1, usize::from)
        .min(4)
        .min(items.len().div_ceil(64));
    let stopped = AtomicBool::new(false);
    let run = |chunk: &[T]| -> Result<Vec<R>> {
        let mut state = init();
        let mut results = Vec::with_capacity(chunk.len());
        for entry in chunk {
            if stopped.load(Ordering::Relaxed) {
                break;
            }
            results.push(
                check(&mut state, entry).inspect_err(|_| stopped.store(true, Ordering::Relaxed))?,
            );
        }
        Ok(results)
    };
    if workers <= 1 {
        return run(items);
    }
    thread::scope(|scope| {
        let mut handles = Vec::new();
        for chunk in items.chunks(items.len().div_ceil(workers)) {
            let run = &run;
            handles.push(
                thread::Builder::new()
                    .name("file-check".into())
                    .spawn_scoped(scope, move || run(chunk))?,
            );
        }
        let mut results = Vec::with_capacity(items.len());
        for handle in handles {
            results.extend(
                handle
                    .join()
                    .map_err(|_| anyhow::anyhow!("文件检查线程意外退出"))??,
            );
        }
        anyhow::ensure!(results.len() == items.len(), "文件检查未完成");
        Ok(results)
    })
}

pub const INTEGRITY_CACHE_SCHEMA_VERSION: u32 = 1;
pub const INTEGRITY_CACHE_DIR: &str = ".mossbridge";
pub const INTEGRITY_CACHE_FILE: &str = "integrity-cache.json";
const MAX_INTEGRITY_CACHE_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IntegrityRecord {
    pub relative_path: String,
    pub size: u64,
    pub modified_at_ms: u64,
    #[serde(default)]
    pub modified_ns: Option<u64>,
    #[serde(default)]
    pub file_id: Option<u64>,
    pub sha256: String,
    pub updated_at_ms: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IntegrityLevel {
    Exists,
    Size,
    CachedDigest,
    Recomputed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IntegrityMode {
    /// Trust a cache entry only when size, modification identity, and digest agree.
    AllowCache,
    /// Always hash the file. Server installs and other security-sensitive checks use this.
    RequireRehash,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum IntegrityCheck {
    Match {
        level: IntegrityLevel,
    },
    Missing {
        relative_path: String,
    },
    SizeMismatch {
        relative_path: String,
        expected: u64,
        actual: u64,
    },
    HashMismatch {
        relative_path: String,
        expected: String,
        actual: String,
    },
    NotAFile {
        relative_path: String,
    },
}

impl IntegrityCheck {
    pub fn is_match(&self) -> bool {
        matches!(self, Self::Match { .. })
    }

    pub fn level(&self) -> Option<IntegrityLevel> {
        match self {
            Self::Match { level } => Some(*level),
            _ => None,
        }
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct CacheFile {
    schema_version: u32,
    records: BTreeMap<String, IntegrityRecord>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CacheView<'a> {
    schema_version: u32,
    records: &'a BTreeMap<String, IntegrityRecord>,
}

#[derive(Debug)]
pub struct IntegrityCache {
    root: PathBuf,
    path: PathBuf,
    records: BTreeMap<String, IntegrityRecord>,
    dirty: bool,
}

impl IntegrityCache {
    pub fn load(root: &Path) -> Self {
        Self::load_file(root, cache_path(root))
    }

    pub(crate) fn assets(root: &Path) -> Self {
        Self::load_file(
            root,
            root.join(INTEGRITY_CACHE_DIR)
                .join("asset-integrity-v1.json"),
        )
    }

    pub(crate) fn pack(root: &Path) -> Self {
        Self::load_file(
            root,
            root.join(INTEGRITY_CACHE_DIR)
                .join("pack-integrity-v1.json"),
        )
    }

    fn load_file(root: &Path, path: PathBuf) -> Self {
        let mut cache = Self {
            root: root.to_path_buf(),
            path,
            records: BTreeMap::new(),
            dirty: false,
        };
        if let Some(directory) = cache.path.parent()
            && fs::symlink_metadata(directory).is_ok_and(|metadata| is_link_or_reparse(&metadata))
        {
            return cache;
        }
        let metadata = match fs::symlink_metadata(&cache.path) {
            Ok(metadata) => metadata,
            Err(_) => return cache,
        };
        if is_link_or_reparse(&metadata)
            || !metadata.is_file()
            || metadata.len() > MAX_INTEGRITY_CACHE_BYTES
        {
            if metadata.is_file() && !is_link_or_reparse(&metadata) {
                let _ = fs::remove_file(&cache.path);
            }
            return cache;
        }

        let parsed = File::open(&cache.path).ok().and_then(|file| {
            serde_json::from_reader::<_, CacheFile>(std::io::BufReader::with_capacity(
                64 * 1024,
                file,
            ))
            .ok()
        });
        let Some(parsed) = parsed else {
            let _ = fs::remove_file(&cache.path);
            return cache;
        };
        if parsed.schema_version != INTEGRITY_CACHE_SCHEMA_VERSION {
            let _ = fs::remove_file(&cache.path);
            return cache;
        }

        for (key, record) in parsed.records {
            if validate_relative_path(&key).is_ok()
                && record.relative_path == key
                && validate_sha256(&record.sha256).is_ok()
            {
                cache.records.insert(key, record);
            }
        }
        cache
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn get(&self, relative_path: &str) -> Option<&IntegrityRecord> {
        self.records.get(relative_path)
    }

    pub fn len(&self) -> usize {
        self.records.len()
    }

    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    pub fn invalidate(&mut self, relative_path: &str) {
        if self.records.remove(relative_path).is_some() {
            self.dirty = true;
        }
    }

    pub fn verify(
        &mut self,
        relative_path: &str,
        expected_size: Option<u64>,
        expected_sha256: Option<&str>,
        mode: IntegrityMode,
    ) -> Result<IntegrityCheck> {
        let path = checked_path(&self.root, relative_path)?;
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                self.invalidate(relative_path);
                return Ok(IntegrityCheck::Missing {
                    relative_path: relative_path.to_string(),
                });
            }
            Err(error) => {
                return Err(error).with_context(|| format!("inspect {}", path.display()));
            }
        };
        if !metadata.file_type().is_file() || is_link_or_reparse(&metadata) {
            self.invalidate(relative_path);
            return Ok(IntegrityCheck::NotAFile {
                relative_path: relative_path.to_string(),
            });
        }

        let size = metadata.len();
        if let Some(expected) = expected_size
            && size != expected
        {
            self.invalidate(relative_path);
            return Ok(IntegrityCheck::SizeMismatch {
                relative_path: relative_path.to_string(),
                expected,
                actual: size,
            });
        }

        let Some(expected_sha256) = expected_sha256 else {
            return Ok(IntegrityCheck::Match {
                level: if expected_size.is_some() {
                    IntegrityLevel::Size
                } else {
                    IntegrityLevel::Exists
                },
            });
        };
        let expected_sha256 = validate_sha256(expected_sha256)?;
        if mode == IntegrityMode::AllowCache
            && self
                .matching_record(relative_path, &metadata)
                .is_some_and(|record| record.sha256.eq_ignore_ascii_case(&expected_sha256))
        {
            return Ok(IntegrityCheck::Match {
                level: IntegrityLevel::CachedDigest,
            });
        }
        let actual = hash_file_sha256(&path)?;
        self.remember(relative_path, &metadata, &actual);
        if actual.eq_ignore_ascii_case(&expected_sha256) {
            Ok(IntegrityCheck::Match {
                level: IntegrityLevel::Recomputed,
            })
        } else {
            Ok(IntegrityCheck::HashMismatch {
                relative_path: relative_path.to_string(),
                expected: expected_sha256,
                actual,
            })
        }
    }

    pub fn record_verified(&mut self, relative_path: &str, sha256: &str) -> Result<()> {
        let sha256 = validate_sha256(sha256)?;
        let path = checked_path(&self.root, relative_path)?;
        let metadata = fs::symlink_metadata(&path)
            .with_context(|| format!("inspect verified file {}", path.display()))?;
        if !metadata.file_type().is_file() || is_link_or_reparse(&metadata) {
            bail!("verified path is not a regular file: {relative_path}");
        }
        self.remember(relative_path, &metadata, &sha256);
        Ok(())
    }

    pub fn save(&mut self) -> Result<()> {
        if !self.dirty {
            return Ok(());
        }
        let directory = self
            .path
            .parent()
            .context("integrity cache path has no parent")?;
        match fs::symlink_metadata(directory) {
            Ok(metadata) if is_link_or_reparse(&metadata) => {
                bail!("integrity cache directory is a symbolic link")
            }
            Ok(metadata) if !metadata.is_dir() => {
                bail!("integrity cache path is not a directory")
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir_all(directory).with_context(|| {
                    format!("create integrity cache directory {}", directory.display())
                })?;
            }
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("inspect integrity cache directory {}", directory.display())
                });
            }
        }
        if let Ok(metadata) = fs::symlink_metadata(&self.path)
            && (is_link_or_reparse(&metadata) || !metadata.is_file())
        {
            bail!("integrity cache file is not a regular file");
        }

        let temporary = self.path.with_file_name(format!(
            "{INTEGRITY_CACHE_FILE}.tmp-{}-{}",
            std::process::id(),
            unix_nanos()
        ));
        let file = File::create_new(&temporary)
            .with_context(|| format!("create integrity cache {}", temporary.display()))?;
        let result = (|| -> Result<()> {
            let mut writer = std::io::BufWriter::new(file);
            serde_json::to_writer(
                &mut writer,
                &CacheView {
                    schema_version: INTEGRITY_CACHE_SCHEMA_VERSION,
                    records: &self.records,
                },
            )
            .context("serialize integrity cache")?;
            writer.write_all(b"\n")?;
            writer.flush()?;
            if writer.get_ref().metadata()?.len() > MAX_INTEGRITY_CACHE_BYTES {
                bail!("integrity cache size limit exceeded");
            }
            writer.get_ref().sync_all()?;
            drop(writer);
            fs::rename(&temporary, &self.path).with_context(|| {
                format!(
                    "replace integrity cache {} with {}",
                    self.path.display(),
                    temporary.display()
                )
            })?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        result?;
        self.dirty = false;
        Ok(())
    }

    // Only called after inspecting all parents and rejecting links.
    pub(crate) fn matching_record(
        &self,
        relative_path: &str,
        metadata: &fs::Metadata,
    ) -> Option<&IntegrityRecord> {
        let record = self.records.get(relative_path)?;
        let (modified_at_ms, file_id) = file_identity(metadata);
        if !metadata.is_file()
            || is_link_or_reparse(metadata)
            || metadata.len() != record.size
            || modified_at_ms != record.modified_at_ms
            || record.file_id != file_id
            || record.modified_ns? != modified_ns(metadata)?
        {
            return None;
        }
        Some(record)
    }

    pub(crate) fn remember(&mut self, relative_path: &str, metadata: &fs::Metadata, sha256: &str) {
        if self
            .matching_record(relative_path, metadata)
            .is_some_and(|r| r.sha256 == sha256)
        {
            return;
        }
        let (modified_at_ms, file_id) = file_identity(metadata);
        let size = metadata.len();
        self.records.insert(
            relative_path.to_string(),
            IntegrityRecord {
                relative_path: relative_path.to_string(),
                size,
                modified_at_ms,
                modified_ns: modified_ns(metadata),
                file_id,
                sha256: sha256.to_string(),
                updated_at_ms: unix_millis(),
            },
        );
        self.dirty = true;
    }
}

fn cache_path(root: &Path) -> PathBuf {
    root.join(INTEGRITY_CACHE_DIR).join(INTEGRITY_CACHE_FILE)
}

fn checked_path(root: &Path, relative_path: &str) -> Result<PathBuf> {
    validate_relative_path(relative_path)?;
    let mut path = root.to_path_buf();
    let segments = Path::new(relative_path)
        .components()
        .filter_map(|component| match component {
            Component::Normal(segment) => Some(segment.to_os_string()),
            _ => None,
        })
        .collect::<Vec<_>>();
    for (index, segment) in segments.iter().enumerate() {
        path.push(segment);
        match fs::symlink_metadata(&path) {
            Ok(metadata) => {
                if is_link_or_reparse(&metadata) {
                    bail!("integrity path contains a symbolic link: {relative_path}");
                }
                if index + 1 < segments.len() && !metadata.is_dir() {
                    bail!("integrity path parent is not a directory: {relative_path}");
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("inspect integrity path {}", path.display()));
            }
        }
    }
    Ok(path)
}

fn validate_relative_path(relative_path: &str) -> Result<()> {
    if relative_path.trim().is_empty() {
        bail!("integrity path is empty");
    }
    let mut segments = 0_usize;
    for component in Path::new(relative_path).components() {
        if !matches!(component, Component::Normal(_)) {
            bail!("integrity path is not a safe relative path: {relative_path}");
        }
        segments += 1;
    }
    if segments == 0 {
        bail!("integrity path is empty");
    }
    Ok(())
}

fn validate_sha256(value: &str) -> Result<String> {
    let value = value.trim().to_ascii_lowercase();
    if value.len() != 64 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        bail!("integrity digest is not a SHA-256 value");
    }
    Ok(value)
}

fn modified_ns(metadata: &fs::Metadata) -> Option<u64> {
    metadata
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_nanos()
        .try_into()
        .ok()
}

fn file_identity(metadata: &fs::Metadata) -> (u64, Option<u64>) {
    let modified_at_ms = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or_default();
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // Creation time changes when a file is replaced through a new handle,
        // which complements modification time for same-size edits.
        (modified_at_ms, Some(metadata.creation_time()))
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (modified_at_ms, Some(metadata.ino()))
    }
    #[cfg(not(any(windows, unix)))]
    {
        (modified_at_ms, None)
    }
}

fn unix_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or_default()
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
        INTEGRITY_CACHE_DIR, INTEGRITY_CACHE_FILE, IntegrityCache, IntegrityCheck, IntegrityLevel,
        IntegrityMode,
    };
    use sha2::{Digest, Sha256};
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::thread;
    use std::time::Duration;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temporary_root(label: &str) -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "mossbridge-integrity-{label}-{}-{unique}",
            std::process::id()
        ));
        fs::create_dir_all(&root).expect("create root");
        root
    }

    fn digest(bytes: &[u8]) -> String {
        hex::encode(Sha256::digest(bytes))
    }

    #[test]
    fn second_check_uses_the_digest_cache() {
        let root = temporary_root("cache-hit");
        let relative = "mods/example.jar";
        fs::create_dir_all(root.join("mods")).expect("create mods");
        let bytes = b"cached mod";
        fs::write(root.join(relative), bytes).expect("write mod");
        let sha256 = digest(bytes);
        let mut cache = IntegrityCache::load(&root);

        let first = cache
            .verify(
                relative,
                Some(bytes.len() as u64),
                Some(&sha256),
                IntegrityMode::AllowCache,
            )
            .expect("first check");
        assert_eq!(first.level(), Some(IntegrityLevel::Recomputed));
        cache.save().expect("save cache");

        let mut reloaded = IntegrityCache::load(&root);
        let second = reloaded
            .verify(
                relative,
                Some(bytes.len() as u64),
                Some(&sha256),
                IntegrityMode::AllowCache,
            )
            .expect("second check");
        assert_eq!(second.level(), Some(IntegrityLevel::CachedDigest));

        fs::remove_dir_all(root).expect("remove root");
    }

    #[test]
    fn size_change_invalidates_the_cache() {
        let root = temporary_root("size-change");
        let relative = "mods/example.jar";
        fs::create_dir_all(root.join("mods")).expect("create mods");
        fs::write(root.join(relative), b"one").expect("write mod");
        let mut cache = IntegrityCache::load(&root);
        cache
            .verify(relative, None, None, IntegrityMode::AllowCache)
            .expect("seed check");
        cache.save().expect("save cache");

        fs::write(root.join(relative), b"one-two").expect("grow mod");
        let mut reloaded = IntegrityCache::load(&root);
        let check = reloaded
            .verify(
                relative,
                Some(3),
                Some(&digest(b"one")),
                IntegrityMode::AllowCache,
            )
            .expect("size check");
        assert!(matches!(check, IntegrityCheck::SizeMismatch { .. }));
        assert!(reloaded.get(relative).is_none());

        fs::remove_dir_all(root).expect("remove root");
    }

    #[test]
    fn same_size_content_change_is_not_reported_as_a_cache_hit() {
        let root = temporary_root("content-change");
        let relative = "mods/example.jar";
        fs::create_dir_all(root.join("mods")).expect("create mods");
        let original = b"aaaa";
        fs::write(root.join(relative), original).expect("write mod");
        let mut cache = IntegrityCache::load(&root);
        cache
            .verify(
                relative,
                Some(original.len() as u64),
                Some(&digest(original)),
                IntegrityMode::AllowCache,
            )
            .expect("seed check");
        cache.save().expect("save cache");

        thread::sleep(Duration::from_millis(20));
        fs::write(root.join(relative), b"bbbb").expect("replace contents");
        let mut reloaded = IntegrityCache::load(&root);
        let check = reloaded
            .verify(
                relative,
                Some(4),
                Some(&digest(original)),
                IntegrityMode::AllowCache,
            )
            .expect("content check");
        assert_eq!(check.level(), None);
        assert!(matches!(check, IntegrityCheck::HashMismatch { .. }));

        fs::remove_dir_all(root).expect("remove root");
    }

    #[test]
    fn corrupt_cache_is_discarded_and_rebuilt() {
        let root = temporary_root("corrupt");
        let relative = "mods/example.jar";
        fs::create_dir_all(root.join("mods")).expect("create mods");
        let bytes = b"mod";
        fs::write(root.join(relative), bytes).expect("write mod");
        let cache_dir = root.join(INTEGRITY_CACHE_DIR);
        fs::create_dir_all(&cache_dir).expect("create cache dir");
        fs::write(cache_dir.join(INTEGRITY_CACHE_FILE), b"{not json").expect("corrupt cache");

        let mut cache = IntegrityCache::load(&root);
        let check = cache
            .verify(
                relative,
                Some(bytes.len() as u64),
                Some(&digest(bytes)),
                IntegrityMode::AllowCache,
            )
            .expect("rebuild check");
        assert_eq!(check.level(), Some(IntegrityLevel::Recomputed));
        cache.save().expect("save rebuilt cache");
        let text = fs::read_to_string(cache_dir.join(INTEGRITY_CACHE_FILE)).expect("read cache");
        serde_json::from_str::<serde_json::Value>(&text).expect("cache should be valid JSON");

        fs::remove_dir_all(root).expect("remove root");
    }

    #[test]
    fn traversal_and_absolute_paths_are_rejected() {
        let root = temporary_root("traversal");
        let mut cache = IntegrityCache::load(&root);
        for path in ["../escape.txt", "..\\escape.txt", "C:\\escape.txt"] {
            assert!(
                cache
                    .verify(path, None, None, IntegrityMode::AllowCache)
                    .is_err(),
                "{path} must be rejected"
            );
        }
        let outside = Path::new("..").join("escape.txt");
        assert!(!root.join(outside).exists());
        fs::remove_dir_all(root).expect("remove root");
    }

    #[test]
    fn deleted_file_invalidates_the_cache() {
        let root = temporary_root("deleted");
        let relative = "mods/example.jar";
        fs::create_dir_all(root.join("mods")).expect("create mods");
        let bytes = b"mod";
        fs::write(root.join(relative), bytes).expect("write mod");
        let mut cache = IntegrityCache::load(&root);
        cache
            .verify(
                relative,
                Some(bytes.len() as u64),
                Some(&digest(bytes)),
                IntegrityMode::AllowCache,
            )
            .expect("seed check");
        assert!(cache.get(relative).is_some());

        fs::remove_file(root.join(relative)).expect("delete mod");
        let check = cache
            .verify(relative, None, None, IntegrityMode::AllowCache)
            .expect("missing check");
        assert!(matches!(check, IntegrityCheck::Missing { .. }));
        assert!(cache.get(relative).is_none());

        fs::remove_dir_all(root).expect("remove root");
    }

    #[test]
    fn server_mode_always_rehashes_even_when_the_cache_matches() {
        let root = temporary_root("rehash");
        let relative = "mods/example.jar";
        fs::create_dir_all(root.join("mods")).expect("create mods");
        let bytes = b"mod";
        fs::write(root.join(relative), bytes).expect("write mod");
        let sha256 = digest(bytes);
        let mut cache = IntegrityCache::load(&root);
        cache
            .verify(
                relative,
                Some(bytes.len() as u64),
                Some(&sha256),
                IntegrityMode::AllowCache,
            )
            .expect("seed check");
        let check = cache
            .verify(
                relative,
                Some(bytes.len() as u64),
                Some(&sha256),
                IntegrityMode::RequireRehash,
            )
            .expect("required rehash");
        assert_eq!(check.level(), Some(IntegrityLevel::Recomputed));

        fs::remove_dir_all(root).expect("remove root");
    }
}
