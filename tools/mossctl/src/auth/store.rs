//! Serialized, short transactions. A lock on the replaceable snapshot would be ineffective.
use super::{Result, State};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
#[cfg(target_os = "linux")]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;

const MAX: u64 = 8 * 1024 * 1024;
// Leave headroom for revocations, expiry timestamps and the bounded audit history.
const GROWTH_LIMIT: usize = 6 * 1024 * 1024;
const SNAPSHOT: &str = "state.json";

pub(crate) struct Store(pub(crate) PathBuf);

pub(super) struct Transaction<'a> {
    root: &'a Path,
    _lock: File,
    #[cfg(target_os = "linux")]
    dir: File,
    initial: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    sha256: String,
    state: State,
}

fn private_file(path: &Path, create: bool) -> Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(create).create_new(create);
    #[cfg(target_os = "linux")]
    {
        use rustix::fs::OFlags;
        options
            .mode(0o600)
            .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY).bits() as i32);
    }
    let file = options.open(path).map_err(|_| "state_unavailable")?;
    let m = file.metadata().map_err(|_| "state_unavailable")?;
    if !m.is_file() {
        return Err("unsafe_state");
    }
    #[cfg(target_os = "linux")]
    if m.uid() != rustix::process::geteuid().as_raw()
        || m.mode() & 0o7777 != 0o600
        || m.nlink() != 1
    {
        return Err("unsafe_state");
    }
    Ok(file)
}

impl Store {
    #[cfg(target_os = "linux")]
    pub(crate) fn preflight(&self, clock: impl Fn() -> Result<u64>) -> Result<()> {
        let lock = self.acquire(false, true)?;
        let state = lock.read(clock()?)?;
        if clock()? < state.last_seen {
            return Err("clock_rollback");
        }
        Ok(())
    }

    pub(super) fn lock(&self, initial: bool) -> Result<Transaction<'_>> {
        self.acquire(initial, false)
    }

    pub(super) fn acquire(&self, initial: bool, bounded: bool) -> Result<Transaction<'_>> {
        let root = &self.0;
        if initial {
            #[cfg(target_os = "linux")]
            let created = fs::DirBuilder::new().mode(0o700).create(root);
            #[cfg(not(target_os = "linux"))]
            let created = fs::create_dir(root);
            created.map_err(|e| match e.kind() {
                std::io::ErrorKind::AlreadyExists => "already_initialized",
                _ => "state_unavailable",
            })?;
            #[cfg(target_os = "linux")]
            File::open(root.parent().ok_or("unsafe_state")?)
                .and_then(|f| f.sync_all())
                .map_err(|_| "state_unavailable")?;
        }
        #[cfg(target_os = "linux")]
        let dir = {
            use rustix::fs::OFlags;
            let f = OpenOptions::new()
                .read(true)
                .custom_flags((OFlags::DIRECTORY | OFlags::NOFOLLOW).bits() as i32)
                .open(root)
                .map_err(|_| "state_unavailable")?;
            let m = f.metadata().map_err(|_| "state_unavailable")?;
            if m.uid() != rustix::process::geteuid().as_raw() || m.mode() & 0o7777 != 0o700 {
                return Err("unsafe_state");
            }
            f
        };
        let lock = private_file(&root.join("lock"), initial)?;
        if bounded {
            let start = std::time::Instant::now();
            loop {
                match lock.try_lock() {
                    Ok(()) => break,
                    Err(std::fs::TryLockError::WouldBlock) if start.elapsed().as_millis() < 500 => {
                        std::thread::sleep(std::time::Duration::from_millis(5))
                    }
                    _ => return Err("lock_failed"),
                }
            }
        } else {
            lock.lock().map_err(|_| "lock_failed")?;
        }
        Ok(Transaction {
            root,
            _lock: lock,
            initial,
            #[cfg(target_os = "linux")]
            dir,
        })
    }
}

fn checksum(state: &State) -> Result<String> {
    let bytes = serde_json::to_vec(state).map_err(|_| "state_invalid")?;
    Ok(hex::encode(Sha256::digest(bytes)))
}

impl Transaction<'_> {
    // Filenames are module constants, never command or device input. Both
    // stores use the same ownership, file type and atomic replacement checks.
    pub(super) fn read_private(&self, name: &'static str, max: u64) -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        private_file(&self.root.join(name), false)?
            .take(max + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| "state_unavailable")?;
        if bytes.len() as u64 > max {
            return Err("state_too_large");
        }
        Ok(bytes)
    }

    pub fn read(&self, now: u64) -> Result<State> {
        if self.initial {
            return State::new(now);
        }
        let bytes = self.read_private(SNAPSHOT, MAX)?;
        let snapshot: Snapshot = serde_json::from_slice(&bytes).map_err(|_| "state_invalid")?;
        if snapshot.state.schema != super::SCHEMA {
            return Err("schema_unsupported");
        }
        if snapshot.sha256 != checksum(&snapshot.state)? {
            return Err("state_invalid");
        }
        snapshot.state.validate()?;
        Ok(snapshot.state)
    }

    pub fn commit(self, state: State, growing: bool) -> Result<()> {
        self.commit_locked(state, growing)
    }

    pub(super) fn commit_locked(&self, state: State, growing: bool) -> Result<()> {
        state.validate()?;
        let snapshot = Snapshot {
            sha256: checksum(&state)?,
            state,
        };
        let bytes = serde_json::to_vec(&snapshot).map_err(|_| "state_invalid")?;
        if bytes.len() as u64 > MAX || (growing && bytes.len() > GROWTH_LIMIT) {
            return Err("state_too_large");
        }
        self.replace_private(SNAPSHOT, &bytes)
    }

    pub(super) fn replace_private(&self, name: &'static str, bytes: &[u8]) -> Result<()> {
        let mut tmp = NamedTempFile::new_in(self.root).map_err(|_| "commit_failed")?;
        tmp.write_all(bytes)
            .and_then(|_| tmp.as_file().sync_all())
            .map_err(|_| "commit_failed")?;
        #[cfg(target_os = "linux")]
        private_file(tmp.path(), false)?;
        let path = self.root.join(name);
        if self.initial {
            tmp.persist_noclobber(path)
        } else {
            tmp.persist(path)
        }
        .map_err(|_| "commit_failed")?;
        #[cfg(target_os = "linux")]
        self.dir.sync_all().map_err(|_| "commit_uncertain")?;
        Ok(())
    }
}
