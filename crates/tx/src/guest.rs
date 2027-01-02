//! A guest at a restaurant table (V32, M3; decided by Mwapsam 31 Dec 2026):
//! someone with the code on a table, or a phone already sitting there. They
//! are no user and hold no permission. What they present, a code or a token,
//! names the organization, as a till's connect reference does; nothing else
//! in their request may.
//!
//! Each is looked up in a read of its own, whose only context is the code or
//! the token's hash: a row-level policy shows that one row and nothing else.
//! The command or read that follows runs in that row's organization, and its
//! handler checks again that the code still works, or the sitting is still
//! open, under its locks.

use std::{fmt, str::FromStr};

use scanpay_types::OrganizationId;
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

use crate::{TRANSACTION_TIMEOUT, domain::Retail, sealed::Sealed};

/// What the caller presented isn't a code or a token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("malformed guest credential")]
pub struct MalformedGuestCredential;

fn url_safe(raw: &str, length: usize) -> bool {
    raw.len() == length
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// The code a table's QR holds: 128 random bits as 22 characters. Never
/// logged.
#[derive(Clone)]
pub struct TableCode(String);

impl TableCode {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for TableCode {
    type Err = MalformedGuestCredential;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        url_safe(raw, 22)
            .then(|| Self(raw.to_owned()))
            .ok_or(MalformedGuestCredential)
    }
}

impl fmt::Debug for TableCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TableCode(..)")
    }
}

/// A guest's phone's token: 256 random bits the phone makes before its first
/// order, as 43 characters. Only its hash leaves this type.
#[derive(Clone)]
pub struct GuestToken(String);

impl GuestToken {
    /// The value stored as `restaurant_guest_phones.token_hash`.
    pub fn hash(&self) -> [u8; 32] {
        Sha256::digest(self.0.as_bytes()).into()
    }
}

impl FromStr for GuestToken {
    type Err = MalformedGuestCredential;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        url_safe(raw, 43)
            .then(|| Self(raw.to_owned()))
            .ok_or(MalformedGuestCredential)
    }
}

impl fmt::Debug for GuestToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("GuestToken(..)")
    }
}

/// Where a code is: a table, or a branch for the menu alone.
#[derive(Debug, Clone, Copy)]
pub struct GuestCode {
    organization_id: OrganizationId,
    id: Uuid,
    branch_id: Uuid,
    table_id: Option<Uuid>,
}

impl GuestCode {
    pub fn id(&self) -> Uuid {
        self.id
    }

    pub fn branch_id(&self) -> Uuid {
        self.branch_id
    }

    pub fn table_id(&self) -> Option<Uuid> {
        self.table_id
    }
}

/// A phone in a sitting, which may have ended since.
#[derive(Debug, Clone, Copy)]
pub struct Guest {
    organization_id: OrganizationId,
    phone_id: Uuid,
    sitting_id: Uuid,
}

impl Guest {
    pub fn phone_id(&self) -> Uuid {
        self.phone_id
    }

    pub fn sitting_id(&self) -> Uuid {
        self.sitting_id
    }
}

/// Who a guest command or read runs for.
#[derive(Debug, Clone, Copy)]
pub enum GuestCaller {
    AtTable(GuestCode),
    Seated(Guest),
}

impl GuestCaller {
    pub(crate) fn organization_id(&self) -> OrganizationId {
        match self {
            Self::AtTable(code) => code.organization_id,
            Self::Seated(guest) => guest.organization_id,
        }
    }

    pub(crate) fn phone_id(&self) -> Option<Uuid> {
        match self {
            Self::AtTable(_) => None,
            Self::Seated(guest) => Some(guest.phone_id),
        }
    }
}

/// A read as retail's producer with no organization and no user.
async fn lookup(pool: &PgPool) -> Result<Transaction<'static, Postgres>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION READ ONLY")
        .execute(&mut *tx)
        .await?;
    sqlx::query(Retail::SET_ROLE).execute(&mut *tx).await?;
    sqlx::query(TRANSACTION_TIMEOUT).execute(&mut *tx).await?;
    Ok(tx)
}

fn organization(id: Uuid) -> Result<OrganizationId, sqlx::Error> {
    OrganizationId::try_from(id)
        .map_err(|_| sqlx::Error::Protocol("a guest's organization id is malformed".into()))
}

/// The working code presented, or `None` for one unknown or replaced, with
/// no detail.
pub async fn find_table_code(
    pool: &PgPool,
    code: &TableCode,
) -> Result<Option<GuestCode>, sqlx::Error> {
    let mut tx = lookup(pool).await?;
    sqlx::query("SELECT set_config('app.guest_code', $1, true)")
        .bind(&code.0)
        .execute(&mut *tx)
        .await?;
    let row: Option<(Uuid, Uuid, Uuid, Option<Uuid>)> = sqlx::query_as(
        "SELECT organization_id, id, branch_ref, table_id FROM retail.restaurant_table_codes \
         WHERE code = $1 AND status = 'active'",
    )
    .bind(&code.0)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    row.map(|(organization_id, id, branch_id, table_id)| {
        Ok(GuestCode {
            organization_id: organization(organization_id)?,
            id,
            branch_id,
            table_id,
        })
    })
    .transpose()
}

/// The phone whose token this is, its sitting open or ended; `None` for a
/// token never used.
pub async fn authenticate_guest(
    pool: &PgPool,
    token: &GuestToken,
) -> Result<Option<Guest>, sqlx::Error> {
    let hash = token.hash();
    let mut tx = lookup(pool).await?;
    sqlx::query("SELECT set_config('app.guest_token_hash', encode($1, 'hex'), true)")
        .bind(hash.as_slice())
        .execute(&mut *tx)
        .await?;
    let row: Option<(Uuid, Uuid, Uuid)> = sqlx::query_as(
        "SELECT organization_id, id, sitting_id FROM retail.restaurant_guest_phones \
         WHERE token_hash = $1",
    )
    .bind(hash.as_slice())
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    row.map(|(organization_id, phone_id, sitting_id)| {
        Ok(Guest {
            organization_id: organization(organization_id)?,
            phone_id,
            sitting_id,
        })
    })
    .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_code_and_a_token_are_plain_characters_of_their_length_and_never_shown() {
        let code: TableCode = "abcdefghijABCDEFGHIJ-_".parse().unwrap();
        assert_eq!(format!("{code:?}"), "TableCode(..)");
        let token: GuestToken = "a".repeat(43).parse().unwrap();
        assert_eq!(format!("{token:?}"), "GuestToken(..)");
        for bad in [
            "",
            "abc",
            "abcdefghijABCDEFGHIJ-!",
            "abcdefghijABCDEFGHIJ-_x",
        ] {
            assert!(bad.parse::<TableCode>().is_err(), "{bad}");
            assert!(bad.parse::<GuestToken>().is_err(), "{bad}");
        }
    }
}
