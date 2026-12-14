//! In-memory V2 invitation and membership domain model.
//!
//! This module deliberately contains no persistence, secret generation, HTTP
//! handling, or authentication. The caller must construct [`RedemptionContext`]
//! only after a trusted verification layer has resolved the identity. An
//! [`InvitationLedger`] is a process-local state machine and is not a durable
//! credential store; production deployments need transactional storage before
//! exposing invitations over a network.

use crate::admission::{AdmissionFacts, Denial, Identity, decide};
use mossbridge_protocol::v2::{AdmissionPolicy, IdentityKind, validate_server_id};
use std::collections::HashMap;
use std::fmt;

/// A process-local invitation state. Expiry does not mutate the record.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InvitationStatus {
    Active,
    Used,
    Revoked,
}

/// An invitation contains only a non-secret identifier. The raw secret belongs
/// to the future transport/credential layer and must never be stored here.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InvitationRecord {
    invite_id: String,
    server_id: String,
    identity: IdentityKind,
    account_id: Option<String>,
    issued_at: u64,
    expires_at: u64,
    status: InvitationStatus,
    used_at: Option<u64>,
    revoked_at: Option<u64>,
}

impl InvitationRecord {
    pub fn invite_id(&self) -> &str {
        &self.invite_id
    }

    pub fn server_id(&self) -> &str {
        &self.server_id
    }

    pub fn identity(&self) -> IdentityKind {
        self.identity
    }

    pub fn account_id(&self) -> Option<&str> {
        self.account_id.as_deref()
    }

    pub fn issued_at(&self) -> u64 {
        self.issued_at
    }

    pub fn expires_at(&self) -> u64 {
        self.expires_at
    }

    pub fn status(&self) -> InvitationStatus {
        self.status
    }

    pub fn used_at(&self) -> Option<u64> {
        self.used_at
    }

    pub fn revoked_at(&self) -> Option<u64> {
        self.revoked_at
    }

    pub fn is_expired(&self, now: u64) -> bool {
        now >= self.expires_at
    }
}

/// A membership is keyed by the verified account subject, never by a mutable
/// player name. Revocation is independent from invitation revocation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Membership {
    server_id: String,
    account_id: String,
    identity: IdentityKind,
    invitation_id: String,
    granted_at: u64,
    revoked_at: Option<u64>,
}

impl Membership {
    pub fn server_id(&self) -> &str {
        &self.server_id
    }

    pub fn account_id(&self) -> &str {
        &self.account_id
    }

    pub fn identity(&self) -> IdentityKind {
        self.identity
    }

    pub fn invitation_id(&self) -> &str {
        &self.invitation_id
    }

    pub fn granted_at(&self) -> u64 {
        self.granted_at
    }

    pub fn revoked_at(&self) -> Option<u64> {
        self.revoked_at
    }

    pub fn is_active(&self) -> bool {
        self.revoked_at.is_none()
    }
}

/// Trusted facts for one invitation redemption.
///
/// This type intentionally does not derive `Deserialize` or expose a
/// name-based constructor. The future enrollment/authentication layer must
/// validate a proof and resolve the stable account ID before creating this
/// value. Holding an [`InvitationRecord`] or knowing its `inviteId` is not proof
/// of identity.
#[derive(Clone, Debug)]
pub struct RedemptionContext {
    server_id: String,
    identity: Identity,
    account_id: Option<String>,
    policy: AdmissionPolicy,
    now: u64,
    banned: bool,
    name_reserved_by_other: bool,
}

impl RedemptionContext {
    /// Creates a context from server-side facts. `account_id` must be stable
    /// and must not be a player display name. Guest and unverified identities
    /// are accepted here so callers can return a precise denial, but they can
    /// never redeem an invitation.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        server_id: &str,
        identity: Identity,
        account_id: Option<&str>,
        policy: AdmissionPolicy,
        now: u64,
        banned: bool,
        name_reserved_by_other: bool,
    ) -> Result<Self, InvitationError> {
        validate_server_id(server_id).map_err(|_| InvitationError::InvalidServerId)?;
        if let Some(account_id) = account_id {
            validate_account_id(account_id)?;
        }
        Ok(Self {
            server_id: server_id.to_string(),
            identity,
            account_id: account_id.map(ToOwned::to_owned),
            policy,
            now,
            banned,
            name_reserved_by_other,
        })
    }

    pub fn server_id(&self) -> &str {
        &self.server_id
    }

    pub fn identity(&self) -> Identity {
        self.identity
    }

    pub fn account_id(&self) -> Option<&str> {
        self.account_id.as_deref()
    }

    pub fn now(&self) -> u64 {
        self.now
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum InvitationError {
    InvalidServerId,
    InvalidAccountId,
    InvalidInviteId,
    InvalidExpiry,
    DuplicateInvitation,
    InvitationNotFound,
    InvitationExpired,
    InvitationUsed,
    InvitationRevoked,
    IdentityMismatch,
    AccountMismatch,
    AccountRequired,
    GuestNotAllowed,
    UnverifiedIdentity,
    Banned,
    ReservedName,
    PolicyDenied(Denial),
    MembershipAlreadyActive,
    MembershipNotFound,
}

impl fmt::Display for InvitationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidServerId => formatter.write_str("invalid server id"),
            Self::InvalidAccountId => formatter.write_str("invalid account id"),
            Self::InvalidInviteId => formatter.write_str("invalid invitation id"),
            Self::InvalidExpiry => formatter.write_str("invitation expiry must be in the future"),
            Self::DuplicateInvitation => formatter.write_str("invitation id already exists"),
            Self::InvitationNotFound => formatter.write_str("invitation not found"),
            Self::InvitationExpired => formatter.write_str("invitation expired"),
            Self::InvitationUsed => formatter.write_str("invitation already used"),
            Self::InvitationRevoked => formatter.write_str("invitation revoked"),
            Self::IdentityMismatch => formatter.write_str("invitation identity branch mismatch"),
            Self::AccountMismatch => formatter.write_str("invitation account binding mismatch"),
            Self::AccountRequired => formatter.write_str("verified account id is required"),
            Self::GuestNotAllowed => formatter.write_str("guests cannot redeem invitations"),
            Self::UnverifiedIdentity => formatter.write_str("unverified identity cannot redeem"),
            Self::Banned => formatter.write_str("identity is banned"),
            Self::ReservedName => {
                formatter.write_str("player name is reserved by another identity")
            }
            Self::PolicyDenied(_) => formatter.write_str("admission policy denied"),
            Self::MembershipAlreadyActive => formatter.write_str("membership is already active"),
            Self::MembershipNotFound => formatter.write_str("membership not found"),
        }
    }
}

impl std::error::Error for InvitationError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        None
    }
}

/// Process-local invitation and membership state, isolated by `serverId`.
///
/// Every mutating operation takes `&mut self`, so a caller can serialize
/// redemption with a mutex. This is not a substitute for a database
/// transaction: a production implementation must atomically persist the used
/// marker and membership together.
#[derive(Default)]
pub struct InvitationLedger {
    invitations: HashMap<(String, String), InvitationRecord>,
    memberships: HashMap<(String, String), Membership>,
}

impl InvitationLedger {
    pub fn new() -> Self {
        Self::default()
    }

    /// Issues an unused invitation. A duplicate ID is scoped to the server,
    /// while the same opaque ID may exist on another isolated server.
    pub fn issue_invitation(
        &mut self,
        server_id: &str,
        invite_id: &str,
        identity: IdentityKind,
        account_id: Option<&str>,
        now: u64,
        expires_at: u64,
    ) -> Result<InvitationRecord, InvitationError> {
        validate_server_id(server_id).map_err(|_| InvitationError::InvalidServerId)?;
        validate_invite_id(invite_id)?;
        if let Some(account_id) = account_id {
            validate_account_id(account_id)?;
        }
        if expires_at <= now {
            return Err(InvitationError::InvalidExpiry);
        }
        let key = (server_id.to_string(), invite_id.to_string());
        if self.invitations.contains_key(&key) {
            return Err(InvitationError::DuplicateInvitation);
        }

        let record = InvitationRecord {
            invite_id: invite_id.to_string(),
            server_id: server_id.to_string(),
            identity,
            account_id: account_id.map(ToOwned::to_owned),
            issued_at: now,
            expires_at,
            status: InvitationStatus::Active,
            used_at: None,
            revoked_at: None,
        };
        self.invitations.insert(key, record.clone());
        Ok(record)
    }

    /// Redeems an invitation exactly once. All checks happen before any state
    /// mutation; a failed redemption leaves both the code and memberships
    /// untouched.
    pub fn redeem_invitation(
        &mut self,
        invite_id: &str,
        context: &RedemptionContext,
    ) -> Result<Membership, InvitationError> {
        validate_invite_id(invite_id)?;
        let key = (context.server_id.clone(), invite_id.to_string());
        let invitation = self
            .invitations
            .get(&key)
            .cloned()
            .ok_or(InvitationError::InvitationNotFound)?;

        match invitation.status {
            InvitationStatus::Used => return Err(InvitationError::InvitationUsed),
            InvitationStatus::Revoked => return Err(InvitationError::InvitationRevoked),
            InvitationStatus::Active => {}
        }
        if invitation.is_expired(context.now) {
            return Err(InvitationError::InvitationExpired);
        }

        let identity = match context.identity {
            Identity::Guest => return Err(InvitationError::GuestNotAllowed),
            Identity::Unverified => return Err(InvitationError::UnverifiedIdentity),
            Identity::Verified(identity) => identity,
        };
        if identity != invitation.identity {
            return Err(InvitationError::IdentityMismatch);
        }
        let account_id = context
            .account_id
            .as_deref()
            .ok_or(InvitationError::AccountRequired)?;
        if let Some(bound_account_id) = invitation.account_id.as_deref()
            && bound_account_id != account_id
        {
            return Err(InvitationError::AccountMismatch);
        }

        let facts = AdmissionFacts {
            identity: Identity::Verified(identity),
            banned: context.banned,
            name_reserved_by_other: context.name_reserved_by_other,
            invited: true,
            allowlisted: false,
        };
        decide(context.policy, facts).map_err(map_denial)?;

        let membership_key = (context.server_id.clone(), account_id.to_string());
        if self
            .memberships
            .get(&membership_key)
            .is_some_and(Membership::is_active)
        {
            // The new invitation is intentionally not consumed.
            return Err(InvitationError::MembershipAlreadyActive);
        }

        let membership = Membership {
            server_id: context.server_id.clone(),
            account_id: account_id.to_string(),
            identity,
            invitation_id: invite_id.to_string(),
            granted_at: context.now,
            revoked_at: None,
        };

        let invitation = self
            .invitations
            .get_mut(&key)
            .expect("invitation was validated above");
        invitation.status = InvitationStatus::Used;
        invitation.used_at = Some(context.now);
        self.memberships.insert(membership_key, membership.clone());
        Ok(membership)
    }

    /// Revokes an unused invitation. Used or already revoked codes cannot be
    /// revived. Expired but unused codes may still be revoked for audit.
    pub fn revoke_invitation(
        &mut self,
        server_id: &str,
        invite_id: &str,
        now: u64,
    ) -> Result<InvitationRecord, InvitationError> {
        validate_server_id(server_id).map_err(|_| InvitationError::InvalidServerId)?;
        validate_invite_id(invite_id)?;
        let key = (server_id.to_string(), invite_id.to_string());
        let invitation = self
            .invitations
            .get_mut(&key)
            .ok_or(InvitationError::InvitationNotFound)?;
        match invitation.status {
            InvitationStatus::Used => return Err(InvitationError::InvitationUsed),
            InvitationStatus::Revoked => return Err(InvitationError::InvitationRevoked),
            InvitationStatus::Active => {}
        }
        invitation.status = InvitationStatus::Revoked;
        invitation.revoked_at = Some(now);
        Ok(invitation.clone())
    }

    /// Revokes an already-granted membership without touching unrelated
    /// invitations. The operation is idempotent for a missing revoked state.
    pub fn revoke_membership(
        &mut self,
        server_id: &str,
        account_id: &str,
        now: u64,
    ) -> Result<Membership, InvitationError> {
        validate_server_id(server_id).map_err(|_| InvitationError::InvalidServerId)?;
        validate_account_id(account_id)?;
        let key = (server_id.to_string(), account_id.to_string());
        let membership = self
            .memberships
            .get_mut(&key)
            .ok_or(InvitationError::MembershipNotFound)?;
        if membership.revoked_at.is_none() {
            membership.revoked_at = Some(now);
        }
        Ok(membership.clone())
    }

    /// Reissues an invitation under a new ID. The old code is revoked only
    /// after all new-code checks pass. A used or revoked code cannot be
    /// resurrected.
    pub fn reissue_invitation(
        &mut self,
        server_id: &str,
        old_invite_id: &str,
        new_invite_id: &str,
        now: u64,
        expires_at: u64,
    ) -> Result<InvitationRecord, InvitationError> {
        validate_server_id(server_id).map_err(|_| InvitationError::InvalidServerId)?;
        validate_invite_id(old_invite_id)?;
        validate_invite_id(new_invite_id)?;
        if expires_at <= now {
            return Err(InvitationError::InvalidExpiry);
        }
        if old_invite_id == new_invite_id {
            return Err(InvitationError::DuplicateInvitation);
        }
        let old_key = (server_id.to_string(), old_invite_id.to_string());
        let old = self
            .invitations
            .get(&old_key)
            .cloned()
            .ok_or(InvitationError::InvitationNotFound)?;
        match old.status {
            InvitationStatus::Used => return Err(InvitationError::InvitationUsed),
            InvitationStatus::Revoked => return Err(InvitationError::InvitationRevoked),
            InvitationStatus::Active => {}
        }
        let new_key = (server_id.to_string(), new_invite_id.to_string());
        if self.invitations.contains_key(&new_key) {
            return Err(InvitationError::DuplicateInvitation);
        }

        let record = InvitationRecord {
            invite_id: new_invite_id.to_string(),
            server_id: server_id.to_string(),
            identity: old.identity,
            account_id: old.account_id,
            issued_at: now,
            expires_at,
            status: InvitationStatus::Active,
            used_at: None,
            revoked_at: None,
        };

        let previous = self
            .invitations
            .get_mut(&old_key)
            .expect("old invitation was validated above");
        previous.status = InvitationStatus::Revoked;
        previous.revoked_at = Some(now);
        self.invitations.insert(new_key, record.clone());
        Ok(record)
    }

    pub fn invitation(&self, server_id: &str, invite_id: &str) -> Option<&InvitationRecord> {
        self.invitations
            .get(&(server_id.to_string(), invite_id.to_string()))
    }

    pub fn membership(&self, server_id: &str, account_id: &str) -> Option<&Membership> {
        self.memberships
            .get(&(server_id.to_string(), account_id.to_string()))
    }
}

fn validate_invite_id(value: &str) -> Result<(), InvitationError> {
    if value.is_empty()
        || value.len() > 128
        || value.trim() != value
        || value.chars().any(|character| {
            character.is_control() || character.is_whitespace() || matches!(character, '/' | '\\')
        })
    {
        return Err(InvitationError::InvalidInviteId);
    }
    Ok(())
}

fn validate_account_id(value: &str) -> Result<(), InvitationError> {
    validate_server_id(value).map_err(|_| InvitationError::InvalidAccountId)
}

fn map_denial(denial: Denial) -> InvitationError {
    match denial {
        Denial::Banned => InvitationError::Banned,
        Denial::ReservedName => InvitationError::ReservedName,
        other => InvitationError::PolicyDenied(other),
    }
}
