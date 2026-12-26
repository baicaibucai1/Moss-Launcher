//! Full snapshots include individual pack-owned files outside the fixed roots.
//! The archive namespace keeps game paths separate from backup metadata. Never
//! enumerate or replace a live parent directory just because a pack owns a file.
use super::*;
use launcher_core::ownership::ManagedFileRecord;
use std::collections::BTreeMap;

pub(super) const PREFIX: &str = "pack-files/";

pub(super) fn extra(record: &ManagedFileRecord) -> bool {
    let first = record.relative_path.split('/').next().unwrap_or_default();
    record.owner.starts_with("pack:")
        && !SNAPSHOT.iter().any(|root| first.eq_ignore_ascii_case(root))
}

pub(super) fn ledger(
    i: &ActiveInstance,
    scope: &[String],
    include: bool,
) -> Result<ManagedFileStore> {
    let mut store = ManagedFileStore::snapshot(&i.game_root)?;
    store
        .files
        .retain(|r| scoped(&r.relative_path, scope) || (include && extra(r)));
    Ok(store)
}

fn records(store: &ManagedFileStore) -> BTreeMap<String, &ManagedFileRecord> {
    store
        .files
        .iter()
        .filter(|r| extra(r))
        .map(|r| (r.relative_path.to_ascii_lowercase(), r))
        .collect()
}

// A missing file has its original ledger record but no content in the index.
// This also distinguishes absent files from empty files (which have a digest).
pub(super) fn scan(
    tree: &mut Tree,
    from: &Path,
    store: &ManagedFileStore,
    archived: bool,
    pool: Option<&incremental::Pool<'_>>,
    cancel: &CancelToken,
) -> Result<()> {
    let files: Vec<_> = records(store).into_values().collect();
    let checked = launcher_core::integrity::ordered_file_checks(&files, Vec::new, |buf, r| {
        cancel.check()?;
        let relative = &r.relative_path;
        let key = format!("{PREFIX}{relative}");
        let path = inspect(from, if archived { &key } else { relative })?;
        let Some(meta) = metadata(&path)? else {
            return Ok(None);
        };
        ensure!(meta.is_file(), "整合包文件已变成目录：{relative}");
        let (digest, reused) = match pool {
            Some(pool) => pool.copy(&path, &meta, &key, buf, cancel)?,
            None => (copy_digest(&path, &meta, None, buf, cancel)?, false),
        };
        Ok(Some((digest, meta.len(), reused)))
    })?;
    for (r, result) in files.into_iter().zip(checked) {
        if result.is_some() {
            tree.record(&format!("{PREFIX}{}", r.relative_path), result);
        }
    }
    Ok(())
}

pub(super) struct Restore<'a> {
    pub root: &'a Path,
    pub archive: &'a Path,
    pub index: &'a Index,
    pub previous: &'a ManagedFileStore,
    pub current: &'a ManagedFileStore,
}

impl Restore<'_> {
    pub(super) fn apply(
        &self,
        tx: &mut FileTransaction,
        copied: &mut Tree,
        cancel: &CancelToken,
    ) -> Result<()> {
        let old = records(self.previous);
        let now = records(self.current);
        let mut paths = now.clone();
        paths.extend(old);
        let occupied: HashSet<_> = self
            .current
            .files
            .iter()
            .filter(|r| !extra(r))
            .map(|r| r.relative_path.to_ascii_lowercase())
            .collect();
        for (name, r) in paths {
            cancel.check()?;
            let relative = &r.relative_path;
            let key = format!("{PREFIX}{relative}");
            let wanted = self.index.get(&key);
            let live = now.get(&name);
            ensure!(
                !occupied.contains(&name)
                    && live.is_none_or(
                        |record| record.owner == r.owner && record.relative_path == *relative
                    ),
                "文件归属或路径已变化，已停止恢复：{relative}"
            );
            let target = inspect(self.root, relative)?;
            let expected = match metadata(&target)? {
                None if wanted.is_none() => continue,
                None => ExpectedPath::Absent,
                Some(meta) => {
                    ensure!(meta.is_file(), "整合包目标已变成目录：{relative}");
                    let record = live.with_context(|| {
                        format!("已存在同名的非整合包文件，已停止恢复：{relative}")
                    })?;
                    let digest = copy_digest(&target, &meta, None, &mut copied.buffer, cancel)?;
                    let actual = hex::encode(digest);
                    if wanted == Some(&actual) {
                        copied.record(&key, Some((digest, meta.len(), false)));
                        continue;
                    }
                    ensure!(
                        actual.eq_ignore_ascii_case(&record.applied_sha256),
                        "整合包文件已被本地修改，为保留修改已停止恢复：{relative}"
                    );
                    ExpectedPath::FileSha256(actual)
                }
            };
            let target = safe_destination(self.root, relative)?;
            tx.prepare_path_verified(&target, expected)?;
            if let Some(expected) = wanted {
                let from = inspect(self.archive, &key)?;
                let meta = metadata(&from)?
                    .filter(fs::Metadata::is_file)
                    .context("快照文件丢失")?;
                let digest = copy_digest(&from, &meta, Some(&target), &mut copied.buffer, cancel)?;
                ensure!(
                    hex::encode(digest) == *expected,
                    "恢复期间快照内容变化：{relative}"
                );
                copied.record(&key, Some((digest, meta.len(), false)));
            }
        }
        Ok(())
    }
}
