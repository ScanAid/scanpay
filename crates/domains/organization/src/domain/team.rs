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

    /// Owner and Finance need a second Owner's approval (DEC-31), which
    /// isn't built: refused `approval_required`, except that the first Owner
    /// acts alone until a second member exists.
    pub fn needs_second_owner(self) -> bool {
        matches!(self, Self::Owner | Self::Finance)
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
    fn owner_and_finance_need_a_second_owner() {
        let needing: Vec<Role> = ALL.into_iter().filter(|r| r.needs_second_owner()).collect();
        assert_eq!(needing, [Role::Owner, Role::Finance]);
    }
}
