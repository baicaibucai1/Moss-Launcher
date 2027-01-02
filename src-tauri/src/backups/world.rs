use super::{Tree, component, inspect, metadata, names, safe_destination, safe_directory};
use anyhow::{Context, Result, ensure};
use launcher_core::CancelToken;
use std::{
    collections::HashSet,
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
};
use zip::{ZipArchive, ZipWriter, write::SimpleFileOptions};

const MAX_ENTRIES: usize = 100_000;
const MAX_BYTES: u64 = 16 * 1024 * 1024 * 1024;

fn source(root: &Path, world: &str) -> Result<(PathBuf, Option<File>)> {
    component(world)?;
    let path = inspect(root, &format!("saves/{world}"))?;
    ensure!(
        metadata(&path)?.is_some_and(|m| m.is_dir()),
        "存档目录不存在"
    );
    ensure!(
        metadata(&path.join("level.dat"))?.is_some_and(|m| m.is_file() && m.len() > 0),
        "缺少有效的 level.dat"
    );
    let lock_path = path.join("session.lock");
    let lock = if metadata(&lock_path)?.is_some() {
        let file = File::open(lock_path)?;
        file.try_lock()
            .context("世界可能正在使用，请退出游戏后重试")?;
        Some(file)
    } else {
        None
    };
    Ok((path, lock))
}

fn stage(
    root: &Path,
    name: &str,
    cancel: &CancelToken,
    write: impl FnOnce(&Path) -> Result<()>,
) -> Result<()> {
    cancel.check()?;
    component(name)?;
    ensure!(
        !name.starts_with('-') && !name.contains('$') && name.encode_utf16().count() <= 128,
        "请使用不超过 128 个字符的目录名，不支持 $ 或以 - 开头"
    );
    let saves = safe_directory(root, "saves")?;
    let dest = inspect(&saves, name)?;
    ensure!(metadata(&dest)?.is_none(), "已有同名存档，请更换目录名");
    // Prepare outside saves so an interrupted extraction never appears as a playable world.
    let temp = tempfile::tempdir_in(root)?;
    let staged = safe_directory(temp.path(), "world")?;
    write(&staged)?;
    ensure!(
        metadata(&staged.join("level.dat"))?.is_some_and(|m| m.is_file() && m.len() > 0),
        "存档缺少有效的 level.dat"
    );
    cancel.check()?;
    ensure!(
        metadata(&inspect(root, &format!("saves/{name}"))?)?.is_none(),
        "目标目录已存在"
    );
    fs::rename(staged, dest).context("无法提交存档，请检查文件占用和重名")?;
    Ok(())
}

pub(super) fn duplicate(root: &Path, world: &str, name: &str, cancel: &CancelToken) -> Result<()> {
    let (from, _lock) = source(root, world)?;
    stage(root, name, cancel, |to| {
        let mut tree = Tree::default();
        for entry in names(&from)? {
            if !entry.eq_ignore_ascii_case("session.lock") {
                tree.visit(&from, Some(to), &entry, cancel)?;
            }
        }
        Ok(())
    })
}

fn zip_parent(path: &Path) -> Result<&Path> {
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        ensure!(
            matches!(path.components().next(), Some(Component::Prefix(p))
                if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))),
            "请选择盘符下的 ZIP 文件，不支持网络共享或设备路径"
        );
    }
    let parent = path.parent().context("ZIP 路径无效")?;
    component(
        path.file_name()
            .and_then(|v| v.to_str())
            .context("文件名无效")?,
    )?;
    ensure!(
        path.extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("zip")),
        "请选择 ZIP 文件"
    );
    ensure!(
        parent.is_absolute() && parent.is_dir(),
        "请选择已有的本地目录"
    );
    launcher_core::safe_absolute_directory(parent)?;
    Ok(parent)
}

fn stream(
    input: &mut impl Read,
    output: &mut impl Write,
    mut remaining: u64,
    cancel: &CancelToken,
    buf: &mut [u8],
) -> Result<()> {
    loop {
        cancel.check()?;
        let read = input.read(buf)?;
        if read == 0 {
            break;
        }
        remaining = remaining
            .checked_sub(read as u64)
            .context("存档文件超出声明大小")?;
        output.write_all(&buf[..read])?;
    }
    ensure!(remaining == 0, "存档文件长度发生变化");
    Ok(())
}

pub(super) fn export(root: &Path, world: &str, path: &Path, cancel: &CancelToken) -> Result<()> {
    let (from, _lock) = source(root, world)?;
    let parent = zip_parent(path)?;
    ensure!(
        !parent.canonicalize()?.starts_with(from.canonicalize()?),
        "请将 ZIP 保存到此存档以外的目录"
    );
    ensure!(metadata(path)?.is_none(), "文件已存在，请选择新文件名");
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    let mut zip = ZipWriter::new(temp.as_file_mut());
    let mut pending = names(&from)?;
    let mut count = 0;
    let mut total = 0_u64;
    let mut buf = vec![0; 128 * 1024];
    while let Some(relative) = pending.pop() {
        cancel.check()?;
        if relative.eq_ignore_ascii_case("session.lock") {
            continue;
        }
        count += 1;
        ensure!(
            count <= MAX_ENTRIES && relative.split('/').count() <= 96,
            "世界文件过多或目录过深"
        );
        let src = inspect(&from, &relative)?;
        let meta = metadata(&src)?.context("导出期间文件已移动")?;
        let options = SimpleFileOptions::default();
        if meta.is_dir() {
            zip.add_directory(&relative, options)?;
            for child in names(&src)? {
                pending.push(format!("{relative}/{child}"));
            }
        } else {
            total = total.saturating_add(meta.len());
            ensure!(total <= MAX_BYTES, "世界超过 16 GiB，建议使用本地备份");
            zip.start_file(&relative, options.large_file(meta.len() >= u32::MAX as u64))?;
            let mut file = File::open(src)?;
            stream(&mut file, &mut zip, meta.len(), cancel, &mut buf)?;
            ensure!(
                meta.modified()? == file.metadata()?.modified()?,
                "导出期间文件发生变化"
            );
        }
    }
    zip.finish()?.sync_all()?;
    cancel.check()?;
    temp.persist_noclobber(path)
        .context("无法保存 ZIP，请确认目标文件不存在")?;
    Ok(())
}

pub(super) fn import(root: &Path, path: &Path, name: &str, cancel: &CancelToken) -> Result<()> {
    zip_parent(path)?;
    ensure!(
        metadata(path)?.is_some_and(|m| m.is_file()),
        "请选择普通 ZIP 文件"
    );
    let mut zip = ZipArchive::new(File::open(path)?).context("无法读取世界 ZIP")?;
    ensure!(zip.len() <= MAX_ENTRIES, "ZIP 中的文件数量超过 10 万");
    let mut prefix = None;
    let mut total = 0_u64;
    let mut seen = HashSet::new();
    for i in 0..zip.len() {
        cancel.check()?;
        let file = zip.by_index(i)?;
        ensure!(
            !file.is_symlink() && !file.encrypted(),
            "不支持链接或加密条目"
        );
        let raw = file.name();
        let key = raw.strip_suffix('/').unwrap_or(raw);
        ensure!(
            key.len() <= 4096 && key.split('/').count() <= 96 && seen.insert(key.to_lowercase()),
            "ZIP 中的路径重复、过长或过深"
        );
        for part in key.split('/') {
            component(part)?;
        }
        if !file.is_dir() && key.rsplit('/').next() == Some("level.dat") {
            ensure!(
                prefix.is_none() && file.size() > 0,
                "请选择只含一个世界的 ZIP"
            );
            let base = &key[..key.len() - "level.dat".len()];
            ensure!(
                base.matches('/').count() <= 1,
                "level.dat 应在 ZIP 顶层或单层世界目录中"
            );
            prefix = Some(base.to_owned());
        }
        total = total.saturating_add(file.size());
        ensure!(total <= MAX_BYTES, "存档解压后超过 16 GiB");
    }
    let prefix = prefix.context("ZIP 中未找到 level.dat")?;
    stage(root, name, cancel, |dest| {
        let mut buf = vec![0; 128 * 1024];
        for i in 0..zip.len() {
            cancel.check()?;
            let mut entry = zip.by_index(i)?;
            let relative = entry
                .name()
                .strip_prefix(&prefix)
                .context("ZIP 包含世界目录以外的文件")?;
            if relative.is_empty() || relative.eq_ignore_ascii_case("session.lock") {
                continue;
            }
            if entry.is_dir() {
                safe_directory(dest, relative.trim_end_matches('/'))?;
                continue;
            }
            let mut target = File::create_new(safe_destination(dest, relative)?)?;
            let size = entry.size();
            stream(&mut entry, &mut target, size, cancel, &mut buf)?;
        }
        super::level::read(dest).context("导入失败，世界元数据无效")?;
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn zip_paths_reject_network_and_device_prefixes_before_access() {
        for path in [
            r"\\example.invalid\share\file.zip",
            r"\\?\UNC\example.invalid\share\file.zip",
            r"\\.\device\file.zip",
        ] {
            assert!(
                zip_parent(Path::new(path))
                    .unwrap_err()
                    .to_string()
                    .contains("不支持网络共享")
            );
        }
    }

    fn make_zip(path: &Path, entries: &[&str]) -> Result<()> {
        let mut zip = ZipWriter::new(File::create_new(path)?);
        for name in entries {
            zip.start_file(*name, SimpleFileOptions::default())?;
            if name.ends_with("level.dat") {
                zip.write_all(&super::super::level::fixture())?;
            } else {
                zip.write_all(b"contents")?;
            }
        }
        zip.finish()?;
        Ok(())
    }

    #[test]
    fn world_copy_and_zip_round_trip_preserve_data_without_session_lock() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let cancel = CancelToken::new();
        let from = safe_directory(root, "saves/老 家")?;
        let original = super::super::level::fixture();
        fs::write(from.join("level.dat"), &original)?;
        fs::write(from.join("session.lock"), b"locked")?;
        fs::write(
            safe_directory(&from, "region")?.join("r.0.0.mca"),
            b"region",
        )?;
        let archive = root.join("世界.zip");
        let lock = File::open(from.join("session.lock"))?;
        lock.try_lock()?;
        assert!(duplicate(root, "老 家", "occupied", &cancel).is_err());
        drop(lock);
        duplicate(root, "老 家", "副本", &cancel)?;
        export(root, "老 家", &archive, &cancel)?;
        assert!(export(root, "老 家", &archive, &cancel).is_err());
        import(root, &archive, "还原", &cancel)?;
        assert!(import(root, &archive, "老 家", &cancel).is_err());
        assert!(duplicate(root, "老 家", "副本", &cancel).is_err());
        assert!(export(root, "老 家", &from.join("bad.zip"), &cancel).is_err());
        for copy in ["还原", "副本"] {
            let dir = root.join("saves").join(copy);
            assert_eq!(fs::read(dir.join("level.dat"))?, original);
            assert_eq!(fs::read(dir.join("region/r.0.0.mca"))?, b"region");
            assert!(!dir.join("session.lock").exists());
        }
        assert_eq!(fs::read(from.join("level.dat"))?, original);
        assert_eq!(fs::read(from.join("session.lock"))?, b"locked");
        Ok(())
    }

    #[test]
    fn world_import_rejects_ambiguous_unsafe_and_partial_archives() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let cancel = CancelToken::new();
        for (n, files) in [
            vec!["../outside", "level.dat"],
            vec!["level.dat", "bad/../../outside"],
            vec!["a/level.dat", "b/level.dat"],
            vec!["a/level.dat", "other"],
            vec!["region/foo"],
            vec!["level.dat", "LEVEL.DAT"],
            vec!["level.dat", r"..\outside"],
            vec!["level.dat", "NUL.txt"],
            vec!["level.dat", "/absolute"],
        ]
        .iter()
        .enumerate()
        {
            let archive = root.join(format!("bad{n}.zip"));
            make_zip(&archive, files)?;
            assert!(
                import(root, &archive, "target", &cancel).is_err(),
                "{files:?}"
            );
            assert!(!root.join("saves/target").exists());
        }
        let broken = root.join("broken.zip");
        fs::write(&broken, b"broken")?;
        assert!(import(root, &broken, "target", &cancel).is_err());
        let bad_level = root.join("bad-level.zip");
        let mut zip = ZipWriter::new(File::create_new(&bad_level)?);
        zip.start_file("level.dat", SimpleFileOptions::default())?;
        zip.write_all(b"not a saved world")?;
        zip.finish()?;
        assert!(import(root, &bad_level, "target", &cancel).is_err());
        assert!(!root.join("saves/target").exists());
        let archive = root.join("ok.zip");
        make_zip(&archive, &["nested/level.dat", "nested/region/1.mca"])?;
        assert!(import(root, &archive, "../outside", &cancel).is_err());
        import(root, &archive, "target", &cancel)?;
        assert!(root.join("saves/target/region/1.mca").is_file());
        assert!(!root.join("outside").exists());
        let result = stage(root, "cancelled", &cancel, |temp| {
            fs::write(temp.join("level.dat"), b"partial")?;
            cancel.cancel();
            Ok(())
        });
        assert!(result.is_err());
        assert_eq!(names(&root.join("saves"))?, ["target"]);
        assert!(!names(root)?.iter().any(|v| v.starts_with(".tmp")));
        Ok(())
    }
}
