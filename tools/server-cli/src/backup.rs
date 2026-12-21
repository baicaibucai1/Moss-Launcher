//! Project backups are private, opt-in, and never write to the running game.
use crate::{
    admin::{atomic, folder, locked, regular},
    index::Stamp,
    ops::take,
    serve::is_link_or_reparse,
};
use anyhow::{Context, Result, ensure};
use mossbridge_protocol::validate_relative_path;
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use zip::{ZipArchive, ZipWriter, write::SimpleFileOptions};

const MARKER: &str = "Moss server backup v1";
pub fn run(dir: &Path, mut args: Vec<String>) -> Result<()> {
    let keep = take(&mut args, "--keep")?.map_or(Ok(7), |s| s.parse::<usize>())?;
    let minutes = take(&mut args, "--every-minutes")?
        .map(|s| s.parse::<u64>())
        .transpose()?;
    let world = take(&mut args, "--world-stopped")?;
    ensure!(
        args.is_empty() && (1..=365).contains(&keep),
        "backup: expected --keep 1..365"
    );
    ensure!(
        minutes.is_none_or(|n| (5..=43200).contains(&n)),
        "interval must be 5..43200 minutes"
    );
    ensure!(
        world.is_none() || minutes.is_none(),
        "只允许停服后手动备份世界"
    );
    let mut last = None;
    loop {
        match capture(dir, keep, world.as_deref(), &mut last) {
            Ok(path) => println!("backup: {}", path.display()),
            Err(e) if minutes.is_some() => eprintln!("backup skipped: {e:#}"),
            Err(e) => return Err(e),
        }
        let Some(n) = minutes else { return Ok(()) };
        std::thread::sleep(Duration::from_secs(n * 60));
    }
}

fn collect(root: &Path, key: &str, files: &mut Vec<String>) -> Result<()> {
    validate_relative_path(key, "备份路径", false)?;
    ensure!(
        key.split('/').count() <= 64 && files.len() < 100_000,
        "备份文件过多或路径过深"
    );
    let path = root.join(key);
    let meta = fs::symlink_metadata(&path)?;
    ensure!(!is_link_or_reparse(&meta), "不备份链接：{key}");
    if meta.is_dir() {
        for entry in fs::read_dir(path)? {
            let name = entry?
                .file_name()
                .into_string()
                .map_err(|_| anyhow::anyhow!("路径编码无效"))?;
            if name != "session.lock" && !name.starts_with(".moss-") {
                collect(root, &format!("{key}/{name}"), files)?;
            }
        }
    } else {
        ensure!(meta.is_file(), "非常规文件：{key}");
        files.push(key.to_owned());
    }
    Ok(())
}

struct Completed {
    path: PathBuf,
    archive: Stamp,
    inputs: Vec<(String, Stamp)>,
}

fn capture(
    root: &Path,
    keep: usize,
    world: Option<&str>,
    last: &mut Option<Completed>,
) -> Result<PathBuf> {
    let _lock = locked(root)?;
    let server = root.join("server");
    let meta = fs::symlink_metadata(&server).context("请先准备 server/ 目录")?;
    ensure!(
        meta.is_dir() && !is_link_or_reparse(&meta),
        "server 必须是普通目录"
    );
    let mut files = Vec::new();
    let scope = if let Some(name) = world {
        validate_relative_path(name, "存档目录名", false)?;
        ensure!(
            !name.contains('/') && name.len() <= 128,
            "需要一个存档目录名"
        );
        let path = server.join(name);
        let m = fs::symlink_metadata(&path)?;
        ensure!(
            m.is_dir() && !is_link_or_reparse(&m) && regular(&path.join("level.dat"))?.is_some(),
            "存档目录无效"
        );
        ensure!(
            !admin_recent_sample(&server)?,
            "仍有近期性能采样，请确认游戏已停服再备份"
        );
        collect(root, &format!("server/{name}"), &mut files)?;
        use sha2::Digest;
        format!("world-{:x}", sha2::Sha256::digest(name.as_bytes()))
    } else {
        for part in [
            "config",
            "defaultconfigs",
            "mods",
            "kubejs",
            "scripts",
            "server.properties",
            "whitelist.json",
            "ops.json",
            "banned-ips.json",
            "banned-players.json",
        ] {
            let key = format!("server/{part}");
            match fs::symlink_metadata(root.join(&key)) {
                Ok(_) => collect(root, &key, &mut files)?,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        "settings".to_owned()
    };
    ensure!(!files.is_empty(), "没有可备份的服务端文件");
    files.sort();
    let store = folder(&folder(&folder(root, ".admin")?, "backups")?, &scope)?;
    // A scheduled run must not overwrite distinct recovery points with
    // identical archives. Keep only metadata in memory between intervals.
    let inputs = files
        .into_iter()
        .map(|key| {
            let stamp =
                Stamp::read(&File::open(root.join(&key))?).context("无法读取备份文件时间")?;
            Ok((key, stamp))
        })
        .collect::<Result<Vec<_>>>()?;
    if let Some(done) = last.as_ref()
        && done.inputs == inputs
        && regular(&done.path)?.is_some()
        && Stamp::read(&File::open(&done.path)?).as_ref() == Some(&done.archive)
    {
        return Ok(done.path.clone());
    }
    let time = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let target = store.join(format!("moss-{time:020}.zip"));
    ensure!(!target.try_exists()?, "backup name collision");
    atomic(&target, |out| {
        let mut zip = ZipWriter::new(out);
        zip.set_comment(MARKER);
        let options =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        for (key, stamp) in &inputs {
            let path = root.join(key);
            let size = regular(&path)?.context("备份期间文件已移除")?;
            let source = File::open(&path)?;
            zip.start_file(key, options.large_file(size >= u32::MAX as u64))?;
            let copied = io::copy(&mut (&source).take(size), &mut zip)?;
            ensure!(
                copied == size && Stamp::read(&File::open(&path)?).as_ref() == Some(stamp),
                "备份期间文件发生变化：{key}"
            );
        }
        zip.finish()?.flush()?;
        Ok(())
    })?;
    let checked = (|| -> Result<()> {
        let mut zip = ZipArchive::new(File::open(&target)?)?;
        ensure!(
            zip.len() == inputs.len() && zip.comment() == MARKER.as_bytes(),
            "备份目录校验失败"
        );
        for i in 0..zip.len() {
            let mut entry = zip.by_index(i)?;
            let size = entry.size();
            ensure!(
                io::copy(&mut entry, &mut io::sink())? == size,
                "备份校验失败"
            );
        }
        Ok(())
    })();
    if checked.is_err() {
        let _ = fs::remove_file(&target);
    }
    checked?;
    let archive = Stamp::read(&File::open(&target)?).context("无法读取备份时间")?;
    // Only rotate older, marked archives in this scope after a full CRC read.
    let mut old = Vec::new();
    for item in fs::read_dir(&store)? {
        let item = item?;
        let name = item.file_name();
        let Some(digits) = name
            .to_str()
            .and_then(|n| n.strip_prefix("moss-"))
            .and_then(|n| n.strip_suffix(".zip"))
        else {
            continue;
        };
        if digits.len() != 20
            || !digits.bytes().all(|b| b.is_ascii_digit())
            || digits.parse::<u128>()? >= time
        {
            continue;
        }
        let meta = item.metadata()?;
        if meta.is_file()
            && !is_link_or_reparse(&meta)
            && ZipArchive::new(File::open(item.path())?)
                .is_ok_and(|zip| zip.comment() == MARKER.as_bytes())
        {
            old.push(item.path());
        }
    }
    old.sort();
    for file in old.iter().take(old.len().saturating_sub(keep - 1)) {
        fs::remove_file(file)?;
    }
    *last = Some(Completed {
        path: target.clone(),
        archive,
        inputs,
    });
    Ok(target)
}

fn admin_recent_sample(server: &Path) -> Result<bool> {
    let path = server.join("moss-performance.json");
    Ok(regular(&path)?.is_some()
        && path.metadata()?.modified()?.elapsed().unwrap_or_default() < Duration::from_secs(30))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rotate_verified_archives_only_and_keep_world_separate() -> Result<()> {
        let d = tempfile::tempdir()?;
        let server = folder(d.path(), "server")?;
        fs::write(server.join("server.properties"), "first")?;
        fs::write(server.join("unrelated"), "private")?;
        let mut last = None;
        let old = capture(d.path(), 1, None, &mut last)?;
        assert_eq!(capture(d.path(), 1, None, &mut last)?, old);
        let keep = old.with_file_name("moss-00000000000000000001.zip");
        fs::write(&keep, "unrelated")?;
        fs::write(server.join("server.properties"), "second")?;
        let latest = capture(d.path(), 1, None, &mut last)?;
        assert!(!old.exists() && keep.exists());
        let mut archive = ZipArchive::new(File::open(&latest)?)?;
        assert_eq!(archive.len(), 1);
        let mut data = String::new();
        archive
            .by_name("server/server.properties")?
            .read_to_string(&mut data)?;
        assert_eq!(data, "second");
        let world = folder(&server, "world")?;
        fs::write(world.join("level.dat"), "world")?;
        assert!(capture(d.path(), 1, Some("../world"), &mut None).is_err());
        assert!(capture(d.path(), 1, Some("world"), &mut None)?.is_file());
        fs::remove_file(server.join("server.properties"))?;
        assert!(capture(d.path(), 1, None, &mut last).is_err());
        assert!(latest.is_file());
        Ok(())
    }
}
