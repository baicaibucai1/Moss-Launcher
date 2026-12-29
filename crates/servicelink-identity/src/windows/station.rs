//! One explicitly provisioned Windows test station. No caller-selected paths.
use super::*;
use crate::{Pairing, Session, Stage};
use base64::{Engine, engine::general_purpose::STANDARD};
use ed25519_dalek::Signer;
use serde::{Deserialize, Serialize};
use servicelink_core::{Peer, Reads, Target, VerifiedTransport};
use servicelink_transport::Enrollment;
use std::{
    os::windows::process::CommandExt,
    process::{Command, Stdio},
};
const ID: [u8; 16] = *b"MossLink.Test.01";
const LOGIN: [u8; 16] = *b"MossLink.SSH..01";
const PROFILE: [u8; 16] = *b"MossLink.Net..01";
const PRINCIPAL: &str = "link-station";
fn open_station(new: bool) -> Result<Identity> {
    let root = Root::at(
        ID,
        new,
        dirs::data_local_dir().ok_or(BAD)?,
        "MossLinkStation".into(),
        false,
    )?;
    Workspace(Arc::new(root)).open()
}
fn write(root: &Root, name: &str, data: &[u8]) -> Result<()> {
    let mut file = root.file(name, GENERIC_WRITE, 0, true)?;
    file.write_all(data)
        .and_then(|_| file.sync_all())
        .map_err(|_| Error::Storage)
}
fn read(root: &Root, name: &str, entropy: &[u8; 16]) -> Result<Zeroizing<Vec<u8>>> {
    let f = root.file(name, GENERIC_READ, FILE_SHARE_READ, false)?;
    protect::dpapi(&Store::snapshot(&f)?, entropy, false)
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Invitation {
    service_id: String,
    invite_id: String,
    secret: String,
}
impl Drop for Invitation {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        self.secret.zeroize();
    }
}
fn hexadecimal(s: &str, n: usize) -> bool {
    s.len() == n
        && s.bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}
/// Input/output are confidential provisioning pipes, never a desktop command.
pub fn enroll(i: Invitation, new: bool) -> Result<Zeroizing<Vec<u8>>> {
    if !i
        .invite_id
        .strip_prefix("inv-")
        .is_some_and(|s| hexadecimal(s, 32))
        || !hexadecimal(&i.secret, 64)
    {
        return Err(Error::Invalid);
    }
    let mut id = open_station(new)?;
    let reg = if new {
        id.create(&i.service_id, PRINCIPAL)?
    } else {
        id.pending(&i.service_id, PRINCIPAL)?
    };
    let key = id.store.read()?.key.ok_or(BAD)?;
    let public = hex::encode(reg.public_key());
    let msg = Zeroizing::new(format!(
        "moss-pair-v1\n{}\n{}\n{}\n{}",
        i.service_id, i.invite_id, i.secret, public
    ));
    let sig = hex::encode(key.sign(msg.as_bytes()).to_bytes());
    Ok(Zeroizing::new(format!(r#"{{"serviceId":"{}","inviteId":"{}","secret":"{}","publicKey":"{}","signature":"{}"}}"#,i.service_id,i.invite_id,i.secret,public,sig).into_bytes()))
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Approval {
    service: String,
    device: String,
    uid: u32,
    host_blob: String,
    mapping: String,
    instance: String,
    from: u64,
    until: u64,
    dns: String,
    port: u16,
}
impl Approval {
    fn pairing(&self, reg: &crate::Registration) -> Result<Pairing> {
        let host_key: [u8; 51] = STANDARD
            .decode(&self.host_blob)
            .map_err(|_| BAD)?
            .try_into()
            .map_err(|_| BAD)?;
        let login = Enrollment {
            login: "moss-read-link".into(),
            uid: self.uid,
            host_key,
        };
        let target = Target {
            peer: Peer {
                uid: self.uid,
                host_key_sha256: Sha256::digest(host_key).into(),
            },
            service_id: self.service.clone(),
            principal_id: PRINCIPAL.into(),
            device_id: self.device.clone(),
            principal_revision: 1,
            device_revision: 1,
            device_fingerprint: reg.fingerprint(),
            instance: self.instance.clone(),
            mapping: hex::decode(&self.mapping)
                .map_err(|_| BAD)?
                .try_into()
                .map_err(|_| BAD)?,
            actions: Reads::Both,
            ttl: 300,
        };
        Pairing::new(reg, &login, &target, self.from, self.until)
    }
}
pub fn provision(profile: Approval) -> Result<String> {
    let mut id = open_station(false)?;
    let reg = id.pending(&profile.service, PRINCIPAL)?;
    let pair = profile.pairing(&reg)?;
    let root = &id.store.root;
    let slot = Workspace::temporary()?;
    let path = &slot.0.path;
    let generated = Command::new(r"C:\Windows\System32\OpenSSH\ssh-keygen.exe")
        .creation_flags(0x08000000)
        .current_dir(path)
        .args(["-q", "-t", "ed25519", "-C", "link", "-N", "", "-f", "once"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let secret = std::fs::read(path.join("once")).map(Zeroizing::new);
    let public = std::fs::read_to_string(path.join("once.pub"));
    let _ = std::fs::remove_file(path.join("once.pub"));
    std::fs::remove_file(path.join("once")).map_err(|_| BAD)?;
    if !generated.is_ok_and(|s| s.success()) {
        return Err(Error::Unavailable);
    }
    let public = public.map_err(|_| BAD)?;
    let encrypted = protect::dpapi(&secret.map_err(|_| BAD)?, &LOGIN, true)?;
    write(root, "login.dat", &encrypted)?;
    write(
        root,
        "known_hosts",
        format!("moss-servicelink ssh-ed25519 {}\n", profile.host_blob).as_bytes(),
    )?;
    write(
        root,
        "profile.dat",
        &protect::dpapi(
            &serde_json::to_vec(&profile).map_err(|_| BAD)?,
            &PROFILE,
            true,
        )?,
    )?;
    id.record_pairing(&pair)?;
    Ok(public)
}
fn clear_login(root: &Root) -> Result<()> {
    match root.file("login", DELETE, 0, false) {
        Err(Error::Missing) => Ok(()),
        Err(e) => Err(e),
        Ok(f) => {
            let info = FILE_DISPOSITION_INFO { DeleteFile: true };
            // SAFETY: verified private single-link file, fixed-size Windows structure.
            if unsafe {
                SetFileInformationByHandle(
                    f.as_raw_handle(),
                    FileDispositionInfo,
                    std::ptr::from_ref(&info).cast(),
                    size_of_val(&info) as u32,
                )
            } == 0
            {
                return Err(BAD);
            }
            Ok(())
        }
    }
}
pub fn connect() -> Result<(Identity, Session<impl VerifiedTransport>)> {
    let mut id = open_station(false)?;
    let root = id.store.root.clone();
    clear_login(&root)?;
    let profile: Approval =
        serde_json::from_slice(&read(&root, "profile.dat", &PROFILE)?).map_err(|_| BAD)?;
    let record = id.store.read()?;
    if !matches!(record.meta.stage, Stage::Paired(_)) {
        return Err(Error::Unpaired);
    }
    let pair = profile.pairing(record.registration()?)?;
    drop(record);
    id.load(&pair)?;
    let _hosts = root.file("known_hosts", GENERIC_READ, FILE_SHARE_READ, false)?;
    for name in ["login-cert.pub", "login.pub"] {
        if !matches!(
            root.file(name, GENERIC_READ, FILE_SHARE_READ, false),
            Err(Error::Missing)
        ) {
            return Err(BAD);
        }
    }
    let result = (|| {
        write(&root, "login", &read(&root, "login.dat", &LOGIN)?)?;
        let _pin = root.file("login", GENERIC_READ, FILE_SHARE_READ, false)?;
        servicelink_transport::station(&profile.dns, profile.port, pair.enrollment(), pair.target())
            .map_err(|_| Error::Connection)
    })();
    clear_login(&root)?;
    let session = id.client(&pair, result?)?;
    Ok((id, session))
}
