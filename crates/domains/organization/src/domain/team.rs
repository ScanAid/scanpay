//! The team's rules (DEC-31, decided 17 Dec 2026): the five fixed roles and
//! which permission changes a member of each.

/// A system role (DEC-31).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Owner,
    Manager,
    Finance,
    Cashier,
    Viewer,
}

/// Not one of the five role codes.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unknown role")]
pub struct UnknownRole;

impl Role {
    pub fn parse(code: &str) -> Result<Self, UnknownRole> {
        match code {
            "owner" => Ok(Self::Owner),
            "manager" => Ok(Self::Manager),
            "finance" => Ok(Self::Finance),
            "cashier" => Ok(Self::Cashier),
            "viewer" => Ok(Self::Viewer),
            _ => Err(UnknownRole),
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Manager => "manager",
            Self::Finance => "finance",
            Self::Cashier => "cashier",
            Self::Viewer => "viewer",
        }
    }

    /// The permission that invites or changes a member with this role:
    /// `team.manage_staff` (Owner, Manager) for Cashier and Viewer,
    /// `team.manage` (Owner) for the rest.
    pub fn managed_with(self) -> &'static str {
        match self {
            Self::Cashier | Self::Viewer => "team.manage_staff",
            Self::Owner | Self::Manager | Self::Finance => "team.manage",
        }
    }

    /// Owner and Finance: a change to or from them is guarded (TEAM-05).
    pub fn is_guarded(self) -> bool {
        matches!(self, Self::Owner | Self::Finance)
    }
}

/// What a guarded change needs (01 TEAM-05, decided by Mwapsam 19 Dec 2026).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gate {
    /// Neither role is Owner or Finance: the change is made as it stands.
    Direct,
    /// The organization's sole active Owner acts alone, with an
    /// action-bound step-up.
    SoleOwnerStepUp,
    /// Two or more active Owners: an independent Owner's approval, with
    /// step-up by the requester (and, to approve, by the approver).
    OwnerApproval,
}

/// The gate for changing a member from `from` (none for an invitation) to
/// `to`, while the organization has `active_owners` active Owners.
pub fn gate(from: Option<Role>, to: Role, active_owners: i64) -> Gate {
    if !to.is_guarded() && !from.is_some_and(Role::is_guarded) {
        Gate::Direct
    } else if active_owners >= 2 {
        Gate::OwnerApproval
    } else {
        Gate::SoleOwnerStepUp
    }
}

/// What suspending or removing an Owner needs (TEAM-05, decided by Mwapsam
/// 25 Dec 2026).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnerEndingGate {
    /// The caller acts alone, with an action-bound step-up.
    StepUp,
    /// Another Owner, independent of the caller and of the member, approves
    /// with step-up; the caller steps up to ask.
    OwnerApproval,
    /// Refused, with this stored code.
    Refuse(&'static str),
}

/// The gate for suspending or removing an Owner, while the organization has
/// `active_owners` active Owners (the caller among them).
/// `own` is whether the caller is the member; `active` whether the member is
/// an active Owner (a suspended one holds no vote and no seat).
///
/// An Owner may remove themselves, with step-up, while another Owner
/// remains; the sole Owner can't be removed. Another Owner needs a third
/// to approve, so with exactly two nobody can end the other against their
/// will (`no_independent_owner`).
pub fn owner_ending_gate(own: bool, active: bool, active_owners: i64) -> OwnerEndingGate {
    if own {
        return if active_owners >= 2 {
            OwnerEndingGate::StepUp
        } else {
            OwnerEndingGate::Refuse("own_membership")
        };
    }
    let independent = active_owners - if active { 2 } else { 1 };
    if independent >= 1 {
        OwnerEndingGate::OwnerApproval
    } else if active {
        OwnerEndingGate::Refuse("no_independent_owner")
    } else {
        OwnerEndingGate::StepUp
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [Role; 5] = [
        Role::Owner,
        Role::Manager,
        Role::Finance,
        Role::Cashier,
        Role::Viewer,
    ];

    #[test]
    fn every_role_parses_from_its_code() {
        for role in ALL {
            assert_eq!(Role::parse(role.code()), Ok(role));
        }
        assert_eq!(Role::parse("Owner"), Err(UnknownRole));
        assert_eq!(Role::parse("admin"), Err(UnknownRole));
    }

    #[test]
    fn managers_handle_only_cashiers_and_viewers() {
        let staff: Vec<Role> = ALL
            .into_iter()
            .filter(|r| r.managed_with() == "team.manage_staff")
            .collect();
        assert_eq!(staff, [Role::Cashier, Role::Viewer]);
    }

    #[test]
    fn owner_and_finance_are_guarded() {
        let guarded: Vec<Role> = ALL.into_iter().filter(|r| r.is_guarded()).collect();
        assert_eq!(guarded, [Role::Owner, Role::Finance]);
    }

    #[test]
    fn team_05_a_change_to_or_from_owner_or_finance_needs_an_independent_owner() {
        for (from, to) in [
            (Some(Role::Manager), Role::Owner),
            (Some(Role::Cashier), Role::Finance),
            (Some(Role::Owner), Role::Manager),
            (Some(Role::Finance), Role::Viewer),
            (Some(Role::Owner), Role::Finance),
            (None, Role::Owner),
            (None, Role::Finance),
        ] {
            assert_eq!(gate(from, to, 2), Gate::OwnerApproval, "{from:?} to {to:?}");
            assert_eq!(gate(from, to, 3), Gate::OwnerApproval, "{from:?} to {to:?}");
            assert_eq!(
                gate(from, to, 1),
                Gate::SoleOwnerStepUp,
                "{from:?} to {to:?}"
            );
        }
    }

    #[test]
    fn other_changes_are_made_directly_however_many_owners() {
        for (from, to) in [
            (Some(Role::Manager), Role::Cashier),
            (Some(Role::Cashier), Role::Viewer),
            (None, Role::Manager),
            (None, Role::Cashier),
        ] {
            for owners in [1, 2, 5] {
                assert_eq!(gate(from, to, owners), Gate::Direct, "{from:?} to {to:?}");
            }
        }
    }

    #[test]
    fn team_05_an_owner_ending_another_owner_needs_a_third_owner_to_approve() {
        // Three active Owners: the caller, the member and one to approve.
        assert_eq!(
            owner_ending_gate(false, true, 3),
            OwnerEndingGate::OwnerApproval
        );
        assert_eq!(
            owner_ending_gate(false, true, 5),
            OwnerEndingGate::OwnerApproval
        );
        // Two: nobody independent could approve, so the request is not made.
        assert_eq!(
            owner_ending_gate(false, true, 2),
            OwnerEndingGate::Refuse("no_independent_owner")
        );
        // A suspended Owner no longer counts: the caller and one more can act.
        assert_eq!(
            owner_ending_gate(false, false, 2),
            OwnerEndingGate::OwnerApproval
        );
        // The sole active Owner removes a suspended Owner alone, with step-up.
        assert_eq!(owner_ending_gate(false, false, 1), OwnerEndingGate::StepUp);
    }

    #[test]
    fn team_05_an_owner_may_remove_themselves_with_step_up_while_another_remains() {
        assert_eq!(owner_ending_gate(true, true, 2), OwnerEndingGate::StepUp);
        assert_eq!(owner_ending_gate(true, true, 4), OwnerEndingGate::StepUp);
        assert_eq!(
            owner_ending_gate(true, true, 1),
            OwnerEndingGate::Refuse("own_membership"),
            "the sole Owner can't be removed"
        );
    }
}
