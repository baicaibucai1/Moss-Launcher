//! Disposable, single-owner local storage. No external path parameters.
mod protect;
mod security;
pub mod station;
#[cfg(test)]
mod tests;
use crate::{Error, Identity, Record, Result, Write as Mode};
use security::Security;
use sha2::{Digest, Sha256};
use std::{
    ffi::c_void,
    fs::File,
    io::{Read, Seek, Write},
    mem::{offset_of, size_of},
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle},
    },
    path::{Component, Path, PathBuf, Prefix},
    ptr::{null, null_mut},
    sync::Arc,
};
use windows_sys::Win32::{
    Foundation::*, Storage::FileSystem::*, System::WindowsProgramming::DRIVE_FIXED,
};
use zeroize::Zeroizing;

const STATE: &str = "device.dat";
const NEXT: &str = "pending.dat";
const LOCK: &str = "exclusive";
const BAD: Error = Error::UnsafeStorage;
struct Local(*mut c_void);
impl Drop for Local {
    fn drop(&mut self) {
        // SAFETY: instances own a single LocalAlloc-compatible API result.
        unsafe {
            LocalFree(self.0);
        }
    }
}
fn wide(path: &Path) -> Result<Vec<u16>> {
    let mut value = path.as_os_str().encode_wide().collect::<Vec<_>>();
    if value.contains(&0) || value.len() > 240 {
        return Err(BAD);
    }
    value.push(0);
    Ok(value)
}
fn error() -> Error {
    match std::io::Error::last_os_error()
        .raw_os_error()
        .map(|e| e as u32)
    {
        Some(ERROR_FILE_NOT_FOUND) => Error::Missing,
        Some(ERROR_SHARING_VIOLATION | ERROR_LOCK_VIOLATION) => Error::Busy,
        Some(ERROR_FILE_EXISTS | ERROR_ALREADY_EXISTS) => Error::Exists,
        Some(ERROR_ACCESS_DENIED | ERROR_CANT_ACCESS_FILE) => BAD,
        _ => Error::Storage,
    }
}
fn open(path: &Path, access: u32, share: u32, attributes: Option<&Local>) -> Result<File> {
    let name = wide(path)?;
    let sa = attributes.map(Local::attributes);
    let disposition = if sa.is_some() {
        CREATE_NEW
    } else {
        OPEN_EXISTING
    };
    // SAFETY: path and the optional non-inheritable descriptor remain live
    // until CreateFile returns. No handle follows a final reparse point.
    let handle = unsafe {
        CreateFileW(
            name.as_ptr(),
            access,
            share,
            sa.as_ref().map_or(null(), std::ptr::from_ref),
            disposition,
            FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS,
            null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(error());
    }
    // SAFETY: transfer sole ownership of the successfully opened handle.
    Ok(unsafe { File::from_raw_handle(handle) })
}
fn verify(file: &File, path: &Path, directory: bool) -> Result<()> {
    let handle = file.as_raw_handle();
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    let mut actual = [0u16; 512];
    // SAFETY: valid borrowed file and bounded, writable output buffers.
    let n = unsafe {
        if GetFileType(handle) != FILE_TYPE_DISK
            || GetFileInformationByHandle(handle, &mut info) == 0
        {
            return Err(BAD);
        }
        GetFinalPathNameByHandleW(handle, actual.as_mut_ptr(), actual.len() as u32, 0)
    } as usize;
    if n == 0
        || n >= actual.len()
        || info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0) != directory
        || (!directory && info.nNumberOfLinks != 1)
    {
        return Err(BAD);
    }
    let name = String::from_utf16(&actual[..n]).map_err(|_| BAD)?;
    if !name
        .strip_prefix(r"\\?\")
        .is_some_and(|s| s.eq_ignore_ascii_case(path.to_str().unwrap_or_default()))
    {
        return Err(BAD);
    }
    Ok(())
}

fn base_pins(base: &Path, sec: &Security) -> Result<Vec<File>> {
    let mut components = base.components();
    if !matches!(components.next(),Some(Component::Prefix(p)) if matches!(p.kind(),Prefix::Disk(_)))
        || !matches!(components.next(), Some(Component::RootDir))
        || components
            .any(|c| !matches!(c,Component::Normal(v) if !v.to_string_lossy().contains(':')))
    {
        return Err(BAD);
    }
    let mut paths = base.ancestors().collect::<Vec<_>>();
    if paths.len() < 2 {
        return Err(BAD);
    }
    paths.reverse();
    let drive = wide(paths[0])?;
    // SAFETY: NUL-terminated local drive root. Never use UNC/network storage.
    if unsafe { GetDriveTypeW(drive.as_ptr()) } != DRIVE_FIXED {
        return Err(BAD);
    }
    let mut pins = Vec::new();
    for path in paths {
        let file = open(
            path,
            FILE_READ_ATTRIBUTES | READ_CONTROL,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
        )?;
        verify(&file, path, true)?;
        if path == base {
            sec.check(&file, true)?;
        }
        pins.push(file);
    }
    Ok(pins)
}
struct Root {
    path: PathBuf,
    id: [u8; 16],
    sec: Security,
    pins: Vec<File>,
    dir: Option<File>,
    owned: bool,
}
impl Root {
    fn open(id: [u8; 16], create: bool) -> Result<Self> {
        // GetTempPathW includes a trailing separator, final handle names do not.
        let base = std::env::temp_dir().components().collect::<PathBuf>();
        Self::at(
            id,
            create,
            base,
            format!("moss-p2f-{}", hex::encode(id)),
            create,
        )
    }
    fn at(id: [u8; 16], create: bool, base: PathBuf, leaf: String, owned: bool) -> Result<Self> {
        let sec = Security::current()?;
        let pins = base_pins(&base, &sec)?;
        let path = base.join(leaf);
        wide(&path.join(NEXT))?;
        if create {
            let descriptor = sec.descriptor()?;
            let name = wide(&path)?;
            // SAFETY: the explicit private descriptor exists through creation.
            if unsafe { CreateDirectoryW(name.as_ptr(), &descriptor.attributes()) } == 0 {
                return Err(error());
            }
        }
        let mut root = Self {
            path,
            id,
            sec,
            pins,
            dir: None,
            owned,
        };
        let dir = open(
            &root.path,
            READ_CONTROL | FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
        )?;
        verify(&dir, &root.path, true)?;
        root.sec.check(&dir, false)?;
        root.dir = Some(dir);
        if create {
            root.file(LOCK, GENERIC_READ | GENERIC_WRITE, 0, true)?
                .sync_all()
                .map_err(|_| Error::Storage)?;
        }
        Ok(root)
    }
    fn check(&self) -> Result<()> {
        self.sec.check_user()?;
        for (file, path) in self.pins.iter().rev().zip(self.path.ancestors().skip(1)) {
            verify(file, path, true)?;
        }
        self.sec.check(self.pins.last().ok_or(BAD)?, true)?;
        let dir = self.dir.as_ref().ok_or(BAD)?;
        verify(dir, &self.path, true)?;
        self.sec.check(dir, false)
    }
    fn file(&self, name: &str, access: u32, share: u32, create: bool) -> Result<File> {
        let sd = if create {
            Some(self.sec.descriptor()?)
        } else {
            None
        };
        let path = self.path.join(name);
        let file = open(
            &path,
            access | READ_CONTROL | FILE_READ_ATTRIBUTES,
            share,
            sd.as_ref(),
        )?;
        self.verify(&file, name)?;
        Ok(file)
    }
    fn verify(&self, file: &File, name: &str) -> Result<()> {
        verify(file, &self.path.join(name), false)?;
        self.sec.check(file, false)
    }
    fn no_interruption(&self) -> Result<()> {
        match self.file(NEXT, GENERIC_READ, FILE_SHARE_READ, false) {
            Err(Error::Missing) => Ok(()),
            Ok(_) => Err(Error::Interrupted),
            Err(e) => Err(e),
        }
    }
}
impl Drop for Root {
    fn drop(&mut self) {
        if !self.owned || self.check().is_err() {
            return;
        }
        // No recursive cleanup. Only remove verified objects created in this
        // private slot. Unexpected entries and unsafe ACLs are left untouched.
        for name in [NEXT, STATE, LOCK] {
            if let Ok(file) = self.file(name, DELETE, 0, false) {
                let info = FILE_DISPOSITION_INFO { DeleteFile: true };
                // SAFETY: verified file, fixed-size FILE_DISPOSITION_INFO.
                unsafe {
                    SetFileInformationByHandle(
                        file.as_raw_handle(),
                        FileDispositionInfo,
                        std::ptr::from_ref(&info).cast(),
                        size_of_val(&info) as u32,
                    );
                }
            }
        }
        self.dir.take();
        let _ = std::fs::remove_dir(&self.path);
    }
}

/// Owns a random, private, disposable Windows directory. Cleanup follows the
/// last open Identity. No general-purpose existing directory can be selected.
pub struct Workspace(Arc<Root>);
impl Workspace {
    pub fn temporary() -> Result<Self> {
        let mut id = [0; 16];
        getrandom::fill(&mut id).map_err(|_| Error::Unavailable)?;
        Ok(Self(Arc::new(Root::open(id, true)?)))
    }
    pub fn open(&self) -> Result<Identity> {
        self.0.check()?;
        let lock = self.0.file(LOCK, GENERIC_READ | GENERIC_WRITE, 0, false)?;
        if lock.metadata().map_err(|_| BAD)?.len() != 0 {
            return Err(BAD);
        }
        Ok(Identity::new(Store {
            current: None,
            lock,
            root: self.0.clone(),
        }))
    }
}

pub(super) struct Store {
    // Close files before dropping the last workspace reference.
    current: Option<(File, [u8; 32])>,
    lock: File,
    root: Arc<Root>,
}
impl Store {
    pub(super) fn unpin(&mut self) {
        self.current.take();
    }
    fn safe(&self) -> Result<()> {
        self.root.check()?;
        self.root.verify(&self.lock, LOCK)
    }
    pub(super) fn check(&self) -> Result<()> {
        self.safe()?;
        self.root.no_interruption()?;
        self.check_pin()
    }
    fn check_pin(&self) -> Result<()> {
        let (file, digest) = self.current.as_ref().ok_or(Error::Locked)?;
        self.root.verify(file, STATE)?;
        // The pin denies writes and replacement. Also detect changes to the
        // actual ciphertext without running DPAPI again or retaining a seed copy.
        if &<[u8; 32]>::from(Sha256::digest(Self::snapshot(file)?)) != digest {
            return Err(Error::Corrupt);
        }
        Ok(())
    }
    fn snapshot(mut file: &File) -> Result<Zeroizing<Vec<u8>>> {
        let size = file.metadata().map_err(|_| Error::Storage)?.len();
        if !(1..=protect::MAX as u64).contains(&size) {
            return Err(Error::Corrupt);
        }
        let mut bytes = Zeroizing::new(vec![0; size as usize]);
        file.rewind().map_err(|_| Error::Storage)?;
        file.read_exact(&mut bytes).map_err(|_| Error::Storage)?;
        Ok(bytes)
    }
    pub(super) fn read(&mut self) -> Result<Record> {
        self.safe()?;
        self.root.no_interruption()?;
        let file = self
            .root
            .file(STATE, GENERIC_READ, FILE_SHARE_READ, false)?;
        let bytes = Self::snapshot(&file)?;
        let record = protect::unseal(&bytes, &self.root.id)?;
        self.current = Some((file, Sha256::digest(&bytes).into()));
        self.check()?;
        Ok(record)
    }
    pub(super) fn write(&mut self, record: &Record, mode: Mode) -> Result<()> {
        self.safe()?;
        let bytes = protect::seal(record, &self.root.id)?;
        let mut file = if mode == Mode::Retire {
            if !matches!(record.meta.stage, crate::Stage::Revoked) {
                return Err(Error::Invalid);
            }
            // A partial transaction must never reactivate the older state.
            match self.root.file(STATE, GENERIC_READ, FILE_SHARE_READ, false) {
                Err(Error::Missing) | Ok(_) => (),
                Err(e) => return Err(e),
            }
            let file = self
                .root
                .file(NEXT, GENERIC_READ | GENERIC_WRITE | DELETE, 0, false)?;
            file.set_len(0).map_err(|_| Error::Storage)?;
            file
        } else {
            if mode == Mode::Replace {
                self.check()?;
            }
            self.root
                .file(NEXT, GENERIC_READ | GENERIC_WRITE | DELETE, 0, true)?
        };
        #[cfg(test)]
        tests::interrupt(tests::Fault::Created)?;
        file.write_all(&bytes)
            .and_then(|_| file.sync_all())
            .map_err(|_| Error::Interrupted)?;
        self.safe()?;
        self.root.verify(&file, NEXT)?;
        if self.current.is_some() {
            self.check_pin()?;
        }
        self.unpin();
        #[cfg(test)]
        tests::interrupt(tests::Fault::Flushed)?;
        rename(&file, &self.root.path.join(STATE), mode != Mode::Create)?;
        #[cfg(test)]
        tests::interrupt(tests::Fault::Renamed)?;
        file.sync_all().map_err(|_| Error::CommitUncertain)?;
        self.root
            .verify(&file, STATE)
            .map_err(|_| Error::CommitUncertain)?;
        if Self::snapshot(&file).map_err(|_| Error::CommitUncertain)? != bytes {
            return Err(Error::CommitUncertain);
        }
        Ok(())
    }
}
fn rename(file: &File, to: &Path, replace: bool) -> Result<()> {
    let name = wide(to)?;
    let bytes = offset_of!(FILE_RENAME_INFO, FileName) + name.len() * 2;
    let mut words = vec![0usize; bytes.div_ceil(size_of::<usize>())];
    let ptr = words.as_mut_ptr().cast::<FILE_RENAME_INFO>();
    // SAFETY: usize storage supplies pointer alignment and room for the header
    // and the full flexible UTF-16 name. FileNameLength excludes the NUL.
    let ok = unsafe {
        (*ptr).Anonymous.ReplaceIfExists = replace;
        (*ptr).FileNameLength = ((name.len() - 1) * 2) as u32;
        std::ptr::copy_nonoverlapping(
            name.as_ptr(),
            std::ptr::addr_of_mut!((*ptr).FileName).cast(),
            name.len(),
        );
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileRenameInfo,
            ptr.cast(),
            bytes as u32,
        )
    };
    if ok == 0 {
        Err(Error::CommitUncertain)
    } else {
        Ok(())
    }
}
