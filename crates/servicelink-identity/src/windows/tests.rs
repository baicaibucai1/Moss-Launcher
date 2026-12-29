use super::*;
use crate::{
    Registration,
    tests::{SERVICE, SUBJECT, example, example_at},
};
use std::{cell::Cell, fs, os::windows::process::CommandExt, process::Command};
use windows_sys::Win32::System::{
    IO::DeviceIoControl, Ioctl::FSCTL_SET_REPARSE_POINT,
    SystemServices::IO_REPARSE_TAG_MOUNT_POINT, Threading::CREATE_NO_WINDOW,
};

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Fault {
    Created,
    Flushed,
    Renamed,
}
thread_local! {static FAULT:Cell<Option<Fault>>=const{Cell::new(None)};}
pub(super) fn interrupt(point: Fault) -> Result<()> {
    if FAULT.get() != Some(point) {
        return Ok(());
    }
    FAULT.set(None);
    Err(if point == Fault::Renamed {
        Error::CommitUncertain
    } else {
        Error::Interrupted
    })
}

#[test]
fn interruption_blocks_fallback_and_recovery_only_retires() {
    for point in [Fault::Created, Fault::Flushed, Fault::Renamed] {
        let ws = Workspace::temporary().unwrap();
        let mut id = ws.open().unwrap();
        let reg = id.create(SERVICE, SUBJECT).unwrap();
        let pair = example(&reg);
        id.record_pairing(&pair).unwrap();
        id.load(&pair).unwrap();
        FAULT.set(Some(point));
        let error = id.revoke(&reg).unwrap_err();
        assert_eq!(id.recheck(&pair), Err(Error::Locked));
        drop(id);
        let mut reopened = ws.open().unwrap();
        if point != Fault::Renamed {
            assert_eq!(error, Error::Interrupted);
            assert_eq!(reopened.load(&pair), Err(Error::Interrupted));
            assert_eq!(
                reopened.create(SERVICE, SUBJECT).err(),
                Some(Error::Interrupted)
            );
            reopened.retire_interrupted().unwrap();
        } else {
            assert_eq!(error, Error::CommitUncertain);
        }
        assert_eq!(reopened.load(&pair), Err(Error::Revoked));
        assert_eq!(reopened.retire_interrupted(), Err(Error::Invalid));
    }
}
#[test]
fn interrupted_first_creation_does_not_recreate() {
    let ws = Workspace::temporary().unwrap();
    let mut id = ws.open().unwrap();
    FAULT.set(Some(Fault::Flushed));
    assert_eq!(id.create(SERVICE, SUBJECT).err(), Some(Error::Interrupted));
    drop(id);
    let mut id = ws.open().unwrap();
    assert_eq!(id.pending(SERVICE, SUBJECT).err(), Some(Error::Interrupted));
    id.retire_interrupted().unwrap();
    assert_eq!(id.pending(SERVICE, SUBJECT).err(), Some(Error::Revoked));
}

#[test]
fn cold_restart() {
    const SLOT: &str = "MOSS_P2F_TEST_SLOT";
    if let Ok(slot) = std::env::var(SLOT) {
        // Reopen only this test's random id, never a path from the environment.
        let id = hex::decode(slot).unwrap().try_into().unwrap();
        let ws = Workspace(Arc::new(Root::open(id, false).unwrap()));
        if std::env::var("MOSS_P2F_BUSY").unwrap() == "true" {
            assert_eq!(ws.open().err(), Some(Error::Busy));
        } else {
            let mut device = ws.open().unwrap();
            let reg: Registration =
                serde_json::from_str(&std::env::var("MOSS_P2F_PUBLIC").unwrap()).unwrap();
            let at = std::env::var("MOSS_P2F_TIME").unwrap().parse().unwrap();
            let pair = example_at(&reg, at);
            device.load(&pair).unwrap();
            device.recheck(&pair).unwrap();
        }
        return;
    }
    let ws = Workspace::temporary().unwrap();
    let mut device = ws.open().unwrap();
    let reg = device.create(SERVICE, SUBJECT).unwrap();
    let at = crate::now().unwrap();
    device.record_pairing(&example_at(&reg, at)).unwrap();
    let run = |busy: bool| {
        // Fixed no-window test executable and case. No seed, credentials or
        // control handles are forwarded to the new process.
        let output = Command::new(std::env::current_exe().unwrap())
            .creation_flags(CREATE_NO_WINDOW)
            .args([
                "--exact",
                "windows::tests::cold_restart",
                "--test-threads=1",
            ])
            .env(SLOT, hex::encode(ws.0.id))
            .env("MOSS_P2F_BUSY", busy.to_string())
            .env("MOSS_P2F_PUBLIC", serde_json::to_string(&reg).unwrap())
            .env("MOSS_P2F_TIME", at.to_string())
            .output()
            .unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed")
        );
    };
    run(true);
    drop(device);
    run(false);
    let path = ws.0.path.clone();
    drop(ws);
    assert!(!path.try_exists().unwrap());
}
#[test]
fn mismatched_key_and_stale_configuration_are_not_usable() {
    let ws = Workspace::temporary().unwrap();
    let mut id = ws.open().unwrap();
    let reg = id.create(SERVICE, SUBJECT).unwrap();
    let pair = example(&reg);
    id.record_pairing(&pair).unwrap();
    id.load(&pair).unwrap();
    // Model a change to bytes after loading even though the live file handle
    // denies ordinary overwrites. No material is modified on disk here.
    id.store.current.as_mut().unwrap().1[0] ^= 1;
    assert_eq!(id.recheck(&pair), Err(Error::Corrupt));
    assert_eq!(id.recheck(&pair), Err(Error::Locked));
    let mut frame = id.store.read().unwrap();
    frame.key = Record::generate(SERVICE, SUBJECT).unwrap().key;
    assert_eq!(protect::seal(&frame, &ws.0.id).err(), Some(Error::Corrupt));
    frame.meta.written = crate::now().unwrap() + 100;
    assert_eq!(frame.validate(), Err(Error::Clock));
    frame.meta.schema = 2;
    assert_eq!(frame.validate(), Err(Error::Corrupt));
}
#[test]
fn file_protection_wrong_context_and_damage() {
    let ws = Workspace::temporary().unwrap();
    let path = ws.0.path.join(STATE);
    let mut id = ws.open().unwrap();
    let reg = id.create(SERVICE, SUBJECT).unwrap();
    let pair = example(&reg);
    id.record_pairing(&pair).unwrap();
    let cipher = fs::read(&path).unwrap();
    let record = protect::unseal(&cipher, &ws.0.id).unwrap();
    let key = record.key.as_ref().unwrap();
    for bytes in [
        &key.as_bytes()[..],
        SERVICE.as_bytes(),
        b"moss-read-1",
        b"survival",
    ] {
        assert!(!cipher.windows(bytes.len()).any(|w| w == bytes));
    }
    let mut other = ws.0.id;
    other[0] ^= 1;
    assert_eq!(
        protect::unseal(&cipher, &other).err(),
        Some(Error::Protection)
    );
    let mut changed = cipher.clone();
    changed[100] ^= 1;
    let mut appended = cipher.clone();
    appended.push(0);
    for bad in [
        changed,
        appended,
        vec![],
        vec![0; protect::MAX + 1],
        cipher[..cipher.len() - 10].to_vec(),
    ] {
        fs::write(&path, bad).unwrap();
        assert_eq!(id.load(&pair), Err(Error::Corrupt));
        assert_eq!(id.recheck(&pair), Err(Error::Locked));
        assert_eq!(id.create(SERVICE, SUBJECT).err(), Some(Error::Corrupt));
    }
    fs::write(&path, cipher).unwrap();
    id.load(&pair).unwrap();
    assert!(fs::write(&path, []).is_err());
    assert!(fs::remove_file(&path).is_err());
    id.recheck(&pair).unwrap();
    id.revoke(&reg).unwrap();
    let tombstone = protect::unseal(&fs::read(path).unwrap(), &ws.0.id).unwrap();
    assert!(tombstone.key.is_none());
}
#[test]
fn thread_exclusion_and_last_handle_cleanup() {
    let ws = Workspace::temporary().unwrap();
    let path = ws.0.path.clone();
    let mut id = ws.open().unwrap();
    std::thread::scope(|scope| {
        for _ in 0..6 {
            scope.spawn(|| assert_eq!(ws.open().err(), Some(Error::Busy)));
        }
    });
    id.create(SERVICE, SUBJECT).unwrap();
    drop(ws);
    assert!(path.try_exists().unwrap());
    drop(id);
    assert!(!path.try_exists().unwrap());
}
#[test]
fn file_directory_acl_and_owner_are_checked_even_after_load() {
    let ws = Workspace::temporary().unwrap();
    let mut id = ws.open().unwrap();
    let pair = example(&id.create(SERVICE, SUBJECT).unwrap());
    id.record_pairing(&pair).unwrap();
    for path in [ws.0.path.join(STATE), ws.0.path.clone()] {
        let file = open(
            &path,
            READ_CONTROL | WRITE_DAC,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
        )
        .unwrap();
        assert_eq!(
            Security::with_different_owner().check(&file, false),
            Err(BAD)
        );
        id.load(&pair).unwrap();
        ws.0.sec.fixture_acl(&file, true);
        let result = id.recheck(&pair);
        let locked = id.recheck(&pair);
        let reload = id.load(&pair);
        ws.0.sec.fixture_acl(&file, false);
        assert_eq!(result, Err(BAD));
        assert_eq!(locked, Err(Error::Locked));
        assert_eq!(reload, Err(BAD));
        id.load(&pair).unwrap();
        id.lock();
    }
}
#[test]
fn additional_link_is_rejected() {
    let ws = Workspace::temporary().unwrap();
    let mut id = ws.open().unwrap();
    let reg = id.create(SERVICE, SUBJECT).unwrap();
    let alias = ws.0.path.join("additional");
    fs::hard_link(ws.0.path.join(STATE), &alias).unwrap();
    let check = id.pending(SERVICE, SUBJECT);
    fs::remove_file(alias).unwrap();
    assert_eq!(check.err(), Some(BAD));
    assert!(id.pending(SERVICE, SUBJECT).unwrap() == reg);
}
#[test]
fn reject_real_directory_junction() {
    let ws = Workspace::temporary().unwrap();
    let dest = Workspace::temporary().unwrap();
    let sub = ws.0.path.join("fixture");
    let sd = ws.0.sec.descriptor().unwrap();
    // SAFETY: create an empty private fixture only in this workspace.
    unsafe {
        assert_ne!(
            CreateDirectoryW(wide(&sub).unwrap().as_ptr(), &sd.attributes()),
            0
        );
    }
    let file = open(
        &sub,
        GENERIC_READ | GENERIC_WRITE,
        FILE_SHARE_READ | FILE_SHARE_WRITE,
        None,
    )
    .unwrap();
    let mut target: Vec<u16> = r"\??\".encode_utf16().collect();
    target.extend(wide(&dest.0.path).unwrap());
    // REPARSE_DATA_BUFFER mount point with a terminated substitute name and
    // empty print name. Both ends are disposable local test directories.
    let mut bytes = IO_REPARSE_TAG_MOUNT_POINT.to_le_bytes().to_vec();
    let n = target.len() as u16 * 2;
    for word in [10 + n, 0, 0, n - 2, n, 0] {
        bytes.extend(word.to_le_bytes());
    }
    for word in target {
        bytes.extend(word.to_le_bytes());
    }
    bytes.extend([0, 0]);
    let mut out = 0;
    // SAFETY: synchronous API using a live handle and sized input buffer.
    let made = unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            FSCTL_SET_REPARSE_POINT,
            bytes.as_ptr().cast(),
            bytes.len() as u32,
            null_mut(),
            0,
            &mut out,
            null_mut(),
        )
    };
    drop(file);
    let result = base_pins(&sub, &ws.0.sec);
    fs::remove_dir(sub).unwrap();
    assert_ne!(made, 0);
    assert_eq!(result.err(), Some(BAD));
    dest.open().unwrap();
}
