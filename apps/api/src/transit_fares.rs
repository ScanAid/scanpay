//! `/v1/transit/routes/{id}/fares` and `/v1/transit/fares/{id}/cancel`:
//! Transit fares (04 §8.4; V2, decided by Mwapsam 27 Dec 2026).
//!
//! A fare prices a journey forward along a route, from an origin stop to a
//! later destination stop (positions on the route). Setting and cancelling
//! need `transit.manage` (Owner and Manager) with a member's own token; any
//! active member lists, and so does a till's cashier token. Each change is a
//! new start-dated row; only a fare that hasn't started is cancelled. An
//! organization that doesn't run Transit is refused `product_not_enabled`
//! (POS-26). The organization comes from the session, never the body (R-01).

use axum::{
    Json, Router,
    extract::{
        DefaultBodyLimit, Path, State,
        rejection::{JsonRejection, PathRejection},
    },
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use scanpay_retail::{
    db::{self, SaleReader},
    domain::{
        tax::parse_instant,
        transit::{FareAmount, Leg, TransitError},
    },
};
use scanpay_tx::{CommandError, Completed, Outcome};
use scanpay_types::Currency;
use serde::Deserialize;
use serde_json::json;
use tracing::{error, info};
use uuid::Uuid;

use crate::{
    bearer::idempotency_key,
    caller::{Api, Reader, reader, signed_in},
    error::{self, invalid_request, refuse, request_id, unauthenticated},
};

/// A fare's few fields; anything larger is refused before parsing.
const BODY_LIMIT: usize = 4 * 1024;

pub fn routes(api: Api) -> Router {
    Router::new()
        .route("/v1/transit/routes/{id}/fares", get(list).post(set))
        .route("/v1/transit/fares/{id}/cancel", post(cancel))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .with_state(api)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetBody {
    origin: i64,
    destination: i64,
    amount_minor: i64,
    currency: String,
    effective_from: Option<String>,
}

/// The authorization and product refusals, all 403.
fn not_allowed(headers: &HeaderMap, code: &'static str) -> Response {
    let message = match code {
        "organization_not_selected" => "select an organization first",
        "membership_inactive" => "your membership here is not active",
        "organization_inactive" => "this organization is not active",
        "device_not_bound" => "this device isn't enrolled in this organization",
        "device_revoked" => "this device has been revoked",
        "product_not_enabled" => "this organization doesn't run Transit",
        _ => "your role can't do that",
    };
    refuse(headers, StatusCode::FORBIDDEN, code, message)
}

fn missing_key(headers: &HeaderMap) -> Response {
    refuse(
        headers,
        StatusCode::BAD_REQUEST,
        "invalid_idempotency_key",
        "send an Idempotency-Key header: a lower-case UUID",
    )
}

fn bad(headers: &HeaderMap, err: TransitError) -> Response {
    refuse(
        headers,
        StatusCode::BAD_REQUEST,
        err.code(),
        &err.to_string(),
    )
}

/// A route's or fare's stored refusal, or a read's `route_not_found`.
fn refusal(headers: &HeaderMap, code: &str) -> Response {
    let (status, message) = match code {
        "route_not_found" => (StatusCode::NOT_FOUND, "no such route here"),
        "fare_not_found" => (StatusCode::NOT_FOUND, "no such fare here"),
        "route_retired" => (StatusCode::CONFLICT, "a retired route takes no fares"),
        "fare_cancelled" => (StatusCode::CONFLICT, "this fare is already cancelled"),
        "fare_already_started" => (
            StatusCode::CONFLICT,
            "a fare that has started can't be cancelled; set a new one instead",
        ),
        "effective_from_in_past" => (
            StatusCode::CONFLICT,
            "a fare can't start in the past; leave the start out to start now",
        ),
        "stop_not_on_route" => (
            StatusCode::BAD_REQUEST,
            "the route doesn't have a stop at that position",
        ),
        _ => {
            error!(refusal = code, "unexpected refusal");
            return refuse(
                headers,
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "something went wrong; try again",
            );
        }
    };
    refuse(headers, status, code, message)
}

fn respond(
    headers: &HeaderMap,
    command: &'static str,
    organization_id: &str,
    success: StatusCode,
    result: Result<Completed, CommandError>,
) -> Response {
    match result {
        Ok(Completed {
            outcome: Outcome::Succeeded(result),
            replayed,
        }) => {
            info!(
                command_key = command,
                aggregate_id = result["fare_id"].as_str().unwrap_or_default(),
                organization_id,
                outcome = "succeeded",
                replayed,
            );
            (success, Json(result)).into_response()
        }
        Ok(Completed {
            outcome: Outcome::Refused(code),
            ..
        }) => {
            info!(command_key = command, organization_id, refusal = code);
            if code == "product_not_enabled" {
                return not_allowed(headers, "product_not_enabled");
            }
            refusal(headers, &code)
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

fn organization_of(signed_in: &scanpay_tx::SignedIn) -> String {
    signed_in
        .organization()
        .map(|o| o.organization_id().to_string())
        .unwrap_or_default()
}

async fn set(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    id: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<SetBody>, JsonRejection>,
) -> Response {
    let signed_in = match signed_in(&pool, &limits, &headers).await {
        Ok(signed_in) => signed_in,
        Err(response) => return *response,
    };
    let Some(key) = idempotency_key(&headers) else {
        return missing_key(&headers);
    };
    let (Ok(Path(route_id)), Ok(Json(body))) = (id, body) else {
        return invalid_request(&headers);
    };
    let leg = match Leg::parse(body.origin, body.destination) {
        Ok(leg) => leg,
        Err(err) => return bad(&headers, err),
    };
    let amount = match FareAmount::parse(body.amount_minor) {
        Ok(amount) => amount,
        Err(err) => return bad(&headers, err),
    };
    if body.currency != Currency::Zmw.as_str() {
        return refuse(
            &headers,
            StatusCode::BAD_REQUEST,
            "unsupported_currency",
            "only ZMW is accepted",
        );
    }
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
    let result = db::set_transit_fare(
        &pool,
        &signed_in,
        key,
        request_id(&headers),
        route_id,
        leg,
        amount,
        Currency::Zmw,
        effective_from,
    )
    .await;
    respond(
        &headers,
        "set_transit_fare",
        &organization_of(&signed_in),
        StatusCode::CREATED,
        result,
    )
}

async fn cancel(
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
    let Ok(Path(fare_id)) = id else {
        return invalid_request(&headers);
    };
    let result =
        db::cancel_transit_fare(&pool, &signed_in, key, request_id(&headers), fare_id).await;
    respond(
        &headers,
        "cancel_transit_fare",
        &organization_of(&signed_in),
        StatusCode::OK,
        result,
    )
}

async fn list(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    id: Result<Path<Uuid>, PathRejection>,
) -> Response {
    let caller = match reader(&pool, &limits, &headers).await {
        Ok(caller) => caller,
        Err(response) => return *response,
    };
    let Ok(Path(route_id)) = id else {
        return invalid_request(&headers);
    };
    let listed = match &caller {
        Reader::Member(signed_in) => {
            db::list_transit_fares(&pool, SaleReader::Member(signed_in), route_id).await
        }
        Reader::Terminal(cashier) => {
            db::list_transit_fares(&pool, SaleReader::Terminal(cashier), route_id).await
        }
    };
    match listed {
        Ok(fares) => (StatusCode::OK, Json(json!({ "fares": fares }))).into_response(),
        Err(CommandError::Refused("route_not_found")) => refusal(&headers, "route_not_found"),
        Err(CommandError::Refused(code)) => not_allowed(&headers, code),
        Err(CommandError::Database(err)) => error::internal(&headers, &err, "list_transit_fares"),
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
    use scanpay_types::{OrganizationId, Product};
    use serde_json::{Value, json};
    use sqlx::postgres::PgConnectOptions;
    use tokio::sync::OnceCell;
    use tower::ServiceExt;
    use uuid::Uuid;

    static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

    async fn options() -> PgConnectOptions {
        PREPARED
            .get_or_init(|| testing::database("scanpay_api_transit_fares_test"))
            .await
            .clone()
    }

    async fn router() -> Router {
        let api = crate::caller::Api::for_tests(testing::app_pool(&options().await, 2).await);
        crate::app(super::routes(api.clone()).merge(crate::transit_routes::routes(api)))
    }

    async fn user(n: u32) -> SeededUser {
        testing::seed_user(&options().await, n).await
    }

    /// An organization with an Owner, a Manager, a Finance member and a
    /// Cashier, each with a member bearer, and a till terminal's cashier
    /// bearer.
    struct Org {
        owner: String,
        manager: String,
        finance: String,
        cashier: String,
        terminal: String,
    }

    async fn organization(n: u32, product: Option<Product>) -> (OrganizationId, Org) {
        let options = options().await;
        let owner = user(n).await;
        let org = testing::seed_organization(&options, owner.user_id, "active").await;
        if let Some(product) = product {
            testing::seed_product(&options, org, product).await;
        }
        let mut bearers = vec![testing::seed_bound_bearer(&options, &owner, org).await];
        let mut cashier_user = None;
        for (offset, role) in [(1, "manager"), (2, "finance"), (3, "cashier")] {
            let who = user(n + offset).await;
            testing::seed_member(&options, org, who.user_id, role, "active").await;
            bearers.push(testing::seed_bound_bearer(&options, &who, org).await);
            if role == "cashier" {
                cashier_user = Some(who);
            }
        }
        let till = testing::seed_till(&options, org).await;
        let device = testing::seed_device(&options, org, till, Uuid::now_v7().as_bytes()).await;
        let terminal = testing::seed_cashier_session(&options, &cashier_user.unwrap(), org, device)
            .await
            .bearer;
        let mut bearers = bearers.into_iter();
        (
            org,
            Org {
                owner: bearers.next().unwrap(),
                manager: bearers.next().unwrap(),
                finance: bearers.next().unwrap(),
                cashier: bearers.next().unwrap(),
                terminal,
            },
        )
    }

    async fn line(n: u32) -> Org {
        organization(n, Some(Product::Transit)).await.1
    }

    fn key() -> String {
        Uuid::now_v7().to_string()
    }

    async fn send(
        router: &Router,
        method: &str,
        uri: &str,
        authorization: Option<&str>,
        key: Option<&str>,
        body: Option<Value>,
    ) -> Response<Body> {
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json")
            .header("x-request-id", "req-fares");
        if let Some(authorization) = authorization {
            request = request.header("authorization", authorization);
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
        assert_eq!(body["request_id"], "req-fares", "{body}");
        assert!(body["message"].is_string(), "{body}");
        body["code"].as_str().unwrap().to_owned()
    }

    /// A Transit route with four stops, made by `owner`: its id.
    async fn route(router: &Router, owner: &str) -> String {
        let response = send(
            router,
            "POST",
            "/v1/transit/routes",
            Some(owner),
            Some(&key()),
            Some(json!({ "name": format!("Route {}", key()),
                         "stops": ["Lusaka", "Kabwe", "Kapiri Mposhi", "Kitwe"] })),
        )
        .await;
        assert_eq!(response.status(), StatusCode::CREATED);
        json_body(response).await["route_id"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    fn fare(origin: i64, destination: i64, amount: i64) -> Value {
        json!({ "origin": origin, "destination": destination,
                "amount_minor": amount, "currency": "ZMW" })
    }

    async fn set(
        router: &Router,
        bearer: &str,
        key: &str,
        route: &str,
        body: Value,
    ) -> Response<Body> {
        send(
            router,
            "POST",
            &format!("/v1/transit/routes/{route}/fares"),
            Some(bearer),
            Some(key),
            Some(body),
        )
        .await
    }

    async fn cancel(router: &Router, bearer: &str, fare: &str) -> Response<Body> {
        send(
            router,
            "POST",
            &format!("/v1/transit/fares/{fare}/cancel"),
            Some(bearer),
            Some(&key()),
            None,
        )
        .await
    }

    async fn list(router: &Router, bearer: &str, route: &str) -> Response<Body> {
        send(
            router,
            "GET",
            &format!("/v1/transit/routes/{route}/fares"),
            Some(bearer),
            None,
            None,
        )
        .await
    }

    const LATER: &str = "2099-01-01T00:00:00Z";

    #[tokio::test]
    async fn v2_fares_are_set_listed_and_a_scheduled_one_cancelled() {
        let router = router().await;
        let org = line(30_000).await;
        let route = route(&router, &org.owner).await;
        let now = set(&router, &org.owner, &key(), &route, fare(1, 4, 15_000)).await;
        assert_eq!(now.status(), StatusCode::CREATED);
        let now = json_body(now).await;
        assert_eq!(now["status"], "in_force");
        let mut later_body = fare(1, 4, 17_500);
        later_body["effective_from"] = json!(LATER);
        let later = set(&router, &org.manager, &key(), &route, later_body).await;
        assert_eq!(later.status(), StatusCode::CREATED);
        let later = json_body(later).await;
        assert_eq!(later["status"], "scheduled");

        for reader in [&org.cashier, &org.finance, &org.terminal] {
            let listed = list(&router, reader, &route).await;
            assert_eq!(listed.status(), StatusCode::OK);
            assert_eq!(json_body(listed).await["fares"], json!([now, later]));
        }

        let cancelled = cancel(&router, &org.owner, later["fare_id"].as_str().unwrap()).await;
        assert_eq!(cancelled.status(), StatusCode::OK);
        assert_eq!(json_body(cancelled).await["status"], "cancelled");
        let listed = json_body(list(&router, &org.owner, &route).await).await;
        assert_eq!(listed["fares"], json!([now]));
    }

    #[tokio::test]
    async fn v2_fare_refusals() {
        let router = router().await;
        let org = line(30_010).await;
        let route = route(&router, &org.owner).await;
        let with = |change: Value| {
            let mut body = fare(1, 2, 5_000);
            for (field, value) in change.as_object().unwrap() {
                body[field] = value.clone();
            }
            body
        };
        for (body, code) in [
            (
                with(json!({ "origin": 2, "destination": 2 })),
                "stops_not_forward",
            ),
            (with(json!({ "origin": 0 })), "stop_position_invalid"),
            (with(json!({ "destination": 51 })), "stop_position_invalid"),
            (with(json!({ "amount_minor": 0 })), "fare_amount_invalid"),
            (with(json!({ "currency": "USD" })), "unsupported_currency"),
            (
                with(json!({ "effective_from": "soon" })),
                "effective_from_invalid",
            ),
            (with(json!({ "destination": 5 })), "stop_not_on_route"),
            (with(json!({ "colour": "red" })), "invalid_request"),
        ] {
            assert_eq!(
                refusal(
                    set(&router, &org.owner, &key(), &route, body.clone()).await,
                    StatusCode::BAD_REQUEST
                )
                .await,
                code,
                "{body}"
            );
        }
        assert_eq!(
            refusal(
                send(
                    &router,
                    "POST",
                    &format!("/v1/transit/routes/{route}/fares"),
                    Some(&org.owner),
                    None,
                    Some(fare(1, 2, 5_000)),
                )
                .await,
                StatusCode::BAD_REQUEST
            )
            .await,
            "invalid_idempotency_key"
        );
        assert_eq!(
            refusal(
                set(
                    &router,
                    &org.owner,
                    &key(),
                    &route,
                    with(json!({ "effective_from": "2001-01-01T00:00:00Z" }))
                )
                .await,
                StatusCode::CONFLICT
            )
            .await,
            "effective_from_in_past"
        );
        let nobody = Uuid::now_v7().to_string();
        assert_eq!(
            refusal(
                set(&router, &org.owner, &key(), &nobody, fare(1, 2, 5_000)).await,
                StatusCode::NOT_FOUND
            )
            .await,
            "route_not_found"
        );
        assert_eq!(
            refusal(
                list(&router, &org.owner, &nobody).await,
                StatusCode::NOT_FOUND
            )
            .await,
            "route_not_found"
        );
        assert_eq!(
            refusal(
                cancel(&router, &org.owner, &nobody).await,
                StatusCode::NOT_FOUND
            )
            .await,
            "fare_not_found"
        );
        assert_eq!(
            refusal(
                set(&router, &org.cashier, &key(), &route, fare(1, 2, 5_000)).await,
                StatusCode::FORBIDDEN
            )
            .await,
            "not_permitted"
        );
        assert_eq!(
            refusal(
                set(&router, &org.terminal, &key(), &route, fare(1, 2, 5_000)).await,
                StatusCode::UNAUTHORIZED
            )
            .await,
            "unauthenticated"
        );

        let retry = key();
        let first = set(&router, &org.owner, &retry, &route, fare(1, 3, 8_000)).await;
        assert_eq!(first.status(), StatusCode::CREATED);
        let first = json_body(first).await;
        let again = set(&router, &org.owner, &retry, &route, fare(1, 3, 8_000)).await;
        assert_eq!(json_body(again).await, first);
        assert_eq!(
            refusal(
                set(&router, &org.owner, &retry, &route, fare(1, 3, 8_001)).await,
                StatusCode::CONFLICT
            )
            .await,
            "idempotency_conflict"
        );
        assert_eq!(
            refusal(
                cancel(&router, &org.owner, first["fare_id"].as_str().unwrap()).await,
                StatusCode::CONFLICT
            )
            .await,
            "fare_already_started"
        );
        let mut later = fare(2, 3, 4_000);
        later["effective_from"] = json!(LATER);
        let later = json_body(set(&router, &org.owner, &key(), &route, later).await).await;
        let later = later["fare_id"].as_str().unwrap().to_owned();
        assert_eq!(
            cancel(&router, &org.owner, &later).await.status(),
            StatusCode::OK
        );
        assert_eq!(
            refusal(
                cancel(&router, &org.owner, &later).await,
                StatusCode::CONFLICT
            )
            .await,
            "fare_cancelled"
        );
        let retired = send(
            &router,
            "POST",
            &format!("/v1/transit/routes/{route}/retire"),
            Some(&org.owner),
            Some(&key()),
            Some(json!({ "version": 1 })),
        )
        .await;
        assert_eq!(retired.status(), StatusCode::OK);
        assert_eq!(
            refusal(
                set(&router, &org.owner, &key(), &route, fare(1, 2, 5_000)).await,
                StatusCode::CONFLICT
            )
            .await,
            "route_retired"
        );
    }

    #[tokio::test]
    async fn v2_fares_are_refused_outside_transit_and_kept_per_organization() {
        let router = router().await;
        let (_, cafe) = organization(30_020, Some(Product::Restaurant)).await;
        let nobody = Uuid::now_v7().to_string();
        for response in [
            set(&router, &cafe.owner, &key(), &nobody, fare(1, 2, 5_000)).await,
            list(&router, &cafe.owner, &nobody).await,
            cancel(&router, &cafe.owner, &nobody).await,
        ] {
            assert_eq!(
                refusal(response, StatusCode::FORBIDDEN).await,
                "product_not_enabled"
            );
        }
        let ours = line(30_030).await;
        let route = route(&router, &ours.owner).await;
        let fare_id = json_body(set(&router, &ours.owner, &key(), &route, fare(1, 2, 5_000)).await)
            .await["fare_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let theirs = line(30_040).await;
        assert_eq!(
            refusal(
                list(&router, &theirs.terminal, &route).await,
                StatusCode::NOT_FOUND
            )
            .await,
            "route_not_found"
        );
        assert_eq!(
            refusal(
                cancel(&router, &theirs.owner, &fare_id).await,
                StatusCode::NOT_FOUND
            )
            .await,
            "fare_not_found"
        );
    }
}
