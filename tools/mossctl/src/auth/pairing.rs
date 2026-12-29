use super::{
    Result, State,
    access::{Device, Grant},
    id, is_id, lower_hex,
};
use ed25519_dalek::{Signature, VerifyingKey};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(super) enum Stage {
    Created,
    Pending,
    Approved,
    Rejected,
    Expired,
    Revoked,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Applicant {
    pub device_id: String,
    pub public_key: String,
    pub fingerprint: String,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Invite {
    pub invite_id: String,
    pub service_id: String,
    pub creator: String,
    pub created_at: u64,
    pub expires_at: u64,
    pub principal_id: String,
    pub principal_revision: u64,
    pub ceiling: Grant,
    pub stage: Stage,
    pub applicant: Option<Applicant>,
    verifier: Option<[u8; 32]>,
    failures: u8,
}

// Only the dedicated delivery channel may receive this buffer. Never derive Debug/Serialize.
pub(crate) struct Delivery(pub Zeroizing<String>);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Proof {
    pub service_id: String,
    pub invite_id: String,
    pub secret: String,
    pub public_key: String,
    pub signature: String,
}

impl Drop for Proof {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        self.secret.zeroize();
    }
}

impl Proof {
    pub fn message(&self) -> Zeroizing<String> {
        Zeroizing::new(format!(
            "moss-pair-v1\n{}\n{}\n{}\n{}",
            self.service_id, self.invite_id, self.secret, self.public_key
        ))
    }

    fn verify(&self, verifier: &[u8; 32]) -> Result<String> {
        if !lower_hex(&self.secret, 64) {
            return Err("invalid_invitation");
        }
        let mut secret = Zeroizing::new([0u8; 32]);
        hex::decode_to_slice(&self.secret, secret.as_mut()).map_err(|_| "invalid_invitation")?;
        let digest: [u8; 32] = Sha256::digest(&secret[..]).into();
        if !bool::from(digest.ct_eq(verifier)) {
            return Err("invalid_invitation");
        }
        let key = public_key(&self.public_key)?;
        if !lower_hex(&self.signature, 128) {
            return Err("invalid_proof");
        }
        let mut signature = [0; 64];
        hex::decode_to_slice(&self.signature, &mut signature).map_err(|_| "invalid_proof")?;
        key.verify_strict(
            self.message().as_bytes(),
            &Signature::from_bytes(&signature),
        )
        .map_err(|_| "invalid_proof")?;
        Ok(fingerprint(&key))
    }
}

pub(super) fn public_key(raw: &str) -> Result<VerifyingKey> {
    let mut bytes = [0; 32];
    hex::decode_to_slice(raw, &mut bytes).map_err(|_| "invalid_proof")?;
    let key = VerifyingKey::from_bytes(&bytes).map_err(|_| "invalid_proof")?;
    if key.is_weak() || raw != hex::encode(bytes) {
        return Err("invalid_proof");
    }
    Ok(key)
}

fn fingerprint(key: &VerifyingKey) -> String {
    hex::encode(Sha256::digest(key.as_bytes()))
}

impl Invite {
    pub fn valid(&self, state: &State) -> bool {
        let Ok(p) = state.principal(&self.principal_id) else {
            return false;
        };
        self.service_id == state.service_id
            && self.creator == "owner"
            && is_id(&self.invite_id, "inv")
            && self.created_at < self.expires_at
            && self.expires_at - self.created_at <= 3600
            && self.expires_at <= self.ceiling.expires_at
            && self.ceiling.valid()
            && self.ceiling.starts_at == self.created_at
            && (1..=p.revision).contains(&self.principal_revision)
            && (!self.open()
                || (p.disabled_at.is_none()
                    && self.principal_revision == p.revision
                    && self.ceiling.within(&p.grant)))
            && self.failures <= 5
            && (self.failures < 5 || self.stage == Stage::Revoked)
            && self.verifier.is_some() == (self.stage == Stage::Created)
            && match &self.applicant {
                Some(a) => {
                    self.stage != Stage::Created
                        && is_id(&a.device_id, "dev")
                        && public_key(&a.public_key).is_ok_and(|k| a.fingerprint == fingerprint(&k))
                }
                None => matches!(self.stage, Stage::Created | Stage::Expired | Stage::Revoked),
            }
    }

    pub fn open(&self) -> bool {
        matches!(self.stage, Stage::Created | Stage::Pending)
    }

    pub fn close(&mut self, stage: Stage) {
        self.verifier = None;
        self.stage = stage;
    }

    // Deliberate projection: never serialize the verifier or the original request in CLI output.
    pub fn view(&self) -> Value {
        json!({"inviteId":self.invite_id,"serviceId":self.service_id,"creator":self.creator,
            "createdAt":self.created_at,"expiresAt":self.expires_at,"stage":self.stage,
            "principalId":self.principal_id,"principalRevision":self.principal_revision,
            "ceiling":self.ceiling,"applicant":self.applicant})
    }
}

impl State {
    // Each issuing protocol constructs and consumes its own purpose-bound
    // message. Only the approved public key and strict verifier are shared.
    pub(super) fn verify_device_proof(
        &self,
        device_id: &str,
        msg: &[u8],
        signature: &str,
    ) -> Result<()> {
        let d = self.device(device_id)?;
        let applicant = self
            .invite(&d.invite_id)?
            .applicant
            .as_ref()
            .ok_or("state_invalid")?;
        if !lower_hex(signature, 128) {
            return Err("invalid_proof");
        }
        let mut bytes = [0; 64];
        hex::decode_to_slice(signature, &mut bytes).map_err(|_| "invalid_proof")?;
        public_key(&applicant.public_key)?
            .verify_strict(msg, &Signature::from_bytes(&bytes))
            .map_err(|_| "invalid_proof")
    }

    pub fn invite(&self, id: &str) -> Result<&Invite> {
        self.invites
            .iter()
            .find(|i| i.invite_id == id)
            .ok_or("invite_not_found")
    }

    fn invite_mut(&mut self, id: &str) -> Result<&mut Invite> {
        self.invites
            .iter_mut()
            .find(|i| i.invite_id == id)
            .ok_or("invite_not_found")
    }

    pub fn create(
        &mut self,
        principal: &str,
        ttl: u64,
        mut ceiling: Grant,
        now: u64,
    ) -> Result<(Value, Delivery)> {
        let p = self.principal(principal)?;
        if p.disabled_at.is_some() || !p.grant.active(now) {
            return Err("principal_inactive");
        }
        ceiling.deny.extend(&p.grant.deny);
        if !ceiling.within(&p.grant) {
            return Err("scope_exceeded");
        }
        let expires_at = now
            .checked_add(ttl)
            .filter(|t| (1..=3600).contains(&ttl) && *t <= ceiling.expires_at)
            .ok_or("invalid_ttl")?;
        let mut secret = Zeroizing::new([0u8; 32]);
        getrandom::fill(secret.as_mut()).map_err(|_| "random_unavailable")?;
        let invite = Invite {
            invite_id: id("inv")?,
            service_id: self.service_id.clone(),
            creator: "owner".into(),
            created_at: now,
            expires_at,
            principal_id: principal.into(),
            principal_revision: p.revision,
            ceiling,
            stage: Stage::Created,
            applicant: None,
            failures: 0,
            verifier: Some(Sha256::digest(&secret[..]).into()),
        };
        let raw = Zeroizing::new(hex::encode(&secret[..]));
        let delivery = Delivery(Zeroizing::new(format!(
            "{{\"serviceId\":\"{}\",\"inviteId\":\"{}\",\"secret\":\"{}\"}}\n",
            self.service_id, invite.invite_id, *raw
        )));
        let view = invite.view();
        self.invites.push(invite);
        Ok((view, delivery))
    }

    fn current(&self, id: &str, stage: Stage, now: u64) -> Result<&Invite> {
        let i = self.invite(id)?;
        if i.service_id != self.service_id {
            return Err("service_mismatch");
        }
        if i.stage == Stage::Expired || now >= i.expires_at {
            return Err("invite_expired");
        }
        if i.stage != stage {
            return Err("invalid_stage");
        }
        let p = self.principal(&i.principal_id)?;
        if now < i.created_at
            || p.disabled_at.is_some()
            || i.principal_revision != p.revision
            || !p.grant.active(now)
            || !i.ceiling.within(&p.grant)
        {
            return Err("stale_grant");
        }
        Ok(i)
    }

    pub fn redeem(&mut self, proof: &Proof, now: u64) -> Result<Value> {
        if proof.service_id != self.service_id {
            return Err("service_mismatch");
        }
        let i = self.current(&proof.invite_id, Stage::Created, now)?;
        let fingerprint = match proof.verify(i.verifier.as_ref().ok_or("state_invalid")?) {
            Ok(fp) => fp,
            Err(code) => {
                let i = self.invite_mut(&proof.invite_id)?;
                i.failures += 1;
                if i.failures >= 5 {
                    i.close(Stage::Revoked);
                }
                return Err(code);
            }
        };
        // A revoked device key cannot be re-enrolled with another invitation.
        if self.invites.iter().any(|i| {
            i.applicant
                .as_ref()
                .is_some_and(|a| a.fingerprint == fingerprint)
                && matches!(i.stage, Stage::Pending | Stage::Approved)
        }) {
            return Err("device_known");
        }
        let applicant = Applicant {
            device_id: id("dev")?,
            public_key: proof.public_key.clone(),
            fingerprint,
        };
        let i = self.invite_mut(&proof.invite_id)?;
        i.applicant = Some(applicant);
        i.close(Stage::Pending);
        Ok(i.view())
    }

    pub fn approve(&mut self, id: &str, fp: &str, mut grant: Grant, now: u64) -> Result<Value> {
        let i = self.current(id, Stage::Pending, now)?;
        let a = i.applicant.as_ref().ok_or("state_invalid")?;
        if fp != a.fingerprint {
            return Err("fingerprint_mismatch");
        }
        grant.deny.extend(&i.ceiling.deny);
        if !grant.within(&i.ceiling) {
            return Err("scope_exceeded");
        }
        let device = Device {
            device_id: a.device_id.clone(),
            invite_id: id.into(),
            principal_id: i.principal_id.clone(),
            fingerprint: fp.into(),
            revision: 1,
            revoked_at: None,
            grant,
        };
        let device_id = device.device_id.clone();
        self.invite_mut(id)?.close(Stage::Approved);
        self.devices.push(device);
        self.device_view(&device_id, now)
    }

    pub fn cancel(&mut self, id: &str, reject: bool) -> Result<Value> {
        let i = self.invite_mut(id)?;
        if !i.open() || (reject && i.stage != Stage::Pending) {
            return Err("invalid_stage");
        }
        i.close(if reject {
            Stage::Rejected
        } else {
            Stage::Revoked
        });
        Ok(i.view())
    }
}
