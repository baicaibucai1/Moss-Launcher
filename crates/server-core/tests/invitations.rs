use mossbridge_protocol::v2::{AdmissionPolicy, EntryPolicy, IdentityKind};
use mossbridge_server_core::admission::{Denial, Identity};
use mossbridge_server_core::invitations::{
    InvitationError, InvitationLedger, InvitationStatus, RedemptionContext,
};
use std::sync::{Arc, Barrier, Mutex};
use std::thread;

const SERVER_A: &str = "7ce348fb-b8b9-4253-9e37-7a54f52f9130";
const SERVER_B: &str = "7ce348fb-b8b9-4253-9e37-7a54f52f9131";
const ACCOUNT_A: &str = "9ce348fb-b8b9-4253-9e37-7a54f52f9130";
const ACCOUNT_B: &str = "9ce348fb-b8b9-4253-9e37-7a54f52f9131";

fn invite_policy(offline: EntryPolicy, official: EntryPolicy) -> AdmissionPolicy {
    AdmissionPolicy { offline, official }
}

fn context(
    server_id: &str,
    identity: IdentityKind,
    account_id: Option<&str>,
    now: u64,
    policy: AdmissionPolicy,
) -> RedemptionContext {
    RedemptionContext::new(
        server_id,
        Identity::Verified(identity),
        account_id,
        policy,
        now,
        false,
        false,
    )
    .unwrap()
}

fn issue(
    ledger: &mut InvitationLedger,
    invite_id: &str,
    account_id: Option<&str>,
) -> mossbridge_server_core::invitations::InvitationRecord {
    ledger
        .issue_invitation(
            SERVER_A,
            invite_id,
            IdentityKind::Offline,
            account_id,
            100,
            200,
        )
        .unwrap()
}

#[test]
fn valid_redemption_consumes_once_and_grants_a_subject_membership() {
    let mut ledger = InvitationLedger::new();
    let record = issue(&mut ledger, "invite-valid", None);
    assert_eq!(record.status(), InvitationStatus::Active);
    assert_eq!(record.account_id(), None);

    let policy = invite_policy(EntryPolicy::Invite, EntryPolicy::Open);
    let membership = ledger
        .redeem_invitation(
            "invite-valid",
            &context(
                SERVER_A,
                IdentityKind::Offline,
                Some(ACCOUNT_A),
                150,
                policy,
            ),
        )
        .unwrap();

    assert_eq!(membership.server_id(), SERVER_A);
    assert_eq!(membership.account_id(), ACCOUNT_A);
    assert!(membership.is_active());
    assert_eq!(membership.invitation_id(), "invite-valid");
    assert_eq!(
        ledger
            .invitation(SERVER_A, "invite-valid")
            .unwrap()
            .status(),
        InvitationStatus::Used
    );
    assert_eq!(
        ledger.membership(SERVER_A, ACCOUNT_A).unwrap().account_id(),
        ACCOUNT_A
    );

    let repeated = ledger.redeem_invitation(
        "invite-valid",
        &context(
            SERVER_A,
            IdentityKind::Offline,
            Some(ACCOUNT_A),
            151,
            policy,
        ),
    );
    assert_eq!(repeated.unwrap_err(), InvitationError::InvitationUsed);
}

#[test]
fn expiry_is_inclusive_and_a_failed_expiry_does_not_consume_the_code() {
    let mut ledger = InvitationLedger::new();
    issue(&mut ledger, "invite-expiry", None);
    let policy = invite_policy(EntryPolicy::Invite, EntryPolicy::Disabled);

    let at_last_second = ledger
        .redeem_invitation(
            "invite-expiry",
            &context(
                SERVER_A,
                IdentityKind::Offline,
                Some(ACCOUNT_A),
                199,
                policy,
            ),
        )
        .unwrap();
    assert!(at_last_second.is_active());

    issue(&mut ledger, "invite-expired", None);
    let expired = ledger.redeem_invitation(
        "invite-expired",
        &context(
            SERVER_A,
            IdentityKind::Offline,
            Some(ACCOUNT_B),
            200,
            policy,
        ),
    );
    assert_eq!(expired.unwrap_err(), InvitationError::InvitationExpired);
    assert_eq!(
        ledger
            .invitation(SERVER_A, "invite-expired")
            .unwrap()
            .status(),
        InvitationStatus::Active
    );
    assert!(ledger.membership(SERVER_A, ACCOUNT_B).is_none());
}

#[test]
fn invitation_expiry_does_not_revoke_an_existing_membership() {
    let mut ledger = InvitationLedger::new();
    issue(&mut ledger, "invite-lasting-membership", None);
    let policy = invite_policy(EntryPolicy::Invite, EntryPolicy::Open);
    ledger
        .redeem_invitation(
            "invite-lasting-membership",
            &context(
                SERVER_A,
                IdentityKind::Offline,
                Some(ACCOUNT_A),
                150,
                policy,
            ),
        )
        .unwrap();

    assert!(ledger.membership(SERVER_A, ACCOUNT_A).unwrap().is_active());
    assert!(
        ledger
            .invitation(SERVER_A, "invite-lasting-membership")
            .unwrap()
            .is_expired(10_000)
    );
    assert!(ledger.membership(SERVER_A, ACCOUNT_A).unwrap().is_active());
}

#[test]
fn invitations_and_memberships_are_isolated_by_server_and_identity() {
    let mut ledger = InvitationLedger::new();
    issue(&mut ledger, "invite-shared-id", None);
    let policy = invite_policy(EntryPolicy::Invite, EntryPolicy::Open);

    assert_eq!(
        ledger
            .redeem_invitation(
                "invite-shared-id",
                &context(
                    SERVER_B,
                    IdentityKind::Offline,
                    Some(ACCOUNT_A),
                    150,
                    policy
                ),
            )
            .unwrap_err(),
        InvitationError::InvitationNotFound
    );
    ledger
        .issue_invitation(
            SERVER_B,
            "invite-shared-id",
            IdentityKind::Offline,
            None,
            100,
            200,
        )
        .unwrap();
    ledger
        .redeem_invitation(
            "invite-shared-id",
            &context(
                SERVER_A,
                IdentityKind::Offline,
                Some(ACCOUNT_A),
                150,
                policy,
            ),
        )
        .unwrap();
    ledger
        .redeem_invitation(
            "invite-shared-id",
            &context(
                SERVER_B,
                IdentityKind::Offline,
                Some(ACCOUNT_A),
                150,
                policy,
            ),
        )
        .unwrap();
    assert!(ledger.membership(SERVER_A, ACCOUNT_A).is_some());
    assert!(ledger.membership(SERVER_B, ACCOUNT_A).is_some());

    let mut wrong_branch = InvitationLedger::new();
    issue(&mut wrong_branch, "invite-offline-only", None);
    assert_eq!(
        wrong_branch
            .redeem_invitation(
                "invite-offline-only",
                &context(
                    SERVER_A,
                    IdentityKind::Official,
                    Some(ACCOUNT_A),
                    150,
                    policy,
                ),
            )
            .unwrap_err(),
        InvitationError::IdentityMismatch
    );
    assert_eq!(
        wrong_branch
            .invitation(SERVER_A, "invite-offline-only")
            .unwrap()
            .status(),
        InvitationStatus::Active
    );
}

#[test]
fn account_binding_guest_unverified_and_policy_failures_preserve_the_code() {
    let mut ledger = InvitationLedger::new();
    issue(&mut ledger, "invite-account-bound", Some(ACCOUNT_A));
    let policy = invite_policy(EntryPolicy::Invite, EntryPolicy::Open);

    assert_eq!(
        ledger
            .redeem_invitation(
                "invite-account-bound",
                &context(
                    SERVER_A,
                    IdentityKind::Offline,
                    Some(ACCOUNT_B),
                    150,
                    policy,
                ),
            )
            .unwrap_err(),
        InvitationError::AccountMismatch
    );
    let guest =
        RedemptionContext::new(SERVER_A, Identity::Guest, None, policy, 150, false, false).unwrap();
    assert_eq!(
        ledger
            .redeem_invitation("invite-account-bound", &guest)
            .unwrap_err(),
        InvitationError::GuestNotAllowed
    );
    let unverified = RedemptionContext::new(
        SERVER_A,
        Identity::Unverified,
        Some(ACCOUNT_A),
        policy,
        150,
        false,
        false,
    )
    .unwrap();
    assert_eq!(
        ledger
            .redeem_invitation("invite-account-bound", &unverified)
            .unwrap_err(),
        InvitationError::UnverifiedIdentity
    );

    let disabled = invite_policy(EntryPolicy::Disabled, EntryPolicy::Open);
    assert_eq!(
        ledger
            .redeem_invitation(
                "invite-account-bound",
                &context(
                    SERVER_A,
                    IdentityKind::Offline,
                    Some(ACCOUNT_A),
                    150,
                    disabled
                ),
            )
            .unwrap_err(),
        InvitationError::PolicyDenied(Denial::Disabled)
    );
    let allowlist = invite_policy(EntryPolicy::Allowlist, EntryPolicy::Open);
    assert_eq!(
        ledger
            .redeem_invitation(
                "invite-account-bound",
                &context(
                    SERVER_A,
                    IdentityKind::Offline,
                    Some(ACCOUNT_A),
                    150,
                    allowlist
                ),
            )
            .unwrap_err(),
        InvitationError::PolicyDenied(Denial::AllowlistRequired)
    );
    assert_eq!(
        ledger
            .invitation(SERVER_A, "invite-account-bound")
            .unwrap()
            .status(),
        InvitationStatus::Active
    );
    assert!(ledger.membership(SERVER_A, ACCOUNT_A).is_none());
}

#[test]
fn banned_and_reserved_identities_are_rejected_before_mutation() {
    let mut ledger = InvitationLedger::new();
    issue(&mut ledger, "invite-banned", None);
    let policy = invite_policy(EntryPolicy::Invite, EntryPolicy::Open);
    let banned = RedemptionContext::new(
        SERVER_A,
        Identity::Verified(IdentityKind::Offline),
        Some(ACCOUNT_A),
        policy,
        150,
        true,
        false,
    )
    .unwrap();
    assert_eq!(
        ledger
            .redeem_invitation("invite-banned", &banned)
            .unwrap_err(),
        InvitationError::Banned
    );

    issue(&mut ledger, "invite-reserved", None);
    let reserved = RedemptionContext::new(
        SERVER_A,
        Identity::Verified(IdentityKind::Offline),
        Some(ACCOUNT_A),
        policy,
        150,
        false,
        true,
    )
    .unwrap();
    assert_eq!(
        ledger
            .redeem_invitation("invite-reserved", &reserved)
            .unwrap_err(),
        InvitationError::ReservedName
    );
    assert_eq!(
        ledger
            .invitation(SERVER_A, "invite-banned")
            .unwrap()
            .status(),
        InvitationStatus::Active
    );
    assert_eq!(
        ledger
            .invitation(SERVER_A, "invite-reserved")
            .unwrap()
            .status(),
        InvitationStatus::Active
    );
}

#[test]
fn failed_attempts_can_be_retried_with_the_same_unconsumed_code() {
    let mut ledger = InvitationLedger::new();
    issue(&mut ledger, "invite-retry", None);
    let policy = invite_policy(EntryPolicy::Invite, EntryPolicy::Open);
    let banned = RedemptionContext::new(
        SERVER_A,
        Identity::Verified(IdentityKind::Offline),
        Some(ACCOUNT_A),
        policy,
        120,
        true,
        false,
    )
    .unwrap();
    assert_eq!(
        ledger
            .redeem_invitation("invite-retry", &banned)
            .unwrap_err(),
        InvitationError::Banned
    );

    let valid = context(
        SERVER_A,
        IdentityKind::Offline,
        Some(ACCOUNT_A),
        121,
        policy,
    );
    ledger.redeem_invitation("invite-retry", &valid).unwrap();
    assert_eq!(
        ledger
            .invitation(SERVER_A, "invite-retry")
            .unwrap()
            .status(),
        InvitationStatus::Used
    );
}

#[test]
fn duplicate_issue_and_membership_conflict_leave_new_codes_available() {
    let mut ledger = InvitationLedger::new();
    issue(&mut ledger, "invite-duplicate", None);
    assert_eq!(
        ledger
            .issue_invitation(
                SERVER_A,
                "invite-duplicate",
                IdentityKind::Offline,
                None,
                101,
                201,
            )
            .unwrap_err(),
        InvitationError::DuplicateInvitation
    );
    ledger
        .issue_invitation(
            SERVER_B,
            "invite-duplicate",
            IdentityKind::Offline,
            None,
            101,
            201,
        )
        .unwrap();

    let policy = invite_policy(EntryPolicy::Invite, EntryPolicy::Open);
    let first = context(
        SERVER_A,
        IdentityKind::Offline,
        Some(ACCOUNT_A),
        150,
        policy,
    );
    ledger
        .redeem_invitation("invite-duplicate", &first)
        .unwrap();
    ledger
        .issue_invitation(
            SERVER_A,
            "invite-second",
            IdentityKind::Offline,
            None,
            150,
            250,
        )
        .unwrap();
    assert_eq!(
        ledger
            .redeem_invitation("invite-second", &first)
            .unwrap_err(),
        InvitationError::MembershipAlreadyActive
    );
    assert_eq!(
        ledger
            .invitation(SERVER_A, "invite-second")
            .unwrap()
            .status(),
        InvitationStatus::Active
    );
}

#[test]
fn invitation_and_membership_revocation_are_independent() {
    let mut ledger = InvitationLedger::new();
    issue(&mut ledger, "invite-revoke-code", None);
    let policy = invite_policy(EntryPolicy::Invite, EntryPolicy::Open);
    let revoked = ledger
        .revoke_invitation(SERVER_A, "invite-revoke-code", 130)
        .unwrap();
    assert_eq!(revoked.status(), InvitationStatus::Revoked);
    assert_eq!(
        ledger
            .redeem_invitation(
                "invite-revoke-code",
                &context(
                    SERVER_A,
                    IdentityKind::Offline,
                    Some(ACCOUNT_A),
                    150,
                    policy
                ),
            )
            .unwrap_err(),
        InvitationError::InvitationRevoked
    );
    assert!(ledger.membership(SERVER_A, ACCOUNT_A).is_none());

    ledger
        .issue_invitation(
            SERVER_A,
            "invite-membership",
            IdentityKind::Offline,
            None,
            131,
            250,
        )
        .unwrap();
    ledger
        .redeem_invitation(
            "invite-membership",
            &context(
                SERVER_A,
                IdentityKind::Offline,
                Some(ACCOUNT_A),
                150,
                policy,
            ),
        )
        .unwrap();
    let revoked_membership = ledger.revoke_membership(SERVER_A, ACCOUNT_A, 160).unwrap();
    assert!(!revoked_membership.is_active());
    assert_eq!(
        ledger
            .invitation(SERVER_A, "invite-membership")
            .unwrap()
            .status(),
        InvitationStatus::Used
    );

    ledger
        .issue_invitation(
            SERVER_A,
            "invite-after-revoke",
            IdentityKind::Offline,
            None,
            161,
            300,
        )
        .unwrap();
    let renewed = ledger
        .redeem_invitation(
            "invite-after-revoke",
            &context(
                SERVER_A,
                IdentityKind::Offline,
                Some(ACCOUNT_A),
                170,
                policy,
            ),
        )
        .unwrap();
    assert!(renewed.is_active());
}

#[test]
fn reissue_invalidates_the_old_code_and_preserves_binding() {
    let mut ledger = InvitationLedger::new();
    issue(&mut ledger, "invite-old", Some(ACCOUNT_A));
    let replacement = ledger
        .reissue_invitation(SERVER_A, "invite-old", "invite-new", 160, 260)
        .unwrap();
    assert_eq!(replacement.status(), InvitationStatus::Active);
    assert_eq!(replacement.account_id(), Some(ACCOUNT_A));
    assert_eq!(
        ledger.invitation(SERVER_A, "invite-old").unwrap().status(),
        InvitationStatus::Revoked
    );

    let policy = invite_policy(EntryPolicy::Invite, EntryPolicy::Open);
    assert_eq!(
        ledger
            .redeem_invitation(
                "invite-old",
                &context(
                    SERVER_A,
                    IdentityKind::Offline,
                    Some(ACCOUNT_A),
                    170,
                    policy
                ),
            )
            .unwrap_err(),
        InvitationError::InvitationRevoked
    );
    ledger
        .redeem_invitation(
            "invite-new",
            &context(
                SERVER_A,
                IdentityKind::Offline,
                Some(ACCOUNT_A),
                170,
                policy,
            ),
        )
        .unwrap();
    assert_eq!(
        ledger.reissue_invitation(SERVER_A, "invite-new", "invite-after-use", 180, 300),
        Err(InvitationError::InvitationUsed)
    );
    assert_eq!(
        ledger
            .reissue_invitation(SERVER_A, "invite-old", "invite-after-revoke", 180, 300)
            .unwrap_err(),
        InvitationError::InvitationRevoked
    );
}

#[test]
fn invalid_inputs_and_policy_are_rejected_without_state_changes() {
    let mut ledger = InvitationLedger::new();
    let valid_server = SERVER_A;
    let valid_account = ACCOUNT_A;
    assert_eq!(
        ledger.issue_invitation(
            "not-a-server",
            "invite",
            IdentityKind::Offline,
            None,
            100,
            200
        ),
        Err(InvitationError::InvalidServerId)
    );
    assert_eq!(
        ledger.issue_invitation(
            valid_server,
            "bad/id",
            IdentityKind::Offline,
            None,
            100,
            200
        ),
        Err(InvitationError::InvalidInviteId)
    );
    assert_eq!(
        ledger.issue_invitation(
            valid_server,
            "invite-bad-account",
            IdentityKind::Offline,
            Some("bad/account"),
            100,
            200
        ),
        Err(InvitationError::InvalidAccountId)
    );
    assert_eq!(
        ledger.issue_invitation(
            valid_server,
            "invite-player-name-account",
            IdentityKind::Offline,
            Some("PlayerName"),
            100,
            200
        ),
        Err(InvitationError::InvalidAccountId)
    );
    assert_eq!(
        ledger.issue_invitation(
            valid_server,
            "invite-past",
            IdentityKind::Offline,
            None,
            200,
            200
        ),
        Err(InvitationError::InvalidExpiry)
    );

    issue(&mut ledger, "invite-invalid-policy", None);
    let invalid_policy = invite_policy(EntryPolicy::Disabled, EntryPolicy::Disabled);
    assert_eq!(
        ledger
            .redeem_invitation(
                "invite-invalid-policy",
                &context(
                    valid_server,
                    IdentityKind::Offline,
                    Some(valid_account),
                    150,
                    invalid_policy
                ),
            )
            .unwrap_err(),
        InvitationError::PolicyDenied(Denial::InvalidPolicy)
    );
    assert_eq!(
        ledger
            .invitation(valid_server, "invite-invalid-policy")
            .unwrap()
            .status(),
        InvitationStatus::Active
    );
}

#[test]
fn concurrent_redemption_has_exactly_one_success() {
    let ledger = Arc::new(Mutex::new(InvitationLedger::new()));
    ledger
        .lock()
        .unwrap()
        .issue_invitation(
            SERVER_A,
            "invite-race",
            IdentityKind::Offline,
            None,
            100,
            200,
        )
        .unwrap();
    let context = Arc::new(context(
        SERVER_A,
        IdentityKind::Offline,
        Some(ACCOUNT_A),
        150,
        invite_policy(EntryPolicy::Invite, EntryPolicy::Open),
    ));
    let barrier = Arc::new(Barrier::new(2));
    let mut handles = Vec::new();
    for _ in 0..2 {
        let ledger = Arc::clone(&ledger);
        let context = Arc::clone(&context);
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            barrier.wait();
            ledger
                .lock()
                .unwrap()
                .redeem_invitation("invite-race", &context)
        }));
    }
    let results = handles
        .into_iter()
        .map(|handle| handle.join().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
    assert_eq!(
        results
            .iter()
            .filter(|result| matches!(result, Err(InvitationError::InvitationUsed)))
            .count(),
        1
    );
    let ledger = ledger.lock().unwrap();
    assert_eq!(
        ledger.invitation(SERVER_A, "invite-race").unwrap().status(),
        InvitationStatus::Used
    );
    assert!(ledger.membership(SERVER_A, ACCOUNT_A).is_some());
}
