use mossbridge_protocol::v2::{AdmissionPolicy, EntryPolicy, IdentityKind};
use mossbridge_server_core::admission::{AdmissionFacts, Denial, Identity, decide};

const OFFICIAL: Identity = Identity::Verified(IdentityKind::Official);
const OFFLINE: Identity = Identity::Verified(IdentityKind::Offline);

fn facts(identity: Identity) -> AdmissionFacts {
    AdmissionFacts {
        identity,
        banned: false,
        name_reserved_by_other: false,
        invited: false,
        allowlisted: false,
    }
}

#[test]
fn only_an_explicit_guest_can_enter_an_open_offline_server_without_proof() {
    let policy = AdmissionPolicy {
        offline: EntryPolicy::Open,
        official: EntryPolicy::Disabled,
    };
    assert_eq!(decide(policy, facts(Identity::Guest)), Ok(()));
    assert_eq!(decide(policy, facts(OFFLINE)), Ok(()));
    assert_eq!(decide(policy, facts(OFFICIAL)), Err(Denial::Disabled));
    assert_eq!(
        decide(policy, facts(Identity::Unverified)),
        Err(Denial::UnverifiedIdentity)
    );
}

#[test]
fn official_only_rejects_offline_accounts_and_guests() {
    let policy = AdmissionPolicy {
        offline: EntryPolicy::Disabled,
        official: EntryPolicy::Open,
    };
    assert_eq!(decide(policy, facts(OFFICIAL)), Ok(()));
    for identity in [OFFLINE, Identity::Guest] {
        assert_eq!(decide(policy, facts(identity)), Err(Denial::Disabled));
    }
}

#[test]
fn mixed_mode_applies_the_selected_branch_without_fallback() {
    let policy = AdmissionPolicy {
        offline: EntryPolicy::Invite,
        official: EntryPolicy::Open,
    };
    assert_eq!(decide(policy, facts(OFFICIAL)), Ok(()));
    assert_eq!(decide(policy, facts(OFFLINE)), Err(Denial::InviteRequired));

    let mut account = facts(OFFLINE);
    account.invited = true;
    assert_eq!(decide(policy, account), Ok(()));
    account.identity = Identity::Guest;
    assert_eq!(decide(policy, account), Err(Denial::InviteRequired));
    account.identity = Identity::Unverified;
    assert_eq!(decide(policy, account), Err(Denial::UnverifiedIdentity));
}

#[test]
fn invitations_and_allowlist_membership_are_independent() {
    let policy = AdmissionPolicy {
        offline: EntryPolicy::Allowlist,
        official: EntryPolicy::Invite,
    };
    let mut account = facts(OFFICIAL);
    account.allowlisted = true;
    assert_eq!(decide(policy, account), Err(Denial::InviteRequired));
    account.identity = OFFLINE;
    assert_eq!(decide(policy, account), Ok(()));
    account.identity = Identity::Guest;
    assert_eq!(decide(policy, account), Err(Denial::AllowlistRequired));
    account.identity = OFFLINE;
    account.allowlisted = false;
    account.invited = true;
    assert_eq!(decide(policy, account), Err(Denial::AllowlistRequired));
    account.identity = OFFICIAL;
    assert_eq!(decide(policy, account), Ok(()));
}

#[test]
fn blocked_and_reserved_names_override_grants_and_open_access() {
    let policy = AdmissionPolicy {
        offline: EntryPolicy::Open,
        official: EntryPolicy::Invite,
    };
    for identity in [Identity::Guest, OFFLINE, OFFICIAL] {
        let mut account = facts(identity);
        account.invited = true;
        account.allowlisted = true;
        account.banned = true;
        assert_eq!(decide(policy, account), Err(Denial::Banned));
        account.banned = false;
        account.name_reserved_by_other = true;
        assert_eq!(decide(policy, account), Err(Denial::ReservedName));
    }
}

#[test]
fn invalid_configuration_denies_even_verified_identities() {
    let policy = AdmissionPolicy {
        offline: EntryPolicy::Disabled,
        official: EntryPolicy::Disabled,
    };
    assert_eq!(decide(policy, facts(OFFICIAL)), Err(Denial::InvalidPolicy));
}
