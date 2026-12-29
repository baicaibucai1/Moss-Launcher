//! The device grammar is closed. In particular, there is no owner or resume frame.
use crate::{Error, Reads, Target};
use serde::de::{MapAccess, Visitor, value::MapAccessDeserializer};
use serde::{Deserialize, Deserializer, Serialize};
use std::{fmt, marker::PhantomData};
use zeroize::Zeroizing;

#[derive(Serialize)]
#[serde(tag = "op", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub(super) enum Request<'a> {
    Hello {
        service_id: &'a str,
        device_id: &'a str,
        instance: &'a str,
        actions: &'static str,
        ttl: u64,
    },
    Proof {
        signature: &'a str,
    },
    Status {
        instance: &'a str,
        seq: u32,
    },
    Logs {
        instance: &'a str,
        seq: u32,
        last: u16,
    },
}

impl Reads {
    pub(super) fn wire(self) -> &'static str {
        match self {
            Self::Monitor => "monitor.read",
            Self::Logs => "logs.read",
            Self::Both => "monitor.read,logs.read",
        }
    }
}

// Serde structs also accept positional arrays. Require a map at every object
// boundary, preserving duplicate fields for the typed deserializer to reject.
pub(super) struct Object<T>(pub T);
impl<'de, T: Deserialize<'de>> Deserialize<'de> for Object<T> {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        struct Map<T>(PhantomData<T>);
        impl<'de, T: Deserialize<'de>> Visitor<'de> for Map<T> {
            type Value = Object<T>;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("object")
            }
            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                T::deserialize(MapAccessDeserializer::new(map)).map(Object)
            }
        }
        de.deserialize_map(Map(PhantomData))
    }
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum Reply<T> {
    Success { ok: bool, data: Object<T> },
    Failure { ok: bool, error: Object<Reason> },
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reason {
    code: String,
}

pub(super) fn reply<T: for<'de> Deserialize<'de>>(line: &[u8]) -> Result<T, Error> {
    match serde_json::from_slice::<Object<Reply<T>>>(line)
        .map_err(|_| Error::Malformed)?
        .0
    {
        Reply::Success { ok: true, data } => Ok(data.0),
        Reply::Failure { ok: false, error } => Err(match error.0.code.as_str() {
            "rejected" => Error::Rejected,
            "session_expired" | "challenge_expired" | "approval_expired" | "grant_expired" => {
                Error::Expired
            }
            "deadline_expired" => Error::Timeout,
            "device_revoked" | "principal_disabled" | "stale_grant" | "session_revoked" => {
                Error::Revoked
            }
            "service_mismatch" | "stale_target" => Error::Binding,
            _ => Error::Denied,
        }),
        _ => Err(Error::Malformed),
    }
}

fn lower_hex(s: &str) -> bool {
    s.bytes()
        .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}
fn id(s: &str, prefix: &str) -> bool {
    s.strip_prefix(prefix)
        .is_some_and(|v| v.len() == 32 && lower_hex(v))
}
fn name(s: &str) -> bool {
    (1..=48).contains(&s.len())
        && s.as_bytes()[0].is_ascii_lowercase()
        && s.bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
}
impl Target {
    pub(super) fn valid(&self) -> bool {
        id(&self.service_id, "svc-")
            && id(&self.device_id, "dev-")
            && name(&self.principal_id)
            && self.principal_id != "owner"
            && name(&self.instance)
            && self.principal_revision > 0
            && self.device_revision > 0
            && self.peer.host_key_sha256 != [0; 32]
            && (1000..=59999).contains(&self.peer.uid)
            && (1..=300).contains(&self.ttl)
    }
}
fn timestamp(s: &str) -> Result<u64, Error> {
    if s.len() > 11 || s.starts_with('0') || !s.bytes().all(|c| c.is_ascii_digit()) {
        return Err(Error::Malformed);
    }
    s.parse().map_err(|_| Error::Malformed)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Challenge {
    stage: String,
    message_hex: String,
    proof_until: u64,
}

/// Only the core can construct this one-use input to the trusted signer.
pub struct VerifiedChallenge(Zeroizing<Vec<u8>>);
impl VerifiedChallenge {
    /// Exact P2T bytes. Use only inside the device's native signing adapter.
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

pub(super) struct Proposal {
    request: String,
    pub proof_until: u64,
    pub review_until: u64,
    expires_at: u64,
}
impl Challenge {
    pub fn verify(
        self,
        t: &Target,
        sent: u64,
        now: u64,
    ) -> Result<(Proposal, VerifiedChallenge), Error> {
        if self.stage != "challenge"
            || self.message_hex.len() > 2048
            || !lower_hex(&self.message_hex)
        {
            return Err(Error::Malformed);
        }
        let bytes = Zeroizing::new(hex::decode(self.message_hex).map_err(|_| Error::Malformed)?);
        let text = std::str::from_utf8(&bytes).map_err(|_| Error::Malformed)?;
        let fields: Vec<_> = text.split('\n').collect();
        let &[
            purpose,
            service,
            principal,
            device,
            fingerprint,
            pr,
            dr,
            connection,
            request,
            instance,
            mapping,
            actions,
            ttl,
            start,
            proof,
            review,
            expires,
            nonce,
            host,
        ] = fields.as_slice()
        else {
            return Err(Error::Malformed);
        };
        if purpose != "moss-ssh-read-v1"
            || service != t.service_id
            || principal != t.principal_id
            || device != t.device_id
            || fingerprint != hex::encode(t.device_fingerprint)
            || pr != t.principal_revision.to_string()
            || dr != t.device_revision.to_string()
            || !id(connection, "conn-")
            || !id(request, "req-")
            || instance != t.instance
            || mapping != hex::encode(t.mapping)
            || actions != t.actions.wire()
            || ttl != t.ttl.to_string()
            || nonce.len() != 64
            || !lower_hex(nonce)
            || host != hex::encode(t.peer.host_key_sha256)
        {
            return Err(Error::Binding);
        }
        let start = timestamp(start)?;
        let proof = timestamp(proof)?;
        let review = timestamp(review)?;
        let expires = timestamp(expires)?;
        if start < sent
            || start > now
            || now >= proof
            || proof != self.proof_until
            || expires > start + t.ttl
            || proof != expires.min(start + 15)
            || review != expires.min(start + 60)
        {
            return Err(Error::Expired);
        }
        Ok((
            Proposal {
                request: request.into(),
                proof_until: proof,
                review_until: review,
                expires_at: expires,
            },
            VerifiedChallenge(bytes),
        ))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Pending {
    stage: String,
    request_id: String,
    review_until: u64,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Approval {
    stage: String,
    entry: String,
    host_key_sha256: String,
    request_id: String,
    session_id: String,
    instance: String,
    actions: String,
    expires_at: u64,
}
impl Proposal {
    pub fn pending(&self, p: Pending) -> Result<(), Error> {
        if p.stage != "pending"
            || p.request_id != self.request
            || p.review_until != self.review_until
        {
            return Err(Error::Binding);
        }
        Ok(())
    }
    pub fn approved(&self, a: Approval, t: &Target, now: u64) -> Result<(Reads, u64), Error> {
        if a.stage != "active"
            || a.entry != "sshReadOnly"
            || a.host_key_sha256 != hex::encode(t.peer.host_key_sha256)
            || a.request_id != self.request
            || !id(&a.session_id, "ses-")
            || a.instance != t.instance
        {
            return Err(Error::Binding);
        }
        let reads = [Reads::Monitor, Reads::Logs, Reads::Both]
            .into_iter()
            .find(|scope| scope.wire() == a.actions && t.actions.covers(*scope))
            .ok_or(Error::Denied)?;
        if a.expires_at <= now || a.expires_at > self.expires_at {
            return Err(Error::Expired);
        }
        Ok((reads, a.expires_at))
    }
}
