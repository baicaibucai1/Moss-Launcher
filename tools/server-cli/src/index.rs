//! Private, disposable project index. Explicit verify/doctor always hash every byte.
use crate::{admin, builder};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    path::Path,
    time::SystemTime,
};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct Stamp {
    len: u64,
    modified: SystemTime,
    identity: [u64; 4],
}

impl Stamp {
    pub(crate) fn read(file: &File) -> Option<Self> {
        let m = file.metadata().ok()?;
        if !m.is_file() {
            return None;
        }
        #[cfg(unix)]
        let identity = {
            use std::os::unix::fs::MetadataExt;
            [m.dev(), m.ino(), m.ctime() as u64, m.ctime_nsec() as u64]
        };
        #[cfg(windows)]
        let identity = {
            use std::os::windows::io::AsRawHandle;
            use windows_sys::Win32::Storage::FileSystem::{
                FILE_BASIC_INFO, FileBasicInfo, GetFileInformationByHandleEx,
            };
            let mut info = FILE_BASIC_INFO::default();
            // SAFETY: the borrowed file is live and the buffer matches FileBasicInfo.
            let ok = unsafe {
                GetFileInformationByHandleEx(
                    file.as_raw_handle(),
                    FileBasicInfo,
                    (&mut info as *mut FILE_BASIC_INFO).cast(),
                    std::mem::size_of_val(&info) as u32,
                )
            };
            if ok == 0 || info.ChangeTime == 0 {
                return None;
            }
            [
                info.CreationTime as u64,
                info.ChangeTime as u64,
                info.LastWriteTime as u64,
                0,
            ]
        };
        #[cfg(not(any(unix, windows)))]
        let identity = return None;
        Some(Self {
            len: m.len(),
            modified: m.modified().ok()?,
            identity,
        })
    }
}
type Entries = BTreeMap<String, (Stamp, String)>;
#[derive(Default)]
pub struct Index {
    previous: Entries,
    next: Entries,
    hashed: u64,
    hits: u64,
    bytes: u64,
}
impl Index {
    pub fn load(path: &Path, full: bool) -> Result<Self> {
        let previous = if !full && admin::regular(path)?.is_some_and(|n| n <= 64 * 1024 * 1024) {
            serde_json::from_slice(&fs::read(path)?).unwrap_or_default()
        } else {
            Entries::new()
        };
        Ok(Self {
            previous,
            ..Default::default()
        })
    }
    pub fn digest(&mut self, path: &Path, key: &str) -> Result<(u64, String)> {
        let stamp = Stamp::read(&File::open(path)?);
        if let Some((stored, hash)) = self.next.get(key).or_else(|| self.previous.get(key))
            && Some(stored) == stamp.as_ref()
            && hash.len() == 64
            && hash.bytes().all(|b| b.is_ascii_hexdigit())
        {
            let result = (stored.len, hash.clone());
            self.next
                .entry(key.to_string())
                .or_insert_with(|| (stamp.unwrap(), result.1.clone()));
            self.hits += 1;
            return Ok(result);
        }
        let (size, hash) = builder::hash_file(path)?;
        self.hashed += 1;
        self.bytes += size;
        if let Some(before) = stamp {
            ensure!(
                Some(&before) == Stamp::read(&File::open(path)?).as_ref(),
                "file changed while hashing: {}",
                path.display()
            );
            self.next.insert(key.to_owned(), (before, hash.clone()));
        }
        Ok((size, hash))
    }
    pub fn save(&self, path: &Path) -> Result<()> {
        println!(
            "index: {} hits, {} hashed ({} bytes)",
            self.hits, self.hashed, self.bytes
        );
        if self.previous != self.next {
            let bytes = serde_json::to_vec(&self.next)?;
            admin::atomic(path, |file| Ok(std::io::Write::write_all(file, &bytes)?))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn warm_index_rejects_modified_content_and_broken_state() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("a");
        let cache = root.path().join("cache");
        fs::write(&path, b"123")?;
        let mut index = Index::default();
        let first = index.digest(&path, "a")?;
        index.save(&cache)?;
        let mut warm = Index::load(&cache, false)?;
        assert_eq!(warm.digest(&path, "a")?, first);
        assert_eq!(warm.bytes, 0);
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(&path, b"456")?;
        assert_ne!(warm.digest(&path, "a")?, first);
        assert_eq!(warm.bytes, 3);
        fs::write(&cache, b"{")?;
        assert!(Index::load(&cache, false)?.previous.is_empty());
        Ok(())
    }
}
