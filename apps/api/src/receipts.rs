//! Phase 1 receipts and reprints (04 §8.4; POS-08, POS-09; 05 §2).
//!
//! - `GET /v1/receipts/{number}`: the receipt, with a member's own token
//!   (`sale.read`) or at a till terminal (`sale.read`, or `sale.read_own`
//!   for its cashier's own till sessions).
//! - `POST /v1/receipts/{number}/reprints`: record a reprint, with the
//!   cashier token; numbered per receipt; needs an Idempotency-Key.
//!
//! Every check runs inside the transaction; the organization comes from the
//! session (R-01). Receipt numbers and bodies are never logged.

use axum::{
    Json, Router,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use scanpay_retail::db::{self, SaleReader};
use scanpay_tx::{CommandError, Completed, Outcome};
use tracing::info;

use crate::{
    bearer::idempotency_key,
    caller::{Api, Reader, cashier, reader},
    error::{self, refuse, request_id, unauthenticated},
};

/// Longer than any receipt number (`receipts.number`); refused unread.
const NUMBER_MAX: usize = 40;

pub fn routes(api: Api) -> Router {
    Router::new()
        .route("/v1/receipts/{number}", get(read))
        .route("/v1/receipts/{number}/reprints", post(reprint))
        .with_state(api)
}

/// Every refusal of these endpoints, with its status and message.
fn refusal(headers: &HeaderMap, code: &str) -> Response {
    let (status, message) = match code {
        "organization_not_selected" => (StatusCode::FORBIDDEN, "select an organization first"),
        "membership_inactive" => (StatusCode::FORBIDDEN, "your membership here is not active"),
        "organization_inactive" => (StatusCode::FORBIDDEN, "this organization is not active"),
        "not_permitted" => (StatusCode::FORBIDDEN, "your role can't do that"),
        "step_up_required" => (StatusCode::FORBIDDEN, "confirm it's you, then try again"),
        "session_not_active" => (
            StatusCode::UNAUTHORIZED,
            "this cashier session has ended; sign in at the till again",
        ),
        "device_not_bound" => (
            StatusCode::FORBIDDEN,
            "this device isn't enrolled in this organization",
        ),
        "device_revoked" => (StatusCode::FORBIDDEN, "this device has been revoked"),
        "receipt_not_found" => (StatusCode::NOT_FOUND, "no such receipt here"),
        "idempotency_conflict" => (
            StatusCode::CONFLICT,
            "this Idempotency-Key was used for a different request",
        ),
        _ => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "something went wrong; try again",
        ),
    };
    refuse(headers, status, code, message)
}

async fn read(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    Path(number): Path<String>,
) -> Response {
    let reader = match reader(&pool, &limits, &headers).await {
        Ok(reader) => reader,
        Err(response) => return *response,
    };
    if number.len() > NUMBER_MAX {
        return refusal(&headers, "receipt_not_found");
    }
    let receipt = match &reader {
        Reader::Member(signed_in) => {
            db::read_receipt(&pool, SaleReader::Member(signed_in), &number).await
        }
        Reader::Terminal(cashier) => {
            db::read_receipt(&pool, SaleReader::Terminal(cashier), &number).await
        }
    };
    match receipt {
        Ok(Some(receipt)) => (StatusCode::OK, Json(receipt)).into_response(),
        Ok(None) => refusal(&headers, "receipt_not_found"),
        Err(CommandError::Refused(code)) => refusal(&headers, code),
        Err(CommandError::Database(err)) => error::internal(&headers, &err, "read_receipt"),
        Err(CommandError::Unauthenticated | CommandError::IdempotencyConflict) => {
            unauthenticated(&headers)
        }
    }
}

async fn reprint(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    Path(number): Path<String>,
) -> Response {
    const COMMAND_KEY: &str = "reprint_receipt";
    let cashier = match cashier(&pool, &limits, &headers).await {
        Ok(cashier) => cashier,
        Err(response) => return *response,
    };
    let Some(key) = idempotency_key(&headers) else {
        return refuse(
            &headers,
            StatusCode::BAD_REQUEST,
            "invalid_idempotency_key",
            "send an Idempotency-Key header: a lower-case UUID",
        );
    };
    if number.len() > NUMBER_MAX {
        return refusal(&headers, "receipt_not_found");
    }
    let result = db::reprint_receipt(&pool, &cashier, key, request_id(&headers), &number).await;
    match result {
        Ok(Completed {
            outcome: Outcome::Succeeded(result),
            replayed,
        }) => {
            info!(command_key = COMMAND_KEY, outcome = "succeeded", replayed);
            (StatusCode::CREATED, Json(result)).into_response()
        }
        Ok(Completed {
            outcome: Outcome::Refused(code),
            ..
        }) => {
            info!(command_key = COMMAND_KEY, refusal = code.as_str());
            refusal(&headers, &code)
        }
        Err(CommandError::Refused(code)) => {
            info!(command_key = COMMAND_KEY, refusal = code);
            refusal(&headers, code)
        }
        Err(CommandError::IdempotencyConflict) => {
            info!(command_key = COMMAND_KEY, refusal = "idempotency_conflict");
            refusal(&headers, "idempotency_conflict")
        }
        Err(CommandError::Unauthenticated) => unauthenticated(&headers),
        Err(CommandError::Database(err)) => error::internal(&headers, &err, COMMAND_KEY),
    }
}

#[cfg(test)]
mod tests {
    use sqlx::PgPool;

    use axum::{
        Router,
        body::Body,
        http::{Request, Response, StatusCode},
    };
    use http_body_util::BodyExt;
    use scanpay_retail::{
        db::{self, SaleLineRequest},
        domain::{sale::ClientFigures, till_session::cash_amount},
    };
    use scanpay_tx::{
        Outcome, authenticate_cashier,
        testing::{self, SeededUser},
    };
    use scanpay_types::{IdempotencyKey, OrganizationId};
    use serde_json::Value;
    use sqlx::{Connection, PgConnection, postgres::PgConnectOptions};
    use tokio::sync::OnceCell;
    use tower::ServiceExt;
    use uuid::Uuid;

    use super::*;

    static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

    async fn options() -> PgConnectOptions {
        PREPARED
            .get_or_init(|| testing::database("scanpay_api_receipts_test"))
            .await
            .clone()
    }

    async fn pool() -> PgPool {
        testing::app_pool(&options().await, 2).await
    }

    async fn router() -> Router {
        crate::app(routes(crate::caller::Api::for_tests(pool().await)))
    }

    async fn user(n: u32) -> SeededUser {
        testing::seed_user(&options().await, n).await
    }

    async fn member(org: OrganizationId, n: u32, role: &str) -> SeededUser {
        let seeded = user(n).await;
        testing::seed_member(&options().await, org, seeded.user_id, role, "active").await;
        seeded
    }

    struct Shop {
        org: OrganizationId,
        till: Uuid,
        soda: Uuid,
    }

    async fn shop(owner: &SeededUser) -> Shop {
        let options = options().await;
        let org = testing::seed_organization(&options, owner.user_id, "active").await;
        let till = testing::seed_till(&options, org).await;
        let soda = Uuid::now_v7();
        let mut conn = PgConnection::connect_with(&options).await.unwrap();
        sqlx::query(
            "INSERT INTO retail.products (id, organization_id, name, active, unit_price_minor, \
               currency, created_by_user_id, created_at, updated_at, version) \
             VALUES ($1, $2, 'Soda', true, 1500, 'ZMW', $1, clock_timestamp(), \
               clock_timestamp(), 1)",
        )
        .bind(soda)
        .bind(org.as_uuid())
        .execute(&mut conn)
        .await
        .unwrap();
        Shop { org, till, soda }
    }

    /// `who` at a new terminal of `till`: the cashier bearer.
    async fn at_till(who: &SeededUser, org: OrganizationId, till: Uuid) -> String {
        let options = options().await;
        let device = testing::seed_device(&options, org, till, Uuid::now_v7().as_bytes()).await;
        testing::seed_cashier_session(&options, who, org, device)
            .await
            .bearer
    }

    fn idempotency() -> IdempotencyKey {
        Uuid::now_v7().to_string().parse().unwrap()
    }

    fn succeeded(outcome: Outcome) -> Value {
        let Outcome::Succeeded(value) = outcome else {
            panic!("{outcome:?}")
        };
        value
    }

    /// Opens `bearer`'s till and sells one K15 soda there, paid exactly:
    /// the receipt number.
    async fn sold(bearer: &str, shop: &Shop) -> String {
        let pool = pool().await;
        let token = bearer.trim_start_matches("Bearer ").parse().unwrap();
        let cashier = authenticate_cashier(&pool, &token).await.unwrap().unwrap();
        let k = |minor| cash_amount(minor, "ZMW").unwrap();
        let _ = db::open_till_session(
            &pool,
            &cashier,
            idempotency(),
            "req",
            cashier.till_id(),
            k(0),
        )
        .await
        .unwrap();
        let sale = Uuid::now_v7();
        let line = SaleLineRequest {
            product_id: shop.soda,
            quantity: 1,
        };
        db::create_sale(&pool, &cashier, "req", sale, &[line])
            .await
            .unwrap();
        let done = db::tender_sale(
            &pool,
            &cashier,
            idempotency(),
            "req",
            sale,
            ClientFigures {
                payable: k(1_500),
                cash_received: k(1_500),
                change: k(0),
            },
        )
        .await
        .unwrap();
        succeeded(done.outcome)["receipt_number"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    async fn send(
        router: &Router,
        method: &str,
        uri: &str,
        bearer: Option<&str>,
        key: Option<&str>,
    ) -> Response<Body> {
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header("x-request-id", "req-receipts");
        if let Some(bearer) = bearer {
            request = request.header("authorization", bearer);
        }
        if let Some(key) = key {
            request = request.header("idempotency-key", key);
        }
        router
            .clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    async fn json_body(response: Response<Body>) -> Value {
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    }

    async fn refusal(response: Response<Body>, status: StatusCode) -> String {
        assert_eq!(response.status(), status);
        let body = json_body(response).await;
        assert_eq!(body["request_id"], "req-receipts", "{body}");
        body["code"].as_str().unwrap().to_owned()
    }

    async fn reprint(
        router: &Router,
        bearer: &str,
        key: Option<&str>,
        number: &str,
    ) -> Response<Body> {
        send(
            router,
            "POST",
            &format!("/v1/receipts/{number}/reprints"),
            Some(bearer),
            key,
        )
        .await
    }

    #[tokio::test]
    async fn pos09_a_reprint_is_recorded_numbered_and_replayed() {
        let router = router().await;
        let owner = user(1).await;
        let shop = shop(&owner).await;
        let cashier_user = member(shop.org, 2, "cashier").await;
        let cashier = at_till(&cashier_user, shop.org, shop.till).await;
        let number = sold(&cashier, &shop).await;
        let other_number = sold(&cashier, &shop).await;

        let k = Uuid::now_v7().to_string();
        let response = reprint(&router, &cashier, Some(&k), &number).await;
        assert_eq!(response.status(), StatusCode::CREATED);
        let first = json_body(response).await;
        assert_eq!(first["receipt_number"], number.as_str());
        assert_eq!(first["reprint"]["reprint_no"], 1);
        assert_eq!(first["reprint_count"], 1);

        let replay = reprint(&router, &cashier, Some(&k), &number).await;
        assert_eq!(replay.status(), StatusCode::CREATED);
        assert_eq!(json_body(replay).await, first);
        let other = reprint(&router, &cashier, Some(&k), &other_number).await;
        assert_eq!(
            refusal(other, StatusCode::CONFLICT).await,
            "idempotency_conflict"
        );
        let next = reprint(
            &router,
            &cashier,
            Some(&Uuid::now_v7().to_string()),
            &number,
        )
        .await;
        assert_eq!(json_body(next).await["reprint"]["reprint_no"], 2);

        assert_eq!(
            refusal(
                reprint(&router, &cashier, None, &number).await,
                StatusCode::BAD_REQUEST
            )
            .await,
            "invalid_idempotency_key"
        );
        let fresh = || Some(Uuid::now_v7().to_string());
        assert_eq!(
            refusal(
                reprint(&router, &cashier, fresh().as_deref(), "B01-TNONE-000001").await,
                StatusCode::NOT_FOUND
            )
            .await,
            "receipt_not_found"
        );
    }

    #[tokio::test]
    async fn dec31_r8_who_reprints() {
        let router = router().await;
        let owner = user(3).await;
        let shop = shop(&owner).await;
        let cashier_user = member(shop.org, 4, "cashier").await;
        let cashier = at_till(&cashier_user, shop.org, shop.till).await;
        let number = sold(&cashier, &shop).await;
        let fresh = || Some(Uuid::now_v7().to_string());

        let other_user = member(shop.org, 5, "cashier").await;
        let other = at_till(&other_user, shop.org, shop.till).await;
        assert_eq!(
            refusal(
                reprint(&router, &other, fresh().as_deref(), &number).await,
                StatusCode::FORBIDDEN
            )
            .await,
            "not_permitted"
        );
        let manager_user = member(shop.org, 6, "manager").await;
        let manager = at_till(&manager_user, shop.org, shop.till).await;
        let response = reprint(&router, &manager, fresh().as_deref(), &number).await;
        assert_eq!(response.status(), StatusCode::CREATED);

        let member_token = testing::seed_bound_bearer(&options().await, &owner, shop.org).await;
        assert_eq!(
            reprint(&router, &member_token, fresh().as_deref(), &number)
                .await
                .status(),
            StatusCode::UNAUTHORIZED,
            "a member's own token is not a cashier token"
        );
        let owner_b = user(7).await;
        let b = self::shop(&owner_b).await;
        let cashier_b = at_till(&owner_b, b.org, b.till).await;
        assert_eq!(
            refusal(
                reprint(&router, &cashier_b, fresh().as_deref(), &number).await,
                StatusCode::NOT_FOUND
            )
            .await,
            "receipt_not_found"
        );
    }

    #[tokio::test]
    async fn pos08_dec31_r8_who_reads_a_receipt() {
        let router = router().await;
        let owner = user(8).await;
        let shop = shop(&owner).await;
        let cashier_user = member(shop.org, 9, "cashier").await;
        let viewer = member(shop.org, 10, "viewer").await;
        let cashier = at_till(&cashier_user, shop.org, shop.till).await;
        let number = sold(&cashier, &shop).await;
        let get = |bearer: String, number: String| {
            let router = router.clone();
            async move {
                send(
                    &router,
                    "GET",
                    &format!("/v1/receipts/{number}"),
                    Some(&bearer),
                    None,
                )
                .await
            }
        };

        let response = get(cashier.clone(), number.clone()).await;
        assert_eq!(response.status(), StatusCode::OK);
        let receipt = json_body(response).await;
        assert_eq!(receipt["receipt_number"], number.as_str());
        assert_eq!(receipt["reprint"], Value::Null);
        let viewer_token = testing::seed_bound_bearer(&options().await, &viewer, shop.org).await;
        let seen = get(viewer_token, number.clone()).await;
        assert_eq!(json_body(seen).await, receipt);

        let cashier_token =
            testing::seed_bound_bearer(&options().await, &cashier_user, shop.org).await;
        assert_eq!(
            refusal(
                get(cashier_token, number.clone()).await,
                StatusCode::FORBIDDEN
            )
            .await,
            "not_permitted",
            "a cashier reads receipts at their till"
        );
        let other_user = member(shop.org, 11, "cashier").await;
        let other = at_till(&other_user, shop.org, shop.till).await;
        assert_eq!(
            refusal(get(other, number.clone()).await, StatusCode::NOT_FOUND).await,
            "receipt_not_found"
        );
        let owner_b = user(12).await;
        let b = self::shop(&owner_b).await;
        let owner_b_token = testing::seed_bound_bearer(&options().await, &owner_b, b.org).await;
        assert_eq!(
            refusal(
                get(owner_b_token, number.clone()).await,
                StatusCode::NOT_FOUND
            )
            .await,
            "receipt_not_found"
        );
        assert_eq!(
            get("Bearer nonsense".to_owned(), number).await.status(),
            StatusCode::UNAUTHORIZED
        );
    }
}
