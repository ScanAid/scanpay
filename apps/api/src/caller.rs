//! Who is calling: the bearer token resolved to its live session, then
//! counted against the request limits (`limits`). Every authenticated
//! endpoint starts here, so every authenticated request is counted.
//!
//! Boxed: a `Response` is large, and these are only the refusal paths.

use axum::{http::HeaderMap, response::Response};
use scanpay_retail::db::{DisconnectedReader, SaleReader};
use scanpay_tx::{Cashier, SignedIn, authenticate, authenticate_cashier};
use sqlx::PgPool;

use crate::{
    bearer::bearer,
    error::{self, unauthenticated},
    limits::Limits,
};

/// The state of the routes that need only the database and the limits.
#[derive(Debug, Clone)]
pub struct Api {
    pub pool: PgPool,
    pub limits: Limits,
}

impl Api {
    /// For tests of other behaviour: no request limits.
    #[cfg(test)]
    pub fn for_tests(pool: PgPool) -> Self {
        Api {
            pool,
            limits: Limits::unlimited(),
        }
    }
}

/// A user's access token: their session, with or without an organization.
pub async fn signed_in(
    pool: &PgPool,
    limits: &Limits,
    headers: &HeaderMap,
) -> Result<SignedIn, Box<Response>> {
    let Some(token) = bearer(headers) else {
        return Err(Box::new(unauthenticated(headers)));
    };
    match authenticate(pool, &token).await {
        Ok(Some(signed_in)) => limits.member(headers, &signed_in).map(|()| signed_in),
        Ok(None) => Err(Box::new(unauthenticated(headers))),
        Err(err) => Err(Box::new(error::internal(headers, &err, "authentication"))),
    }
}

/// A POS request's cashier, from its cashier token. A user's access token
/// is not one, and gets 401.
pub async fn cashier(
    pool: &PgPool,
    limits: &Limits,
    headers: &HeaderMap,
) -> Result<Cashier, Box<Response>> {
    let Some(token) = bearer(headers) else {
        return Err(Box::new(unauthenticated(headers)));
    };
    match authenticate_cashier(pool, &token).await {
        Ok(Some(cashier)) => limits.cashier(headers, &cashier).map(|()| cashier),
        Ok(None) => Err(Box::new(unauthenticated(headers))),
        Err(err) => Err(Box::new(error::internal(headers, &err, "authentication"))),
    }
}

/// A member's token, or else a till terminal's cashier token.
pub enum Reader {
    Member(SignedIn),
    Terminal(Cashier),
}

impl Reader {
    /// The same caller as retail reads for them.
    pub fn as_sale_reader(&self) -> SaleReader<'_> {
        match self {
            Reader::Member(signed_in) => SaleReader::Member(signed_in),
            Reader::Terminal(cashier) => SaleReader::Terminal(cashier),
        }
    }

    /// The same caller as retail lists disconnected tills for them.
    pub fn as_disconnected_reader(&self) -> DisconnectedReader<'_> {
        match self {
            Reader::Member(signed_in) => DisconnectedReader::Member(signed_in),
            Reader::Terminal(cashier) => DisconnectedReader::Terminal(cashier),
        }
    }

    /// The organization the session is for, as text for the logs; empty when
    /// a member hasn't selected one.
    pub fn organization_id(&self) -> String {
        match self {
            Reader::Member(signed_in) => signed_in
                .organization()
                .map(|o| o.organization_id().to_string())
                .unwrap_or_default(),
            Reader::Terminal(cashier) => cashier.organization_id().to_string(),
        }
    }
}

pub async fn reader(
    pool: &PgPool,
    limits: &Limits,
    headers: &HeaderMap,
) -> Result<Reader, Box<Response>> {
    let Some(token) = bearer(headers) else {
        return Err(Box::new(unauthenticated(headers)));
    };
    match authenticate(pool, &token).await {
        Ok(Some(signed_in)) => {
            return limits
                .member(headers, &signed_in)
                .map(|()| Reader::Member(signed_in));
        }
        Ok(None) => {}
        Err(err) => return Err(Box::new(error::internal(headers, &err, "authentication"))),
    }
    match authenticate_cashier(pool, &token).await {
        Ok(Some(cashier)) => limits
            .cashier(headers, &cashier)
            .map(|()| Reader::Terminal(cashier)),
        Ok(None) => Err(Box::new(unauthenticated(headers))),
        Err(err) => Err(Box::new(error::internal(headers, &err, "authentication"))),
    }
}
