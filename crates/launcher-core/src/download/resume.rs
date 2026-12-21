//! Only opt-in public artifacts with a pinned digest may leave a checkpoint.
//! Existing prefixes are read-only. A new file is verified in full before promotion.
use super::*;

pub(super) const MIN_BYTES: u64 = 1024 * 1024;

pub(super) fn key(item: &DownloadItem) -> Option<String> {
    if !item.resumable
        || item.size.is_some_and(|n| n < MIN_BYTES)
        || item.sources.iter().any(|s| {
            !s.headers.is_empty()
                || !matches!(
                    s.kind,
                    DownloadSourceKind::Official | DownloadSourceKind::Mirror
                )
        })
    {
        return None;
    }
    let hash = item
        .sha256
        .as_ref()
        .or(item.sha512.as_ref())
        .or(item.sha1.as_ref())?;
    Some(format!(".moss-{}.part-", &hash[..32]))
}

pub(super) struct Prefix {
    pub path: PathBuf,
    pub file: File,
    pub len: u64,
}

pub(super) fn find(dir: &Path, key: &str, limit: u64) -> Option<Prefix> {
    let mut best: Option<Prefix> = None;
    for entry in fs::read_dir(dir).ok()?.flatten() {
        let name = entry.file_name();
        let Some(suffix) = name.to_str().and_then(|n| n.strip_prefix(key)) else {
            continue;
        };
        if suffix.parse::<u128>().is_err() || !entry.file_type().is_ok_and(|ty| ty.is_file()) {
            continue;
        }
        let path = entry.path();
        // The writer creates its file just before taking the lock.
        if entry.metadata().is_ok_and(|m| m.len() == 0) {
            continue;
        }
        let Ok(file) = File::open(&path) else {
            continue;
        };
        if file.try_lock().is_err() {
            continue;
        }
        let Ok(meta) = file.metadata() else { continue };
        let len = meta.len();
        if len > 0 && len < limit && best.as_ref().is_none_or(|p| p.len < len) {
            if let Some(old) = best.replace(Prefix { file, path, len }) {
                old.discard();
            }
        } else {
            Prefix { file, path, len }.discard();
        }
    }
    best
}

impl Prefix {
    pub fn discard(self) {
        drop(self.file);
        let _ = fs::remove_file(self.path);
    }

    pub fn copy_to(
        &mut self,
        out: &mut File,
        hasher: &mut MultiHasher,
        cancel: &CancelToken,
    ) -> Result<(), AttemptFailure> {
        let mut buffer = [0; COPY_BUFFER_BYTES];
        let mut remaining = self.len;
        let io = |err: std::io::Error| {
            AttemptFailure::new(DownloadFailureKind::Io, format!("恢复下载缓存失败：{err}"))
                .permanent()
        };
        while remaining > 0 {
            if cancel.is_cancelled() {
                return Err(AttemptFailure::new(
                    DownloadFailureKind::Cancelled,
                    "取消续传",
                ));
            }
            let n = remaining.min(buffer.len() as u64) as usize;
            self.file.read_exact(&mut buffer[..n]).map_err(io)?;
            out.write_all(&buffer[..n]).map_err(io)?;
            hasher.update(&buffer[..n]);
            remaining -= n as u64;
        }
        Ok(())
    }
}

// A mirror may ignore Range, reject it, or return a different representation.
// Only a complete suffix of the expected object can be joined to the prefix.
pub(super) fn range_total(
    header: &str,
    offset: u64,
    expected: Option<u64>,
    length: Option<u64>,
) -> Option<u64> {
    let (range, total) = header.strip_prefix("bytes ")?.split_once('/')?;
    let (start, end) = range.split_once('-')?;
    let total = total.parse::<u64>().ok()?;
    (start.parse::<u64>().ok()? == offset
        && total > offset
        && end.parse::<u64>().ok()?.checked_add(1)? == total
        && expected.is_none_or(|v| v == total)
        && length.is_none_or(|v| v == total - offset))
    .then_some(total)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_accepts_the_expected_complete_suffix() {
        assert_eq!(
            range_total("bytes 10-19/20", 10, Some(20), Some(10)),
            Some(20)
        );
        for bad in [
            "bytes 0-19/20",
            "bytes 10-18/20",
            "bytes 10-20/21",
            "bytes 10-19/*",
            "bytes 10-18446744073709551615/20",
        ] {
            assert_eq!(range_total(bad, 10, Some(20), None), None);
        }
        assert_eq!(range_total("bytes 10-19/20", 10, None, Some(9)), None);
    }
}
