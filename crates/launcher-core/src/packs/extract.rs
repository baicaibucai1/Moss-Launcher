//! Extract only into the transaction's private workspace. Workers never mutate
//! live files, the ownership ledger or the journal. One coordinator handles those.
use super::{InstallableOverride, UpdatePlan, is_pack_seed, safe_destination};
use crate::task::CancelToken;
use anyhow::{Context, Result, bail, ensure};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
    mpsc,
};
use std::thread;
use zip::ZipArchive;

const MAX_WORKERS: usize = 4;
const BUFFER: usize = 128 * 1024;

// File::try_clone shares a seek cursor. Keep independent logical positions,
// holding the file lock only for the actual read, never during inflate or sync.
// Cloning a ZipArchive then shares its parsed directory and the original handle.
#[derive(Clone)]
pub(super) struct Reader {
    file: Arc<Mutex<File>>,
    position: u64,
    length: u64,
}

impl Reader {
    pub(super) fn open(path: &Path) -> io::Result<Self> {
        let file = File::open(path)?;
        Ok(Self {
            length: file.metadata()?.len(),
            file: Arc::new(Mutex::new(file)),
            position: 0,
        })
    }
}
impl Read for Reader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut file = self
            .file
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        file.seek(SeekFrom::Start(self.position))?;
        let n = file.read(buf)?;
        self.position += n as u64;
        Ok(n)
    }
}
impl Seek for Reader {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        self.position = match from {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::End(n) => self.length.checked_add_signed(n),
            SeekFrom::Current(n) => self.position.checked_add_signed(n),
        }
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "无效的压缩包偏移量"))?;
        Ok(self.position)
    }
}

fn copy_entry(
    mut input: impl Read,
    mut output: impl Write,
    size: u64,
    buffer: &mut [u8],
    cancel: &CancelToken,
    stop: &AtomicBool,
) -> Result<()> {
    let mut left = size;
    loop {
        cancel.check()?;
        ensure!(!stop.load(Ordering::Relaxed), "整合包解压已停止");
        // Read through EOF for the ZIP CRC check, but never inflate more
        // than one byte past the validated size, even for malformed entries.
        let limit = left.saturating_add(1).min(buffer.len() as u64) as usize;
        let n = input.read(&mut buffer[..limit])?;
        if n == 0 {
            break;
        }
        ensure!(n as u64 <= left, "解压文件超出声明大小");
        output.write_all(&buffer[..n])?;
        left -= n as u64;
    }
    ensure!(left == 0, "解压文件大小不符，缺少 {left} 字节");
    Ok(())
}

pub(super) struct Batch<'a> {
    pub entries: &'a [InstallableOverride],
    pub stage: &'a Path,
    pub plan: &'a UpdatePlan,
    pub cancel: &'a CancelToken,
}

impl Batch<'_> {
    fn unpack(
        &self,
        archive: &mut ZipArchive<Reader>,
        index: usize,
        buffer: &mut [u8],
        stop: &AtomicBool,
    ) -> Result<Option<PathBuf>> {
        self.cancel.check()?;
        let item = &self.entries[index];
        if !is_pack_seed(&item.relative_path) && !self.plan.should_write(&item.relative_path) {
            return Ok(None);
        }
        let input = archive.by_name(&item.archive_name)?;
        ensure!(input.size() == item.size, "压缩包条目大小已变更");
        let path = safe_destination(self.stage, &item.relative_path)?;
        let mut file = File::create_new(&path)?;
        copy_entry(input, &mut file, item.size, buffer, self.cancel, stop)?;
        file.sync_all()?;
        Ok(Some(path))
    }

    pub fn run(
        &self,
        mut archive: ZipArchive<Reader>,
        mut finish: impl FnMut(&InstallableOverride, Option<PathBuf>) -> Result<()>,
    ) -> Result<()> {
        let workers = thread::available_parallelism()
            .map_or(1, usize::from)
            .min(MAX_WORKERS)
            .min(self.entries.len().div_ceil(16));
        let stop = AtomicBool::new(false);
        if workers <= 1 {
            let mut buffer = vec![0; BUFFER];
            for (index, item) in self.entries.iter().enumerate() {
                let result = self
                    .unpack(&mut archive, index, &mut buffer, &stop)
                    .with_context(|| format!("解压 {} 失败", item.relative_path))?;
                finish(item, result)?;
            }
            return Ok(());
        }
        let next = AtomicUsize::new(0);
        thread::scope(|scope| {
            let (sender, receiver) = mpsc::sync_channel(workers);
            let mut handles = Vec::new();
            for _ in 0..workers {
                let sender = sender.clone();
                let mut reader = archive.clone();
                let next = &next;
                let stop = &stop;
                handles.push(
                    thread::Builder::new()
                        .name("pack-extract".into())
                        .spawn_scoped(scope, move || {
                            let mut buffer = vec![0; BUFFER];
                            while !stop.load(Ordering::Relaxed) {
                                let index = next.fetch_add(1, Ordering::Relaxed);
                                let Some(item) = self.entries.get(index) else {
                                    break;
                                };
                                let result = self
                                    .unpack(&mut reader, index, &mut buffer, stop)
                                    .with_context(|| format!("解压 {} 失败", item.relative_path));
                                let failed = result.is_err();
                                if sender.send((index, result)).is_err() {
                                    break;
                                }
                                if failed {
                                    stop.store(true, Ordering::Relaxed);
                                    break;
                                }
                            }
                        })?,
                );
            }
            drop(sender);
            let mut completed = 0;
            let mut outcome = Ok(());
            for (index, result) in &receiver {
                outcome = result.and_then(|path| finish(&self.entries[index], path));
                if outcome.is_err() {
                    stop.store(true, Ordering::Relaxed);
                    break;
                }
                completed += 1;
            }
            // Unblock senders before joining. Rollback may remove this directory
            // only after all files and ZIP readers have been closed.
            drop(receiver);
            let mut panicked = false;
            for handle in handles {
                panicked |= handle.join().is_err();
            }
            outcome?;
            if panicked || completed != self.entries.len() {
                bail!("整合包解压线程意外中断");
            }
            Ok(())
        })
    }
}
