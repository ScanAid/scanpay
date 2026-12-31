//! `/v1/restaurant/menu` and `/v1/restaurant/choices`: the Restaurant menu
//! (04 §8.4; V33, decided 31 Dec 2026).
//!
//! Groups, what the menu says about each dish (its group, who makes it, the
//! questions a waiter asks), the questions and their options, and dishes off
//! for today. Changing it needs `catalogue.manage` (Owner, Manager), with a
//! member's token or signed in at a till; reading it needs `catalogue.read`
//! (every role). An organization that doesn't run Restaurant is refused
//! `product_not_enabled` on every route (POS-26). The handler authenticates,
//! then parses, then calls retail. Names and amounts are never logged.

use axum::{
    Json, Router,
    extract::{
        DefaultBodyLimit, Path, Query, State,
        rejection::{JsonRejection, PathRejection, QueryRejection},
    },
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, patch, post, put},
};
use scanpay_retail::{
    db::{self, ProductReader},
    domain::restaurant_menu::{DishSettings, MenuName, MenuRefusal, NewOption, Station},
};
use scanpay_tx::{CommandError, Completed, Outcome};
use scanpay_types::IdempotencyKey;
use serde::Deserialize;
use tracing::{error, info};
use uuid::Uuid;

use crate::{
    bearer::idempotency_key,
    caller::{Api, Reader, reader},
    error::{self, invalid_request, refuse, request_id, unauthenticated},
};

/// The largest body is a question with 20 options, names escaped; anything
/// larger is refused before parsing.
const BODY_LIMIT: usize = 16 * 1024;

// Kept one route a line: `every_route_is_documented_in_the_openapi_document`
// reads each path from the line that mounts it.
#[rustfmt::skip]
pub fn routes(api: Api) -> Router {
    Router::new()
        .route("/v1/restaurant/menu", get(read))
        .route("/v1/restaurant/menu/groups", post(create_group))
        .route("/v1/restaurant/menu/groups/{id}", patch(update_group))
        .route("/v1/restaurant/menu/groups/{id}/retire", post(retire_group))
        .route("/v1/restaurant/menu/dishes/{id}", put(set_dish))
        .route("/v1/restaurant/menu/dishes/{id}/off-today", post(off_today))
        .route("/v1/restaurant/menu/dishes/{id}/back-on", post(back_on))
        .route("/v1/restaurant/choices", post(create_choice))
        .route("/v1/restaurant/choices/{id}/retire", post(retire_choice))
        .route("/v1/restaurant/choices/{id}/options", post(add_option))
        .route("/v1/restaurant/choices/{id}/options/{option_id}/retire", post(retire_option))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .with_state(api)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MenuQuery {
    branch_id: Option<Uuid>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GroupBody {
    name: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateGroupBody {
    version: i32,
    name: Option<String>,
    position: Option<i32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VersionBody {
    version: i32,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum StationBody {
    Kitchen,
    Bar,
}

/// All of it is replaced; a left-out position is kept.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DishBody {
    version: i32,
    group_id: Option<Uuid>,
    station: StationBody,
    position: Option<i32>,
    choice_ids: Vec<Uuid>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BranchBody {
    branch_id: Option<Uuid>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OptionBody {
    name: String,
    price_change_minor: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ChoiceBody {
    name: String,
    options: Vec<OptionBody>,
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
        "name_required" => (StatusCode::BAD_REQUEST, "a name is needed"),
        "name_too_long" => (StatusCode::BAD_REQUEST, "that name is too long"),
        "name_has_control_character" => (
            StatusCode::BAD_REQUEST,
            "a name can't contain a control character",
        ),
        "price_change_invalid" => (StatusCode::BAD_REQUEST, "a price change is 0 to K100,000"),
        "position_invalid" => (StatusCode::BAD_REQUEST, "that position is out of range"),
        "nothing_to_change" => (StatusCode::BAD_REQUEST, "send a name, a position or both"),
        "options_required" => (
            StatusCode::BAD_REQUEST,
            "a question needs at least one option",
        ),
        "too_many_options" => (StatusCode::BAD_REQUEST, "a question has at most 20 options"),
        "too_many_choices" => (StatusCode::BAD_REQUEST, "a dish asks at most 5 questions"),
        "choice_repeated" => (StatusCode::BAD_REQUEST, "a dish asks each question once"),
        "product_not_found" => (StatusCode::NOT_FOUND, "no such product here"),
        "branch_not_found" => (StatusCode::NOT_FOUND, "no such branch here"),
        "menu_group_not_found" => (StatusCode::NOT_FOUND, "no such active menu group here"),
        "choice_not_found" => (StatusCode::NOT_FOUND, "no such active question here"),
        "option_not_found" => (StatusCode::NOT_FOUND, "this question has no such option"),
        "menu_group_name_taken" => (
            StatusCode::CONFLICT,
            "an active menu group already uses this name",
        ),
        "choice_name_taken" => (
            StatusCode::CONFLICT,
            "an active question already uses this name",
        ),
        "option_name_taken" => (
            StatusCode::CONFLICT,
            "this question already has an option with this name",
        ),
        "menu_group_retired" => (StatusCode::CONFLICT, "this menu group is retired"),
        "choice_retired" => (StatusCode::CONFLICT, "this question is retired"),
        "option_retired" => (StatusCode::CONFLICT, "this option is retired"),
        "last_option" => (
            StatusCode::CONFLICT,
            "a question keeps at least one option; retire the question instead",
        ),
        "dish_already_off" => (StatusCode::CONFLICT, "this dish is already off today"),
        "dish_not_off" => (StatusCode::CONFLICT, "this dish isn't off today"),
        "too_many_menu_groups" => (StatusCode::CONFLICT, "a menu has at most 100 groups"),
        "too_many_menu_choices" => (StatusCode::CONFLICT, "a menu has at most 200 questions"),
        "too_many_menu_dishes" => (StatusCode::CONFLICT, "a menu has at most 2,000 dishes"),
        "version_conflict" => (
            StatusCode::CONFLICT,
            "this changed since it was read; read the menu again and retry",
        ),
        "idempotency_conflict" => (
            StatusCode::CONFLICT,
            "this Idempotency-Key was used for a different request",
        ),
        _ => {
            error!(code, "unexpected menu refusal");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "something went wrong; try again",
            )
        }
    };
    refuse(headers, status, code, message)
}

/// Who is calling and the key they sent: every write starts here.
async fn begin(
    Api { pool, limits }: &Api,
    headers: &HeaderMap,
) -> Result<(Reader, IdempotencyKey), Box<Response>> {
    let who = reader(pool, limits, headers).await?;
    let Some(key) = idempotency_key(headers) else {
        return Err(Box::new(refuse(
            headers,
            StatusCode::BAD_REQUEST,
            "invalid_idempotency_key",
            "send an Idempotency-Key header: a lower-case UUID",
        )));
    };
    Ok((who, key))
}

fn wrong(headers: &HeaderMap, refused: MenuRefusal) -> Response {
    refusal(headers, refused.code())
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
            info!(command_key, outcome = "succeeded", replayed);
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

async fn read(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    query: Result<Query<MenuQuery>, QueryRejection>,
) -> Response {
    let who = match reader(&pool, &limits, &headers).await {
        Ok(who) => who,
        Err(response) => return *response,
    };
    let Ok(Query(query)) = query else {
        return invalid_request(&headers);
    };
    let who = match &who {
        Reader::Member(signed_in) => ProductReader::Member(signed_in),
        Reader::Terminal(cashier) => ProductReader::Terminal(cashier),
    };
    match db::read_menu(&pool, who, query.branch_id).await {
        Ok(menu) => (StatusCode::OK, Json(menu)).into_response(),
        Err(CommandError::Refused(code)) => refusal(&headers, code),
        Err(CommandError::Database(err)) => error::internal(&headers, &err, "read_menu"),
        Err(CommandError::Unauthenticated | CommandError::IdempotencyConflict) => {
            unauthenticated(&headers)
        }
    }
}

async fn create_group(
    State(api): State<Api>,
    headers: HeaderMap,
    body: Result<Json<GroupBody>, JsonRejection>,
) -> Response {
    let (who, key) = match begin(&api, &headers).await {
        Ok(begun) => begun,
        Err(response) => return *response,
    };
    let Ok(Json(body)) = body else {
        return invalid_request(&headers);
    };
    let name = match MenuName::group(&body.name) {
        Ok(name) => name,
        Err(err) => return wrong(&headers, err),
    };
    let result = db::create_menu_group(&api.pool, &who, key, request_id(&headers), &name).await;
    respond(&headers, "create_menu_group", StatusCode::CREATED, result)
}

async fn update_group(
    State(api): State<Api>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<UpdateGroupBody>, JsonRejection>,
) -> Response {
    let (who, key) = match begin(&api, &headers).await {
        Ok(begun) => begun,
        Err(response) => return *response,
    };
    let Ok(Path(group_id)) = path else {
        return refusal(&headers, "menu_group_not_found");
    };
    let Ok(Json(body)) = body else {
        return invalid_request(&headers);
    };
    let name = match body.name.as_deref().map(MenuName::group).transpose() {
        Ok(name) => name,
        Err(err) => return wrong(&headers, err),
    };
    let result = db::update_menu_group(
        &api.pool,
        &who,
        key,
        request_id(&headers),
        group_id,
        body.version,
        name.as_ref(),
        body.position,
    )
    .await;
    respond(&headers, "update_menu_group", StatusCode::OK, result)
}

async fn retire_group(
    State(api): State<Api>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<VersionBody>, JsonRejection>,
) -> Response {
    let (who, key) = match begin(&api, &headers).await {
        Ok(begun) => begun,
        Err(response) => return *response,
    };
    let Ok(Path(group_id)) = path else {
        return refusal(&headers, "menu_group_not_found");
    };
    let Ok(Json(body)) = body else {
        return invalid_request(&headers);
    };
    let result = db::retire_menu_group(
        &api.pool,
        &who,
        key,
        request_id(&headers),
        group_id,
        body.version,
    )
    .await;
    respond(&headers, "retire_menu_group", StatusCode::OK, result)
}

async fn set_dish(
    State(api): State<Api>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<DishBody>, JsonRejection>,
) -> Response {
    let (who, key) = match begin(&api, &headers).await {
        Ok(begun) => begun,
        Err(response) => return *response,
    };
    let Ok(Path(product_id)) = path else {
        return refusal(&headers, "product_not_found");
    };
    let Ok(Json(body)) = body else {
        return invalid_request(&headers);
    };
    let settings = DishSettings {
        version: body.version,
        group: body.group_id,
        station: match body.station {
            StationBody::Kitchen => Station::Kitchen,
            StationBody::Bar => Station::Bar,
        },
        position: body.position,
        choices: body.choice_ids,
    };
    let result = db::set_menu_dish(
        &api.pool,
        &who,
        key,
        request_id(&headers),
        product_id,
        &settings,
    )
    .await;
    respond(&headers, "set_menu_dish", StatusCode::OK, result)
}

async fn off_today(
    State(api): State<Api>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<BranchBody>, JsonRejection>,
) -> Response {
    let (who, key) = match begin(&api, &headers).await {
        Ok(begun) => begun,
        Err(response) => return *response,
    };
    let Ok(Path(product_id)) = path else {
        return refusal(&headers, "product_not_found");
    };
    let Ok(Json(body)) = body else {
        return invalid_request(&headers);
    };
    let result = db::take_dish_off_today(
        &api.pool,
        &who,
        key,
        request_id(&headers),
        product_id,
        body.branch_id,
    )
    .await;
    respond(&headers, "take_dish_off_today", StatusCode::OK, result)
}

async fn back_on(
    State(api): State<Api>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<BranchBody>, JsonRejection>,
) -> Response {
    let (who, key) = match begin(&api, &headers).await {
        Ok(begun) => begun,
        Err(response) => return *response,
    };
    let Ok(Path(product_id)) = path else {
        return refusal(&headers, "product_not_found");
    };
    let Ok(Json(body)) = body else {
        return invalid_request(&headers);
    };
    let result = db::put_dish_back(
        &api.pool,
        &who,
        key,
        request_id(&headers),
        product_id,
        body.branch_id,
    )
    .await;
    respond(&headers, "put_dish_back", StatusCode::OK, result)
}

async fn create_choice(
    State(api): State<Api>,
    headers: HeaderMap,
    body: Result<Json<ChoiceBody>, JsonRejection>,
) -> Response {
    let (who, key) = match begin(&api, &headers).await {
        Ok(begun) => begun,
        Err(response) => return *response,
    };
    let Ok(Json(body)) = body else {
        return invalid_request(&headers);
    };
    let name = match MenuName::item(&body.name) {
        Ok(name) => name,
        Err(err) => return wrong(&headers, err),
    };
    let options: Result<Vec<_>, _> = body
        .options
        .iter()
        .map(|o| NewOption::new(&o.name, o.price_change_minor))
        .collect();
    let options = match options {
        Ok(options) => options,
        Err(err) => return wrong(&headers, err),
    };
    let result =
        db::create_choice(&api.pool, &who, key, request_id(&headers), &name, &options).await;
    respond(&headers, "create_choice", StatusCode::CREATED, result)
}

async fn retire_choice(
    State(api): State<Api>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<VersionBody>, JsonRejection>,
) -> Response {
    let (who, key) = match begin(&api, &headers).await {
        Ok(begun) => begun,
        Err(response) => return *response,
    };
    let Ok(Path(choice_id)) = path else {
        return refusal(&headers, "choice_not_found");
    };
    let Ok(Json(body)) = body else {
        return invalid_request(&headers);
    };
    let result = db::retire_choice(
        &api.pool,
        &who,
        key,
        request_id(&headers),
        choice_id,
        body.version,
    )
    .await;
    respond(&headers, "retire_choice", StatusCode::OK, result)
}

async fn add_option(
    State(api): State<Api>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<OptionBody>, JsonRejection>,
) -> Response {
    let (who, key) = match begin(&api, &headers).await {
        Ok(begun) => begun,
        Err(response) => return *response,
    };
    let Ok(Path(choice_id)) = path else {
        return refusal(&headers, "choice_not_found");
    };
    let Ok(Json(body)) = body else {
        return invalid_request(&headers);
    };
    let option = match NewOption::new(&body.name, body.price_change_minor) {
        Ok(option) => option,
        Err(err) => return wrong(&headers, err),
    };
    let result = db::add_choice_option(
        &api.pool,
        &who,
        key,
        request_id(&headers),
        choice_id,
        &option,
    )
    .await;
    respond(&headers, "add_choice_option", StatusCode::CREATED, result)
}

async fn retire_option(
    State(api): State<Api>,
    headers: HeaderMap,
    path: Result<Path<(Uuid, Uuid)>, PathRejection>,
    body: Result<Json<VersionBody>, JsonRejection>,
) -> Response {
    let (who, key) = match begin(&api, &headers).await {
        Ok(begun) => begun,
        Err(response) => return *response,
    };
    let Ok(Path((choice_id, option_id))) = path else {
        return refusal(&headers, "option_not_found");
    };
    let Ok(Json(body)) = body else {
        return invalid_request(&headers);
    };
    let result = db::retire_choice_option(
        &api.pool,
        &who,
        key,
        request_id(&headers),
        choice_id,
        option_id,
        body.version,
    )
    .await;
    respond(&headers, "retire_choice_option", StatusCode::OK, result)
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
            .get_or_init(|| testing::database("scanpay_api_restaurant_menu_test"))
            .await
            .clone()
    }

    async fn router() -> Router {
        let api = crate::caller::Api::for_tests(testing::app_pool(&options().await, 2).await);
        crate::app(super::routes(api.clone()).merge(crate::products::routes(api)))
    }

    async fn user(n: u32) -> SeededUser {
        testing::seed_user(&options().await, n).await
    }

    struct Org {
        owner: String,
        cashier: String,
        /// The cashier's till session token.
        till: String,
        /// The Manager's, at the same till.
        manager_till: String,
        dish: String,
    }

    async fn organization(router: &Router, n: u32, product: Product) -> Org {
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
        // One device holds one session, so the Manager has their own.
        let second = testing::seed_device(&options, org, till, Uuid::now_v7().as_bytes()).await;
        let owner = testing::seed_bound_bearer(&options, &owner, org).await;
        let dish = send(
            router,
            "POST",
            "/v1/products",
            Some(&owner),
            Some(&key()),
            Some(json!({ "name": "Steak", "unit_price_minor": 10_000, "currency": "ZMW" })),
        )
        .await;
        Org {
            dish: text(&json_body(dish).await, "product_id"),
            owner,
            cashier: testing::seed_bound_bearer(&options, &cashier, org).await,
            till: testing::seed_cashier_session(&options, &cashier, org, device)
                .await
                .bearer,
            manager_till: testing::seed_cashier_session(&options, &manager, org, second)
                .await
                .bearer,
        }
    }

    fn key() -> String {
        Uuid::now_v7().to_string()
    }

    fn text(value: &Value, field: &str) -> String {
        value[field]
            .as_str()
            .unwrap_or_else(|| panic!("no {field}: {value}"))
            .to_owned()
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
            .header("x-request-id", "req-menu");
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

    /// A command with a fresh key: its status and body.
    async fn run(
        router: &Router,
        bearer: &str,
        method: &str,
        path: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        let uri = format!("/v1/restaurant/{path}");
        let response = send(router, method, &uri, Some(bearer), Some(&key()), Some(body)).await;
        (response.status(), json_body(response).await)
    }

    async fn json_body(response: Response<Body>) -> Value {
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    }

    async fn menu(router: &Router, bearer: &str, query: &str) -> (StatusCode, Value) {
        let uri = format!("/v1/restaurant/menu{query}");
        let response = send(router, "GET", &uri, Some(bearer), None, None).await;
        (response.status(), json_body(response).await)
    }

    #[track_caller]
    fn refused((status, body): (StatusCode, Value), expected: u16, code: &str) {
        assert_eq!(
            (status.as_u16(), &body["code"]),
            (expected, &code.into()),
            "{body}"
        );
        assert_eq!(body["request_id"], "req-menu");
    }

    fn cooked() -> Value {
        json!({ "name": "How cooked?", "options": [
            { "name": "Medium", "price_change_minor": 0 },
            { "name": "Extra thick", "price_change_minor": 2_000 },
        ] })
    }

    /// Every write: its method, path and a body that would do.
    fn writes(id: &str) -> Vec<(&'static str, String, Value)> {
        vec![
            ("POST", "menu/groups".into(), json!({ "name": "Grill" })),
            (
                "PATCH",
                format!("menu/groups/{id}"),
                json!({ "version": 1, "position": 2 }),
            ),
            (
                "POST",
                format!("menu/groups/{id}/retire"),
                json!({ "version": 1 }),
            ),
            (
                "PUT",
                format!("menu/dishes/{id}"),
                json!({ "version": 0, "group_id": null, "station": "bar", "choice_ids": [] }),
            ),
            ("POST", format!("menu/dishes/{id}/off-today"), json!({})),
            ("POST", format!("menu/dishes/{id}/back-on"), json!({})),
            ("POST", "choices".into(), cooked()),
            (
                "POST",
                format!("choices/{id}/retire"),
                json!({ "version": 1 }),
            ),
            (
                "POST",
                format!("choices/{id}/options"),
                json!({ "name": "Rare", "price_change_minor": 0 }),
            ),
            (
                "POST",
                format!("choices/{id}/options/{id}/retire"),
                json!({ "version": 1 }),
            ),
        ]
    }

    #[tokio::test]
    async fn v33_a_manager_at_the_till_builds_the_menu_and_the_waiter_reads_it() {
        let router = router().await;
        let org = organization(&router, 100, Product::Restaurant).await;
        let who = org.manager_till.as_str();
        let (status, group) = run(
            &router,
            who,
            "POST",
            "menu/groups",
            json!({ "name": " Grill " }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(group["name"], "Grill");
        let group = text(&group, "group_id");
        let (status, choice) = run(&router, who, "POST", "choices", cooked()).await;
        assert_eq!(status, StatusCode::CREATED);
        let (choice, option) = (
            text(&choice, "choice_id"),
            text(&choice["options"][0], "option_id"),
        );
        let (status, dish) = run(
            &router,
            who,
            "PUT",
            &format!("menu/dishes/{}", org.dish),
            json!({ "version": 0, "group_id": group, "station": "bar", "position": 3,
                    "choice_ids": [choice] }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            (&dish["version"], &dish["position"]),
            (&1.into(), &3.into())
        );
        let (status, _) = run(
            &router,
            who,
            "PATCH",
            &format!("menu/groups/{group}"),
            json!({ "version": 1, "name": "From the grill", "position": 4 }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, grown) = run(
            &router,
            who,
            "POST",
            &format!("choices/{choice}/options"),
            json!({ "name": "Rare", "price_change_minor": 0 }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(grown["options"].as_array().unwrap().len(), 3);
        let (status, _) = run(
            &router,
            who,
            "POST",
            &format!("choices/{choice}/options/{option}/retire"),
            json!({ "version": 1 }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, off) = run(
            &router,
            who,
            "POST",
            &format!("menu/dishes/{}/off-today", org.dish),
            json!({}),
        )
        .await;
        assert_eq!((status, &off["off_today"]), (StatusCode::OK, &true.into()));

        for reader in [&org.till, &org.cashier, &org.owner] {
            let (status, seen) = menu(&router, reader, "").await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(seen["groups"][0]["name"], "From the grill");
            assert_eq!(seen["dishes"][0]["choice_ids"], json!([choice]));
            assert_eq!(seen["choices"][0]["options"][0]["name"], "Extra thick");
            assert_eq!(seen["off_today"], json!([org.dish]));
        }
        let (status, back) = run(
            &router,
            who,
            "POST",
            &format!("menu/dishes/{}/back-on", org.dish),
            json!({}),
        )
        .await;
        assert_eq!(
            (status, &back["off_today"]),
            (StatusCode::OK, &false.into())
        );
        for path in [format!("choices/{choice}/retire")] {
            assert_eq!(
                run(&router, who, "POST", &path, json!({ "version": 1 }))
                    .await
                    .0,
                StatusCode::OK
            );
        }
        let (status, retired) = run(
            &router,
            who,
            "POST",
            &format!("menu/groups/{group}/retire"),
            json!({ "version": 2 }),
        )
        .await;
        assert_eq!(
            (status, &retired["status"]),
            (StatusCode::OK, &"retired".into())
        );
    }

    #[tokio::test]
    async fn v33_a_retry_returns_the_same_group_and_the_key_takes_no_other() {
        let router = router().await;
        let org = organization(&router, 110, Product::Restaurant).await;
        let same = key();
        let post = async |path: &str, body: Value| {
            let uri = format!("/v1/restaurant/{path}");
            let response = send(
                &router,
                "POST",
                &uri,
                Some(&org.owner),
                Some(&same),
                Some(body),
            )
            .await;
            (response.status(), json_body(response).await)
        };
        for (path, body, other) in [
            (
                "menu/groups",
                json!({ "name": "Grill" }),
                json!({ "name": "Drinks" }),
            ),
            (
                "choices",
                cooked(),
                json!({ "name": "How cooked?", "options": [
                    { "name": "Medium", "price_change_minor": 0 } ] }),
            ),
        ] {
            let first = post(path, body.clone()).await;
            assert_eq!(first.0, StatusCode::CREATED);
            assert_eq!(post(path, body).await, first);
            refused(post(path, other).await, 409, "idempotency_conflict");
        }
    }

    #[tokio::test]
    async fn v33_what_is_wrong_with_a_request_is_said_before_anything_changes() {
        let router = router().await;
        let org = organization(&router, 120, Product::Restaurant).await;
        let dish = format!("menu/dishes/{}", org.dish);
        let group = format!("menu/groups/{}", key());
        let options = |count: usize| -> Value {
            (0..count)
                .map(|n| json!({ "name": format!("Way {n}"), "price_change_minor": 0 }))
                .collect()
        };
        let dish_body = |station: &str, position: Value, choices: Vec<String>| {
            json!({ "version": 0, "group_id": null, "station": station, "position": position,
                    "choice_ids": choices })
        };
        let twice = key();
        for (method, path, body, code) in [
            (
                "POST",
                "menu/groups",
                json!({ "name": " " }),
                "name_required",
            ),
            (
                "POST",
                "menu/groups",
                json!({ "name": "x".repeat(41) }),
                "name_too_long",
            ),
            (
                "POST",
                "menu/groups",
                json!({ "name": "a\nb" }),
                "name_has_control_character",
            ),
            ("POST", "menu/groups", json!({}), "invalid_request"),
            (
                "PATCH",
                &group,
                json!({ "version": 1 }),
                "nothing_to_change",
            ),
            (
                "PATCH",
                &group,
                json!({ "version": 1, "position": 0 }),
                "position_invalid",
            ),
            (
                "PUT",
                &dish,
                dish_body("oven", Value::Null, vec![]),
                "invalid_request",
            ),
            (
                "PUT",
                &dish,
                dish_body("bar", 100_001.into(), vec![]),
                "position_invalid",
            ),
            (
                "PUT",
                &dish,
                dish_body("bar", Value::Null, vec![twice.clone(), twice]),
                "choice_repeated",
            ),
            (
                "PUT",
                &dish,
                dish_body("bar", Value::Null, (0..6).map(|_| key()).collect()),
                "too_many_choices",
            ),
            (
                "POST",
                "choices",
                json!({ "name": "Ice?", "options": [] }),
                "options_required",
            ),
            (
                "POST",
                "choices",
                json!({ "name": "Ice?", "options": options(21) }),
                "too_many_options",
            ),
            (
                "POST",
                "choices",
                json!({ "name": "Ice?", "options": [{ "name": "Yes", "price_change_minor": -1 }] }),
                "price_change_invalid",
            ),
        ] {
            refused(
                run(&router, &org.owner, method, path, body).await,
                400,
                code,
            );
        }
        // A question with 20 options of 60 letters fits.
        let long: Value = (0..20)
            .map(|n| json!({ "name": format!("{n:é>60}"), "price_change_minor": 10_000_000 }))
            .collect();
        let (status, _) = run(
            &router,
            &org.owner,
            "POST",
            "choices",
            json!({ "name": "é".repeat(60), "options": long }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
    }

    #[tokio::test]
    async fn v33_the_menu_refuses_what_it_cant_do() {
        let router = router().await;
        let org = organization(&router, 130, Product::Restaurant).await;
        let who = org.owner.as_str();
        let post = async |path: String, body: Value| run(&router, who, "POST", &path, body).await;
        let group = post("menu/groups".into(), json!({ "name": "Grill" }))
            .await
            .1;
        let group = text(&group, "group_id");
        refused(
            post("menu/groups".into(), json!({ "name": "GRILL" })).await,
            409,
            "menu_group_name_taken",
        );
        refused(
            post(
                format!("menu/groups/{group}/retire"),
                json!({ "version": 5 }),
            )
            .await,
            409,
            "version_conflict",
        );
        post(
            format!("menu/groups/{group}/retire"),
            json!({ "version": 1 }),
        )
        .await;
        refused(
            post(
                format!("menu/groups/{group}/retire"),
                json!({ "version": 2 }),
            )
            .await,
            409,
            "menu_group_retired",
        );
        refused(
            post(
                format!("menu/groups/{}/retire", key()),
                json!({ "version": 1 }),
            )
            .await,
            404,
            "menu_group_not_found",
        );

        let choice = post("choices".into(), cooked()).await.1;
        let (one, two) = (
            text(&choice["options"][0], "option_id"),
            text(&choice["options"][1], "option_id"),
        );
        let choice = text(&choice, "choice_id");
        refused(
            post("choices".into(), cooked()).await,
            409,
            "choice_name_taken",
        );
        let option = |name: &str| json!({ "name": name, "price_change_minor": 0 });
        refused(
            post(format!("choices/{choice}/options"), option("MEDIUM")).await,
            409,
            "option_name_taken",
        );
        refused(
            post(format!("choices/{}/options", key()), option("Rare")).await,
            404,
            "choice_not_found",
        );
        let drop = async |option: &str, version: i32| {
            post(
                format!("choices/{choice}/options/{option}/retire"),
                json!({ "version": version }),
            )
            .await
        };
        assert_eq!(drop(&one, 1).await.0, StatusCode::OK);
        refused(drop(&one, 2).await, 409, "option_retired");
        refused(drop(&two, 1).await, 409, "last_option");
        refused(drop(&key(), 1).await, 404, "option_not_found");
        post(format!("choices/{choice}/retire"), json!({ "version": 1 })).await;
        refused(
            post(format!("choices/{choice}/retire"), json!({ "version": 2 })).await,
            409,
            "choice_retired",
        );

        let put = async |dish: &str, group: Option<&str>, choices: Vec<&str>| {
            run(
                &router,
                who,
                "PUT",
                &format!("menu/dishes/{dish}"),
                json!({ "version": 0, "group_id": group, "station": "kitchen", "choice_ids": choices }),
            )
            .await
        };
        refused(put(&key(), None, vec![]).await, 404, "product_not_found");
        refused(
            put(&org.dish, Some(&group), vec![]).await,
            404,
            "menu_group_not_found",
        );
        refused(
            put(&org.dish, None, vec![&choice]).await,
            404,
            "choice_not_found",
        );

        let today = async |way: &str, body: Value| {
            post(format!("menu/dishes/{}/{way}", org.dish), body).await
        };
        refused(today("back-on", json!({})).await, 409, "dish_not_off");
        assert_eq!(today("off-today", json!({})).await.0, StatusCode::OK);
        refused(today("off-today", json!({})).await, 409, "dish_already_off");
        refused(
            today("off-today", json!({ "branch_id": key() })).await,
            404,
            "branch_not_found",
        );
        refused(
            menu(&router, who, &format!("?branch_id={}", key())).await,
            404,
            "branch_not_found",
        );
        refused(
            menu(&router, who, "?branch_id=x").await,
            400,
            "invalid_request",
        );
    }

    #[tokio::test]
    async fn v33_every_menu_change_needs_a_key_a_permission_and_restaurant() {
        let router = router().await;
        let org = organization(&router, 140, Product::Restaurant).await;
        let shop = organization(&router, 150, Product::Retail).await;
        for (method, path, body) in writes(&org.dish) {
            for who in [&org.cashier, &org.till] {
                refused(
                    run(&router, who, method, &path, body.clone()).await,
                    403,
                    "not_permitted",
                );
            }
            refused(
                run(&router, "Bearer nope", method, &path, body.clone()).await,
                401,
                "unauthenticated",
            );
            refused(
                run(&router, &shop.owner, method, &path, body.clone()).await,
                403,
                "product_not_enabled",
            );
            let uri = format!("/v1/restaurant/{path}");
            let keyless = send(&router, method, &uri, Some(&org.owner), None, Some(body)).await;
            refused(
                (keyless.status(), json_body(keyless).await),
                400,
                "invalid_idempotency_key",
            );
        }
        refused(
            menu(&router, &shop.owner, "").await,
            403,
            "product_not_enabled",
        );
        refused(
            menu(&router, "Bearer nope", "").await,
            401,
            "unauthenticated",
        );
    }
}
