//! `/v1/transit/routes`: Transit routes (04 §8.4; V2, decided by Mwapsam 27
//! Dec 2026: a module inside `retail`).
//!
//! Creating, renaming and retiring need `transit.manage` (Owner and
//! Manager) with a member's own token; any active member lists, and so does
//! a till's cashier token (to sell tickets, a later slice). An organization
//! that doesn't run Transit is refused `product_not_enabled` on every route
//! (POS-26). The organization comes from the session, never the body
//! (R-01). The handler authenticates, then parses, then calls retail. Names
//! are never logged.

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
use scanpay_retail::{
    db::{self, SaleReader},
    domain::transit::{RouteName, RouteStops, TransitError},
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

/// A name and up to 50 stop names of 80 characters; anything larger is
/// refused before parsing.
const BODY_LIMIT: usize = 32 * 1024;

pub fn routes(api: Api) -> Router {
    Router::new()
        .route("/v1/transit/routes", get(list).post(create))
        .route("/v1/transit/routes/{id}", patch(rename))
        .route("/v1/transit/routes/{id}/retire", post(retire))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .with_state(api)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateBody {
    name: String,
    stops: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RenameBody {
    name: String,
    version: i32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RetireBody {
    version: i32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListQuery {
    include_retired: Option<bool>,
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

fn organization_of(signed_in: &scanpay_tx::SignedIn) -> String {
    signed_in
        .organization()
        .map(|o| o.organization_id().to_string())
        .unwrap_or_default()
}

fn missing_key(headers: &HeaderMap) -> Response {
    refuse(
        headers,
        StatusCode::BAD_REQUEST,
        "invalid_idempotency_key",
        "send an Idempotency-Key header: a lower-case UUID",
    )
}

fn bad(headers: &HeaderMap, err: TransitError) -> Box<Response> {
    Box::new(refuse(
        headers,
        StatusCode::BAD_REQUEST,
        err.code(),
        &err.to_string(),
    ))
}

/// Maps a finished command to its response; `success` is 201 or 200.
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
                aggregate_id = result["route_id"].as_str().unwrap_or_default(),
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
            match code.as_str() {
                "product_not_enabled" => not_allowed(headers, "product_not_enabled"),
                "route_name_taken" => refuse(
                    headers,
                    StatusCode::CONFLICT,
                    "route_name_taken",
                    "another active route already uses this name",
                ),
                "stops_duplicate" => refuse(
                    headers,
                    StatusCode::BAD_REQUEST,
                    "stops_duplicate",
                    "a route names each stop once",
                ),
                "route_has_scheduled_trips" => refuse(
                    headers,
                    StatusCode::CONFLICT,
                    "route_has_scheduled_trips",
                    "depart or cancel the route's scheduled trips first",
                ),
                "route_retired" => refuse(
                    headers,
                    StatusCode::CONFLICT,
                    "route_retired",
                    "a retired route can't change",
                ),
                "version_conflict" => refuse(
                    headers,
                    StatusCode::CONFLICT,
                    "version_conflict",
                    "this route changed; read it again and retry",
                ),
                "route_not_found" => refuse(
                    headers,
                    StatusCode::NOT_FOUND,
                    "route_not_found",
                    "no such route here",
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
        return missing_key(&headers);
    };
    let Ok(Json(body)) = body else {
        return invalid_request(&headers);
    };
    let name = match RouteName::parse(&body.name) {
        Ok(name) => name,
        Err(err) => return *bad(&headers, err),
    };
    let raw: Vec<&str> = body.stops.iter().map(String::as_str).collect();
    let stops = match RouteStops::parse(&raw) {
        Ok(stops) => stops,
        Err(err) => return *bad(&headers, err),
    };
    let result =
        db::create_transit_route(&pool, &signed_in, key, request_id(&headers), &name, &stops).await;
    respond(
        &headers,
        "create_transit_route",
        &organization_of(&signed_in),
        StatusCode::CREATED,
        result,
    )
}

async fn rename(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    id: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<RenameBody>, JsonRejection>,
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
    let name = match RouteName::parse(&body.name) {
        Ok(name) => name,
        Err(err) => return *bad(&headers, err),
    };
    let result = db::rename_transit_route(
        &pool,
        &signed_in,
        key,
        request_id(&headers),
        route_id,
        body.version,
        &name,
    )
    .await;
    respond(
        &headers,
        "rename_transit_route",
        &organization_of(&signed_in),
        StatusCode::OK,
        result,
    )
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
    let (Ok(Path(route_id)), Ok(Json(body))) = (id, body) else {
        return invalid_request(&headers);
    };
    let result = db::retire_transit_route(
        &pool,
        &signed_in,
        key,
        request_id(&headers),
        route_id,
        body.version,
    )
    .await;
    respond(
        &headers,
        "retire_transit_route",
        &organization_of(&signed_in),
        StatusCode::OK,
        result,
    )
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
    let include_retired = query.include_retired.unwrap_or(false);
    let listed = match &caller {
        Reader::Member(signed_in) => {
            db::list_transit_routes(&pool, SaleReader::Member(signed_in), include_retired).await
        }
        Reader::Terminal(cashier) => {
            db::list_transit_routes(&pool, SaleReader::Terminal(cashier), include_retired).await
        }
    };
    match listed {
        Ok(routes) => (StatusCode::OK, Json(json!({ "routes": routes }))).into_response(),
        Err(CommandError::Refused(code)) => not_allowed(&headers, code),
        Err(CommandError::Database(err)) => error::internal(&headers, &err, "list_transit_routes"),
        // A read stores no key and checks no session state beyond the token.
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
            .get_or_init(|| testing::database("scanpay_api_transit_routes_test"))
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
            .header("x-request-id", "req-routes");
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
        assert_eq!(body["request_id"], "req-routes", "{body}");
        assert!(body["message"].is_string(), "{body}");
        body["code"].as_str().unwrap().to_owned()
    }

    fn stops() -> Value {
        json!(["Lusaka", "Kabwe", "Kapiri Mposhi", "Kitwe"])
    }

    async fn create(router: &Router, bearer: &str, key: &str, body: Value) -> Response<Body> {
        send(
            router,
            "POST",
            "/v1/transit/routes",
            Some(bearer),
            Some(key),
            Some(body),
        )
        .await
    }

    async fn made(router: &Router, bearer: &str, name: &str) -> Value {
        let response = create(
            router,
            bearer,
            &key(),
            json!({ "name": name, "stops": stops() }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::CREATED);
        json_body(response).await
    }

    async fn rename(router: &Router, bearer: &str, id: &str, body: Value) -> Response<Body> {
        send(
            router,
            "PATCH",
            &format!("/v1/transit/routes/{id}"),
            Some(bearer),
            Some(&key()),
            Some(body),
        )
        .await
    }

    async fn retire(router: &Router, bearer: &str, id: &str, version: i64) -> Response<Body> {
        send(
            router,
            "POST",
            &format!("/v1/transit/routes/{id}/retire"),
            Some(bearer),
            Some(&key()),
            Some(json!({ "version": version })),
        )
        .await
    }

    async fn list(router: &Router, bearer: Option<&str>, query: &str) -> Response<Body> {
        send(
            router,
            "GET",
            &format!("/v1/transit/routes{query}"),
            bearer,
            None,
            None,
        )
        .await
    }

    #[tokio::test]
    async fn v2_a_route_is_created_listed_renamed_and_retired() {
        let router = router().await;
        let org = line(30_000).await;
        let route = made(&router, &org.owner, "Lusaka - Kitwe").await;
        assert_eq!(route["name"], "Lusaka - Kitwe");
        assert_eq!(route["status"], "active");
        assert_eq!(route["stops"][3]["name"], "Kitwe");
        assert_eq!(route["stops"][3]["position"], 4);
        let id = route["route_id"].as_str().unwrap().to_owned();

        for reader in [&org.cashier, &org.finance, &org.terminal] {
            let listed = list(&router, Some(reader), "").await;
            assert_eq!(listed.status(), StatusCode::OK);
            assert_eq!(
                json_body(listed).await["routes"][0]["route_id"],
                id.as_str()
            );
        }

        let renamed = rename(
            &router,
            &org.manager,
            &id,
            json!({ "name": "Lusaka to Kitwe", "version": 1 }),
        )
        .await;
        assert_eq!(renamed.status(), StatusCode::OK);
        assert_eq!(json_body(renamed).await["version"], 2);

        let retired = retire(&router, &org.owner, &id, 2).await;
        assert_eq!(retired.status(), StatusCode::OK);
        assert_eq!(json_body(retired).await["status"], "retired");
        let active = json_body(list(&router, Some(&org.owner), "").await).await;
        assert_eq!(active["routes"], json!([]));
        let all = json_body(list(&router, Some(&org.owner), "?include_retired=true").await).await;
        assert_eq!(all["routes"][0]["status"], "retired");
    }

    #[tokio::test]
    async fn v2_route_refusals() {
        let router = router().await;
        let org = line(30_010).await;
        for (body, code) in [
            (
                json!({ "name": " ", "stops": stops() }),
                "route_name_required",
            ),
            (
                json!({ "name": "R", "stops": ["Lusaka"] }),
                "stops_count_invalid",
            ),
            (
                json!({ "name": "R", "stops": ["Lusaka", "LUSAKA"] }),
                "stops_duplicate",
            ),
            (
                json!({ "name": "R", "stops": ["Lusaka", ""] }),
                "stop_name_required",
            ),
            (json!({ "name": "R" }), "invalid_request"),
        ] {
            assert_eq!(
                refusal(
                    create(&router, &org.owner, &key(), body).await,
                    StatusCode::BAD_REQUEST
                )
                .await,
                code
            );
        }
        assert_eq!(
            refusal(
                send(
                    &router,
                    "POST",
                    "/v1/transit/routes",
                    Some(&org.owner),
                    None,
                    Some(json!({ "name": "R", "stops": stops() }))
                )
                .await,
                StatusCode::BAD_REQUEST
            )
            .await,
            "invalid_idempotency_key"
        );
        assert_eq!(
            refusal(
                create(
                    &router,
                    &org.cashier,
                    &key(),
                    json!({ "name": "R", "stops": stops() })
                )
                .await,
                StatusCode::FORBIDDEN
            )
            .await,
            "not_permitted"
        );
        assert_eq!(
            refusal(
                create(
                    &router,
                    &org.terminal,
                    &key(),
                    json!({ "name": "R", "stops": stops() })
                )
                .await,
                StatusCode::UNAUTHORIZED
            )
            .await,
            "unauthenticated"
        );

        let same = key();
        let body = json!({ "name": "Lusaka - Kitwe", "stops": stops() });
        let first = create(&router, &org.owner, &same, body.clone()).await;
        assert_eq!(first.status(), StatusCode::CREATED);
        let first = json_body(first).await;
        let again = create(&router, &org.owner, &same, body).await;
        assert_eq!(json_body(again).await, first);
        assert_eq!(
            refusal(
                create(
                    &router,
                    &org.owner,
                    &same,
                    json!({ "name": "Lusaka - Ndola", "stops": stops() })
                )
                .await,
                StatusCode::CONFLICT
            )
            .await,
            "idempotency_conflict"
        );
        assert_eq!(
            refusal(
                create(
                    &router,
                    &org.manager,
                    &key(),
                    json!({ "name": "lusaka - kitwe", "stops": stops() })
                )
                .await,
                StatusCode::CONFLICT
            )
            .await,
            "route_name_taken"
        );
        let id = first["route_id"].as_str().unwrap();
        assert_eq!(
            refusal(
                rename(
                    &router,
                    &org.owner,
                    id,
                    json!({ "name": "X", "version": 9 })
                )
                .await,
                StatusCode::CONFLICT
            )
            .await,
            "version_conflict"
        );
        assert_eq!(
            retire(&router, &org.owner, id, 1).await.status(),
            StatusCode::OK
        );
        assert_eq!(
            refusal(
                retire(&router, &org.owner, id, 2).await,
                StatusCode::CONFLICT
            )
            .await,
            "route_retired"
        );
        let nobody = Uuid::now_v7().to_string();
        assert_eq!(
            refusal(
                retire(&router, &org.owner, &nobody, 1).await,
                StatusCode::NOT_FOUND
            )
            .await,
            "route_not_found"
        );
        assert_eq!(
            refusal(list(&router, None, "").await, StatusCode::UNAUTHORIZED).await,
            "unauthenticated"
        );
        assert_eq!(
            refusal(
                list(&router, Some(&org.owner), "?other=1").await,
                StatusCode::BAD_REQUEST
            )
            .await,
            "invalid_request"
        );
    }

    #[tokio::test]
    async fn v2_routes_are_refused_outside_transit_and_kept_per_organization() {
        let router = router().await;
        let (_, shop) = organization(30_020, Some(Product::Retail)).await;
        assert_eq!(
            refusal(
                create(
                    &router,
                    &shop.owner,
                    &key(),
                    json!({ "name": "R", "stops": stops() })
                )
                .await,
                StatusCode::FORBIDDEN
            )
            .await,
            "product_not_enabled"
        );
        assert_eq!(
            refusal(
                list(&router, Some(&shop.owner), "").await,
                StatusCode::FORBIDDEN
            )
            .await,
            "product_not_enabled"
        );
        let ours = line(30_030).await;
        let theirs = line(30_040).await;
        let route = made(&router, &theirs.owner, "Lusaka - Kitwe").await;
        let id = route["route_id"].as_str().unwrap();
        let listed =
            json_body(list(&router, Some(&ours.owner), "?include_retired=true").await).await;
        assert_eq!(listed["routes"], json!([]));
        assert_eq!(
            refusal(
                rename(
                    &router,
                    &ours.owner,
                    id,
                    json!({ "name": "Mine", "version": 1 })
                )
                .await,
                StatusCode::NOT_FOUND
            )
            .await,
            "route_not_found"
        );
    }
}
