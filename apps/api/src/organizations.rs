//! ScanPay registers businesses (04 §8.0.4; decided by Mwapsam 27 Dec 2026;
//! nobody signs up alone):
//!
//! - `POST /v1/organizations`: a staff member holding `register_business`
//!   creates an organization for its owner's phone, with its TPIN; it starts
//!   with a founding claim for that phone and no member. Anyone else is
//!   refused `not_permitted`.
//! - `GET /v1/me/founding-claims`: the caller's pending claims, addressed
//!   to their own verified phone, with the registered details to check.
//! - `GET /v1/me/organizations`: the organizations the caller belongs to, to
//!   choose one for the session.
//! - `POST /v1/founding-claims/{id}/accept`: the owner accepts; the worker
//!   then makes them the founding Owner (`founding_claim.accepted`).
//!
//! Until the owner accepts, staff holding `register_business` put a wrong
//! registration right (slice R2): cancel a claim with a reason
//! (`POST /v1/founding-claims/{id}/cancel`), issue a new one, after a
//! cancellation or an expiry (`POST /v1/organizations/{id}/founding-claims`),
//! or correct the names, product, TPIN and first branch's contact details, which reissues the open claim
//! (`PATCH /v1/organizations/{id}/registration`).
//!
//! Staff holding `register_business` also read what they registered (slice
//! R3, decided by Mwapsam 28 Dec 2026): `GET /v1/organizations` lists every
//! business, newest first, with where its latest founding claim stands, and
//! `GET /v1/organizations/{id}` shows one with all its claims.
//!
//! Each handler only authenticates, parses and calls the shared domain, in
//! that order, so an unauthenticated caller learns nothing about their key
//! or body. Creating is keyed to the caller (05 TX-7). Names, phones and
//! bodies are never logged.

use axum::{
    Json, Router,
    extract::{
        DefaultBodyLimit, Path, Query, State,
        rejection::{JsonRejection, PathRejection, QueryRejection},
    },
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, patch, post},
};
use scanpay_shared::{
    db,
    domain::{
        NewOrganization,
        registration::{Correction, EndReason, Registration, Tpin},
    },
};
use scanpay_tx::{CommandError, Completed, Outcome};
use scanpay_types::{PhoneE164, Product};
use serde::Deserialize;
use serde_json::json;
use tracing::{error, info};
use uuid::Uuid;

use crate::{
    bearer::idempotency_key,
    branches::{contact_change, given},
    caller::{Api, signed_in},
    error::{self, invalid_request, refuse, request_id, unauthenticated},
};

/// Two names, a phone and a TPIN; anything larger is refused before parsing.
const BODY_LIMIT: usize = 16 * 1024;

pub fn routes(api: Api) -> Router {
    Router::new()
        .route("/v1/organizations", post(create).get(list))
        .route("/v1/organizations/{id}", get(detail))
        .route("/v1/me/organizations", get(mine))
        .route("/v1/me/founding-claims", get(my_claims))
        .route("/v1/founding-claims/{id}/accept", post(accept))
        .route("/v1/founding-claims/{id}/cancel", post(cancel))
        .route("/v1/organizations/{id}/founding-claims", post(issue))
        .route("/v1/organizations/{id}/registration", patch(correct))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .with_state(api)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateBody {
    legal_name: String,
    trading_name: Option<String>,
    /// `retail` when left out (POS-26).
    product: Option<String>,
    owner_phone: String,
    tpin: String,
    /// The first branch's, for its receipts (slice 2d).
    branch_phone: Option<String>,
    branch_address: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CancelBody {
    reason: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IssueBody {
    owner_phone: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CorrectBody {
    legal_name: String,
    trading_name: Option<String>,
    /// `retail` when left out, as on registration.
    product: Option<String>,
    tpin: String,
    /// The first branch's: left out, they stay; `null` removes one.
    #[serde(default, deserialize_with = "given")]
    branch_phone: Option<Option<String>>,
    #[serde(default, deserialize_with = "given")]
    branch_address: Option<Option<String>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListQuery {
    cursor: Option<Uuid>,
    limit: Option<u16>,
    /// Part of a name, any case, or the start of a TPIN.
    q: Option<String>,
}

const PAGE_DEFAULT: u16 = 50;
const PAGE_MAX: u16 = 100;

fn bad_request(headers: &HeaderMap, code: &str, message: &str) -> Response {
    refuse(headers, StatusCode::BAD_REQUEST, code, message)
}

fn missing_key(headers: &HeaderMap) -> Response {
    bad_request(
        headers,
        "invalid_idempotency_key",
        "send an Idempotency-Key header: a lower-case UUID",
    )
}

async fn create(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    body: Result<Json<CreateBody>, JsonRejection>,
) -> Response {
    let signed_in = match signed_in(&pool, &limits, &headers).await {
        Ok(signed_in) => signed_in,
        Err(response) => return *response,
    };
    let Some(key) = idempotency_key(&headers) else {
        return missing_key(&headers);
    };
    let Ok(Json(body)) = body else {
        return invalid_request(&headers);
    };
    let product = match body.product.as_deref().map(Product::parse).transpose() {
        Ok(product) => product.unwrap_or(Product::Retail),
        Err(err) => return bad_request(&headers, err.code(), &err.to_string()),
    };
    let organization = match NewOrganization::parse(&body.legal_name, body.trading_name.as_deref())
    {
        Ok(organization) => organization.with_product(product),
        Err(err) => return bad_request(&headers, err.code(), &err.to_string()),
    };
    let Ok(owner_phone) = PhoneE164::parse(&body.owner_phone) else {
        return bad_request(
            &headers,
            "invalid_phone",
            "the owner's phone is an E.164 number, such as +260971234567",
        );
    };
    let tpin = match Tpin::parse(&body.tpin) {
        Ok(tpin) => tpin,
        Err(err) => return bad_request(&headers, err.code(), &err.to_string()),
    };
    let first_branch = match contact_change(
        body.branch_phone.as_deref().map(Some),
        body.branch_address.as_deref().map(Some),
    ) {
        Ok(contact) => contact,
        Err((code, message)) => return bad_request(&headers, code, &message),
    };
    let request = Registration::new(organization, owner_phone, tpin)
        .with_first_branch(first_branch.phone.flatten(), first_branch.address.flatten());

    let result =
        db::create_organization(&pool, &signed_in, key, request_id(&headers), &request).await;
    match result {
        Ok(Completed {
            outcome: Outcome::Succeeded(result),
            replayed,
        }) => {
            let id = result["organization_id"].as_str().unwrap_or_default();
            info!(
                command_key = "create_organization",
                aggregate_id = id,
                organization_id = id,
                outcome = "succeeded",
                replayed,
            );
            (StatusCode::CREATED, Json(result)).into_response()
        }
        // `not_permitted`, stored when the grant was revoked mid-request.
        Ok(Completed {
            outcome: Outcome::Refused(code),
            ..
        }) => refusal(&headers, "create_organization", &code),
        Err(CommandError::Unauthenticated) => unauthenticated(&headers),
        // `not_permitted`, or `user_held` when the hold landed after
        // authentication.
        Err(CommandError::Refused(code)) => refusal(&headers, "create_organization", code),
        Err(CommandError::IdempotencyConflict) => {
            refusal(&headers, "create_organization", "idempotency_conflict")
        }
        Err(CommandError::Database(err)) => error::internal(&headers, &err, "create_organization"),
    }
}

/// A refusal's response, logged by command and code only.
fn refusal(headers: &HeaderMap, command_key: &'static str, code: &str) -> Response {
    info!(command_key, refusal = code);
    let (status, message) = match code {
        "not_permitted" => (
            StatusCode::FORBIDDEN,
            "only ScanPay staff register businesses",
        ),
        "user_held" => (StatusCode::FORBIDDEN, "this account can't do that now"),
        "organization_inactive" => (StatusCode::FORBIDDEN, "this organization is not active"),
        "claim_not_found" => (StatusCode::NOT_FOUND, "no such registration for you"),
        "organization_not_found" => (StatusCode::NOT_FOUND, "no such organization"),
        "claim_pending" => (
            StatusCode::CONFLICT,
            "this business already has an open registration; cancel it first",
        ),
        "claim_not_pending" => (
            StatusCode::CONFLICT,
            "this registration is not open any more",
        ),
        "already_founded" => (
            StatusCode::CONFLICT,
            "the owner has already accepted this business",
        ),
        "idempotency_conflict" => (
            StatusCode::CONFLICT,
            "this Idempotency-Key was used for a different request",
        ),
        _ => {
            error!(command_key, "unexpected refusal");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "something went wrong; try again",
            )
        }
    };
    let code = if status == StatusCode::INTERNAL_SERVER_ERROR {
        "internal_error"
    } else {
        code
    };
    refuse(headers, status, code, message)
}

async fn mine(State(Api { pool, limits }): State<Api>, headers: HeaderMap) -> Response {
    let signed_in = match signed_in(&pool, &limits, &headers).await {
        Ok(signed_in) => signed_in,
        Err(response) => return *response,
    };
    match db::my_organizations(&pool, &signed_in).await {
        Ok(mine) => (StatusCode::OK, Json(json!({ "organizations": mine }))).into_response(),
        Err(err) => error::internal(&headers, &err, "my_organizations"),
    }
}

async fn my_claims(State(Api { pool, limits }): State<Api>, headers: HeaderMap) -> Response {
    let signed_in = match signed_in(&pool, &limits, &headers).await {
        Ok(signed_in) => signed_in,
        Err(response) => return *response,
    };
    match db::my_founding_claims(&pool, &signed_in).await {
        Ok(claims) => (StatusCode::OK, Json(json!({ "founding_claims": claims }))).into_response(),
        Err(err) => error::internal(&headers, &err, "my_founding_claims"),
    }
}

async fn accept(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    id: Result<Path<Uuid>, PathRejection>,
) -> Response {
    let signed_in = match signed_in(&pool, &limits, &headers).await {
        Ok(signed_in) => signed_in,
        Err(response) => return *response,
    };
    let Some(key) = idempotency_key(&headers) else {
        return missing_key(&headers);
    };
    let Ok(Path(id)) = id else {
        return refusal(&headers, "accept_founding_claim", "claim_not_found");
    };
    let result = db::accept_founding_claim(&pool, &signed_in, key, request_id(&headers), id).await;
    match result {
        Ok(Completed {
            outcome: Outcome::Succeeded(result),
            replayed,
        }) => {
            let id = result["organization_id"].as_str().unwrap_or_default();
            info!(
                command_key = "accept_founding_claim",
                organization_id = id,
                outcome = "succeeded",
                replayed,
            );
            (StatusCode::OK, Json(result)).into_response()
        }
        Ok(Completed {
            outcome: Outcome::Refused(code),
            ..
        }) => refusal(&headers, "accept_founding_claim", &code),
        Err(CommandError::Refused(code)) => refusal(&headers, "accept_founding_claim", code),
        Err(CommandError::IdempotencyConflict) => {
            refusal(&headers, "accept_founding_claim", "idempotency_conflict")
        }
        Err(CommandError::Unauthenticated) => unauthenticated(&headers),
        Err(CommandError::Database(err)) => {
            error::internal(&headers, &err, "accept_founding_claim")
        }
    }
}

/// Answers a staff command on a registration: `status` on success, its
/// refusal otherwise. Logged by command and id only.
fn answer(
    headers: &HeaderMap,
    command_key: &'static str,
    status: StatusCode,
    result: Result<Completed, CommandError>,
) -> Response {
    match result {
        Ok(Completed {
            outcome: Outcome::Succeeded(result),
            replayed,
        }) => {
            let id = result["organization_id"].as_str().unwrap_or_default();
            info!(
                command_key,
                organization_id = id,
                outcome = "succeeded",
                replayed
            );
            (status, Json(result)).into_response()
        }
        Ok(Completed {
            outcome: Outcome::Refused(code),
            ..
        }) => refusal(headers, command_key, &code),
        Err(CommandError::Refused(code)) => refusal(headers, command_key, code),
        Err(CommandError::IdempotencyConflict) => {
            refusal(headers, command_key, "idempotency_conflict")
        }
        Err(CommandError::Unauthenticated) => unauthenticated(headers),
        Err(CommandError::Database(err)) => error::internal(headers, &err, command_key),
    }
}

async fn cancel(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    id: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<CancelBody>, JsonRejection>,
) -> Response {
    const COMMAND: &str = "cancel_founding_claim";
    let signed_in = match signed_in(&pool, &limits, &headers).await {
        Ok(signed_in) => signed_in,
        Err(response) => return *response,
    };
    let Some(key) = idempotency_key(&headers) else {
        return missing_key(&headers);
    };
    let Ok(Path(id)) = id else {
        return refusal(&headers, COMMAND, "claim_not_found");
    };
    let Ok(Json(body)) = body else {
        return invalid_request(&headers);
    };
    let reason = match EndReason::parse(&body.reason) {
        Ok(reason) => reason,
        Err(err) => return bad_request(&headers, err.code(), &err.to_string()),
    };
    let result =
        db::cancel_founding_claim(&pool, &signed_in, key, request_id(&headers), id, &reason).await;
    answer(&headers, COMMAND, StatusCode::OK, result)
}

async fn issue(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    id: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<IssueBody>, JsonRejection>,
) -> Response {
    const COMMAND: &str = "issue_founding_claim";
    let signed_in = match signed_in(&pool, &limits, &headers).await {
        Ok(signed_in) => signed_in,
        Err(response) => return *response,
    };
    let Some(key) = idempotency_key(&headers) else {
        return missing_key(&headers);
    };
    let Ok(Path(id)) = id else {
        return refusal(&headers, COMMAND, "organization_not_found");
    };
    let Ok(Json(body)) = body else {
        return invalid_request(&headers);
    };
    let Ok(owner_phone) = PhoneE164::parse(&body.owner_phone) else {
        return bad_request(
            &headers,
            "invalid_phone",
            "the owner's phone is an E.164 number, such as +260971234567",
        );
    };
    let result = db::issue_founding_claim(
        &pool,
        &signed_in,
        key,
        request_id(&headers),
        id,
        &owner_phone,
    )
    .await;
    answer(&headers, COMMAND, StatusCode::CREATED, result)
}

async fn correct(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    id: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<CorrectBody>, JsonRejection>,
) -> Response {
    const COMMAND: &str = "correct_registration";
    let signed_in = match signed_in(&pool, &limits, &headers).await {
        Ok(signed_in) => signed_in,
        Err(response) => return *response,
    };
    let Some(key) = idempotency_key(&headers) else {
        return missing_key(&headers);
    };
    let Ok(Path(id)) = id else {
        return refusal(&headers, COMMAND, "organization_not_found");
    };
    let Ok(Json(body)) = body else {
        return invalid_request(&headers);
    };
    let product = match body.product.as_deref().map(Product::parse).transpose() {
        Ok(product) => product.unwrap_or(Product::Retail),
        Err(err) => return bad_request(&headers, err.code(), &err.to_string()),
    };
    let organization = match NewOrganization::parse(&body.legal_name, body.trading_name.as_deref())
    {
        Ok(organization) => organization.with_product(product),
        Err(err) => return bad_request(&headers, err.code(), &err.to_string()),
    };
    let tpin = match Tpin::parse(&body.tpin) {
        Ok(tpin) => tpin,
        Err(err) => return bad_request(&headers, err.code(), &err.to_string()),
    };
    let first_branch = match contact_change(
        body.branch_phone.as_ref().map(Option::as_deref),
        body.branch_address.as_ref().map(Option::as_deref),
    ) {
        Ok(contact) => contact,
        Err((code, message)) => return bad_request(&headers, code, &message),
    };
    let correction = Correction::new(organization, tpin).with_first_branch(first_branch);
    let result = db::correct_registration(
        &pool,
        &signed_in,
        key,
        request_id(&headers),
        id,
        &correction,
    )
    .await;
    answer(&headers, COMMAND, StatusCode::OK, result)
}

async fn list(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    query: Result<Query<ListQuery>, QueryRejection>,
) -> Response {
    let signed_in = match signed_in(&pool, &limits, &headers).await {
        Ok(signed_in) => signed_in,
        Err(response) => return *response,
    };
    let Ok(Query(query)) = query else {
        return invalid_request(&headers);
    };
    let limit = query.limit.unwrap_or(PAGE_DEFAULT);
    if !(1..=PAGE_MAX).contains(&limit) {
        return invalid_request(&headers);
    }
    // A blank `q=` is no search.
    let search = query.q.as_deref().map(str::trim).filter(|q| !q.is_empty());
    if search.is_some_and(|q| q.chars().count() > db::SEARCH_MAX) {
        return invalid_request(&headers);
    }
    match db::registered_businesses(&pool, &signed_in, query.cursor, limit, search).await {
        Ok(page) => (StatusCode::OK, Json(json!(page))).into_response(),
        Err(CommandError::Refused(code)) => refusal(&headers, "registered_businesses", code),
        Err(CommandError::Database(err)) => {
            error::internal(&headers, &err, "registered_businesses")
        }
        Err(CommandError::Unauthenticated | CommandError::IdempotencyConflict) => {
            unauthenticated(&headers)
        }
    }
}

async fn detail(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    id: Result<Path<Uuid>, PathRejection>,
) -> Response {
    let signed_in = match signed_in(&pool, &limits, &headers).await {
        Ok(signed_in) => signed_in,
        Err(response) => return *response,
    };
    // A malformed id names no organization, the same answer as an unknown
    // one, but only once the caller is known to be staff.
    let id = id.ok().map(|Path(id)| id).unwrap_or(Uuid::nil());
    match db::registered_business(&pool, &signed_in, id).await {
        Ok(business) => (StatusCode::OK, Json(json!(business))).into_response(),
        Err(CommandError::Refused(code)) => refusal(&headers, "registered_business", code),
        Err(CommandError::Database(err)) => error::internal(&headers, &err, "registered_business"),
        Err(CommandError::Unauthenticated | CommandError::IdempotencyConflict) => {
            unauthenticated(&headers)
        }
    }
}

#[cfg(test)]
mod tests {
    use axum::{
        Router,
        body::Body,
        http::{Request, Response, StatusCode},
    };
    use http_body_util::BodyExt;
    use scanpay_tx::testing::{self, SeededUser};
    use serde_json::{Value, json};
    use sqlx::{Connection, PgConnection, postgres::PgConnectOptions};
    use tokio::sync::OnceCell;
    use tower::ServiceExt;
    use uuid::Uuid;

    use super::*;

    static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

    async fn options() -> PgConnectOptions {
        PREPARED
            .get_or_init(|| testing::database("scanpay_api_organizations_test"))
            .await
            .clone()
    }

    async fn superuser() -> PgConnection {
        PgConnection::connect_with(&options().await).await.unwrap()
    }

    async fn router() -> Router {
        crate::app(routes(crate::caller::Api::for_tests(
            testing::app_pool(&options().await, 2).await,
        )))
    }

    async fn user(n: u32) -> SeededUser {
        testing::seed_user(&options().await, n).await
    }

    /// A user holding `register_business`, as the staff-grants runbook gives.
    async fn staff(n: u32) -> SeededUser {
        let seeded = user(n).await;
        testing::seed_staff_grant(&options().await, seeded.user_id, "register_business").await;
        seeded
    }

    /// The owner phone and TPIN every registration carries, unless the
    /// body names its own.
    fn registered(mut body: Value) -> Value {
        let fields = body.as_object_mut().unwrap();
        fields
            .entry("owner_phone")
            .or_insert(json!(testing::seeded_phone(900)));
        fields.entry("tpin").or_insert(json!("1002003004"));
        body
    }

    fn key(n: u32) -> String {
        format!("0193b3a0-0000-7000-8000-{n:012}")
    }

    /// A request with any of the three parts left out or replaced.
    async fn post(
        router: &Router,
        authorization: Option<&str>,
        key: Option<&str>,
        body: &str,
    ) -> Response<Body> {
        let mut request = Request::post("/v1/organizations")
            .header("content-type", "application/json")
            .header("x-request-id", "req-orgs");
        if let Some(authorization) = authorization {
            request = request.header("authorization", authorization);
        }
        if let Some(key) = key {
            request = request.header("idempotency-key", key);
        }
        router
            .clone()
            .oneshot(request.body(Body::from(body.to_owned())).unwrap())
            .await
            .unwrap()
    }

    async fn create(router: &Router, user: &SeededUser, key: &str, body: Value) -> Response<Body> {
        let body = registered(body);
        post(router, Some(&user.bearer), Some(key), &body.to_string()).await
    }

    async fn json_body(response: Response<Body>) -> Value {
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    }

    /// Asserts the stable error shape (05 §2) and returns the code.
    async fn refusal(response: Response<Body>, status: StatusCode) -> String {
        assert_eq!(response.status(), status);
        let body = json_body(response).await;
        assert_eq!(body["request_id"], "req-orgs", "{body}");
        assert!(body["message"].is_string(), "{body}");
        body["code"].as_str().unwrap().to_owned()
    }

    async fn organizations_founded_by(user: &SeededUser) -> i64 {
        sqlx::query_scalar(
            "SELECT count(*) FROM shared.organizations WHERE created_by_user_id = $1",
        )
        .bind(user.user_id)
        .fetch_one(&mut superuser().await)
        .await
        .unwrap()
    }

    fn kabwe() -> Value {
        registered(json!({ "legal_name": "Kabwe Traders Ltd", "trading_name": "Kabwe Mart" }))
    }

    #[tokio::test]
    async fn shr_21_staff_create_an_active_organization_with_a_founding_claim() {
        let router = router().await;
        let founder = staff(101).await;
        let response = create(&router, &founder, &key(1), kabwe()).await;
        assert_eq!(response.status(), StatusCode::CREATED);
        let body = json_body(response).await;
        assert!(body["founding_claim_id"].is_string(), "{body}");
        assert!(body["claim_expires_at"].is_string(), "{body}");
        let id: Uuid = body["organization_id"].as_str().unwrap().parse().unwrap();

        let mut admin = superuser().await;
        let (legal, trading, status, created_by): (String, Option<String>, String, Uuid) =
            sqlx::query_as(
                "SELECT legal_name, trading_name, status, created_by_user_id \
                 FROM shared.organizations WHERE id = $1",
            )
            .bind(id)
            .fetch_one(&mut admin)
            .await
            .unwrap();
        assert_eq!(legal, "Kabwe Traders Ltd");
        assert_eq!(trading.as_deref(), Some("Kabwe Mart"));
        assert_eq!(status, "active");
        assert_eq!(created_by, founder.user_id);
        let claim: (String, String) = sqlx::query_as(
            "SELECT phone_e164, status FROM shared.founding_claims WHERE organization_id = $1",
        )
        .bind(id)
        .fetch_one(&mut admin)
        .await
        .unwrap();
        assert_eq!(claim, (testing::seeded_phone(900), "pending".into()));
    }

    async fn created_event_product(id: Uuid) -> Value {
        sqlx::query_scalar(
            "SELECT payload->'product' FROM shared.outbox_events \
             WHERE event_type = 'organization.created' AND aggregate_id = $1",
        )
        .bind(id)
        .fetch_one(&mut superuser().await)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn pos_26_the_organization_created_event_names_the_product() {
        let router = router().await;
        let founder = staff(111).await;
        for (n, product) in [
            (11, "restaurant"),
            (12, "fuel"),
            (13, "transit"),
            (14, "retail"),
        ] {
            let body = json!({ "legal_name": "Kabwe Traders Ltd", "product": product });
            let response = create(&router, &founder, &key(n), body).await;
            assert_eq!(response.status(), StatusCode::CREATED, "{product}");
            let id: Uuid = json_body(response).await["organization_id"]
                .as_str()
                .unwrap()
                .parse()
                .unwrap();
            assert_eq!(created_event_product(id).await, json!(product));
        }
    }

    #[tokio::test]
    async fn pos_26_an_organization_created_without_a_product_runs_retail() {
        let router = router().await;
        let founder = staff(112).await;
        let response = create(&router, &founder, &key(15), kabwe()).await;
        assert_eq!(response.status(), StatusCode::CREATED);
        let id: Uuid = json_body(response).await["organization_id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(created_event_product(id).await, json!("retail"));
    }

    #[tokio::test]
    async fn pos_26_an_unknown_product_is_400_invalid_product_and_nothing_is_created() {
        let router = router().await;
        let founder = staff(113).await;
        for (n, product) in [(16, "bar"), (17, "Retail"), (18, "")] {
            let body = json!({ "legal_name": "Kabwe Traders Ltd", "product": product });
            let response = create(&router, &founder, &key(n), body).await;
            assert_eq!(
                refusal(response, StatusCode::BAD_REQUEST).await,
                "invalid_product",
                "{product:?}"
            );
        }
        // Not a string at all is an invalid request, as for any other field.
        let body = json!({ "legal_name": "Kabwe Traders Ltd", "product": 7 });
        let response = create(&router, &founder, &key(19), body).await;
        assert_eq!(
            refusal(response, StatusCode::BAD_REQUEST).await,
            "invalid_request"
        );
        assert_eq!(organizations_founded_by(&founder).await, 0);
    }

    #[tokio::test]
    async fn pos_26_the_same_key_with_another_product_is_409_idempotency_conflict() {
        let router = router().await;
        let founder = staff(114).await;
        let cafe = json!({ "legal_name": "Kabwe Traders Ltd", "product": "restaurant" });
        let first = create(&router, &founder, &key(20), cafe.clone()).await;
        assert_eq!(first.status(), StatusCode::CREATED);
        let again = create(&router, &founder, &key(20), cafe).await;
        assert_eq!(again.status(), StatusCode::CREATED);
        let fuel = json!({ "legal_name": "Kabwe Traders Ltd", "product": "fuel" });
        let response = create(&router, &founder, &key(20), fuel).await;
        assert_eq!(
            refusal(response, StatusCode::CONFLICT).await,
            "idempotency_conflict"
        );
        assert_eq!(organizations_founded_by(&founder).await, 1);
    }

    #[tokio::test]
    async fn a_retry_with_the_same_key_and_body_returns_the_same_organization() {
        let router = router().await;
        let founder = staff(102).await;
        let first = create(&router, &founder, &key(2), kabwe()).await;
        assert_eq!(first.status(), StatusCode::CREATED);
        let first = json_body(first).await;
        let again = create(&router, &founder, &key(2), kabwe()).await;
        assert_eq!(again.status(), StatusCode::CREATED);
        assert_eq!(json_body(again).await, first);
        assert_eq!(organizations_founded_by(&founder).await, 1);
    }

    #[tokio::test]
    async fn the_same_key_with_a_different_body_is_409_idempotency_conflict() {
        let router = router().await;
        let founder = staff(103).await;
        let first = create(&router, &founder, &key(3), kabwe()).await;
        assert_eq!(first.status(), StatusCode::CREATED);
        let other = json!({ "legal_name": "Ndola Hardware Ltd" });
        let response = create(&router, &founder, &key(3), other).await;
        assert_eq!(
            refusal(response, StatusCode::CONFLICT).await,
            "idempotency_conflict"
        );
        assert_eq!(organizations_founded_by(&founder).await, 1);
    }

    /// Keys are scoped to the caller (05 TX-7): another user's key never
    /// returns, or blocks, someone else's organization.
    #[tokio::test]
    async fn another_user_with_the_same_key_gets_their_own_organization() {
        let router = router().await;
        let (first, second) = (staff(104).await, staff(105).await);
        let a = json_body(create(&router, &first, &key(4), kabwe()).await).await;
        let response = create(&router, &second, &key(4), kabwe()).await;
        assert_eq!(response.status(), StatusCode::CREATED);
        let b = json_body(response).await;
        assert_ne!(a["organization_id"], b["organization_id"]);
        assert_eq!(organizations_founded_by(&second).await, 1);
    }

    #[tokio::test]
    async fn without_a_valid_bearer_token_it_is_401_and_nothing_is_created() {
        let router = router().await;
        let body = kabwe().to_string();
        let unknown = format!("Bearer {}", "A".repeat(43));
        for authorization in [
            None,
            Some("Basic dXNlcjpwYXNz"),
            Some("Bearer"),
            Some("Bearer not a token!"),
            Some(unknown.as_str()),
        ] {
            let response = post(&router, authorization, Some(&key(5)), &body).await;
            assert_eq!(
                refusal(response, StatusCode::UNAUTHORIZED).await,
                "unauthenticated",
                "{authorization:?}"
            );
        }
        let count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM shared.command_keys WHERE key = $1::uuid")
                .bind(key(5))
                .fetch_one(&mut superuser().await)
                .await
                .unwrap();
        assert_eq!(count, 0);
    }

    /// Authentication comes first: an unauthenticated caller learns nothing
    /// about their body or key.
    #[tokio::test]
    async fn authentication_is_checked_before_the_key_and_body() {
        let router = router().await;
        let response = post(&router, None, None, "not json").await;
        assert_eq!(
            refusal(response, StatusCode::UNAUTHORIZED).await,
            "unauthenticated"
        );
    }

    /// A held user's token stops authenticating (05 §4), so they are sent
    /// back to sign in, where the hold refuses them `account_unavailable`.
    #[tokio::test]
    async fn a_held_users_token_is_401_and_nothing_is_created() {
        let router = router().await;
        let held = staff(106).await;
        sqlx::query("UPDATE shared.users SET status = 'held' WHERE id = $1")
            .bind(held.user_id)
            .execute(&mut superuser().await)
            .await
            .unwrap();
        let response = create(&router, &held, &key(6), kabwe()).await;
        assert_eq!(
            refusal(response, StatusCode::UNAUTHORIZED).await,
            "unauthenticated"
        );
        assert_eq!(organizations_founded_by(&held).await, 0);
    }

    #[tokio::test]
    async fn a_missing_or_malformed_idempotency_key_is_400() {
        let router = router().await;
        let founder = staff(107).await;
        let bearer = &founder.bearer;
        let body = kabwe().to_string();
        for key in [
            None,
            Some("not-a-uuid"),
            Some("00000000-0000-0000-0000-000000000000"),
            Some("0193B3A0-0000-7000-8000-000000000007"),
        ] {
            let response = post(&router, Some(bearer), key, &body).await;
            assert_eq!(
                refusal(response, StatusCode::BAD_REQUEST).await,
                "invalid_idempotency_key",
                "{key:?}"
            );
        }
        assert_eq!(organizations_founded_by(&founder).await, 0);
    }

    #[tokio::test]
    async fn a_malformed_body_is_400_invalid_request() {
        let router = router().await;
        let founder = staff(108).await;
        let bearer = &founder.bearer;
        for body in [
            "not json",
            "{}",
            r#"{"legal_name": 7}"#,
            r#"{"legal_name": "Kabwe Traders Ltd", "status": "closed"}"#,
        ] {
            let response = post(&router, Some(bearer), Some(&key(8)), body).await;
            assert_eq!(
                refusal(response, StatusCode::BAD_REQUEST).await,
                "invalid_request",
                "{body}"
            );
        }
        assert_eq!(organizations_founded_by(&founder).await, 0);
    }

    #[tokio::test]
    async fn invalid_names_are_400_with_their_code() {
        let router = router().await;
        let founder = staff(109).await;
        let long = "x".repeat(201);
        let cases = [
            (json!({ "legal_name": "   " }), "legal_name_required"),
            (json!({ "legal_name": long }), "legal_name_too_long"),
            (
                json!({ "legal_name": "Kabwe", "trading_name": long }),
                "trading_name_too_long",
            ),
            (
                json!({ "legal_name": "Kabwe\nTraders" }),
                "name_has_control_character",
            ),
        ];
        for (n, (body, code)) in (10..).zip(cases) {
            let response = create(&router, &founder, &key(n), body).await;
            assert_eq!(refusal(response, StatusCode::BAD_REQUEST).await, code);
        }
        assert_eq!(organizations_founded_by(&founder).await, 0);
    }

    #[tokio::test]
    async fn usr_01_a_user_without_register_business_is_403_not_permitted() {
        let router = router().await;
        let shopkeeper = user(120).await;
        let response = create(&router, &shopkeeper, &key(30), kabwe()).await;
        assert_eq!(
            refusal(response, StatusCode::FORBIDDEN).await,
            "not_permitted"
        );
        assert_eq!(organizations_founded_by(&shopkeeper).await, 0);
    }

    #[tokio::test]
    async fn usr_01_the_owner_phone_and_tpin_are_required_and_checked() {
        let router = router().await;
        let founder = staff(121).await;
        let cases = [
            (
                json!({ "legal_name": "Kabwe", "owner_phone": "0971", "tpin": "1002003004" }),
                "invalid_phone",
            ),
            (
                json!({ "legal_name": "Kabwe", "owner_phone": "+260977000001", "tpin": "12345" }),
                "invalid_tpin",
            ),
        ];
        for (n, (body, code)) in (31..).zip(cases) {
            let response = post(
                &router,
                Some(&founder.bearer),
                Some(&key(n)),
                &body.to_string(),
            )
            .await;
            assert_eq!(refusal(response, StatusCode::BAD_REQUEST).await, code);
        }
        for (n, body) in (33..).zip([
            json!({ "legal_name": "Kabwe", "tpin": "1002003004" }),
            json!({ "legal_name": "Kabwe", "owner_phone": "+260977000001" }),
        ]) {
            let response = post(
                &router,
                Some(&founder.bearer),
                Some(&key(n)),
                &body.to_string(),
            )
            .await;
            assert_eq!(
                refusal(response, StatusCode::BAD_REQUEST).await,
                "invalid_request"
            );
        }
        assert_eq!(organizations_founded_by(&founder).await, 0);
    }

    async fn send(
        router: &Router,
        method: &str,
        uri: &str,
        authorization: Option<&str>,
        key: Option<&str>,
    ) -> Response<Body> {
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header("x-request-id", "req-orgs");
        if let Some(authorization) = authorization {
            request = request.header("authorization", authorization);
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

    /// Staff user `staff_n` registers a business for user `owner_n`'s phone;
    /// returns the organization and the claim.
    async fn register(router: &Router, staff_n: u32, owner_n: u32, key_n: u32) -> (String, String) {
        register_by(router, &staff(staff_n).await, owner_n, key_n).await
    }

    async fn register_by(
        router: &Router,
        registrar: &SeededUser,
        owner_n: u32,
        key_n: u32,
    ) -> (String, String) {
        let body = json!({
            "legal_name": "Mansa Traders Ltd",
            "owner_phone": testing::seeded_phone(owner_n),
            "tpin": "1002003004",
        });
        let response = create(router, registrar, &key(key_n), body).await;
        assert_eq!(response.status(), StatusCode::CREATED);
        let body = json_body(response).await;
        (
            body["organization_id"].as_str().unwrap().to_owned(),
            body["founding_claim_id"].as_str().unwrap().to_owned(),
        )
    }

    #[tokio::test]
    async fn usr_01_the_owner_lists_and_accepts_their_founding_claim() {
        let router = router().await;
        let (org, claim) = register(&router, 130, 131, 40).await;
        let owner = user(131).await;

        let mine = send(
            &router,
            "GET",
            "/v1/me/founding-claims",
            Some(&owner.bearer),
            None,
        )
        .await;
        assert_eq!(mine.status(), StatusCode::OK);
        let mine = json_body(mine).await;
        assert_eq!(
            mine["founding_claims"][0]["founding_claim_id"],
            json!(claim)
        );
        assert_eq!(
            mine["founding_claims"][0]["legal_name"],
            "Mansa Traders Ltd"
        );
        assert_eq!(mine["founding_claims"][0]["tpin"], "1002003004");

        let uri = format!("/v1/founding-claims/{claim}/accept");
        let accepted = send(&router, "POST", &uri, Some(&owner.bearer), Some(&key(41))).await;
        assert_eq!(accepted.status(), StatusCode::OK);
        let accepted = json_body(accepted).await;
        assert_eq!(
            accepted,
            json!({ "organization_id": org, "founding_claim_id": claim })
        );
        let again = send(&router, "POST", &uri, Some(&owner.bearer), Some(&key(41))).await;
        assert_eq!(again.status(), StatusCode::OK);
        assert_eq!(json_body(again).await, accepted);
        let other_key = send(&router, "POST", &uri, Some(&owner.bearer), Some(&key(42))).await;
        assert_eq!(
            refusal(other_key, StatusCode::NOT_FOUND).await,
            "claim_not_found"
        );
    }

    #[tokio::test]
    async fn usr_01_a_person_lists_the_organizations_they_belong_to() {
        let router = router().await;
        let me = user(960).await;
        let org = testing::seed_organization(&options().await, me.user_id, "active").await;
        let uri = "/v1/me/organizations";
        let mine = send(&router, "GET", uri, Some(&me.bearer), None).await;
        assert_eq!(mine.status(), StatusCode::OK);
        assert_eq!(
            json_body(mine).await,
            json!({ "organizations": [{
                "organization_id": org.to_string(),
                "legal_name": "Test Organization Ltd",
                "trading_name": null,
                "status": "active",
                "product": "retail",
                "role_code": "owner",
                "membership_status": "active",
            }] })
        );

        let stranger = user(961).await;
        let none = send(&router, "GET", uri, Some(&stranger.bearer), None).await;
        assert_eq!(json_body(none).await, json!({ "organizations": [] }));
        let nobody = send(&router, "GET", uri, None, None).await;
        assert_eq!(
            refusal(nobody, StatusCode::UNAUTHORIZED).await,
            "unauthenticated"
        );
    }

    #[tokio::test]
    async fn someone_elses_claim_or_a_bad_id_is_404_claim_not_found() {
        let router = router().await;
        let (_, claim) = register(&router, 140, 141, 50).await;
        let stranger = user(142).await;
        let mine = send(
            &router,
            "GET",
            "/v1/me/founding-claims",
            Some(&stranger.bearer),
            None,
        )
        .await;
        assert_eq!(json_body(mine).await, json!({ "founding_claims": [] }));
        for uri in [
            format!("/v1/founding-claims/{claim}/accept"),
            "/v1/founding-claims/not-a-uuid/accept".to_owned(),
        ] {
            let response = send(
                &router,
                "POST",
                &uri,
                Some(&stranger.bearer),
                Some(&key(51)),
            )
            .await;
            assert_eq!(
                refusal(response, StatusCode::NOT_FOUND).await,
                "claim_not_found",
                "{uri}"
            );
        }
    }

    #[tokio::test]
    async fn accepting_on_a_suspended_organization_is_403_organization_inactive() {
        let router = router().await;
        let (org, claim) = register(&router, 150, 151, 60).await;
        sqlx::query(
            "UPDATE shared.organizations SET status = 'suspended', version = 2 WHERE id = $1::uuid",
        )
        .bind(&org)
        .execute(&mut superuser().await)
        .await
        .unwrap();
        let owner = user(151).await;
        let uri = format!("/v1/founding-claims/{claim}/accept");
        let response = send(&router, "POST", &uri, Some(&owner.bearer), Some(&key(61))).await;
        assert_eq!(
            refusal(response, StatusCode::FORBIDDEN).await,
            "organization_inactive"
        );
    }

    #[tokio::test]
    async fn the_claim_routes_need_a_bearer_and_accepting_needs_a_key() {
        let router = router().await;
        let (_, claim) = register(&router, 160, 161, 70).await;
        let uri = format!("/v1/founding-claims/{claim}/accept");
        for (method, uri) in [("GET", "/v1/me/founding-claims"), ("POST", uri.as_str())] {
            let response = send(&router, method, uri, None, Some(&key(71))).await;
            assert_eq!(
                refusal(response, StatusCode::UNAUTHORIZED).await,
                "unauthenticated",
                "{method} {uri}"
            );
        }
        let owner = user(161).await;
        let response = send(&router, "POST", &uri, Some(&owner.bearer), None).await;
        assert_eq!(
            refusal(response, StatusCode::BAD_REQUEST).await,
            "invalid_idempotency_key"
        );
    }

    async fn send_json(
        router: &Router,
        method: &str,
        uri: &str,
        user: &SeededUser,
        key: Option<&str>,
        body: Value,
    ) -> Response<Body> {
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json")
            .header("x-request-id", "req-orgs")
            .header("authorization", &user.bearer);
        if let Some(key) = key {
            request = request.header("idempotency-key", key);
        }
        router
            .clone()
            .oneshot(request.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap()
    }

    async fn cancel(
        router: &Router,
        staff: &SeededUser,
        claim: &str,
        key_n: u32,
    ) -> Response<Body> {
        let uri = format!("/v1/founding-claims/{claim}/cancel");
        let body = json!({ "reason": "sent to the wrong number" });
        send_json(router, "POST", &uri, staff, Some(&key(key_n)), body).await
    }

    async fn issue(
        router: &Router,
        staff: &SeededUser,
        org: &str,
        owner_n: u32,
        key_n: u32,
    ) -> Response<Body> {
        let uri = format!("/v1/organizations/{org}/founding-claims");
        let body = json!({ "owner_phone": testing::seeded_phone(owner_n) });
        send_json(router, "POST", &uri, staff, Some(&key(key_n)), body).await
    }

    fn correction() -> Value {
        json!({
            "legal_name": "Mansa General Dealers Ltd",
            "trading_name": "Mansa Mart",
            "product": "restaurant",
            "tpin": "2003004005",
        })
    }

    async fn correct(
        router: &Router,
        staff: &SeededUser,
        org: &str,
        key_n: u32,
        body: Value,
    ) -> Response<Body> {
        let uri = format!("/v1/organizations/{org}/registration");
        send_json(router, "PATCH", &uri, staff, Some(&key(key_n)), body).await
    }

    #[tokio::test]
    async fn usr_01_staff_cancel_a_claim_and_the_owner_can_no_longer_accept_it() {
        let router = router().await;
        let registrar = staff(200).await;
        let (org, claim) = register_by(&router, &registrar, 201, 200).await;

        let response = cancel(&router, &registrar, &claim, 201).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = json_body(response).await;
        assert_eq!(
            body,
            json!({ "founding_claim_id": claim, "organization_id": org, "status": "cancelled" })
        );
        let again = cancel(&router, &registrar, &claim, 201).await;
        assert_eq!(again.status(), StatusCode::OK);
        assert_eq!(json_body(again).await, body);
        let other_key = cancel(&router, &registrar, &claim, 202).await;
        assert_eq!(
            refusal(other_key, StatusCode::CONFLICT).await,
            "claim_not_pending"
        );

        let owner = user(201).await;
        let uri = format!("/v1/founding-claims/{claim}/accept");
        let response = send(&router, "POST", &uri, Some(&owner.bearer), Some(&key(203))).await;
        assert_eq!(
            refusal(response, StatusCode::NOT_FOUND).await,
            "claim_not_found"
        );
    }

    #[tokio::test]
    async fn a_cancellation_needs_a_reason() {
        let router = router().await;
        let registrar = staff(210).await;
        let (_, claim) = register_by(&router, &registrar, 211, 210).await;
        let uri = format!("/v1/founding-claims/{claim}/cancel");
        let long = "x".repeat(501);
        for (n, body, code) in [
            (211, json!({ "reason": "  " }), "reason_required"),
            (212, json!({ "reason": long }), "reason_too_long"),
            (
                213,
                json!({ "reason": "a\nb" }),
                "reason_has_control_character",
            ),
            (214, json!({}), "invalid_request"),
        ] {
            let response = send_json(&router, "POST", &uri, &registrar, Some(&key(n)), body).await;
            assert_eq!(refusal(response, StatusCode::BAD_REQUEST).await, code);
        }
    }

    #[tokio::test]
    async fn usr_01_staff_issue_a_new_claim_once_the_old_one_is_cancelled() {
        let router = router().await;
        let registrar = staff(220).await;
        let (org, claim) = register_by(&router, &registrar, 221, 220).await;

        let open = issue(&router, &registrar, &org, 222, 221).await;
        assert_eq!(refusal(open, StatusCode::CONFLICT).await, "claim_pending");

        assert_eq!(
            cancel(&router, &registrar, &claim, 222).await.status(),
            StatusCode::OK
        );
        let response = issue(&router, &registrar, &org, 222, 223).await;
        assert_eq!(response.status(), StatusCode::CREATED);
        let body = json_body(response).await;
        assert_eq!(body["organization_id"], json!(org));
        assert!(body["claim_expires_at"].is_string(), "{body}");
        let again = issue(&router, &registrar, &org, 222, 223).await;
        assert_eq!(json_body(again).await, body);

        let owner = user(222).await;
        let mine = send(
            &router,
            "GET",
            "/v1/me/founding-claims",
            Some(&owner.bearer),
            None,
        )
        .await;
        assert_eq!(
            json_body(mine).await["founding_claims"][0]["founding_claim_id"],
            body["founding_claim_id"]
        );

        let uri = format!("/v1/organizations/{org}/founding-claims");
        let bad = json!({ "owner_phone": "0971" });
        let response = send_json(&router, "POST", &uri, &registrar, Some(&key(224)), bad).await;
        assert_eq!(
            refusal(response, StatusCode::BAD_REQUEST).await,
            "invalid_phone"
        );
    }

    #[tokio::test]
    async fn usr_01_staff_correct_a_registration_while_its_claim_is_open() {
        let router = router().await;
        let registrar = staff(230).await;
        let (org, claim) = register_by(&router, &registrar, 231, 230).await;

        let response = correct(&router, &registrar, &org, 231, correction()).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = json_body(response).await;
        assert_eq!(body["organization_id"], json!(org));
        assert_ne!(body["founding_claim_id"], json!(claim));
        let again = correct(&router, &registrar, &org, 231, correction()).await;
        assert_eq!(json_body(again).await, body);
        let mut other = correction();
        other["tpin"] = json!("3004005006");
        let conflict = correct(&router, &registrar, &org, 231, other).await;
        assert_eq!(
            refusal(conflict, StatusCode::CONFLICT).await,
            "idempotency_conflict"
        );

        let owner = user(231).await;
        let mine = json_body(
            send(
                &router,
                "GET",
                "/v1/me/founding-claims",
                Some(&owner.bearer),
                None,
            )
            .await,
        )
        .await;
        let listed = &mine["founding_claims"][0];
        assert_eq!(listed["legal_name"], "Mansa General Dealers Ltd");
        assert_eq!(listed["product"], "restaurant");
        assert_eq!(listed["tpin"], "2003004005");

        for (n, body, code) in [
            (
                232,
                json!({ "legal_name": " ", "tpin": "2003004005" }),
                "legal_name_required",
            ),
            (
                233,
                json!({ "legal_name": "Mansa", "tpin": "12" }),
                "invalid_tpin",
            ),
            (
                234,
                json!({ "legal_name": "Mansa", "tpin": "2003004005", "product": "bar" }),
                "invalid_product",
            ),
            (235, json!({ "legal_name": "Mansa" }), "invalid_request"),
        ] {
            let response = correct(&router, &registrar, &org, n, body).await;
            assert_eq!(refusal(response, StatusCode::BAD_REQUEST).await, code);
        }
    }

    #[tokio::test]
    async fn usr_01_an_accepted_registration_is_409_already_founded() {
        let router = router().await;
        let registrar = staff(240).await;
        let (org, claim) = register_by(&router, &registrar, 241, 240).await;
        let owner = user(241).await;
        let uri = format!("/v1/founding-claims/{claim}/accept");
        let accepted = send(&router, "POST", &uri, Some(&owner.bearer), Some(&key(241))).await;
        assert_eq!(accepted.status(), StatusCode::OK);

        let response = correct(&router, &registrar, &org, 242, correction()).await;
        assert_eq!(
            refusal(response, StatusCode::CONFLICT).await,
            "already_founded"
        );
        let response = issue(&router, &registrar, &org, 243, 243).await;
        assert_eq!(
            refusal(response, StatusCode::CONFLICT).await,
            "already_founded"
        );
    }

    #[tokio::test]
    async fn usr_01_without_register_business_the_staff_routes_are_403_not_permitted() {
        let router = router().await;
        let (org, claim) = register(&router, 250, 251, 250).await;
        // The owner themselves holds no grant either.
        let owner = user(251).await;
        for response in [
            cancel(&router, &owner, &claim, 251).await,
            issue(&router, &owner, &org, 252, 252).await,
            correct(&router, &owner, &org, 253, correction()).await,
        ] {
            assert_eq!(
                refusal(response, StatusCode::FORBIDDEN).await,
                "not_permitted"
            );
        }
    }

    #[tokio::test]
    async fn an_unknown_or_malformed_id_is_404_for_staff() {
        let router = router().await;
        let registrar = staff(260).await;
        let unknown = Uuid::now_v7().to_string();
        let response = cancel(&router, &registrar, &unknown, 261).await;
        assert_eq!(
            refusal(response, StatusCode::NOT_FOUND).await,
            "claim_not_found"
        );
        let response = cancel(&router, &registrar, "not-a-uuid", 262).await;
        assert_eq!(
            refusal(response, StatusCode::NOT_FOUND).await,
            "claim_not_found"
        );
        for org in [unknown.as_str(), "not-a-uuid"] {
            let response = issue(&router, &registrar, org, 263, 263).await;
            assert_eq!(
                refusal(response, StatusCode::NOT_FOUND).await,
                "organization_not_found",
                "{org}"
            );
            let response = correct(&router, &registrar, org, 264, correction()).await;
            assert_eq!(
                refusal(response, StatusCode::NOT_FOUND).await,
                "organization_not_found",
                "{org}"
            );
        }
    }

    #[tokio::test]
    async fn the_staff_routes_need_a_key() {
        let router = router().await;
        let registrar = staff(270).await;
        let (org, claim) = register_by(&router, &registrar, 271, 270).await;
        for (method, uri, body) in [
            (
                "POST",
                format!("/v1/founding-claims/{claim}/cancel"),
                json!({ "reason": "wrong number" }),
            ),
            (
                "POST",
                format!("/v1/organizations/{org}/founding-claims"),
                json!({ "owner_phone": testing::seeded_phone(272) }),
            ),
            (
                "PATCH",
                format!("/v1/organizations/{org}/registration"),
                correction(),
            ),
        ] {
            let response = send_json(&router, method, &uri, &registrar, None, body).await;
            assert_eq!(
                refusal(response, StatusCode::BAD_REQUEST).await,
                "invalid_idempotency_key",
                "{method} {uri}"
            );
        }
    }

    // Staff read registrations (USR-01, slice R3; decided by Mwapsam 28 Dec
    // 2026: a staff tool lists the businesses and whether the owner accepted).
    // Every test here shares one database, so each finds its own rows by a
    // name no other test uses.

    async fn register_named(
        router: &Router,
        registrar: &SeededUser,
        legal_name: &str,
        owner_n: u32,
        key_n: u32,
    ) -> (String, String) {
        let body = json!({
            "legal_name": legal_name,
            "trading_name": format!("{legal_name} Shop"),
            "owner_phone": testing::seeded_phone(owner_n),
            "tpin": "3004005006",
        });
        let response = create(router, registrar, &key(key_n), body).await;
        assert_eq!(response.status(), StatusCode::CREATED);
        let body = json_body(response).await;
        (
            body["organization_id"].as_str().unwrap().to_owned(),
            body["founding_claim_id"].as_str().unwrap().to_owned(),
        )
    }

    async fn read(router: &Router, user: &SeededUser, uri: &str) -> Response<Body> {
        send(router, "GET", uri, Some(&user.bearer), None).await
    }

    #[tokio::test]
    async fn usr_01_staff_list_registered_businesses_with_where_each_claim_stands() {
        let router = router().await;
        let registrar = staff(400).await;
        let (first, first_claim) =
            register_named(&router, &registrar, "Lukasa Wholesale", 401, 400).await;
        let (second, second_claim) =
            register_named(&router, &registrar, "Lukasa Wholesale Two", 402, 401).await;

        let response = read(&router, &registrar, "/v1/organizations?q=lukasa").await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = json_body(response).await;
        let listed = body["organizations"].as_array().unwrap();
        assert_eq!(listed.len(), 2, "{body}");
        assert_eq!(body["next_cursor"], Value::Null);
        // Newest first.
        assert_eq!(listed[0]["organization_id"], json!(second));
        assert_eq!(listed[1]["organization_id"], json!(first));
        let one = &listed[1];
        assert_eq!(one["legal_name"], "Lukasa Wholesale");
        assert_eq!(one["trading_name"], "Lukasa Wholesale Shop");
        assert_eq!(one["tpin"], "3004005006");
        assert_eq!(one["product"], "retail");
        assert_eq!(one["status"], "active");
        assert!(one["created_at"].as_str().unwrap().ends_with('Z'), "{one}");
        let claim = &one["founding_claim"];
        assert_eq!(claim["founding_claim_id"], json!(first_claim));
        assert_eq!(claim["status"], "pending");
        assert_eq!(claim["owner_phone"], json!(testing::seeded_phone(401)));
        assert!(
            claim["expires_at"].as_str().unwrap().ends_with('Z'),
            "{claim}"
        );
        assert_eq!(claim["ended_at"], Value::Null);
        assert_eq!(claim["end_reason"], Value::Null);

        // Cancelled by staff, and accepted by its owner.
        assert_eq!(
            cancel(&router, &registrar, &first_claim, 402)
                .await
                .status(),
            StatusCode::OK
        );
        let owner = user(402).await;
        let uri = format!("/v1/founding-claims/{second_claim}/accept");
        assert_eq!(
            send(&router, "POST", &uri, Some(&owner.bearer), Some(&key(403)))
                .await
                .status(),
            StatusCode::OK
        );
        let body = json_body(read(&router, &registrar, "/v1/organizations?q=LUKASA").await).await;
        let listed = body["organizations"].as_array().unwrap();
        assert_eq!(listed[0]["founding_claim"]["status"], "accepted");
        assert!(
            listed[0]["founding_claim"]["ended_at"].is_string(),
            "{body}"
        );
        assert_eq!(listed[1]["founding_claim"]["status"], "cancelled");
        assert_eq!(
            listed[1]["founding_claim"]["end_reason"],
            "sent to the wrong number"
        );
    }

    #[tokio::test]
    async fn usr_01_a_claim_past_its_expiry_is_listed_as_expired() {
        let router = router().await;
        let registrar = staff(410).await;
        let (org, claim) = register_named(&router, &registrar, "Chipata Hardware", 411, 410).await;
        // The claim's dates never change in the application, so the test
        // moves them back with triggers off for this session only.
        let mut db = superuser().await;
        sqlx::query("SET session_replication_role = replica")
            .execute(&mut db)
            .await
            .unwrap();
        sqlx::query(
            "UPDATE shared.founding_claims SET created_at = now() - interval '31 days', \
             expires_at = now() - interval '1 day' WHERE id = $1::uuid",
        )
        .bind(&claim)
        .execute(&mut db)
        .await
        .unwrap();

        let body = json_body(
            read(
                &router,
                &registrar,
                "/v1/organizations?q=chipata%20hardware",
            )
            .await,
        )
        .await;
        assert_eq!(body["organizations"][0]["organization_id"], json!(org));
        assert_eq!(
            body["organizations"][0]["founding_claim"]["status"],
            "expired"
        );
    }

    #[tokio::test]
    async fn usr_01_the_list_finds_a_business_by_name_or_tpin_and_pages_by_cursor() {
        let router = router().await;
        let registrar = staff(420).await;
        let mut made = Vec::new();
        for (n, name) in ["Mongu Fresh A", "Mongu Fresh B", "Mongu Fresh C"]
            .iter()
            .enumerate()
        {
            let n = u32::try_from(n).unwrap();
            made.push(
                register_named(&router, &registrar, name, 421 + n, 420 + n)
                    .await
                    .0,
            );
        }
        // Found by the trading name too.
        let first = json_body(
            read(
                &router,
                &registrar,
                "/v1/organizations?q=mongu%20fresh&limit=2",
            )
            .await,
        )
        .await;
        let page: Vec<&Value> = first["organizations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| &o["organization_id"])
            .collect();
        assert_eq!(page, [&json!(made[2]), &json!(made[1])], "{first}");
        let cursor = first["next_cursor"].as_str().unwrap();
        let second = json_body(
            read(
                &router,
                &registrar,
                &format!("/v1/organizations?q=mongu%20fresh&limit=2&cursor={cursor}"),
            )
            .await,
        )
        .await;
        assert_eq!(
            second["organizations"][0]["organization_id"],
            json!(made[0])
        );
        assert_eq!(second["organizations"].as_array().unwrap().len(), 1);
        assert_eq!(second["next_cursor"], Value::Null);

        let by_tpin = json_body(
            read(
                &router,
                &registrar,
                "/v1/organizations?q=3004005006&limit=100",
            )
            .await,
        )
        .await;
        let ids: Vec<&Value> = by_tpin["organizations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| &o["organization_id"])
            .collect();
        assert!(made.iter().all(|m| ids.contains(&&json!(m))), "{by_tpin}");

        let long = "x".repeat(101);
        for query in [
            "limit=0",
            "limit=101",
            "cursor=x",
            "other=1",
            &format!("q={long}"),
        ] {
            let response = read(&router, &registrar, &format!("/v1/organizations?{query}")).await;
            assert_eq!(
                refusal(response, StatusCode::BAD_REQUEST).await,
                "invalid_request",
                "{query}"
            );
        }
    }

    #[tokio::test]
    async fn usr_01_staff_see_one_business_with_every_claim_it_has_had() {
        let router = router().await;
        let registrar = staff(430).await;
        let (org, old) = register_named(&router, &registrar, "Kasama Pharmacy", 431, 430).await;
        assert_eq!(
            cancel(&router, &registrar, &old, 431).await.status(),
            StatusCode::OK
        );
        let reissued = json_body(issue(&router, &registrar, &org, 432, 432).await).await;

        let response = read(&router, &registrar, &format!("/v1/organizations/{org}")).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = json_body(response).await;
        assert_eq!(body["organization_id"], json!(org));
        assert_eq!(body["legal_name"], "Kasama Pharmacy");
        assert_eq!(
            body["founding_claim"]["founding_claim_id"],
            reissued["founding_claim_id"]
        );
        assert_eq!(
            body["founding_claim"]["owner_phone"],
            json!(testing::seeded_phone(432))
        );
        let claims = body["founding_claims"].as_array().unwrap();
        assert_eq!(claims.len(), 2, "{body}");
        assert_eq!(
            claims[0]["founding_claim_id"],
            reissued["founding_claim_id"]
        );
        assert_eq!(claims[1]["founding_claim_id"], json!(old));
        assert_eq!(claims[1]["status"], "cancelled");
        assert_eq!(claims[1]["end_reason"], "sent to the wrong number");

        for id in [Uuid::now_v7().to_string(), "not-a-uuid".to_owned()] {
            let response = read(&router, &registrar, &format!("/v1/organizations/{id}")).await;
            assert_eq!(
                refusal(response, StatusCode::NOT_FOUND).await,
                "organization_not_found",
                "{id}"
            );
        }
    }

    #[tokio::test]
    async fn usr_01_only_staff_holding_register_business_read_registrations() {
        let router = router().await;
        let (org, claim) = register(&router, 440, 441, 440).await;
        // The owner, even once they have accepted, holds no grant.
        let owner = user(441).await;
        let uri = format!("/v1/founding-claims/{claim}/accept");
        assert_eq!(
            send(&router, "POST", &uri, Some(&owner.bearer), Some(&key(441)))
                .await
                .status(),
            StatusCode::OK
        );
        let stranger = user(442).await;
        for who in [&owner, &stranger] {
            for uri in [
                "/v1/organizations".to_owned(),
                format!("/v1/organizations/{org}"),
            ] {
                let response = read(&router, who, &uri).await;
                assert_eq!(
                    refusal(response, StatusCode::FORBIDDEN).await,
                    "not_permitted",
                    "{uri}"
                );
            }
        }
        for uri in [
            "/v1/organizations".to_owned(),
            format!("/v1/organizations/{org}"),
        ] {
            let response = send(&router, "GET", &uri, None, None).await;
            assert_eq!(
                refusal(response, StatusCode::UNAUTHORIZED).await,
                "unauthenticated",
                "{uri}"
            );
        }
    }

    // The first branch's phone and address (slice 2d) -----------------------

    async fn first_branch(org: &str) -> (Option<String>, Option<String>) {
        sqlx::query_as(
            "SELECT phone, address FROM shared.branches \
             WHERE organization_id = $1::uuid AND is_default",
        )
        .bind(org)
        .fetch_one(&mut superuser().await)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn slice_2d_staff_record_the_first_branchs_contact_details_and_the_owner_sees_them() {
        let router = router().await;
        let registrar = staff(950).await;
        let owner = user(951).await;
        let body = json!({
            "legal_name": "Kabwe Traders Ltd",
            "owner_phone": testing::seeded_phone(951),
            "branch_phone": "0215 123456",
            "branch_address": " Plot 9, Independence Avenue ",
        });
        let response = create(&router, &registrar, &key(950), body).await;
        assert_eq!(response.status(), StatusCode::CREATED);
        let org = json_body(response).await["organization_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let (phone, address) = ("+260215123456", "Plot 9, Independence Avenue");
        assert_eq!(
            first_branch(&org).await,
            (Some(phone.into()), Some(address.into()))
        );
        let mine = || async {
            json_body(read(&router, &owner, "/v1/me/founding-claims").await).await
                ["founding_claims"][0]
                .clone()
        };
        let claim = mine().await;
        assert_eq!(claim["branch_phone"], phone);
        assert_eq!(claim["branch_address"], address);

        // A correction that doesn't name them keeps them; one that does
        // replaces or clears them, on the branch and on the new claim.
        let response = correct(&router, &registrar, &org, 951, correction()).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(mine().await["branch_phone"], phone);
        let mut body = correction();
        body["branch_phone"] = Value::Null;
        body["branch_address"] = json!("Plot 10");
        let response = correct(&router, &registrar, &org, 952, body).await;
        assert_eq!(response.status(), StatusCode::OK);
        let claim = mine().await;
        assert_eq!(claim["branch_phone"], Value::Null);
        assert_eq!(claim["branch_address"], "Plot 10");
        assert_eq!(first_branch(&org).await, (None, Some("Plot 10".into())));

        // A claim issued again carries them too.
        let id = claim["founding_claim_id"].as_str().unwrap();
        let response = cancel(&router, &registrar, id, 953).await;
        assert_eq!(response.status(), StatusCode::OK);
        let response = issue(&router, &registrar, &org, 951, 954).await;
        assert_eq!(response.status(), StatusCode::CREATED);
        assert_eq!(mine().await["branch_address"], "Plot 10");
    }

    #[tokio::test]
    async fn slice_2d_the_contact_details_are_optional_and_checked() {
        let router = router().await;
        let registrar = staff(955).await;
        let org = json_body(create(&router, &registrar, &key(955), kabwe()).await).await;
        assert_eq!(
            first_branch(org["organization_id"].as_str().unwrap()).await,
            (None, None)
        );
        for (n, (field, value, code)) in (956..).zip([
            ("branch_phone", json!("0971"), "invalid_phone"),
            ("branch_address", json!(" "), "branch_address_required"),
            (
                "branch_address",
                json!("x".repeat(201)),
                "branch_address_too_long",
            ),
        ]) {
            let mut body = kabwe();
            body[field] = value;
            let response = create(&router, &registrar, &key(n), body).await;
            assert_eq!(refusal(response, StatusCode::BAD_REQUEST).await, code);
        }
    }
}
