use crate::paths::{is_link_or_reparse, safe_directory};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const TRANSACTION_DIR: &str = ".mossbridge-tx";
const JOURNAL_FILE: &str = "journal.json";
const COMMITTED_FILE: &str = "committed";
const LOCK_FILE: &str = "root.lock";

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ExpectedPath {
    Absent,
    FileSha256(String),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct JournalEntry {
    relative: String,
    backup: Option<String>,
    existed: bool,
    #[serde(default)]
    backup_created: bool,
    #[serde(default)]
    restore_started: bool,
}

#[derive(Debug, Deserialize, Serialize)]
struct Journal {
    entries: Vec<JournalEntry>,
}

pub struct FileTransaction {
    root: PathBuf,
    workspace: PathBuf,
    entries: Vec<JournalEntry>,
    committed: bool,
    _lock: File,
}

impl FileTransaction {
    pub fn new(root: &Path, label: &str) -> Result<Self> {
        let root = dunce::canonicalize(root)
            .with_context(|| format!("解析事务根目录 {} 失败", root.display()))?;
        let transactions = safe_directory(&root, TRANSACTION_DIR).with_context(|| {
            format!("创建安全事务目录 {}", root.join(TRANSACTION_DIR).display())
        })?;
        let lock = acquire_root_lock(&transactions, &root)?;
        recover_locked(&root)?;
        let workspace = safe_directory(
            &transactions,
            &format!("{label}-{}-{}", std::process::id(), unix_nanos()),
        )
        .with_context(|| format!("创建事务目录 {} 失败", transactions.display()))?;
        safe_directory(&workspace, "backups")
            .with_context(|| format!("创建事务备份目录 {} 失败", workspace.display()))?;

        let transaction = Self {
            root,
            workspace,
            entries: Vec::new(),
            committed: false,
            _lock: lock,
        };
        transaction.persist()?;
        Ok(transaction)
    }

    /// Build a fresh instance privately. The transaction workspace is recovered
    /// on interruption, so individual staged files need no separate journal.
    pub(crate) fn staging_directory(&self) -> Result<PathBuf> {
        safe_directory(&self.workspace, "incoming")
    }

    pub(crate) fn publish_staged(&mut self, stage: &Path) -> Result<()> {
        for entry in fs::read_dir(stage)? {
            let entry = entry?;
            let dest = self.root.join(entry.file_name());
            self.prepare_path_verified(&dest, ExpectedPath::Absent)?;
            fs::rename(entry.path(), &dest)
                .with_context(|| format!("提交新实例文件 {}", dest.display()))?;
        }
        Ok(())
    }

    pub fn prepare_path(&mut self, destination: &Path) -> Result<()> {
        self.prepare_path_inner(destination, false, None)
    }

    pub fn prepare_path_preserve(&mut self, destination: &Path) -> Result<()> {
        self.prepare_path_inner(destination, true, None)
    }

    pub fn prepare_path_verified(
        &mut self,
        destination: &Path,
        expected: ExpectedPath,
    ) -> Result<()> {
        self.prepare_path_inner(destination, false, Some(expected))
    }

    fn prepare_path_inner(
        &mut self,
        destination: &Path,
        preserve: bool,
        expected: Option<ExpectedPath>,
    ) -> Result<()> {
        if self.committed {
            bail!("事务已经提交，不能再准备路径");
        }
        let relative = self.relative_path(destination)?;
        if self
            .entries
            .iter()
            .any(|entry| entry.relative.eq_ignore_ascii_case(&relative))
        {
            bail!("事务路径重复：{relative}");
        }
        let lower_relative = relative.to_ascii_lowercase();
        if lower_relative == TRANSACTION_DIR
            || lower_relative.starts_with(&format!("{TRANSACTION_DIR}/"))
        {
            bail!("不能把事务目录本身纳入事务：{relative}");
        }
        self.validate_existing_parent_chain(destination)?;

        let metadata = match fs::symlink_metadata(destination) {
            Ok(metadata) => Some(metadata),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("检查事务目标 {} 失败", destination.display()));
            }
        };
        if metadata.as_ref().is_some_and(is_link_or_reparse) {
            bail!("事务目标不能是符号链接：{}", destination.display());
        }
        if preserve && metadata.as_ref().is_some_and(std::fs::Metadata::is_dir) {
            bail!("保留式事务目标必须是文件：{}", destination.display());
        }
        match &expected {
            Some(ExpectedPath::Absent) if metadata.is_some() => {
                bail!("事务目标在操作前已出现：{}", destination.display());
            }
            Some(ExpectedPath::FileSha256(_)) => {
                let Some(metadata) = metadata.as_ref() else {
                    bail!("事务目标在操作前已消失：{}", destination.display());
                };
                if is_link_or_reparse(metadata) || !metadata.is_file() {
                    bail!("事务目标不是普通文件：{}", destination.display());
                }
            }
            _ => {}
        }

        let backup = metadata
            .as_ref()
            .map(|_| format!("backups/{}", self.entries.len()));
        if let Some(backup) = &backup {
            let backup_path = self.workspace.join(backup);
            if let Some(parent) = backup_path.parent() {
                fs::create_dir_all(parent)
                    .with_context(|| format!("创建事务备份目录 {} 失败", parent.display()))?;
            }
        }

        self.entries.push(JournalEntry {
            relative,
            backup: backup.clone(),
            existed: metadata.is_some(),
            backup_created: false,
            restore_started: false,
        });
        if let Err(error) = self.persist() {
            self.entries.pop();
            return Err(error).context("persist transaction journal before touching files");
        }

        if let Some(backup) = &backup {
            let backup_path = self.workspace.join(backup);
            let result = if preserve {
                let temporary = self.workspace.join(format!(
                    "{backup}.tmp-{}-{}",
                    std::process::id(),
                    unix_nanos()
                ));
                let result = (|| -> std::io::Result<()> {
                    fs::copy(destination, &temporary)?;
                    OpenOptions::new()
                        .read(true)
                        .write(true)
                        .open(&temporary)?
                        .sync_all()?;
                    fs::rename(&temporary, &backup_path)
                })();
                if result.is_err() {
                    let _ = fs::remove_file(&temporary);
                }
                result
            } else {
                fs::rename(destination, &backup_path)
            };
            if let Err(error) = result {
                self.entries.pop();
                let _ = self.persist();
                return Err(error).with_context(|| {
                    if preserve {
                        format!(
                            "复制备份 {} 到 {} 失败",
                            destination.display(),
                            backup_path.display()
                        )
                    } else {
                        format!(
                            "备份 {} 到 {} 失败",
                            destination.display(),
                            backup_path.display()
                        )
                    }
                });
            }
            if let Some(entry) = self.entries.last_mut() {
                entry.backup_created = true;
            }
            if let Err(error) = self.persist() {
                return Err(error).context("persist transaction backup state");
            }
            if let Some(ExpectedPath::FileSha256(expected_sha256)) = expected.as_ref() {
                let verified_path = if preserve { destination } else { &backup_path };
                let actual_sha256 =
                    crate::download::hash_file_sha256(verified_path).with_context(|| {
                        format!("校验事务目标 {} 的当前摘要失败", destination.display())
                    })?;
                if !actual_sha256.eq_ignore_ascii_case(expected_sha256) {
                    let rollback = self.rollback();
                    if let Err(rollback_error) = rollback {
                        return Err(anyhow::anyhow!(
                            "事务目标在确认后发生变化：{}；回滚也失败：{rollback_error:#}",
                            destination.display()
                        ));
                    }
                    bail!("事务目标在确认后发生变化：{}", destination.display());
                }
            }
        }

        Ok(())
    }

    pub fn commit(mut self) -> Result<()> {
        let marker = self.workspace.join(COMMITTED_FILE);
        let temporary_marker = self.workspace.join(format!(
            "{COMMITTED_FILE}.tmp-{}-{}",
            std::process::id(),
            unix_nanos()
        ));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary_marker)
            .with_context(|| format!("创建事务提交标记 {} 失败", marker.display()))?;
        let marker_result = (|| -> Result<()> {
            file.write_all(b"committed\n")?;
            file.sync_all()?;
            drop(file);
            fs::rename(&temporary_marker, &marker)
                .with_context(|| format!("提交事务标记 {} 失败", marker.display()))?;
            Ok(())
        })();
        if marker_result.is_err() {
            let _ = fs::remove_file(&temporary_marker);
            return marker_result;
        }
        self.committed = true;
        if let Err(error) = self.cleanup_committed() {
            eprintln!(
                "已提交事务 {} 的清理未完成：{error:#}",
                self.workspace.display()
            );
        }
        Ok(())
    }

    fn cleanup_committed(&self) -> Result<()> {
        match fs::remove_file(self.workspace.join(JOURNAL_FILE)) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("清理已提交事务日志 {} 失败", self.workspace.display())
                });
            }
        }
        let backups = self.workspace.join("backups");
        match fs::remove_dir_all(&backups) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("清理已提交事务备份 {} 失败", backups.display()));
            }
        }
        fs::remove_dir_all(&self.workspace)
            .with_context(|| format!("清理安装事务目录 {} 失败", self.workspace.display()))
    }

    pub fn recover(root: &Path) -> Result<usize> {
        let root = dunce::canonicalize(root)
            .with_context(|| format!("解析恢复根目录 {} 失败", root.display()))?;
        let transactions = safe_directory(&root, TRANSACTION_DIR).with_context(|| {
            format!("创建安全事务目录 {}", root.join(TRANSACTION_DIR).display())
        })?;
        let _lock = acquire_root_lock(&transactions, &root)?;
        recover_locked(&root)
    }
}

fn acquire_root_lock(transactions: &Path, root: &Path) -> Result<File> {
    let lock_path = transactions.join(LOCK_FILE);
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .with_context(|| format!("打开事务根锁 {} 失败", lock_path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => {
            bail!("另一个 Moss 进程正在使用该游戏目录：{}", root.display())
        }
        Err(std::fs::TryLockError::Error(error)) => {
            Err(error).with_context(|| format!("锁定事务根目录 {} 失败", root.display()))
        }
    }
}

fn recover_locked(root: &Path) -> Result<usize> {
    let transactions = root.join(TRANSACTION_DIR);
    match fs::symlink_metadata(&transactions) {
        Ok(metadata) if is_link_or_reparse(&metadata) => {
            bail!("事务目录不能是符号链接：{}", transactions.display());
        }
        Ok(metadata) if !metadata.is_dir() => {
            bail!("事务目录不是目录：{}", transactions.display());
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("检查事务目录 {} 失败", transactions.display()));
        }
    }
    let entries = match fs::read_dir(&transactions) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("读取事务目录 {} 失败", transactions.display()));
        }
    };

    let mut recovered = 0_usize;
    let mut recovery_error = None;
    for entry in entries {
        let entry = entry.context("读取中断事务条目失败")?;
        let metadata = fs::symlink_metadata(entry.path())?;
        if is_link_or_reparse(&metadata) || !metadata.is_dir() {
            continue;
        }
        let workspace = entry.path();
        if committed_marker_is_valid(&workspace)? {
            if let Err(error) = fs::remove_dir_all(&workspace) {
                // A committed transaction needs no rollback. Cleanup failure must
                // not block all future transactions on this instance; retry on the
                // next recovery pass instead.
                eprintln!(
                    "清理已提交事务 {} 未完成，将在下次恢复时重试：{error}",
                    workspace.display()
                );
            }
            continue;
        }
        let has_primary_journal = workspace.join(JOURNAL_FILE).exists();
        let mut journal = match recoverable_journal(&workspace) {
            Ok(Some(journal)) => journal,
            Ok(None) if has_primary_journal => {
                recovery_error.get_or_insert_with(|| {
                    anyhow::anyhow!("中断事务 {} 的日志无法解析", workspace.display())
                });
                continue;
            }
            Ok(None) => {
                if workspace_has_backups(&workspace)? {
                    recovery_error.get_or_insert_with(|| {
                        anyhow::anyhow!("中断事务 {} 缺少日志但仍有备份文件", workspace.display())
                    });
                } else {
                    let _ = fs::remove_dir_all(&workspace);
                }
                continue;
            }
            Err(error) => {
                recovery_error.get_or_insert_with(|| {
                    error.context(format!("读取中断事务 {} 失败", workspace.display()))
                });
                continue;
            }
        };
        match rollback_entries(root, &workspace, &mut journal.entries) {
            Ok(()) => {
                let _ = fs::remove_dir_all(&workspace);
                recovered += 1;
            }
            Err(error) => {
                recovery_error.get_or_insert_with(|| {
                    error.context(format!(
                        "无法恢复中断事务 {}，已保留事务目录",
                        workspace.display()
                    ))
                });
            }
        }
    }
    if let Some(error) = recovery_error {
        Err(error)
    } else {
        Ok(recovered)
    }
}

impl FileTransaction {
    fn relative_path(&self, destination: &Path) -> Result<String> {
        let relative = destination.strip_prefix(&self.root).with_context(|| {
            format!(
                "事务目标 {} 不在根目录 {} 内",
                destination.display(),
                self.root.display()
            )
        })?;
        let mut segments = Vec::new();
        for component in relative.components() {
            let Component::Normal(segment) = component else {
                bail!("事务目标不是安全的相对路径：{}", destination.display());
            };
            let segment = segment
                .to_str()
                .with_context(|| format!("事务路径不是有效 Unicode：{}", destination.display()))?;
            if segment.is_empty() || segment.contains('/') || segment.contains('\\') {
                bail!("事务路径包含非法片段：{}", destination.display());
            }
            segments.push(segment.to_string());
        }
        if segments.is_empty() {
            bail!("事务目标不能是根目录");
        }
        Ok(segments.join("/"))
    }

    fn validate_existing_parent_chain(&self, destination: &Path) -> Result<()> {
        let relative = destination.strip_prefix(&self.root).with_context(|| {
            format!(
                "事务目标 {} 不在根目录 {} 内",
                destination.display(),
                self.root.display()
            )
        })?;
        let mut current = self.root.clone();
        let mut components = relative.components().peekable();
        while let Some(component) = components.next() {
            if components.peek().is_none() {
                break;
            }
            let Component::Normal(segment) = component else {
                bail!("事务目标不是安全的相对路径：{}", destination.display());
            };
            current.push(segment);
            match fs::symlink_metadata(&current) {
                Ok(metadata) if is_link_or_reparse(&metadata) => {
                    bail!("事务目标父路径包含符号链接：{}", current.display());
                }
                Ok(metadata) if !metadata.is_dir() => {
                    bail!("事务目标父路径不是目录：{}", current.display());
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("检查事务目标父路径 {} 失败", current.display()));
                }
            }
        }
        Ok(())
    }

    fn persist(&self) -> Result<()> {
        persist_journal(&self.workspace, &self.entries)
    }

    fn rollback(&mut self) -> Result<()> {
        if self.committed {
            return Ok(());
        }
        rollback_entries(&self.root, &self.workspace, &mut self.entries)?;
        self.committed = true;
        let _ = fs::remove_dir_all(&self.workspace);
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn abandon_for_test(mut self) {
        self.committed = true;
    }
}

fn persist_journal(workspace: &Path, entries: &[JournalEntry]) -> Result<()> {
    // Reuse the existing journal format without cloning every path at each
    // checkpoint. Older recovery readers accept compact JSON as well.
    #[derive(Serialize)]
    struct JournalView<'a> {
        entries: &'a [JournalEntry],
    }
    let journal = serde_json::to_vec(&JournalView { entries }).context("序列化安装事务失败")?;
    let path = workspace.join(JOURNAL_FILE);
    let temporary = workspace.join(format!(
        "{JOURNAL_FILE}.tmp-{}-{}",
        std::process::id(),
        unix_nanos()
    ));
    let result = (|| -> Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
            .with_context(|| format!("创建事务日志 {} 失败", temporary.display()))?;
        file.write_all(&journal)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        drop(file);
        // Replace in the same directory without first unlinking the last checkpoint.
        fs::rename(&temporary, &path)
            .with_context(|| format!("提交事务日志 {} 失败", path.display()))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

impl Drop for FileTransaction {
    fn drop(&mut self) {
        if !self.committed
            && let Err(error) = self.rollback()
        {
            eprintln!(
                "事务 {} 回滚失败，已保留恢复目录：{error:#}",
                self.workspace.display()
            );
        }
    }
}

fn rollback_entries(root: &Path, workspace: &Path, entries: &mut [JournalEntry]) -> Result<()> {
    for index in (0..entries.len()).rev() {
        let entry = entries[index].clone();
        let destination = journal_destination(root, &entry.relative)?;
        if entry.existed {
            let Some(backup) = &entry.backup else {
                bail!("事务日志缺少已存在目标的备份路径：{}", entry.relative);
            };
            let backup = journal_backup_path(workspace, backup)?;
            if !backup.exists() {
                if entry.restore_started
                    && fs::symlink_metadata(&destination)
                        .is_ok_and(|metadata| metadata.is_file() || metadata.is_dir())
                {
                    continue;
                }
                if entry.backup_created {
                    bail!(
                        "事务备份 {} 缺失，无法安全恢复 {}",
                        backup.display(),
                        destination.display()
                    );
                }
                continue;
            }
            if !entry.restore_started {
                entries[index].restore_started = true;
                persist_journal(workspace, entries)?;
            }
            remove_path(&destination)?;
            if let Some(parent) = destination.parent() {
                fs::create_dir_all(parent)
                    .with_context(|| format!("恢复事务父目录 {} 失败", parent.display()))?;
            }
            fs::rename(&backup, &destination).with_context(|| {
                format!(
                    "恢复事务文件 {} 到 {} 失败",
                    backup.display(),
                    destination.display()
                )
            })?;
        } else {
            remove_path(&destination)?;
        }
    }
    Ok(())
}

fn recoverable_journal(workspace: &Path) -> Result<Option<Journal>> {
    let primary = workspace.join(JOURNAL_FILE);
    match fs::read(&primary) {
        Ok(bytes) => match serde_json::from_slice::<Journal>(&bytes) {
            Ok(journal) => return Ok(Some(journal)),
            Err(error) => {
                eprintln!("无法解析中断事务 {}：{error}", primary.display());
            }
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).with_context(|| format!("读取事务日志 {} 失败", primary.display()));
        }
    }

    let mut temporaries = Vec::new();
    let entries = match fs::read_dir(workspace) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("读取事务目录 {} 失败", workspace.display()));
        }
    };
    for entry in entries {
        let entry = entry.context("读取事务日志临时文件失败")?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with("journal.json.tmp-") {
            continue;
        }
        let modified = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        temporaries.push((modified, entry.path()));
    }
    temporaries.sort_by_key(|(modified, _)| std::cmp::Reverse(*modified));
    for (_, path) in temporaries {
        let Ok(bytes) = fs::read(&path) else {
            continue;
        };
        match serde_json::from_slice::<Journal>(&bytes) {
            Ok(journal) => return Ok(Some(journal)),
            Err(error) => {
                eprintln!("无法解析事务日志临时文件 {}：{error}", path.display());
            }
        }
    }
    Ok(None)
}

fn workspace_has_backups(workspace: &Path) -> Result<bool> {
    let backups = workspace.join("backups");
    match fs::read_dir(&backups) {
        Ok(mut entries) => Ok(entries.next().is_some()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => {
            Err(error).with_context(|| format!("读取事务备份目录 {} 失败", backups.display()))
        }
    }
}

fn committed_marker_is_valid(workspace: &Path) -> Result<bool> {
    let marker = workspace.join(COMMITTED_FILE);
    match fs::read(&marker) {
        Ok(bytes) => Ok(bytes == b"committed\n"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => {
            Err(error).with_context(|| format!("读取事务提交标记 {} 失败", marker.display()))
        }
    }
}

fn journal_destination(root: &Path, relative: &str) -> Result<PathBuf> {
    if relative.is_empty() || relative.contains('\\') {
        bail!("事务日志中的相对路径无效：{relative:?}");
    }
    let mut destination = root.to_path_buf();
    let segments = relative.split('/').collect::<Vec<_>>();
    if segments
        .first()
        .is_some_and(|segment| segment.eq_ignore_ascii_case(TRANSACTION_DIR))
    {
        bail!("事务恢复目标不能位于事务目录内：{relative:?}");
    }
    for (index, segment) in segments.iter().enumerate() {
        if segment.is_empty() || *segment == "." || *segment == ".." || segment.contains(':') {
            bail!("事务日志中的相对路径越界：{relative:?}");
        }
        destination.push(*segment);
        match fs::symlink_metadata(&destination) {
            Ok(metadata) if is_link_or_reparse(&metadata) => {
                bail!("事务恢复目标包含符号链接：{}", destination.display());
            }
            Ok(metadata) if index + 1 < segments.len() && !metadata.is_dir() => {
                bail!("事务恢复目标的父路径不是目录：{}", destination.display());
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("检查事务恢复目标 {} 失败", destination.display()));
            }
        }
    }
    if destination == root || !destination.starts_with(root) {
        bail!("事务日志中的相对路径越界：{relative:?}");
    }
    Ok(destination)
}

fn journal_backup_path(workspace: &Path, backup: &str) -> Result<PathBuf> {
    let Some(name) = backup.strip_prefix("backups/") else {
        bail!("事务日志中的备份路径无效：{backup:?}");
    };
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains(':')
    {
        bail!("事务日志中的备份路径越界：{backup:?}");
    }
    let backups = workspace.join("backups");
    match fs::symlink_metadata(&backups) {
        Ok(metadata) if is_link_or_reparse(&metadata) => {
            bail!("事务备份目录不能是符号链接：{}", backups.display());
        }
        Ok(metadata) if !metadata.is_dir() => {
            bail!("事务备份目录不是目录：{}", backups.display());
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error)
                .with_context(|| format!("检查事务备份目录 {} 失败", backups.display()));
        }
    }
    let path = workspace.join(backup);
    if !path.starts_with(workspace) {
        bail!("事务日志中的备份路径越界：{backup:?}");
    }
    if fs::symlink_metadata(&path).is_ok_and(|metadata| is_link_or_reparse(&metadata)) {
        bail!("事务日志中的备份不能是符号链接：{backup:?}");
    }
    Ok(path)
}

fn remove_path(path: &Path) -> Result<()> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(error).with_context(|| format!("读取事务目标 {} 失败", path.display()));
        }
    };
    if metadata.is_dir() {
        fs::remove_dir_all(path)
            .with_context(|| format!("删除事务目录 {} 失败", path.display()))?;
    } else {
        fs::remove_file(path).with_context(|| format!("删除事务文件 {} 失败", path.display()))?;
    }
    Ok(())
}

fn unix_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::{COMMITTED_FILE, ExpectedPath, FileTransaction, Journal, JournalEntry};
    use std::fs;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temporary_root(label: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "mossbridge-transaction-{label}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn restores_overwritten_and_created_files_on_drop() {
        let root = temporary_root("rollback");
        let existing = root.join("mods").join("example.jar");
        fs::create_dir_all(existing.parent().unwrap()).unwrap();
        fs::write(&existing, b"old").unwrap();
        let created = root.join("config").join("new.toml");
        fs::create_dir_all(created.parent().unwrap()).unwrap();

        {
            let mut transaction = FileTransaction::new(&root, "test").unwrap();
            transaction.prepare_path(&existing).unwrap();
            fs::write(&existing, b"new").unwrap();
            transaction.prepare_path(&created).unwrap();
            fs::write(&created, b"created").unwrap();
        }

        assert_eq!(fs::read(&existing).unwrap(), b"old");
        assert!(!created.exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn verified_prepare_rolls_back_when_the_expected_digest_or_absence_changes() {
        let root = temporary_root("verified-prepare");
        let existing = root.join("mods").join("old.jar");
        fs::create_dir_all(existing.parent().unwrap()).unwrap();
        fs::write(&existing, b"old-content").unwrap();

        let mut transaction = FileTransaction::new(&root, "mismatch").unwrap();
        let error = transaction
            .prepare_path_verified(&existing, ExpectedPath::FileSha256("0".repeat(64)))
            .expect_err("digest mismatch must abort the transaction");
        assert!(format!("{error:#}").contains("发生变化"));
        assert_eq!(fs::read(&existing).unwrap(), b"old-content");
        drop(transaction);

        let mut transaction = FileTransaction::new(&root, "unexpected-file").unwrap();
        let error = transaction
            .prepare_path_verified(&existing, ExpectedPath::Absent)
            .expect_err("an existing destination must not satisfy an absence expectation");
        assert!(format!("{error:#}").contains("已出现"));
        assert_eq!(fs::read(&existing).unwrap(), b"old-content");
        drop(transaction);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn commits_without_restoring_old_files() {
        let root = temporary_root("commit");
        let file = root.join("config").join("value.toml");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, b"old").unwrap();

        let mut transaction = FileTransaction::new(&root, "test").unwrap();
        transaction.prepare_path(&file).unwrap();
        fs::write(&file, b"new").unwrap();
        transaction.commit().unwrap();

        assert_eq!(fs::read(&file).unwrap(), b"new");
        assert!(!root.join(".mossbridge-tx").join("missing").exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn a_second_transaction_on_the_same_root_is_rejected() {
        let root = temporary_root("root-lock");
        let first = FileTransaction::new(&root, "first").unwrap();
        let error = match FileTransaction::new(&root, "second") {
            Ok(_) => panic!("a concurrent transaction must be rejected"),
            Err(error) => error,
        };
        assert!(format!("{error:#}").contains("另一个 Moss 进程"));
        drop(first);

        let replacement = FileTransaction::new(&root, "replacement").unwrap();
        drop(replacement);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn new_recovers_an_interrupted_transaction_before_starting() {
        let root = temporary_root("auto-recover");
        let file = root.join("config").join("value.toml");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, b"old").unwrap();
        let workspace = root.join(".mossbridge-tx").join("crashed");
        fs::create_dir_all(workspace.join("backups")).unwrap();
        fs::rename(&file, workspace.join("backups/0")).unwrap();
        fs::write(&file, b"partial").unwrap();
        let journal = Journal {
            entries: vec![JournalEntry {
                relative: "config/value.toml".to_string(),
                backup: Some("backups/0".to_string()),
                existed: true,
                backup_created: true,
                restore_started: false,
            }],
        };
        fs::write(
            workspace.join("journal.json"),
            serde_json::to_vec(&journal).unwrap(),
        )
        .unwrap();

        let transaction = FileTransaction::new(&root, "fresh").unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"old");
        drop(transaction);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn preserve_backup_keeps_file_in_place_until_rollback() {
        let root = temporary_root("preserve");
        let file = root.join("launcher_profiles.json");
        fs::write(&file, b"{\"profiles\":{\"mine\":{}}}").unwrap();

        {
            let mut transaction = FileTransaction::new(&root, "test").unwrap();
            transaction.prepare_path_preserve(&file).unwrap();
            assert_eq!(fs::read(&file).unwrap(), b"{\"profiles\":{\"mine\":{}}}");
            fs::write(&file, b"{\"profiles\":{\"installer\":{}}}").unwrap();
        }

        assert_eq!(fs::read(&file).unwrap(), b"{\"profiles\":{\"mine\":{}}}");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn recovery_keeps_the_destination_when_the_backup_was_never_created() {
        let root = temporary_root("journal-first");
        let file = root.join("mods").join("example.jar");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, b"old").unwrap();

        let mut transaction = FileTransaction::new(&root, "test").unwrap();
        transaction.entries.push(JournalEntry {
            relative: "mods/example.jar".to_string(),
            backup: Some("backups/0".to_string()),
            existed: true,
            backup_created: false,
            restore_started: false,
        });
        transaction.persist().unwrap();
        transaction.abandon_for_test();

        assert_eq!(FileTransaction::recover(&root).unwrap(), 1);
        assert_eq!(fs::read(&file).unwrap(), b"old");
        assert!(
            root.join(".mossbridge-tx")
                .read_dir()
                .map(|mut entries| entries.all(|entry| {
                    entry
                        .map(|entry| {
                            entry
                                .file_type()
                                .map(|file_type| !file_type.is_dir())
                                .unwrap_or(false)
                        })
                        .unwrap_or(false)
                }))
                .unwrap_or(true)
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn recovery_uses_a_pending_journal_when_the_primary_is_missing() {
        let root = temporary_root("pending-journal");
        let file = root.join("mods").join("example.jar");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, b"new").unwrap();
        let workspace = root.join(".mossbridge-tx").join("crashed");
        fs::create_dir_all(workspace.join("backups")).unwrap();
        fs::write(workspace.join("backups/0"), b"old").unwrap();
        let journal = Journal {
            entries: vec![JournalEntry {
                relative: "mods/example.jar".to_string(),
                backup: Some("backups/0".to_string()),
                existed: true,
                backup_created: true,
                restore_started: false,
            }],
        };
        fs::write(
            workspace.join("journal.json.tmp-1-1"),
            serde_json::to_vec(&journal).unwrap(),
        )
        .unwrap();

        assert_eq!(FileTransaction::recover(&root).unwrap(), 1);
        assert_eq!(fs::read(&file).unwrap(), b"old");
        assert!(!workspace.exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn recovery_only_cleans_a_committed_transaction() {
        let root = temporary_root("committed-marker");
        let file = root.join("mods").join("example.jar");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, b"new").unwrap();
        let workspace = root.join(".mossbridge-tx").join("committed");
        fs::create_dir_all(workspace.join("backups")).unwrap();
        fs::write(workspace.join("backups/0"), b"old").unwrap();
        let journal = Journal {
            entries: vec![JournalEntry {
                relative: "mods/example.jar".to_string(),
                backup: Some("backups/0".to_string()),
                existed: true,
                backup_created: true,
                restore_started: false,
            }],
        };
        fs::write(
            workspace.join("journal.json"),
            serde_json::to_vec(&journal).unwrap(),
        )
        .unwrap();
        fs::write(workspace.join(COMMITTED_FILE), b"committed\n").unwrap();

        assert_eq!(FileTransaction::recover(&root).unwrap(), 0);
        assert_eq!(fs::read(&file).unwrap(), b"new");
        assert!(!workspace.exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn recovery_does_not_trust_an_incomplete_commit_marker() {
        let root = temporary_root("incomplete-marker");
        let file = root.join("mods").join("example.jar");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, b"new").unwrap();
        let workspace = root.join(".mossbridge-tx").join("incomplete");
        fs::create_dir_all(workspace.join("backups")).unwrap();
        fs::write(workspace.join("backups/0"), b"old").unwrap();
        let journal = Journal {
            entries: vec![JournalEntry {
                relative: "mods/example.jar".to_string(),
                backup: Some("backups/0".to_string()),
                existed: true,
                backup_created: true,
                restore_started: false,
            }],
        };
        fs::write(
            workspace.join("journal.json"),
            serde_json::to_vec(&journal).unwrap(),
        )
        .unwrap();
        fs::write(workspace.join(COMMITTED_FILE), b"").unwrap();

        assert_eq!(FileTransaction::recover(&root).unwrap(), 1);
        assert_eq!(fs::read(&file).unwrap(), b"old");
        assert!(!workspace.exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn recovery_fails_closed_when_a_recorded_backup_is_missing() {
        let root = temporary_root("missing-recorded-backup");
        let file = root.join("mods").join("example.jar");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, b"new").unwrap();
        let workspace = root.join(".mossbridge-tx").join("missing-backup");
        fs::create_dir_all(workspace.join("backups")).unwrap();
        let journal = Journal {
            entries: vec![JournalEntry {
                relative: "mods/example.jar".to_string(),
                backup: Some("backups/0".to_string()),
                existed: true,
                backup_created: true,
                restore_started: false,
            }],
        };
        fs::write(
            workspace.join("journal.json"),
            serde_json::to_vec(&journal).unwrap(),
        )
        .unwrap();

        let error = FileTransaction::recover(&root)
            .expect_err("a missing recorded backup must fail recovery");
        assert!(format!("{error:#}").contains("备份"));
        assert_eq!(fs::read(&file).unwrap(), b"new");
        assert!(workspace.exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn recovery_finishes_a_rollback_that_crashed_after_restoring_the_destination() {
        let root = temporary_root("rollback-after-restore");
        let file = root.join("mods").join("example.jar");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, b"old").unwrap();
        let workspace = root.join(".mossbridge-tx").join("restore-crashed");
        fs::create_dir_all(workspace.join("backups")).unwrap();
        let journal = Journal {
            entries: vec![JournalEntry {
                relative: "mods/example.jar".to_string(),
                backup: Some("backups/0".to_string()),
                existed: true,
                backup_created: true,
                restore_started: true,
            }],
        };
        fs::write(
            workspace.join("journal.json"),
            serde_json::to_vec(&journal).unwrap(),
        )
        .unwrap();

        assert_eq!(FileTransaction::recover(&root).unwrap(), 1);
        assert_eq!(fs::read(&file).unwrap(), b"old");
        assert!(!workspace.exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn recovery_accepts_a_directory_destination_after_the_restore_was_recorded() {
        let root = temporary_root("rollback-directory-after-restore");
        let directory = root.join("versions").join("1.21.1-neoforge");
        fs::create_dir_all(&directory).unwrap();
        fs::write(directory.join("1.21.1-neoforge.json"), b"restored").unwrap();
        let workspace = root
            .join(".mossbridge-tx")
            .join("directory-restore-crashed");
        fs::create_dir_all(workspace.join("backups")).unwrap();
        let journal = Journal {
            entries: vec![JournalEntry {
                relative: "versions/1.21.1-neoforge".to_string(),
                backup: Some("backups/0".to_string()),
                existed: true,
                backup_created: true,
                restore_started: true,
            }],
        };
        fs::write(
            workspace.join("journal.json"),
            serde_json::to_vec(&journal).unwrap(),
        )
        .unwrap();

        assert_eq!(FileTransaction::recover(&root).unwrap(), 1);
        assert_eq!(
            fs::read(directory.join("1.21.1-neoforge.json")).unwrap(),
            b"restored"
        );
        assert!(!workspace.exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn recovery_rejects_journal_paths_outside_the_root() {
        let root = temporary_root("journal-traversal");
        let outside = root
            .parent()
            .unwrap()
            .join(format!("outside-{}.txt", std::process::id()));
        fs::write(&outside, b"keep").unwrap();
        let workspace = root.join(".mossbridge-tx").join("malicious");
        fs::create_dir_all(&workspace).unwrap();
        let relative = format!("../{}", outside.file_name().unwrap().to_string_lossy());
        let journal = Journal {
            entries: vec![JournalEntry {
                relative,
                backup: None,
                existed: false,
                backup_created: false,
                restore_started: false,
            }],
        };
        fs::write(
            workspace.join("journal.json"),
            serde_json::to_vec(&journal).unwrap(),
        )
        .unwrap();

        let error = FileTransaction::recover(&root).expect_err("unsafe journal must fail recovery");
        assert!(format!("{error:#}").contains("无法恢复中断事务"));
        assert_eq!(fs::read(&outside).unwrap(), b"keep");
        assert!(workspace.exists());

        let _ = fs::remove_file(outside);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn transaction_targets_cannot_enter_the_transaction_directory_by_case() {
        let root = temporary_root("transaction-dir-case");
        let mut transaction = FileTransaction::new(&root, "case-test").unwrap();
        let error = transaction
            .prepare_path(&root.join(".MOSSBRIDGE-TX").join("target"))
            .expect_err("transaction directory targets must be rejected");
        assert!(format!("{error:#}").contains("事务目录"));
        drop(transaction);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn recovery_rejects_journal_targets_inside_the_transaction_directory() {
        let root = temporary_root("journal-transaction-dir");
        let workspace = root.join(".mossbridge-tx").join("malicious");
        fs::create_dir_all(workspace.join("backups")).unwrap();
        let journal = Journal {
            entries: vec![JournalEntry {
                relative: ".MOSSBRIDGE-TX/root.lock".to_string(),
                backup: None,
                existed: false,
                backup_created: false,
                restore_started: false,
            }],
        };
        fs::write(
            workspace.join("journal.json"),
            serde_json::to_vec(&journal).unwrap(),
        )
        .unwrap();

        let error = FileTransaction::recover(&root)
            .expect_err("journal targets inside the transaction directory must fail");
        assert!(format!("{error:#}").contains("事务目录"));
        assert!(workspace.exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn recovery_removes_an_empty_workspace_without_a_journal() {
        let root = temporary_root("empty-workspace");
        let workspace = root.join(".mossbridge-tx").join("crashed");
        fs::create_dir_all(workspace.join("backups")).unwrap();

        assert_eq!(FileTransaction::recover(&root).unwrap(), 0);
        assert!(!workspace.exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn recovery_refuses_backups_without_a_journal() {
        let root = temporary_root("missing-journal");
        let workspace = root.join(".mossbridge-tx").join("crashed");
        fs::create_dir_all(workspace.join("backups")).unwrap();
        fs::write(workspace.join("backups/0"), b"old").unwrap();

        let error =
            FileTransaction::recover(&root).expect_err("missing journal must fail recovery");
        assert!(format!("{error:#}").contains("缺少日志"));
        assert!(workspace.join("backups/0").exists());
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(windows)]
    #[test]
    fn rejects_a_symlinked_transaction_directory() {
        use std::os::windows::fs::symlink_dir;

        let root = temporary_root("symlink-workspace");
        let outside = temporary_root("symlink-workspace-outside");
        let link = root.join(".mossbridge-tx");
        if symlink_dir(&outside, &link).is_err() {
            let _ = fs::remove_dir_all(root);
            let _ = fs::remove_dir_all(outside);
            return;
        }

        let error = match FileTransaction::new(&root, "test") {
            Ok(_) => panic!("a symlinked transaction directory must be rejected"),
            Err(error) => error,
        };
        assert!(format!("{error:#}").contains("符号链接"));
        assert!(
            outside
                .read_dir()
                .map(|mut entries| entries.next().is_none())
                .unwrap_or(true)
        );

        let _ = fs::remove_dir(&link);
        let _ = fs::remove_dir_all(root);
        let _ = fs::remove_dir_all(outside);
    }

    #[cfg(windows)]
    #[test]
    fn rejects_a_transaction_target_through_a_symlinked_parent() {
        use std::os::windows::fs::symlink_dir;

        let root = temporary_root("symlink-target-parent");
        let outside = temporary_root("symlink-target-outside");
        let link = root.join("versions");
        if symlink_dir(&outside, &link).is_err() {
            let _ = fs::remove_dir_all(root);
            let _ = fs::remove_dir_all(outside);
            return;
        }

        let mut transaction = FileTransaction::new(&root, "test").unwrap();
        let destination = link.join("1.21.1").join("client.jar");
        let error = transaction
            .prepare_path(&destination)
            .expect_err("a symlinked target parent must be rejected");
        assert!(format!("{error:#}").contains("符号链接"));
        assert!(!outside.join("1.21.1").exists());

        drop(transaction);
        let _ = fs::remove_dir(&link);
        let _ = fs::remove_dir_all(root);
        let _ = fs::remove_dir_all(outside);
    }

    #[cfg(windows)]
    #[test]
    fn recovery_rejects_a_symlinked_transaction_directory() {
        use std::os::windows::fs::symlink_dir;

        let root = temporary_root("symlink-recovery");
        let outside = temporary_root("symlink-recovery-outside");
        let link = root.join(".mossbridge-tx");
        if symlink_dir(&outside, &link).is_err() {
            let _ = fs::remove_dir_all(root);
            let _ = fs::remove_dir_all(outside);
            return;
        }

        let error = FileTransaction::recover(&root)
            .expect_err("recovery must not follow a symlinked transaction directory");
        assert!(format!("{error:#}").contains("符号链接"));

        let _ = fs::remove_dir(&link);
        let _ = fs::remove_dir_all(root);
        let _ = fs::remove_dir_all(outside);
    }

    #[cfg(windows)]
    #[test]
    fn committed_cleanup_failure_does_not_block_new_transactions() {
        use std::os::windows::fs::OpenOptionsExt;

        let root = temporary_root("committed-cleanup-blocked");
        let workspace = root.join(".mossbridge-tx").join("committed-blocked");
        fs::create_dir_all(workspace.join("backups")).unwrap();
        fs::write(workspace.join(COMMITTED_FILE), b"committed\n").unwrap();
        let blocked = workspace.join("backups").join("0");
        fs::write(&blocked, b"backup").unwrap();
        let handle = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&blocked)
            .unwrap();

        let transaction = FileTransaction::new(&root, "after-blocked-cleanup")
            .expect("committed cleanup failure must not block new transactions");
        drop(transaction);
        assert!(workspace.exists());

        drop(handle);
        FileTransaction::recover(&root).expect("recovery retries committed cleanup");
        assert!(!workspace.exists());
        let _ = fs::remove_dir_all(root);
    }
}
