//! DPAPI current-user protection. No UI, machine scope, descriptions, or
//! plaintext key serialization. Both outputs belong to LocalFree.
use super::Local;
use crate::{Error, Metadata, Record, Result, Stage};
use ed25519_dalek::SigningKey;
use sha2::{Digest, Sha256};
use std::{
    ptr::{null, null_mut},
    slice,
};
use windows_sys::Win32::Security::Cryptography::{
    CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
};
use zeroize::{Zeroize, Zeroizing};

const MAGIC: &[u8; 8] = b"MossSL01";
pub(super) const MAX: usize = 16384;
fn blob(input: &[u8]) -> Result<CRYPT_INTEGER_BLOB> {
    Ok(CRYPT_INTEGER_BLOB {
        cbData: input.len().try_into().map_err(|_| Error::Corrupt)?,
        pbData: input.as_ptr().cast_mut(),
    })
}
pub(super) fn dpapi(input: &[u8], id: &[u8; 16], protect: bool) -> Result<Zeroizing<Vec<u8>>> {
    if input.is_empty() || input.len() > MAX {
        return Err(Error::Corrupt);
    }
    let src = blob(input)?;
    let mut entropy = b"Moss.ServiceLink.device.v1\0".to_vec();
    entropy.extend_from_slice(id);
    let context = blob(&entropy)?;
    let mut dst = CRYPT_INTEGER_BLOB::default();
    // SAFETY: src and context borrow live immutable bytes for these synchronous
    // calls. DPAPI allocates the output on success and does not retain inputs.
    let ok = unsafe {
        if protect {
            CryptProtectData(
                &src,
                null(),
                &context,
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut dst,
            )
        } else {
            CryptUnprotectData(
                &src,
                null_mut(),
                &context,
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut dst,
            )
        }
    };
    if ok == 0 || dst.pbData.is_null() {
        return Err(Error::Protection);
    }
    let _output = Local(dst.pbData.cast());
    // SAFETY: the successful API returns cbData exclusive bytes until LocalFree.
    let bytes = unsafe { slice::from_raw_parts_mut(dst.pbData, dst.cbData as usize) };
    let result = if bytes.is_empty() || bytes.len() > MAX {
        Err(Error::Corrupt)
    } else {
        Ok(Zeroizing::new(bytes.to_vec()))
    };
    bytes.zeroize();
    result
}

pub(super) fn seal(record: &Record, id: &[u8; 16]) -> Result<Zeroizing<Vec<u8>>> {
    record.validate()?;
    let meta = serde_json::to_vec(&record.meta).map_err(|_| Error::Invalid)?;
    let mut plain = Zeroizing::new(Vec::with_capacity(12 + meta.len() + 32));
    plain.extend_from_slice(MAGIC);
    plain.extend_from_slice(&(meta.len() as u32).to_le_bytes());
    plain.extend_from_slice(&meta);
    if let Some(key) = &record.key {
        plain.extend_from_slice(key.as_bytes());
    }
    let mut cipher = dpapi(&plain, id, true)?;
    if cipher.len() > MAX - 32 {
        return Err(Error::Corrupt);
    }
    // A checksum detects accidental damage to outer framing (including
    // trailing bytes). Authentication and secrecy come only from DPAPI.
    let checksum = Sha256::digest(&cipher);
    cipher.extend_from_slice(&checksum);
    Ok(cipher)
}
pub(super) fn unseal(cipher: &[u8], id: &[u8; 16]) -> Result<Record> {
    let (cipher, checksum) = cipher
        .split_at_checked(cipher.len().checked_sub(32).ok_or(Error::Corrupt)?)
        .ok_or(Error::Corrupt)?;
    if &Sha256::digest(cipher)[..] != checksum {
        return Err(Error::Corrupt);
    }
    let plain = dpapi(cipher, id, false)?;
    if plain.len() < 12 || !plain.starts_with(MAGIC) {
        return Err(Error::Corrupt);
    }
    let size = u32::from_le_bytes(plain[8..12].try_into().map_err(|_| Error::Corrupt)?) as usize;
    let (json, seed) = plain[12..].split_at_checked(size).ok_or(Error::Corrupt)?;
    let meta: Metadata = serde_json::from_slice(json).map_err(|_| Error::Corrupt)?;
    if serde_json::to_vec(&meta).map_err(|_| Error::Corrupt)? != json {
        return Err(Error::Corrupt);
    }
    let key = match (&meta.stage, seed.len()) {
        (Stage::Revoked, 0) => None,
        (Stage::Revoked, _) => return Err(Error::Corrupt),
        (_, 32) => Some(SigningKey::from_bytes(
            seed.try_into().map_err(|_| Error::Corrupt)?,
        )),
        _ => return Err(Error::Corrupt),
    };
    let record = Record { meta, key };
    record.validate()?;
    Ok(record)
}
