//! Only these synthetic slots may supply active releases. Neither a channel
//! name nor a digest received over HTTP ever participates in filesystem lookup.
use super::*;
use mossbridge_protocol::v2::{
    ReleaseRef,
    release::{MAX_RELEASE_BYTES, ReleaseManifest},
    release_owner,
};

const SLOTS: [&str; 2] = ["release.json", "release-alt.json"];
#[derive(Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Channel {
    pub channel: String,
    pub guest_visible: bool,
    maintenance: bool,
}

pub(super) fn validate_slots(policy: &Policy, names: &mut HashSet<String>) -> Option<()> {
    let mut seen = HashSet::new();
    for (slot, c) in policy.releases.iter().enumerate() {
        release_owner(&policy.server_id, &c.channel).ok()?;
        if !seen.insert(&c.channel) || !names.remove(*SLOTS.get(slot)?) {
            return None;
        }
    }
    Some(())
}

pub(super) fn load(
    dir: &Path,
    id: &str,
    slot: usize,
    c: &Channel,
) -> Option<(ReleaseRef, Vec<u8>)> {
    let bytes = read_file(&dir.join(SLOTS.get(slot)?), MAX_RELEASE_BYTES as u64)?;
    let reference = ReleaseRef {
        channel: c.channel.clone(),
        revision: hex::encode(Sha256::digest(&bytes)),
    };
    ReleaseManifest::verify(&bytes, id, &reference).ok()?;
    Some((reference, bytes))
}

pub(super) enum Resource {
    Channel(String),
    Manifest(String),
}
impl Resource {
    pub fn parse(path: &str) -> Result<Option<Self>, Error> {
        if let Some(name) = path.strip_prefix("/v2/channels/") {
            if !(1..=32).contains(&name.len())
                || !name.as_bytes()[0].is_ascii_alphanumeric()
                || !name.bytes().all(|b| {
                    b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-')
                })
            {
                return Err(Error::Invalid);
            }
            Ok(Some(Self::Channel(name.to_owned())))
        } else if let Some(rev) = path.strip_prefix("/v2/releases/") {
            if rev.len() != 64
                || !rev
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            {
                return Err(Error::Invalid);
            }
            Ok(Some(Self::Manifest(rev.to_owned())))
        } else {
            Ok(None)
        }
    }
}

impl Service {
    fn grants(&self, digest: &[u8; 32]) -> Result<Vec<(String, String)>, Error> {
        self.with_active(|sessions, _, _| {
            let session = sessions
                .iter()
                .find(|s| super::super::constant_time_eq(&s.digest, digest))
                .ok_or(Error::Unauthorized)?;
            if session.release_grants.is_empty() {
                return Err(Error::Denied);
            }
            Ok(session.release_grants.clone())
        })
    }
    pub(super) fn release(&self, token: &str, target: Resource) -> Result<Vec<u8>, Error> {
        let digest = Self::token_digest(token)?;
        let grants = self.grants(&digest)?;
        self.available()?;
        let id = &self.descriptor.server_id;
        for (slot, c) in self.policy.releases.iter().enumerate() {
            if !c.guest_visible
                || !grants
                    .iter()
                    .any(|(owner, name)| owner == id && name == &c.channel)
                || matches!(&target, Resource::Channel(name) if name != &c.channel)
            {
                continue;
            }
            let (active, bytes) = load(&self.dir, id, slot, c).ok_or(Error::Unavailable)?;
            let body = match &target {
                Resource::Manifest(rev) if rev != &active.revision => continue,
                Resource::Manifest(_) => bytes,
                Resource::Channel(_) => serde_json::to_vec(&serde_json::json!({
                    "active": active,
                    "staged": null,
                    "running": null,
                    "maintenance": c.maintenance,
                    "observedAt": null
                }))
                .map_err(|_| Error::Unavailable)?,
            };
            // File validation can outlive a session. Do not hold its mutex during I/O.
            self.available()?;
            if self.grants(&digest)? != grants {
                return Err(Error::Denied);
            }
            return Ok(body);
        }
        Err(Error::Missing)
    }
}
