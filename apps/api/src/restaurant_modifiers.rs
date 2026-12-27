//! `/v1/restaurant/modifiers`: the organization's Restaurant modifiers (04
//! §8.4; V5, decided by Mwapsam 26 Dec 2026; the modifier rules chosen the
//! same day).
//!
//! Adding and retiring need `catalogue.manage` (Owner and Manager); reading
//! needs `catalogue.read` (every role) with a member's token, or a till's
//! cashier token, so the till can offer them. An organization that doesn't
//! run Restaurant is refused `product_not_enabled` on every route (POS-26).
//! The handler authenticates, then parses, then calls retail. Names and
//! amounts are never logged.

use axum::{
    Json, Router,
    extract::{
        DefaultBodyLimit, Path, Query, State,
        rejection::{JsonRejection, PathRejection, QueryRejection},
    },
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use scanpay_retail::{
    db::{self, ProductReader},
    domain::restaurant_modifier::{ModifierName, price_change},
};
use scanpay_tx::{CommandError, Completed, Outcome};
use serde::Deserialize;
use tracing::{error, info};
use uuid::Uuid;

use crate::{
    bearer::idempotency_key,
    caller::{Api, Reader, reader, signed_in},
    error::{self, invalid_request, refuse, request_id, unauthenticated},
};

/// A name, a price change or a version; anything larger is refused before
/// parsing.
const BODY_LIMIT: usize = 4 * 1024;

pub fn routes(api: Api) -> Router {
    Router::new()
        .route("/v1/restaurant/modifiers", get(list).post(create))
        .route("/v1/restaurant/modifiers/{id}/retire", post(retire))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .with_state(api)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateBody {
    name: String,
    price_change_minor: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RetireBody {
    version: i32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListQuery {
    active: Option<bool>,
}

fn refusal(headers: &HeaderMap, code: &str) -> Response {
    let (status, message) = match code {
        "organization_not_selected" => (StatusCode::FORBIDDEN, "select an organization first"),
        "membership_inactive" => (StatusCode::FORBIDDEN, "your membership here is not active"),
        "organization_inactive" => (StatusCode::FORBIDDEN, "this organization is not active"),
        "not_permitted" => (StatusCode::FORBIDDEN, "your role can't do that"),
        "product_not_enabled" => (
            StatusCode::FORBIDDEN,
            "this organization doesn't run Restaurant",
        ),
        "session_not_active" => (
            StatusCode::UNAUTHORIZED,
            "this cashier session has ended; sign in at the till again",
        ),
        "device_not_bound" => (
            StatusCode::FORBIDDEN,
            "this device isn't enrolled in this organization",
        ),
        "device_revoked" => (StatusCode::FORBIDDEN, "this device has been revoked"),
        "modifier_name_taken" => (
            StatusCode::CONFLICT,
            "an active modifier already uses this name",
        ),
        "modifier_retired" => (StatusCode::CONFLICT, "this modifier is already retired"),
        "version_conflict" => (
            StatusCode::CONFLICT,
            "this modifier changed; read it again and retry",
        ),
        "modifier_not_found" => (StatusCode::NOT_FOUND, "no such modifier here"),
        "idempotency_conflict" => (
            StatusCode::CONFLICT,
            "this Idempotency-Key was used for a different request",
        ),
        _ => {
            error!(code, "unexpected modifier refusal");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "something went wrong; try again",
            )
        }
    };
    refuse(headers, status, code, message)
}

fn missing_key(headers: &HeaderMap) -> Response {
    refuse(
        headers,
        StatusCode::BAD_REQUEST,
        "invalid_idempotency_key",
        "send an Idempotency-Key header: a lower-case UUID",
    )
}

/// A command's result as a response, logged by command and outcome only.
fn respond(
    headers: &HeaderMap,
    command_key: &'static str,
    success: StatusCode,
    result: Result<Completed, CommandError>,
) -> Response {
    match result {
        Ok(Completed {
            outcome: Outcome::Succeeded(result),
            replayed,
        }) => {
            info!(
                command_key,
                aggregate_id = result["modifier_id"].as_str().unwrap_or_default(),
                outcome = "succeeded",
                replayed,
            );
            (success, Json(result)).into_response()
        }
        Ok(Completed {
            outcome: Outcome::Refused(code),
            ..
        }) => {
            info!(command_key, refusal = code.as_str());
            refusal(headers, &code)
        }
        Err(CommandError::Refused(code)) => {
            info!(command_key, refusal = code);
            refusal(headers, code)
        }
        Err(CommandError::IdempotencyConflict) => {
            info!(command_key, refusal = "idempotency_conflict");
            refusal(headers, "idempotency_conflict")
        }
        Err(CommandError::Unauthenticated) => unauthenticated(headers),
        Err(CommandError::Database(err)) => error::internal(headers, &err, command_key),
    }
}

fn bad(headers: &HeaderMap, code: &'static str, message: &str) -> Response {
    refuse(headers, StatusCode::BAD_REQUEST, code, message)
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
    let name = match ModifierName::parse(&body.name) {
        Ok(name) => name,
        Err(err) => return bad(&headers, err.code(), &err.to_string()),
    };
    let change = match price_change(body.price_change_minor) {
        Ok(change) => change,
        Err(err) => return bad(&headers, err.code(), &err.to_string()),
    };
    let result =
        db::create_modifier(&pool, &signed_in, key, request_id(&headers), &name, change).await;
    respond(&headers, "create_modifier", StatusCode::CREATED, result)
}

async fn retire(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    id: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<RetireBody>, JsonRejection>,
) -> Response {
    let signed_in = match signed_in(&pool, &limits, &headers).await {
        Ok(signed_in) => signed_in,
        Err(response) => return *response,
    };
    let Some(key) = idempotency_key(&headers) else {
        return missing_key(&headers);
    };
    let Ok(Path(modifier_id)) = id else {
        return refusal(&headers, "modifier_not_found");
    };
    let Ok(Json(body)) = body else {
        return invalid_request(&headers);
    };
    let result = db::retire_modifier(
        &pool,
        &signed_in,
        key,
        request_id(&headers),
        modifier_id,
        body.version,
    )
    .await;
    respond(&headers, "retire_modifier", StatusCode::OK, result)
}

async fn list(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    query: Result<Query<ListQuery>, QueryRejection>,
) -> Response {
    let reader = match reader(&pool, &limits, &headers).await {
        Ok(reader) => reader,
        Err(response) => return *response,
    };
    let Ok(Query(query)) = query else {
        return invalid_request(&headers);
    };
    let reader = match &reader {
        Reader::Member(signed_in) => ProductReader::Member(signed_in),
        Reader::Terminal(cashier) => ProductReader::Terminal(cashier),
    };
    match db::list_modifiers(&pool, reader, query.active.unwrap_or(false)).await {
        Ok(list) => (StatusCode::OK, Json(list)).into_response(),
        Err(CommandError::Refused(code)) => refusal(&headers, code),
        Err(CommandError::Database(err)) => error::internal(&headers, &err, "list_modifiers"),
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
    use scanpay_types::Product;
    use serde_json::{Value, json};
    use sqlx::postgres::PgConnectOptions;
    use tokio::sync::OnceCell;
    use tower::ServiceExt;
    use uuid::Uuid;

    static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

    async fn options() -> PgConnectOptions {
        PREPARED
            .get_or_init(|| testing::database("scanpay_api_restaurant_modifiers_test"))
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

    struct Org {
        owner: String,
        manager: String,
        cashier: String,
        /// The cashier's till session token.
        till: String,
    }

    async fn organization(n: u32, product: Product) -> Org {
        let options = options().await;
        let owner = user(n).await;
        let org = testing::seed_organization(&options, owner.user_id, "active").await;
        testing::seed_product(&options, org, product).await;
        let manager = user(n + 1).await;
        testing::seed_member(&options, org, manager.user_id, "manager", "active").await;
        let cashier = user(n + 2).await;
        testing::seed_member(&options, org, cashier.user_id, "cashier", "active").await;
        let till = testing::seed_till(&options, org).await;
        let device = testing::seed_device(&options, org, till, Uuid::now_v7().as_bytes()).await;
        Org {
            owner: testing::seed_bound_bearer(&options, &owner, org).await,
            manager: testing::seed_bound_bearer(&options, &manager, org).await,
            cashier: testing::seed_bound_bearer(&options, &cashier, org).await,
            till: testing::seed_cashier_session(&options, &cashier, org, device)
                .await
                .bearer,
        }
    }

    fn key() -> String {
        Uuid::now_v7().to_string()
    }

    async fn send(
        router: &Router,
        method: &str,
        uri: &str,
        bearer: Option<&str>,
        key: Option<&str>,
        body: Option<Value>,
    ) -> Response<Body> {
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json")
            .header("x-request-id", "req-modifiers");
        if let Some(bearer) = bearer {
            request = request.header("authorization", bearer);
        }
        if let Some(key) = key {
            request = request.header("idempotency-key", key);
        }
        let body = body.map_or_else(Body::empty, |b| Body::from(b.to_string()));
        router
            .clone()
            .oneshot(request.body(body).unwrap())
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
        assert_eq!(body["request_id"], "req-modifiers", "{body}");
        body["code"].as_str().unwrap().to_owned()
    }

    async fn create(router: &Router, bearer: &str, key: &str, body: Value) -> Response<Body> {
        send(
            router,
            "POST",
            "/v1/restaurant/modifiers",
            Some(bearer),
            Some(key),
            Some(body),
        )
        .await
    }

    async fn retire(router: &Router, bearer: &str, id: &str, version: i64) -> Response<Body> {
        send(
            router,
            "POST",
            &format!("/v1/restaurant/modifiers/{id}/retire"),
            Some(bearer),
            Some(&key()),
            Some(json!({ "version": version })),
        )
        .await
    }

    async fn list(router: &Router, bearer: &str, query: &str) -> Response<Body> {
        send(
            router,
            "GET",
            &format!("/v1/restaurant/modifiers{query}"),
            Some(bearer),
            None,
            None,
        )
        .await
    }

    #[tokio::test]
    async fn v5_an_owner_adds_a_modifier_and_a_retry_returns_it() {
        let router = router().await;
        let org = organization(100, Product::Restaurant).await;
        let same = key();
        let body = json!({ "name": " Extra cheese ", "price_change_minor": 500 });
        let first = create(&router, &org.owner, &same, body.clone()).await;
        assert_eq!(first.status(), StatusCode::CREATED);
        let first = json_body(first).await;
        assert_eq!(first["name"], "Extra cheese");
        assert_eq!(first["price_change_minor"], 500);
        assert_eq!(first["status"], "active");
        let again = create(&router, &org.owner, &same, body).await;
        assert_eq!(again.status(), StatusCode::CREATED);
        assert_eq!(json_body(again).await, first);
        assert_eq!(
            refusal(
                create(
                    &router,
                    &org.owner,
                    &same,
                    json!({ "name": "Gravy", "price_change_minor": 1 })
                )
                .await,
                StatusCode::CONFLICT
            )
            .await,
            "idempotency_conflict"
        );
    }

    #[tokio::test]
    async fn v5_create_refusals() {
        let router = router().await;
        let org = organization(110, Product::Restaurant).await;
        for (body, code) in [
            (
                json!({ "name": "  ", "price_change_minor": 0 }),
                "modifier_name_required",
            ),
            (
                json!({ "name": "x".repeat(61), "price_change_minor": 0 }),
                "modifier_name_too_long",
            ),
            (
                json!({ "name": "No\nonion", "price_change_minor": 0 }),
                "modifier_name_has_control_character",
            ),
            (
                json!({ "name": "Discount", "price_change_minor": -1 }),
                "price_change_invalid",
            ),
            (
                json!({ "name": "Gold", "price_change_minor": 10_000_001 }),
                "price_change_invalid",
            ),
            (json!({ "name": "Gold" }), "invalid_request"),
        ] {
            assert_eq!(
                refusal(
                    create(&router, &org.manager, &key(), body.clone()).await,
                    StatusCode::BAD_REQUEST
                )
                .await,
                code,
                "{body}"
            );
        }
        let created = create(
            &router,
            &org.manager,
            &key(),
            json!({ "name": "No onion", "price_change_minor": 0 }),
        )
        .await;
        assert_eq!(created.status(), StatusCode::CREATED);
        assert_eq!(
            refusal(
                create(
                    &router,
                    &org.owner,
                    &key(),
                    json!({ "name": "NO ONION", "price_change_minor": 0 })
                )
                .await,
                StatusCode::CONFLICT
            )
            .await,
            "modifier_name_taken"
        );
        assert_eq!(
            refusal(
                create(
                    &router,
                    &org.cashier,
                    &key(),
                    json!({ "name": "Gravy", "price_change_minor": 0 })
                )
                .await,
                StatusCode::FORBIDDEN
            )
            .await,
            "not_permitted"
        );
        let missing = send(
            &router,
            "POST",
            "/v1/restaurant/modifiers",
            Some(&org.owner),
            None,
            Some(json!({ "name": "Gravy", "price_change_minor": 0 })),
        )
        .await;
        assert_eq!(
            refusal(missing, StatusCode::BAD_REQUEST).await,
            "invalid_idempotency_key"
        );
        assert_eq!(
            refusal(
                create(
                    &router,
                    "Bearer nope",
                    &key(),
                    json!({ "name": "Gravy", "price_change_minor": 0 })
                )
                .await,
                StatusCode::UNAUTHORIZED
            )
            .await,
            "unauthenticated"
        );
    }

    #[tokio::test]
    async fn v5_a_modifier_is_retired_for_good_and_the_till_lists_the_active_ones() {
        let router = router().await;
        let org = organization(120, Product::Restaurant).await;
        let cheese = json_body(
            create(
                &router,
                &org.owner,
                &key(),
                json!({ "name": "Extra cheese", "price_change_minor": 500 }),
            )
            .await,
        )
        .await;
        let id = cheese["modifier_id"].as_str().unwrap();
        create(
            &router,
            &org.owner,
            &key(),
            json!({ "name": "No onion", "price_change_minor": 0 }),
        )
        .await;

        assert_eq!(
            refusal(
                retire(&router, &org.owner, id, 9).await,
                StatusCode::CONFLICT
            )
            .await,
            "version_conflict"
        );
        let retired = retire(&router, &org.manager, id, 1).await;
        assert_eq!(retired.status(), StatusCode::OK);
        assert_eq!(json_body(retired).await["status"], "retired");
        assert_eq!(
            refusal(
                retire(&router, &org.owner, id, 2).await,
                StatusCode::CONFLICT
            )
            .await,
            "modifier_retired"
        );
        assert_eq!(
            refusal(
                retire(&router, &org.owner, &Uuid::now_v7().to_string(), 1).await,
                StatusCode::NOT_FOUND
            )
            .await,
            "modifier_not_found"
        );
        assert_eq!(
            refusal(
                retire(&router, &org.cashier, id, 2).await,
                StatusCode::FORBIDDEN
            )
            .await,
            "not_permitted"
        );

        let all = list(&router, &org.cashier, "").await;
        assert_eq!(all.status(), StatusCode::OK);
        assert_eq!(
            json_body(all).await["modifiers"].as_array().unwrap().len(),
            2
        );
        let active = list(&router, &org.till, "?active=true").await;
        assert_eq!(active.status(), StatusCode::OK);
        let active = json_body(active).await;
        assert_eq!(active["modifiers"].as_array().unwrap().len(), 1);
        assert_eq!(active["modifiers"][0]["name"], "No onion");
        assert_eq!(
            refusal(
                list(&router, &org.owner, "?active=maybe").await,
                StatusCode::BAD_REQUEST
            )
            .await,
            "invalid_request"
        );
        assert_eq!(
            refusal(
                list(&router, "Bearer nope", "").await,
                StatusCode::UNAUTHORIZED
            )
            .await,
            "unauthenticated"
        );
    }

    #[tokio::test]
    async fn v5_modifiers_are_refused_outside_restaurant() {
        let router = router().await;
        let shop = organization(130, Product::Retail).await;
        assert_eq!(
            refusal(
                create(
                    &router,
                    &shop.owner,
                    &key(),
                    json!({ "name": "Gravy", "price_change_minor": 0 })
                )
                .await,
                StatusCode::FORBIDDEN
            )
            .await,
            "product_not_enabled"
        );
        assert_eq!(
            refusal(list(&router, &shop.owner, "").await, StatusCode::FORBIDDEN).await,
            "product_not_enabled"
        );
        assert_eq!(
            refusal(
                retire(&router, &shop.owner, &Uuid::now_v7().to_string(), 1).await,
                StatusCode::FORBIDDEN
            )
            .await,
            "product_not_enabled"
        );
    }
}
