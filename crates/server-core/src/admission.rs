//! Pure V2 admission policy. The caller must authenticate the selected identity
//! and resolve its current grants before calling into this module.

use mossbridge_protocol::v2::{AdmissionPolicy, EntryPolicy, IdentityKind};

/// A failed proof must stay unverified, even if guest access is enabled.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Identity {
    Unverified,
    /// An explicit offline guest request, without an account or name ownership.
    Guest,
    /// A verified server account (offline) or a verified official identity.
    Verified(IdentityKind),
}

/// Trusted, server-side facts for one request on one server. Do not construct
/// these from client assertions. If a lookup fails, deny instead of substituting
/// defaults. Grants are attached to the verified principal, never a display name.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AdmissionFacts {
    pub identity: Identity,
    pub banned: bool,
    pub name_reserved_by_other: bool,
    /// A still-valid membership obtained by redeeming an invitation.
    pub invited: bool,
    pub allowlisted: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Denial {
    InvalidPolicy,
    UnverifiedIdentity,
    Banned,
    ReservedName,
    Disabled,
    InviteRequired,
    AllowlistRequired,
}

/// Checks a single identity branch. Registration alone grants no invitation
/// or allowlist privileges. A successful decision does not issue a session.
pub fn decide(policy: AdmissionPolicy, facts: AdmissionFacts) -> Result<(), Denial> {
    policy.validate().map_err(|_| Denial::InvalidPolicy)?;
    if facts.banned {
        return Err(Denial::Banned);
    }
    if facts.name_reserved_by_other {
        return Err(Denial::ReservedName);
    }
    let branch = match facts.identity {
        Identity::Unverified => return Err(Denial::UnverifiedIdentity),
        Identity::Guest | Identity::Verified(IdentityKind::Offline) => policy.offline,
        Identity::Verified(IdentityKind::Official) => policy.official,
    };
    let verified = matches!(facts.identity, Identity::Verified(_));
    match branch {
        EntryPolicy::Disabled => Err(Denial::Disabled),
        EntryPolicy::Open => Ok(()),
        EntryPolicy::Invite if verified && facts.invited => Ok(()),
        EntryPolicy::Invite => Err(Denial::InviteRequired),
        EntryPolicy::Allowlist if verified && facts.allowlisted => Ok(()),
        EntryPolicy::Allowlist => Err(Denial::AllowlistRequired),
    }
}
