//! `POST /v1/tax-rates` and `GET /v1/tax-rates`: an organization's sales tax
//! rate (04 §8.4; V23, decided by Mwapsam 25 Dec 2026).
//!
//! Setting a rate needs `tax.manage` (Owner only); reading it and its history
//! needs `tax.read` (Owner, Manager, Finance). Prices include tax; the rate is
//! one percentage, written as text so no float is involved. A sale takes the
//! rate in force when it is created. The organization comes from the session
//! (R-01).

use axum::{
    Json, Router,
    extract::{
        DefaultBodyLimit, Query, State,
        rejection::{JsonRejection, QueryRejection},
    },
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
};
use scanpay_retail::{
    db,
    domain::tax::{TaxRate, parse_instant},
};
use scanpay_tx::{CommandError, Completed, Outcome};
use serde::Deserialize;
use tracing::{error, info};
use uuid::Uuid;

use crate::{
    bearer::idempotency_key,
    caller::{Api, signed_in},
    error::{self, invalid_request, refuse, request_id, unauthenticated},
};

/// A rate and a start time; anything larger is refused before parsing.
const BODY_LIMIT: usize = 4 * 1024;
const PAGE_DEFAULT: u16 = 50;
const PAGE_MAX: u16 = 100;

pub fn routes(api: Api) -> Router {
    Router::new()
        .route("/v1/tax-rates", get(list).post(create))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .with_state(api)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateBody {
    /// A percentage as text: `16`, `16.5`, `7.25`.
    rate_percent: String,
    /// A whole UTC instant, `2027-01-01T00:00:00Z`; none starts it now.
    effective_from: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListQuery {
    cursor: Option<Uuid>,
    limit: Option<u16>,
}

/// The member-authorization refusals (05 TX-5), all 403.
fn not_allowed(headers: &HeaderMap, code: &'static str) -> Response {
    let message = match code {
        "organization_not_selected" => "select an organization first",
        "membership_inactive" => "your membership here is not active",
        "organization_inactive" => "this organization is not active",
        "step_up_required" => "confirm it's you, then try again",
        _ => "your role can't do that",
    };
    refuse(headers, StatusCode::FORBIDDEN, code, message)
}

fn organization_of(signed_in: &scanpay_tx::SignedIn) -> String {
    signed_in
        .organization()
        .map(|o| o.organization_id().to_string())
        .unwrap_or_default()
}

fn respond(
    headers: &HeaderMap,
    organization_id: &str,
    result: Result<Completed, CommandError>,
) -> Response {
    let command = "create_tax_rate";
    match result {
        Ok(Completed {
            outcome: Outcome::Succeeded(result),
            replayed,
        }) => {
            info!(
                command_key = command,
                aggregate_id = result["tax_rate_id"].as_str().unwrap_or_default(),
                organization_id,
                outcome = "succeeded",
                replayed,
            );
            (StatusCode::CREATED, Json(result)).into_response()
        }
        Ok(Completed {
            outcome: Outcome::Refused(code),
            ..
        }) => {
            info!(command_key = command, organization_id, refusal = code);
            match code.as_str() {
                "effective_from_in_past" => refuse(
                    headers,
                    StatusCode::CONFLICT,
                    "effective_from_in_past",
                    "a rate can't start in the past; leave the start out to start now",
                ),
                _ => {
                    error!(command_key = command, "unexpected stored refusal");
                    refuse(
                        headers,
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "internal_error",
                        "something went wrong; try again",
                    )
                }
            }
        }
        Err(CommandError::Unauthenticated) => unauthenticated(headers),
        Err(CommandError::Refused(code)) => {
            info!(command_key = command, organization_id, refusal = code);
            not_allowed(headers, code)
        }
        Err(CommandError::IdempotencyConflict) => {
            info!(
                command_key = command,
                organization_id,
                refusal = "idempotency_conflict"
            );
            refuse(
                headers,
                StatusCode::CONFLICT,
                "idempotency_conflict",
                "this Idempotency-Key was used for a different request",
            )
        }
        Err(CommandError::Database(err)) => error::internal(headers, &err, command),
    }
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
        return refuse(
            &headers,
            StatusCode::BAD_REQUEST,
            "invalid_idempotency_key",
            "send an Idempotency-Key header: a lower-case UUID",
        );
    };
    let Ok(Json(body)) = body else {
        return invalid_request(&headers);
    };
    let rate = match TaxRate::parse_percent(&body.rate_percent) {
        Ok(rate) => rate,
        Err(err) => {
            return refuse(
                &headers,
                StatusCode::BAD_REQUEST,
                err.code(),
                &err.to_string(),
            );
        }
    };
    let effective_from = match body
        .effective_from
        .as_deref()
        .map(parse_instant)
        .transpose()
    {
        Ok(effective_from) => effective_from,
        Err(err) => {
            return refuse(
                &headers,
                StatusCode::BAD_REQUEST,
                err.code(),
                &err.to_string(),
            );
        }
    };
    let result = db::create_tax_rate(
        &pool,
        &signed_in,
        key,
        request_id(&headers),
        rate,
        effective_from,
    )
    .await;
    respond(&headers, &organization_of(&signed_in), result)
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
    match db::list_tax_rates(&pool, &signed_in, query.cursor, limit).await {
        Ok(page) => (StatusCode::OK, Json(page)).into_response(),
        Err(CommandError::Refused(code)) => not_allowed(&headers, code),
        Err(CommandError::Database(err)) => error::internal(&headers, &err, "list_tax_rates"),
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
    use scanpay_types::OrganizationId;
    use serde_json::{Value, json};
    use sqlx::postgres::PgConnectOptions;
    use tokio::sync::OnceCell;
    use tower::ServiceExt;

    static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

    async fn options() -> PgConnectOptions {
        PREPARED
            .get_or_init(|| testing::database("scanpay_api_tax_test"))
            .await
            .clone()
    }

    async fn router() -> Router {
        crate::app(super::routes(crate::caller::Api::for_tests(
            testing::app_pool(&options().await, 2).await,
        )))
    }

    async fn user(n: u32) -> SeededUser {
        testing::seed_user(&options().await, n).await
    }

    /// An organization founded by user `n`, with an Owner, a Manager, a
    /// Finance member, a Cashier and a Viewer, each with a bearer.
    struct Org {
        owner: String,
        manager: String,
        finance: String,
        cashier: String,
        viewer: String,
    }

    async fn organization(n: u32) -> (OrganizationId, Org) {
        let options = options().await;
        let owner = user(n).await;
        let org = testing::seed_organization(&options, owner.user_id, "active").await;
        let mut bearers = vec![testing::seed_bound_bearer(&options, &owner, org).await];
        for (offset, role) in [
            (1, "manager"),
            (2, "finance"),
            (3, "cashier"),
            (4, "viewer"),
        ] {
            let who = user(n + offset).await;
            testing::seed_member(&options, org, who.user_id, role, "active").await;
            bearers.push(testing::seed_bound_bearer(&options, &who, org).await);
        }
        let mut bearers = bearers.into_iter();
        (
            org,
            Org {
                owner: bearers.next().unwrap(),
                manager: bearers.next().unwrap(),
                finance: bearers.next().unwrap(),
                cashier: bearers.next().unwrap(),
                viewer: bearers.next().unwrap(),
            },
        )
    }

    fn key(n: u32) -> String {
        format!("0193b3a0-0000-7000-8000-{n:012}")
    }

    async fn send(
        router: &Router,
        method: &str,
        uri: &str,
        authorization: Option<&str>,
        key: Option<&str>,
        body: &str,
    ) -> Response<Body> {
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json")
            .header("x-request-id", "req-tax");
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

    async fn set(router: &Router, bearer: &str, n: u32, body: Value) -> Response<Body> {
        send(
            router,
            "POST",
            "/v1/tax-rates",
            Some(bearer),
            Some(&key(n)),
            &body.to_string(),
        )
        .await
    }

    async fn list(router: &Router, bearer: Option<&str>, query: &str) -> Response<Body> {
        send(
            router,
            "GET",
            &format!("/v1/tax-rates{query}"),
            bearer,
            None,
            "",
        )
        .await
    }

    async fn json_body(response: Response<Body>) -> Value {
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    }

    async fn refusal(response: Response<Body>, status: StatusCode) -> String {
        assert_eq!(response.status(), status);
        let body = json_body(response).await;
        assert_eq!(body["request_id"], "req-tax", "{body}");
        assert!(body["message"].is_string(), "{body}");
        body["code"].as_str().unwrap().to_owned()
    }

    #[tokio::test]
    async fn v23_the_owner_sets_a_rate_and_it_is_listed_as_in_force() {
        let router = router().await;
        let (_, org) = organization(9_000).await;
        let empty = list(&router, Some(&org.owner), "").await;
        assert_eq!(empty.status(), StatusCode::OK);
        let empty = json_body(empty).await;
        assert_eq!(empty["current"], Value::Null);
        assert_eq!(empty["rates"], json!([]));

        let response = set(&router, &org.owner, 1, json!({ "rate_percent": "16" })).await;
        assert_eq!(response.status(), StatusCode::CREATED);
        let made = json_body(response).await;
        assert_eq!(made["rate_percent"], "16.00");
        assert!(made["tax_rate_id"].is_string());

        let page = json_body(list(&router, Some(&org.owner), "").await).await;
        assert_eq!(page["current"]["rate_percent"], "16.00");
        assert_eq!(page["rates"].as_array().unwrap().len(), 1);
        assert_eq!(page["next_cursor"], Value::Null);

        let later = set(
            &router,
            &org.owner,
            2,
            json!({ "rate_percent": "20.5", "effective_from": "2099-01-01T00:00:00Z" }),
        )
        .await;
        assert_eq!(later.status(), StatusCode::CREATED);
        let page = json_body(list(&router, Some(&org.owner), "").await).await;
        assert_eq!(
            page["current"]["rate_percent"], "16.00",
            "20.50 hasn't started"
        );
        assert_eq!(page["rates"][0]["rate_percent"], "20.50", "newest first");
    }

    #[tokio::test]
    async fn v23_a_retry_replays_and_the_same_key_with_another_body_conflicts() {
        let router = router().await;
        let (_, org) = organization(9_010).await;
        let body = json!({ "rate_percent": "16" });
        let first = json_body(set(&router, &org.owner, 1, body.clone()).await).await;
        let again = set(&router, &org.owner, 1, body).await;
        assert_eq!(again.status(), StatusCode::CREATED);
        assert_eq!(json_body(again).await, first);
        let other = set(&router, &org.owner, 1, json!({ "rate_percent": "17" })).await;
        assert_eq!(
            refusal(other, StatusCode::CONFLICT).await,
            "idempotency_conflict"
        );
        let page = json_body(list(&router, Some(&org.owner), "").await).await;
        assert_eq!(page["rates"].as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn v23_a_bad_rate_or_start_is_refused_before_anything_is_stored() {
        let router = router().await;
        let (_, org) = organization(9_020).await;
        for (n, body, code) in [
            (1, json!({ "rate_percent": "16%" }), "rate_invalid"),
            (2, json!({ "rate_percent": "abc" }), "rate_invalid"),
            (3, json!({ "rate_percent": "100.01" }), "rate_invalid"),
            // Three digits a 16-bit sum would wrap into a small rate.
            (21, json!({ "rate_percent": "656" }), "rate_invalid"),
            (22, json!({ "rate_percent": "670" }), "rate_invalid"),
            (23, json!({ "rate_percent": "999" }), "rate_invalid"),
            (4, json!({ "rate_percent": "-1" }), "rate_invalid"),
            (5, json!({ "rate_percent": "" }), "rate_invalid"),
            (
                6,
                json!({ "rate_percent": "16", "effective_from": "next week" }),
                "effective_from_invalid",
            ),
            (
                7,
                json!({ "rate_percent": "16", "effective_from": "2027-02-30T00:00:00Z" }),
                "effective_from_invalid",
            ),
            (8, json!({ "rate_percent": 16 }), "invalid_request"),
            (9, json!({}), "invalid_request"),
            (
                10,
                json!({ "rate_percent": "16", "extra": 1 }),
                "invalid_request",
            ),
        ] {
            let response = set(&router, &org.owner, n, body).await;
            assert_eq!(
                refusal(response, StatusCode::BAD_REQUEST).await,
                code,
                "{n}"
            );
        }
        let past = set(
            &router,
            &org.owner,
            11,
            json!({ "rate_percent": "16", "effective_from": "2020-01-01T00:00:00Z" }),
        )
        .await;
        assert_eq!(
            refusal(past, StatusCode::CONFLICT).await,
            "effective_from_in_past"
        );
        let no_key = send(
            &router,
            "POST",
            "/v1/tax-rates",
            Some(&org.owner),
            None,
            &json!({ "rate_percent": "16" }).to_string(),
        )
        .await;
        assert_eq!(
            refusal(no_key, StatusCode::BAD_REQUEST).await,
            "invalid_idempotency_key"
        );
        let page = json_body(list(&router, Some(&org.owner), "").await).await;
        assert_eq!(page["rates"], json!([]), "none of them was stored");
    }

    #[tokio::test]
    async fn dec31_only_the_owner_sets_a_rate_and_three_roles_read_it() {
        let router = router().await;
        let (_, org) = organization(9_030).await;
        for (n, bearer) in [
            (1, &org.manager),
            (2, &org.finance),
            (3, &org.cashier),
            (4, &org.viewer),
        ] {
            let response = set(&router, bearer, n, json!({ "rate_percent": "16" })).await;
            assert_eq!(
                refusal(response, StatusCode::FORBIDDEN).await,
                "not_permitted",
                "{n}"
            );
        }
        for bearer in [&org.owner, &org.manager, &org.finance] {
            assert_eq!(
                list(&router, Some(bearer), "").await.status(),
                StatusCode::OK
            );
        }
        for bearer in [&org.cashier, &org.viewer] {
            let response = list(&router, Some(bearer), "").await;
            assert_eq!(
                refusal(response, StatusCode::FORBIDDEN).await,
                "not_permitted"
            );
        }
        let anonymous = list(&router, None, "").await;
        assert_eq!(
            refusal(anonymous, StatusCode::UNAUTHORIZED).await,
            "unauthenticated"
        );
    }

    #[tokio::test]
    async fn r8_another_organization_sees_none_of_the_rates() {
        let router = router().await;
        let (_, one) = organization(9_040).await;
        let (_, two) = organization(9_050).await;
        set(&router, &one.owner, 1, json!({ "rate_percent": "16" })).await;
        let theirs = json_body(list(&router, Some(&two.owner), "").await).await;
        assert_eq!(theirs["current"], Value::Null);
        assert_eq!(theirs["rates"], json!([]));
    }

    #[tokio::test]
    async fn v23_the_list_pages_by_cursor_and_refuses_a_bad_page() {
        let router = router().await;
        let (_, org) = organization(9_060).await;
        for n in 1..=3 {
            set(
                &router,
                &org.owner,
                n,
                json!({ "rate_percent": format!("{n}") }),
            )
            .await;
        }
        let first = json_body(list(&router, Some(&org.owner), "?limit=2").await).await;
        assert_eq!(first["rates"].as_array().unwrap().len(), 2);
        let cursor = first["next_cursor"].as_str().unwrap().to_owned();
        let rest = json_body(
            list(
                &router,
                Some(&org.owner),
                &format!("?limit=2&cursor={cursor}"),
            )
            .await,
        )
        .await;
        assert_eq!(rest["rates"].as_array().unwrap().len(), 1);
        assert_eq!(rest["rates"][0]["rate_percent"], "1.00");
        assert_eq!(rest["next_cursor"], Value::Null);
        for query in ["?limit=0", "?limit=101", "?cursor=nope", "?other=1"] {
            let response = list(&router, Some(&org.owner), query).await;
            assert_eq!(
                refusal(response, StatusCode::BAD_REQUEST).await,
                "invalid_request",
                "{query}"
            );
        }
    }
}
