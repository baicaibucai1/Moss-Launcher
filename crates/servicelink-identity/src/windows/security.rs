//! Security descriptors are supplied at creation, never fixed up afterwards.
use super::{Local, wide};
use crate::{Error, Result};
use std::{
    fs::File,
    mem::size_of,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    ptr::{addr_of, null_mut},
};
use windows_sys::Win32::{
    Foundation::{ERROR_NO_TOKEN, GENERIC_ALL, GetLastError},
    Security::{Authorization::*, *},
    Storage::FileSystem::{FILE_ALL_ACCESS, FILE_DELETE_CHILD, WRITE_DAC, WRITE_OWNER},
    System::{SystemServices::ACCESS_ALLOWED_ACE_TYPE, Threading::*},
};

const BAD: Error = Error::UnsafeStorage;

fn user() -> Result<String> {
    let mut token = null_mut();
    // SAFETY: each call initializes token on success. The pseudo-handles are
    // borrowed, while each returned real token handle is closed exactly once.
    unsafe {
        if OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut token) != 0 {
            drop(OwnedHandle::from_raw_handle(token));
            return Err(BAD);
        }
        if GetLastError() != ERROR_NO_TOKEN
            || OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0
        {
            return Err(Error::Unavailable);
        }
        let token = OwnedHandle::from_raw_handle(token);
        let mut data = [0usize; 64];
        let mut len = 0;
        if GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            data.as_mut_ptr().cast(),
            size_of_val(&data) as u32,
            &mut len,
        ) == 0
            || len < size_of::<TOKEN_USER>() as u32
        {
            return Err(Error::Unavailable);
        }
        let sid = (*data.as_ptr().cast::<TOKEN_USER>()).User.Sid;
        if sid.is_null() || IsValidSid(sid) == 0 || IsWellKnownSid(sid, WinLocalSystemSid) != 0 {
            return Err(BAD);
        }
        let mut text = null_mut();
        if ConvertSidToStringSidW(sid, &mut text) == 0 || text.is_null() {
            return Err(BAD);
        }
        let _free = Local(text.cast());
        // ConvertSidToStringSidW guarantees a NUL-terminated UTF-16 string.
        let mut n = 0;
        while *text.add(n) != 0 {
            n += 1;
        }
        String::from_utf16(std::slice::from_raw_parts(text, n)).map_err(|_| BAD)
    }
}

pub(super) struct Security {
    sid: String,
}
impl Security {
    #[cfg(test)]
    pub(super) fn with_different_owner() -> Self {
        Self {
            sid: "S-1-5-18".into(),
        }
    }
    #[cfg(test)]
    pub(super) fn fixture_acl(&self, file: &File, extra: bool) {
        // Only on our own disposable fixture. Add SYSTEM read access, then
        // restore the original single-ACE descriptor before cleanup.
        let suffix = if extra { "(A;;FR;;;SY)" } else { "" };
        let sd = descriptor(&format!("D:P(A;;FA;;;{}){}", self.sid, suffix)).unwrap();
        let mut acl = null_mut();
        let mut present = 0;
        let mut defaulted = 0;
        // SAFETY: the file handle and DACL backing descriptor live throughout.
        unsafe {
            assert_ne!(
                GetSecurityDescriptorDacl(sd.0, &mut present, &mut acl, &mut defaulted),
                0
            );
            assert!(present != 0 && !acl.is_null());
            assert_eq!(
                SetSecurityInfo(
                    file.as_raw_handle(),
                    SE_FILE_OBJECT,
                    DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                    null_mut(),
                    null_mut(),
                    acl,
                    null_mut()
                ),
                0
            );
        }
    }
    pub(super) fn current() -> Result<Self> {
        Ok(Self { sid: user()? })
    }
    pub(super) fn check_user(&self) -> Result<()> {
        if self.sid != user()? {
            return Err(BAD);
        }
        Ok(())
    }
    pub(super) fn descriptor(&self) -> Result<Local> {
        let sddl = format!("O:{}D:P(A;;FA;;;{})", self.sid, self.sid);
        descriptor(&sddl)
    }
    /// The OS temporary base need not be private. It must be owned by the
    /// current account and cannot allow strangers to delete the private child
    /// or change the base's ACL. The base itself is pinned against rename.
    pub(super) fn check(&self, file: &File, base: bool) -> Result<()> {
        let expected = self.descriptor()?;
        let mut owner = null_mut();
        let mut acl = null_mut();
        let mut sd = null_mut();
        let mut control = 0;
        let mut revision = 0;
        let mut mine = null_mut();
        let mut defaulted = 0;
        // SAFETY: GetSecurityInfo returns a self-contained descriptor with
        // owner and DACL valid until LocalFree. Reject absent or invalid ACLs
        // before iterating their ACEs. The expected descriptor lives throughout.
        unsafe {
            if GetSecurityInfo(
                file.as_raw_handle(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                &mut owner,
                null_mut(),
                &mut acl,
                null_mut(),
                &mut sd,
            ) != 0
                || sd.is_null()
            {
                return Err(BAD);
            }
            let _free = Local(sd);
            if owner.is_null()
                || acl.is_null()
                || IsValidAcl(acl) == 0
                || IsValidSid(owner) == 0
                || GetSecurityDescriptorOwner(expected.0, &mut mine, &mut defaulted) == 0
                || mine.is_null()
                || EqualSid(owner, mine) == 0
                || GetSecurityDescriptorControl(sd, &mut control, &mut revision) == 0
                || (!base && (control & SE_DACL_PROTECTED == 0 || (*acl).AceCount != 1))
            {
                return Err(BAD);
            }
            let mut full = false;
            for index in 0..(*acl).AceCount {
                let mut entry = null_mut();
                if GetAce(acl, index as u32, &mut entry) == 0 || entry.is_null() {
                    return Err(BAD);
                }
                let header = &*entry.cast::<ACE_HEADER>();
                if header.AceType as u32 != ACCESS_ALLOWED_ACE_TYPE
                    || (header.AceSize as usize) < 16
                {
                    return Err(BAD);
                }
                let ace = entry.cast::<ACCESS_ALLOWED_ACE>();
                let sid: PSID = addr_of!((*ace).SidStart).cast_mut().cast();
                let mask = (*ace).Mask;
                // A standard ACE contains an 8-byte header/mask followed by
                // the SID header and a variable number of u32 subauthorities.
                let count = *sid.cast::<u8>().add(1);
                if 16 + 4 * u16::from(count) != header.AceSize
                    || IsValidSid(sid) == 0
                    || GetLengthSid(sid) + 8 != u32::from(header.AceSize)
                {
                    return Err(BAD);
                }
                if base && header.AceFlags as u32 & INHERIT_ONLY_ACE != 0 {
                    continue;
                }
                if EqualSid(sid, mine) != 0 {
                    if mask == FILE_ALL_ACCESS && (base || header.AceFlags == 0) {
                        full = true;
                    }
                } else if !base
                    || (IsWellKnownSid(sid, WinLocalSystemSid) == 0
                        && IsWellKnownSid(sid, WinBuiltinAdministratorsSid) == 0
                        && mask & (FILE_DELETE_CHILD | WRITE_DAC | WRITE_OWNER | GENERIC_ALL) != 0)
                {
                    return Err(BAD);
                }
            }
            if !full {
                return Err(BAD);
            }
        }
        Ok(())
    }
}
fn descriptor(sddl: &str) -> Result<Local> {
    let input = wide(sddl.as_ref())?;
    let mut ptr = null_mut();
    // SAFETY: NUL-terminated SDDL, returned descriptor owned by LocalFree.
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            input.as_ptr(),
            SDDL_REVISION_1,
            &mut ptr,
            null_mut(),
        )
    } == 0
        || ptr.is_null()
    {
        return Err(BAD);
    }
    Ok(Local(ptr))
}
impl Local {
    pub(super) fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0,
            bInheritHandle: 0,
        }
    }
}
