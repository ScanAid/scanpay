//! `/v1/transit/trips`: Transit trips (04 §8.4; V2, decided by Mwapsam 27 Dec
//! 2026).
//!
//! A trip is a route's scheduled departure with its seats. Scheduling and
//! cancelling need `transit.manage` (Owner and Manager) with a member's own
//! token; marking a trip departed needs `till.manage` (Owner and Manager),
//! with a member's token or at a till; any active member, and any till,
//! reads trips. Departing and cancelling are final. An organization that
//! doesn't run Transit is refused `product_not_enabled` (POS-26). The
//! organization comes from the session, never the body (R-01).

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
    db::{self, SaleReader, TripActor},
    domain::{
        tax::parse_instant,
        transit::{Seats, TransitError, cancel_reason},
    },
};
use scanpay_tx::{CommandError, Completed, Outcome};
use serde::Deserialize;
use serde_json::json;
use tracing::{error, info};
use uuid::Uuid;

use crate::{
    bearer::idempotency_key,
    caller::{Api, Reader, reader, signed_in},
    error::{self, invalid_request, refuse, request_id, unauthenticated},
};

/// A trip's few fields, or a reason; anything larger is refused first.
const BODY_LIMIT: usize = 4 * 1024;
const LIST_LIMIT: u16 = 50;
const LIST_LIMIT_MAX: u16 = 100;

pub fn routes(api: Api) -> Router {
    Router::new()
        .route("/v1/transit/trips", get(list).post(schedule))
        .route("/v1/transit/trips/{id}", get(read))
        .route("/v1/transit/trips/{id}/depart", post(depart))
        .route("/v1/transit/trips/{id}/cancel", post(cancel))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .with_state(api)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ScheduleBody {
    route_id: Uuid,
    departs_at: String,
    seats: i64,
    /// Whether each ticket takes a numbered seat; fixed once scheduled.
    #[serde(default)]
    numbered_seats: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DepartBody {
    version: i32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CancelBody {
    version: i32,
    reason: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "lowercase")]
enum Status {
    Scheduled,
    Departed,
    Cancelled,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListQuery {
    status: Option<Status>,
    route_id: Option<Uuid>,
    cursor: Option<Uuid>,
    limit: Option<u16>,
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

/// A trip's stored refusal, or a read's `trip_not_found`.
fn refusal(headers: &HeaderMap, code: &str) -> Response {
    let (status, message) = match code {
        "route_not_found" => (StatusCode::NOT_FOUND, "no such route here"),
        "trip_not_found" => (StatusCode::NOT_FOUND, "no such trip here"),
        "route_retired" => (StatusCode::CONFLICT, "a retired route takes no trips"),
        "trip_exists" => (
            StatusCode::CONFLICT,
            "the route already has a trip at that time",
        ),
        "departs_at_in_past" => (StatusCode::CONFLICT, "a trip is scheduled ahead"),
        "trip_departed" => (StatusCode::CONFLICT, "this trip has departed"),
        "trip_cancelled" => (StatusCode::CONFLICT, "this trip was cancelled"),
        "trip_has_tickets" => (
            StatusCode::CONFLICT,
            "this trip has tickets; void its open sales first",
        ),
        "version_conflict" => (
            StatusCode::CONFLICT,
            "this trip changed; read it again and retry",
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
                aggregate_id = result["trip_id"].as_str().unwrap_or_default(),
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

async fn schedule(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    body: Result<Json<ScheduleBody>, JsonRejection>,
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
    let seats = match Seats::parse(body.seats) {
        Ok(seats) => seats,
        Err(err) => return bad(&headers, err),
    };
    let Ok(departs_at) = parse_instant(&body.departs_at) else {
        return refuse(
            &headers,
            StatusCode::BAD_REQUEST,
            "departs_at_invalid",
            "send the departure as YYYY-MM-DDTHH:MM:SSZ",
        );
    };
    let result = db::schedule_transit_trip(
        &pool,
        &signed_in,
        key,
        request_id(&headers),
        body.route_id,
        departs_at,
        seats,
        body.numbered_seats,
    )
    .await;
    respond(
        &headers,
        "schedule_transit_trip",
        &organization_of(&signed_in),
        StatusCode::CREATED,
        result,
    )
}

async fn depart(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    id: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<DepartBody>, JsonRejection>,
) -> Response {
    let caller = match reader(&pool, &limits, &headers).await {
        Ok(caller) => caller,
        Err(response) => return *response,
    };
    let Some(key) = idempotency_key(&headers) else {
        return missing_key(&headers);
    };
    let (Ok(Path(trip_id)), Ok(Json(body))) = (id, body) else {
        return invalid_request(&headers);
    };
    let (actor, organization_id) = match &caller {
        Reader::Member(signed_in) => (TripActor::Member(signed_in), organization_of(signed_in)),
        Reader::Terminal(cashier) => (
            TripActor::Terminal(cashier),
            cashier.organization_id().to_string(),
        ),
    };
    let result = db::depart_transit_trip(
        &pool,
        actor,
        key,
        request_id(&headers),
        trip_id,
        body.version,
    )
    .await;
    respond(
        &headers,
        "depart_transit_trip",
        &organization_id,
        StatusCode::OK,
        result,
    )
}

async fn cancel(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    id: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<CancelBody>, JsonRejection>,
) -> Response {
    let signed_in = match signed_in(&pool, &limits, &headers).await {
        Ok(signed_in) => signed_in,
        Err(response) => return *response,
    };
    let Some(key) = idempotency_key(&headers) else {
        return missing_key(&headers);
    };
    let (Ok(Path(trip_id)), Ok(Json(body))) = (id, body) else {
        return invalid_request(&headers);
    };
    let reason = match cancel_reason(&body.reason) {
        Ok(reason) => reason,
        Err(err) => return bad(&headers, err),
    };
    let result = db::cancel_transit_trip(
        &pool,
        &signed_in,
        key,
        request_id(&headers),
        trip_id,
        body.version,
        &reason,
    )
    .await;
    respond(
        &headers,
        "cancel_transit_trip",
        &organization_of(&signed_in),
        StatusCode::OK,
        result,
    )
}

fn as_reader(caller: &Reader) -> SaleReader<'_> {
    match caller {
        Reader::Member(signed_in) => SaleReader::Member(signed_in),
        Reader::Terminal(cashier) => SaleReader::Terminal(cashier),
    }
}

fn read_failed(headers: &HeaderMap, err: CommandError, what: &'static str) -> Response {
    match err {
        CommandError::Refused("trip_not_found") => refusal(headers, "trip_not_found"),
        CommandError::Refused(code) => not_allowed(headers, code),
        CommandError::Database(err) => error::internal(headers, &err, what),
        CommandError::Unauthenticated | CommandError::IdempotencyConflict => {
            unauthenticated(headers)
        }
    }
}

async fn read(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    id: Result<Path<Uuid>, PathRejection>,
) -> Response {
    let caller = match reader(&pool, &limits, &headers).await {
        Ok(caller) => caller,
        Err(response) => return *response,
    };
    let Ok(Path(trip_id)) = id else {
        return invalid_request(&headers);
    };
    match db::read_transit_trip(&pool, as_reader(&caller), trip_id).await {
        Ok(trip) => (StatusCode::OK, Json(trip)).into_response(),
        Err(err) => read_failed(&headers, err, "read_transit_trip"),
    }
}

async fn list(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    query: Result<Query<ListQuery>, QueryRejection>,
) -> Response {
    let caller = match reader(&pool, &limits, &headers).await {
        Ok(caller) => caller,
        Err(response) => return *response,
    };
    let Ok(Query(query)) = query else {
        return invalid_request(&headers);
    };
    let limit = query.limit.unwrap_or(LIST_LIMIT);
    if !(1..=LIST_LIMIT_MAX).contains(&limit) {
        return invalid_request(&headers);
    }
    let status = match query.status.unwrap_or(Status::Scheduled) {
        Status::Scheduled => "scheduled",
        Status::Departed => "departed",
        Status::Cancelled => "cancelled",
    };
    match db::list_transit_trips(
        &pool,
        as_reader(&caller),
        status,
        query.route_id,
        query.cursor,
        limit,
    )
    .await
    {
        Ok(page) => (
            StatusCode::OK,
            Json(json!({ "trips": page.trips, "next_cursor": page.next_cursor })),
        )
            .into_response(),
        Err(err) => read_failed(&headers, err, "list_transit_trips"),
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
            .get_or_init(|| testing::database("scanpay_api_transit_trips_test"))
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
            .header("x-request-id", "req-trips");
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
        assert_eq!(body["request_id"], "req-trips", "{body}");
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

    const AT: &str = "2099-01-01T08:00:00Z";

    async fn schedule(router: &Router, bearer: &str, key: &str, body: Value) -> Response<Body> {
        send(
            router,
            "POST",
            "/v1/transit/trips",
            Some(bearer),
            Some(key),
            Some(body),
        )
        .await
    }

    async fn scheduled(router: &Router, bearer: &str, route: &str, at: &str) -> Value {
        let response = schedule(
            router,
            bearer,
            &key(),
            json!({ "route_id": route, "departs_at": at, "seats": 65 }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::CREATED);
        json_body(response).await
    }

    async fn depart(router: &Router, bearer: &str, trip: &str, version: i64) -> Response<Body> {
        send(
            router,
            "POST",
            &format!("/v1/transit/trips/{trip}/depart"),
            Some(bearer),
            Some(&key()),
            Some(json!({ "version": version })),
        )
        .await
    }

    async fn cancel(router: &Router, bearer: &str, trip: &str, body: Value) -> Response<Body> {
        send(
            router,
            "POST",
            &format!("/v1/transit/trips/{trip}/cancel"),
            Some(bearer),
            Some(&key()),
            Some(body),
        )
        .await
    }

    async fn get(router: &Router, bearer: &str, uri: &str) -> Response<Body> {
        send(router, "GET", uri, Some(bearer), None, None).await
    }

    #[tokio::test]
    async fn v2_a_trip_is_scheduled_listed_read_departed_and_another_cancelled() {
        let router = router().await;
        let org = line(30_000).await;
        let route = route(&router, &org.owner).await;
        let trip = scheduled(&router, &org.manager, &route, AT).await;
        assert_eq!(trip["status"], "scheduled");
        assert_eq!(trip["seats"], 65);
        assert_eq!(trip["numbered_seats"], false, "unnumbered unless asked");
        let id = trip["trip_id"].as_str().unwrap().to_owned();
        let later = scheduled(&router, &org.owner, &route, "2099-01-02T08:00:00Z").await;

        for reader in [&org.cashier, &org.finance, &org.terminal] {
            let one = get(&router, reader, &format!("/v1/transit/trips/{id}")).await;
            assert_eq!(one.status(), StatusCode::OK);
            assert_eq!(json_body(one).await, trip);
            let page = get(&router, reader, "/v1/transit/trips?limit=1").await;
            assert_eq!(page.status(), StatusCode::OK);
            let page = json_body(page).await;
            assert_eq!(page["trips"], json!([trip]));
            assert_eq!(page["next_cursor"], trip["trip_id"]);
            let rest = json_body(
                get(
                    &router,
                    reader,
                    &format!("/v1/transit/trips?limit=1&cursor={id}"),
                )
                .await,
            )
            .await;
            assert_eq!(rest["trips"], json!([later]));
            assert_eq!(rest["next_cursor"], Value::Null);
        }

        let departed = depart(&router, &org.owner, &id, 1).await;
        assert_eq!(departed.status(), StatusCode::OK);
        assert_eq!(json_body(departed).await["status"], "departed");
        let gone = json_body(
            get(
                &router,
                &org.owner,
                &format!("/v1/transit/trips?status=departed&route_id={route}"),
            )
            .await,
        )
        .await;
        assert_eq!(gone["trips"][0]["trip_id"], id.as_str());

        let later_id = later["trip_id"].as_str().unwrap();
        let cancelled = cancel(
            &router,
            &org.owner,
            later_id,
            json!({ "version": 1, "reason": " no driver " }),
        )
        .await;
        assert_eq!(cancelled.status(), StatusCode::OK);
        let cancelled = json_body(cancelled).await;
        assert_eq!(cancelled["status"], "cancelled");
        assert_eq!(cancelled["cancel_reason"], "no driver");
    }

    #[tokio::test]
    async fn v2_a_trip_may_number_its_seats() {
        let router = router().await;
        let org = line(30_200).await;
        let route = route(&router, &org.owner).await;
        let numbered = schedule(
            &router,
            &org.owner,
            &key(),
            json!({ "route_id": route, "departs_at": AT, "seats": 40,
                    "numbered_seats": true }),
        )
        .await;
        assert_eq!(numbered.status(), StatusCode::CREATED);
        assert_eq!(json_body(numbered).await["numbered_seats"], true);
        let not_a_flag = schedule(
            &router,
            &org.owner,
            &key(),
            json!({ "route_id": route, "departs_at": "2099-01-02T08:00:00Z", "seats": 40,
                    "numbered_seats": "yes" }),
        )
        .await;
        assert_eq!(
            refusal(not_a_flag, StatusCode::BAD_REQUEST).await,
            "invalid_request"
        );
    }

    #[tokio::test]
    async fn v2_a_manager_at_a_till_marks_a_trip_departed_and_a_cashier_cannot() {
        let router = router().await;
        let options = options().await;
        let (org_id, org) = organization(30_010, Some(Product::Transit)).await;
        let route = route(&router, &org.owner).await;
        let trip = scheduled(&router, &org.owner, &route, AT).await;
        let id = trip["trip_id"].as_str().unwrap();
        assert_eq!(
            refusal(
                depart(&router, &org.terminal, id, 1).await,
                StatusCode::FORBIDDEN
            )
            .await,
            "not_permitted"
        );
        let manager = user(30_015).await;
        testing::seed_member(&options, org_id, manager.user_id, "manager", "active").await;
        let till = testing::seed_till(&options, org_id).await;
        let device = testing::seed_device(&options, org_id, till, Uuid::now_v7().as_bytes()).await;
        let manager_at_till = testing::seed_cashier_session(&options, &manager, org_id, device)
            .await
            .bearer;
        let departed = depart(&router, &manager_at_till, id, 1).await;
        assert_eq!(departed.status(), StatusCode::OK);
        assert_eq!(json_body(departed).await["status"], "departed");
    }

    #[tokio::test]
    async fn v2_trip_refusals() {
        let router = router().await;
        let org = line(30_020).await;
        let route = route(&router, &org.owner).await;
        let with = |change: Value| {
            let mut body = json!({ "route_id": route, "departs_at": AT, "seats": 65 });
            for (field, value) in change.as_object().unwrap() {
                body[field] = value.clone();
            }
            body
        };
        for (body, code) in [
            (with(json!({ "seats": 0 })), "seats_invalid"),
            (with(json!({ "seats": 201 })), "seats_invalid"),
            (
                with(json!({ "departs_at": "tomorrow" })),
                "departs_at_invalid",
            ),
            (with(json!({ "colour": "red" })), "invalid_request"),
        ] {
            assert_eq!(
                refusal(
                    schedule(&router, &org.owner, &key(), body.clone()).await,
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
                    "/v1/transit/trips",
                    Some(&org.owner),
                    None,
                    Some(with(json!({})))
                )
                .await,
                StatusCode::BAD_REQUEST
            )
            .await,
            "invalid_idempotency_key"
        );
        assert_eq!(
            refusal(
                schedule(
                    &router,
                    &org.owner,
                    &key(),
                    with(json!({ "departs_at": "2001-01-01T08:00:00Z" }))
                )
                .await,
                StatusCode::CONFLICT
            )
            .await,
            "departs_at_in_past"
        );
        let nobody = Uuid::now_v7().to_string();
        assert_eq!(
            refusal(
                schedule(
                    &router,
                    &org.owner,
                    &key(),
                    with(json!({ "route_id": nobody }))
                )
                .await,
                StatusCode::NOT_FOUND
            )
            .await,
            "route_not_found"
        );
        assert_eq!(
            refusal(
                schedule(&router, &org.cashier, &key(), with(json!({}))).await,
                StatusCode::FORBIDDEN
            )
            .await,
            "not_permitted"
        );
        assert_eq!(
            refusal(
                schedule(&router, &org.terminal, &key(), with(json!({}))).await,
                StatusCode::UNAUTHORIZED
            )
            .await,
            "unauthenticated"
        );
        let retry = key();
        let first = schedule(&router, &org.owner, &retry, with(json!({}))).await;
        assert_eq!(first.status(), StatusCode::CREATED);
        let first = json_body(first).await;
        assert_eq!(
            json_body(schedule(&router, &org.owner, &retry, with(json!({}))).await).await,
            first
        );
        assert_eq!(
            refusal(
                schedule(&router, &org.owner, &retry, with(json!({ "seats": 66 }))).await,
                StatusCode::CONFLICT
            )
            .await,
            "idempotency_conflict"
        );
        assert_eq!(
            refusal(
                schedule(&router, &org.owner, &key(), with(json!({}))).await,
                StatusCode::CONFLICT
            )
            .await,
            "trip_exists"
        );
        let id = first["trip_id"].as_str().unwrap().to_owned();
        for (body, code) in [
            (json!({ "version": 1, "reason": " " }), "reason_required"),
            (
                json!({ "version": 1, "reason": "x".repeat(201) }),
                "reason_too_long",
            ),
            (json!({ "version": 1 }), "invalid_request"),
        ] {
            assert_eq!(
                refusal(
                    cancel(&router, &org.owner, &id, body).await,
                    StatusCode::BAD_REQUEST
                )
                .await,
                code
            );
        }
        assert_eq!(
            refusal(
                depart(&router, &org.owner, &id, 9).await,
                StatusCode::CONFLICT
            )
            .await,
            "version_conflict"
        );
        assert_eq!(
            refusal(
                send(
                    &router,
                    "POST",
                    &format!("/v1/transit/routes/{route}/retire"),
                    Some(&org.owner),
                    Some(&key()),
                    Some(json!({ "version": 1 })),
                )
                .await,
                StatusCode::CONFLICT
            )
            .await,
            "route_has_scheduled_trips"
        );
        assert_eq!(
            depart(&router, &org.owner, &id, 1).await.status(),
            StatusCode::OK
        );
        assert_eq!(
            refusal(
                depart(&router, &org.owner, &id, 2).await,
                StatusCode::CONFLICT
            )
            .await,
            "trip_departed"
        );
        assert_eq!(
            refusal(
                cancel(
                    &router,
                    &org.owner,
                    &id,
                    json!({ "version": 2, "reason": "late" })
                )
                .await,
                StatusCode::CONFLICT
            )
            .await,
            "trip_departed"
        );
        let other = scheduled(&router, &org.owner, &route, "2099-03-01T08:00:00Z").await;
        let other = other["trip_id"].as_str().unwrap();
        assert_eq!(
            cancel(
                &router,
                &org.owner,
                other,
                json!({ "version": 1, "reason": "late" })
            )
            .await
            .status(),
            StatusCode::OK
        );
        assert_eq!(
            refusal(
                depart(&router, &org.owner, other, 2).await,
                StatusCode::CONFLICT
            )
            .await,
            "trip_cancelled"
        );
        for uri in [format!("/v1/transit/trips/{nobody}")] {
            assert_eq!(
                refusal(get(&router, &org.owner, &uri).await, StatusCode::NOT_FOUND).await,
                "trip_not_found"
            );
        }
        assert_eq!(
            refusal(
                get(&router, &org.owner, "/v1/transit/trips?status=lost").await,
                StatusCode::BAD_REQUEST
            )
            .await,
            "invalid_request"
        );
        assert_eq!(
            refusal(
                get(&router, &org.owner, "/v1/transit/trips?limit=101").await,
                StatusCode::BAD_REQUEST
            )
            .await,
            "invalid_request"
        );
        assert_eq!(
            refusal(
                depart(&router, &org.owner, &nobody, 1).await,
                StatusCode::NOT_FOUND
            )
            .await,
            "trip_not_found"
        );
    }

    #[tokio::test]
    async fn v2_trips_are_refused_outside_transit_and_kept_per_organization() {
        let router = router().await;
        let (_, cafe) = organization(30_030, Some(Product::Restaurant)).await;
        let nobody = Uuid::now_v7().to_string();
        for response in [
            schedule(
                &router,
                &cafe.owner,
                &key(),
                json!({ "route_id": nobody, "departs_at": AT, "seats": 65 }),
            )
            .await,
            get(&router, &cafe.owner, "/v1/transit/trips").await,
            get(&router, &cafe.owner, &format!("/v1/transit/trips/{nobody}")).await,
            depart(&router, &cafe.owner, &nobody, 1).await,
            cancel(
                &router,
                &cafe.owner,
                &nobody,
                json!({ "version": 1, "reason": "x" }),
            )
            .await,
        ] {
            assert_eq!(
                refusal(response, StatusCode::FORBIDDEN).await,
                "product_not_enabled"
            );
        }
        let ours = line(30_040).await;
        let route = route(&router, &ours.owner).await;
        let trip = scheduled(&router, &ours.owner, &route, AT).await;
        let id = trip["trip_id"].as_str().unwrap();
        let theirs = line(30_050).await;
        assert_eq!(
            refusal(
                get(
                    &router,
                    &theirs.terminal,
                    &format!("/v1/transit/trips/{id}")
                )
                .await,
                StatusCode::NOT_FOUND
            )
            .await,
            "trip_not_found"
        );
        let listed = json_body(get(&router, &theirs.owner, "/v1/transit/trips").await).await;
        assert_eq!(listed["trips"], json!([]));
        assert_eq!(
            refusal(
                depart(&router, &theirs.owner, id, 1).await,
                StatusCode::NOT_FOUND
            )
            .await,
            "trip_not_found"
        );
    }
}
