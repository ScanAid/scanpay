//! Reports (Phase 2; POS-17; 05 §2), with a member's own token and
//! `sale.read`:
//! - `GET /v1/reports/sales`: totals per day.
//! - `GET /v1/reports/products`: totals per product, most sales first.
//! - `GET /v1/reports/cashiers`: totals per member, most sales first.
//! - `GET /v1/reports/rejected-sales`: the offline sales rejected, read from
//!   the sales themselves, so without the worker's delay.
//!
//! Each covers `from` to `to`, whole days in Africa/Lusaka, both included.
//! They read retail's daily totals, which the worker fills, so a report
//! trails the till by the worker's delay. `branch_id` (U6) limits a report to
//! one branch; without it a report covers every branch.

use axum::{
    Json, Router,
    extract::{
        Query, State,
        rejection::{JsonRejection, QueryRejection},
    },
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use scanpay_retail::{
    db::{self, ReportPage},
    domain::report::ReportPeriod,
};
use scanpay_tx::{CommandError, Completed, Outcome};
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::{error, info};
use uuid::Uuid;

use crate::{
    bearer::idempotency_key,
    caller::{Api, signed_in},
    error::{self, invalid_request, refuse, request_id, unauthenticated},
};

/// Rows a page (Proposed, as the sales list).
const PAGE_DEFAULT: u16 = 50;
const PAGE_MAX: u16 = 200;

pub fn routes(api: Api) -> Router {
    Router::new()
        .route("/v1/reports/sales", get(sales))
        .route("/v1/reports/products", get(products))
        .route("/v1/reports/cashiers", get(cashiers))
        .route("/v1/reports/rejected-sales", get(rejected_sales))
        .route("/v1/reports/self-reviewed-sales", get(self_reviewed_sales))
        .route("/v1/reports/rebuild", post(rebuild))
        .with_state(api)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SalesQuery {
    from: String,
    to: String,
    branch_id: Option<Uuid>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PagedQuery {
    from: String,
    to: String,
    branch_id: Option<Uuid>,
    cursor: Option<Uuid>,
    limit: Option<u16>,
}

impl PagedQuery {
    fn parse(&self) -> Option<(ReportPeriod, u16)> {
        let limit = self.limit.unwrap_or(PAGE_DEFAULT);
        let period = ReportPeriod::parse(&self.from, &self.to)?;
        (1..=PAGE_MAX).contains(&limit).then_some((period, limit))
    }
}

async fn sales(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    query: Result<Query<SalesQuery>, QueryRejection>,
) -> Response {
    let signed_in = match signed_in(&pool, &limits, &headers).await {
        Ok(signed_in) => signed_in,
        Err(response) => return *response,
    };
    let Some((period, branch)) = query
        .ok()
        .and_then(|Query(q)| Some((ReportPeriod::parse(&q.from, &q.to)?, q.branch_id)))
    else {
        return invalid_request(&headers);
    };
    match db::sales_report(&pool, &signed_in, period, branch).await {
        Ok(days) => report(period, json!({ "days": days })),
        Err(err) => failure(&headers, err, "sales_report"),
    }
}

async fn products(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    query: Result<Query<PagedQuery>, QueryRejection>,
) -> Response {
    let signed_in = match signed_in(&pool, &limits, &headers).await {
        Ok(signed_in) => signed_in,
        Err(response) => return *response,
    };
    let Some((query, (period, limit))) = paged(query) else {
        return invalid_request(&headers);
    };
    match db::products_report(
        &pool,
        &signed_in,
        period,
        query.branch_id,
        query.cursor,
        limit,
    )
    .await
    {
        Ok(ReportPage { rows, next_cursor }) => report(
            period,
            json!({ "products": rows, "next_cursor": next_cursor }),
        ),
        Err(err) => failure(&headers, err, "products_report"),
    }
}

async fn cashiers(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    query: Result<Query<PagedQuery>, QueryRejection>,
) -> Response {
    let signed_in = match signed_in(&pool, &limits, &headers).await {
        Ok(signed_in) => signed_in,
        Err(response) => return *response,
    };
    let Some((query, (period, limit))) = paged(query) else {
        return invalid_request(&headers);
    };
    match db::cashiers_report(
        &pool,
        &signed_in,
        period,
        query.branch_id,
        query.cursor,
        limit,
    )
    .await
    {
        Ok(ReportPage { rows, next_cursor }) => report(
            period,
            json!({ "cashiers": rows, "next_cursor": next_cursor }),
        ),
        Err(err) => failure(&headers, err, "cashiers_report"),
    }
}

async fn rejected_sales(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    query: Result<Query<PagedQuery>, QueryRejection>,
) -> Response {
    let signed_in = match signed_in(&pool, &limits, &headers).await {
        Ok(signed_in) => signed_in,
        Err(response) => return *response,
    };
    let Some((query, (period, limit))) = paged(query) else {
        return invalid_request(&headers);
    };
    match db::rejected_sales_report(
        &pool,
        &signed_in,
        period,
        query.branch_id,
        query.cursor,
        limit,
    )
    .await
    {
        Ok(ReportPage { rows, next_cursor }) => report(
            period,
            json!({ "rejected_sales": rows, "next_cursor": next_cursor }),
        ),
        Err(err) => failure(&headers, err, "rejected_sales_report"),
    }
}

async fn self_reviewed_sales(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    query: Result<Query<PagedQuery>, QueryRejection>,
) -> Response {
    let signed_in = match signed_in(&pool, &limits, &headers).await {
        Ok(signed_in) => signed_in,
        Err(response) => return *response,
    };
    let Some((query, (period, limit))) = paged(query) else {
        return invalid_request(&headers);
    };
    match db::self_reviewed_sales_report(
        &pool,
        &signed_in,
        period,
        query.branch_id,
        query.cursor,
        limit,
    )
    .await
    {
        Ok(ReportPage { rows, next_cursor }) => report(
            period,
            json!({ "self_reviewed_sales": rows, "next_cursor": next_cursor }),
        ),
        Err(err) => failure(&headers, err, "self_reviewed_sales_report"),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RebuildBody {
    /// The Africa/Lusaka day to rebuild, `YYYY-MM-DD`.
    date: String,
}

/// `POST /v1/reports/rebuild` (Owner, `report.rebuild`): rewrites one day's
/// report totals of the organization from its sales, returns and refunds.
/// Takes an `Idempotency-Key` and a `date`.
async fn rebuild(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    body: Result<Json<RebuildBody>, JsonRejection>,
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
    match db::rebuild_report_totals(&pool, &signed_in, key, request_id(&headers), &body.date).await
    {
        Ok(Completed {
            outcome: Outcome::Succeeded(result),
            replayed,
        }) => {
            info!(
                command_key = "rebuild_report_totals",
                outcome = "succeeded",
                replayed
            );
            (StatusCode::OK, Json(result)).into_response()
        }
        Ok(Completed {
            outcome: Outcome::Refused(code),
            ..
        }) if code == "rebuild_too_soon" => {
            info!(
                command_key = "rebuild_report_totals",
                refusal = code.as_str()
            );
            refuse(
                &headers,
                StatusCode::TOO_MANY_REQUESTS,
                "rebuild_too_soon",
                "a rebuild ran a moment ago; wait a minute",
            )
        }
        Ok(Completed {
            outcome: Outcome::Refused(code),
            ..
        }) => {
            error!(
                command_key = "rebuild_report_totals",
                refusal = code.as_str(),
                "unexpected stored refusal"
            );
            refuse(
                &headers,
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "something went wrong; try again",
            )
        }
        Err(CommandError::IdempotencyConflict) => refuse(
            &headers,
            StatusCode::CONFLICT,
            "idempotency_conflict",
            "this Idempotency-Key was used for a different request",
        ),
        Err(CommandError::Refused("invalid_request")) => invalid_request(&headers),
        Err(err) => failure(&headers, err, "rebuild_report_totals"),
    }
}

fn paged(
    query: Result<Query<PagedQuery>, QueryRejection>,
) -> Option<(PagedQuery, (ReportPeriod, u16))> {
    let Query(query) = query.ok()?;
    let parsed = query.parse()?;
    Some((query, parsed))
}

/// The report's rows, with the period they cover and the days' time zone.
fn report(period: ReportPeriod, mut body: Value) -> Response {
    body["from"] = json!(period.from());
    body["to"] = json!(period.to());
    body["time_zone"] = json!("Africa/Lusaka");
    (StatusCode::OK, Json(body)).into_response()
}

fn failure(headers: &HeaderMap, err: CommandError, what: &'static str) -> Response {
    let code = match err {
        CommandError::Refused(code) => code,
        CommandError::Database(err) => return error::internal(headers, &err, what),
        CommandError::Unauthenticated | CommandError::IdempotencyConflict => {
            return unauthenticated(headers);
        }
    };
    if code == "branch_not_found" {
        return refuse(
            headers,
            StatusCode::NOT_FOUND,
            code,
            "no such branch in this organization",
        );
    }
    let message = match code {
        "organization_not_selected" => "select an organization first",
        "membership_inactive" => "your membership here is not active",
        "organization_inactive" => "this organization is not active",
        _ => "your role can't do that",
    };
    refuse(headers, StatusCode::FORBIDDEN, code, message)
}

#[cfg(test)]
mod tests {
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use http_body_util::BodyExt;
    use scanpay_tx::testing::{self, SeededUser};
    use scanpay_types::OrganizationId;
    use serde_json::{Value, json};
    use sqlx::{Connection, PgConnection, postgres::PgConnectOptions};
    use tokio::sync::OnceCell;
    use tower::ServiceExt;
    use uuid::Uuid;

    use super::*;

    static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

    async fn options() -> PgConnectOptions {
        PREPARED
            .get_or_init(|| testing::database("scanpay_api_reports_test"))
            .await
            .clone()
    }

    /// The status and body of `GET uri`, and the refusal code, if any.
    async fn get(uri: &str, bearer: Option<&str>) -> (StatusCode, Value) {
        let pool = testing::app_pool(&options().await, 1).await;
        let router = crate::app(routes(Api::for_tests(pool)));
        let mut request = Request::builder().uri(uri);
        if let Some(bearer) = bearer {
            request = request.header("authorization", bearer);
        }
        let response = router
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap_or_default())
    }

    struct Shop {
        org: OrganizationId,
        owner: SeededUser,
        cashier: SeededUser,
        soda: Uuid,
        bread: Uuid,
    }

    /// Two days of totals, as the worker would have left them: on the 9th
    /// the cashier sold a K15 soda; on the 10th they sold a K25 bread and
    /// paid out K10, and the owner recorded the soda's return.
    async fn shop(n: u32) -> Shop {
        let options = options().await;
        let owner = testing::seed_user(&options, n).await;
        let cashier = testing::seed_user(&options, n + 1).await;
        let org = testing::seed_organization(&options, owner.user_id, "active").await;
        testing::seed_member(&options, org, cashier.user_id, "cashier", "active").await;
        let (soda, bread) = (Uuid::now_v7(), Uuid::now_v7());
        let mut conn = PgConnection::connect_with(&options).await.unwrap();
        for (id, name) in [(soda, "Soda"), (bread, "Bread")] {
            sqlx::query(
                "INSERT INTO retail.products (id, organization_id, name, active, \
                   unit_price_minor, currency, created_by_user_id, created_at, updated_at, \
                   version) \
                 VALUES ($1, $2, $3, true, 1500, 'ZMW', $1, clock_timestamp(), \
                   clock_timestamp(), 1)",
            )
            .bind(id)
            .bind(org.as_uuid())
            .bind(name)
            .execute(&mut conn)
            .await
            .unwrap();
        }
        sqlx::query(
            "INSERT INTO retail.daily_member_totals \
               (organization_id, day, currency, branch_ref, user_ref, sales_count, sales_minor, \
                returns_count, returns_minor, refunds_count, refunds_minor) \
             SELECT $1, v.day::date, 'ZMW', b.id, v.user_ref, v.a, v.b, v.c, v.d, v.e, v.f \
             FROM shared.branches b, (VALUES \
               ('2026-03-09', $2, 1, 1500, 0, 0, 0, 0), \
               ('2026-03-10', $2, 1, 2500, 0, 0, 1, 1000), \
               ('2026-03-10', $3, 0, 0, 1, 1500, 0, 0)) \
               AS v(day, user_ref, a, b, c, d, e, f) \
             WHERE b.organization_id = $1 AND b.is_default",
        )
        .bind(org.as_uuid())
        .bind(cashier.user_id)
        .bind(owner.user_id)
        .execute(&mut conn)
        .await
        .unwrap();
        // V23: the 10th's sale was made with a rate set (K25.00 at 16% holds
        // K3.45 of tax) and so was the sale the owner took back (K15.00: K2.07).
        for (user, statement) in [
            (
                cashier.user_id,
                "UPDATE retail.daily_member_totals SET taxed_sales_minor = 2500, \
                   tax_minor = 345 WHERE user_ref = $1 AND day = '2026-03-10'",
            ),
            (
                owner.user_id,
                "UPDATE retail.daily_member_totals SET taxed_returns_minor = 1500, \
                   returns_tax_minor = 207 WHERE user_ref = $1 AND day = '2026-03-10'",
            ),
        ] {
            sqlx::query(statement)
                .bind(user)
                .execute(&mut conn)
                .await
                .unwrap();
        }
        sqlx::query(
            "INSERT INTO retail.daily_product_totals \
               (organization_id, day, currency, branch_ref, product_ref, quantity_sold, \
                sales_minor, quantity_returned, returns_minor) \
             SELECT $1, v.day::date, 'ZMW', b.id, v.product_ref, v.a, v.b, v.c, v.d \
             FROM shared.branches b, (VALUES \
               ('2026-03-09', $2, 1, 1500, 0, 0), \
               ('2026-03-10', $2, 0, 0, 1, 1500), \
               ('2026-03-10', $3, 1, 2500, 0, 0)) AS v(day, product_ref, a, b, c, d) \
             WHERE b.organization_id = $1 AND b.is_default",
        )
        .bind(org.as_uuid())
        .bind(soda)
        .bind(bread)
        .execute(&mut conn)
        .await
        .unwrap();
        Shop {
            org,
            owner,
            cashier,
            soda,
            bread,
        }
    }

    const MARCH: &str = "from=2026-03-01&to=2026-03-31";

    #[tokio::test]
    async fn pos17_the_sales_report_lists_days_in_the_period() {
        let shop = shop(1).await;
        let bearer = testing::seed_bound_bearer(&options().await, &shop.owner, shop.org).await;
        let (status, body) = get(&format!("/v1/reports/sales?{MARCH}"), Some(&bearer)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body,
            json!({
                "from": "2026-03-01", "to": "2026-03-31", "time_zone": "Africa/Lusaka",
                "days": [
                    { "date": "2026-03-09", "currency": "ZMW", "sales_count": 1,
                      "sales_minor": 1500, "recorded_external_minor": 0,
                      "returns_count": 0, "returns_minor": 0,
                      "net_sales_minor": 1500, "refunds_count": 0, "refunds_minor": 0,
                      "tax_minor": 0, "returns_tax_minor": 0, "net_tax_minor": 0,
                      "untaxed_sales_minor": 1500, "untaxed_returns_minor": 0 },
                    { "date": "2026-03-10", "currency": "ZMW", "sales_count": 1,
                      "sales_minor": 2500, "recorded_external_minor": 0,
                      "returns_count": 1, "returns_minor": 1500,
                      "net_sales_minor": 1000, "refunds_count": 1, "refunds_minor": 1000,
                      "tax_minor": 345, "returns_tax_minor": 207, "net_tax_minor": 138,
                      "untaxed_sales_minor": 0, "untaxed_returns_minor": 0 },
                ],
            })
        );
        let (_, body) = get(
            "/v1/reports/sales?from=2026-03-09&to=2026-03-09",
            Some(&bearer),
        )
        .await;
        assert_eq!(body["days"].as_array().unwrap().len(), 1, "{body}");
    }

    #[tokio::test]
    async fn pos17_the_products_and_cashiers_reports_page_by_cursor() {
        let shop = shop(10).await;
        let bearer = testing::seed_bound_bearer(&options().await, &shop.owner, shop.org).await;
        for (report, id, first, second) in [
            ("products", "product_id", shop.bread, shop.soda),
            (
                "cashiers",
                "user_id",
                shop.cashier.user_id,
                shop.owner.user_id,
            ),
        ] {
            let uri = format!("/v1/reports/{report}?{MARCH}&limit=1");
            let (status, page) = get(&uri, Some(&bearer)).await;
            assert_eq!(status, StatusCode::OK, "{page}");
            assert_eq!(page["time_zone"], "Africa/Lusaka");
            assert_eq!(page[report][0][id], first.to_string(), "{page}");
            assert_eq!(page["next_cursor"], first.to_string());
            let (_, page) = get(&format!("{uri}&cursor={first}"), Some(&bearer)).await;
            assert_eq!(page[report][0][id], second.to_string(), "{page}");
            assert_eq!(page["next_cursor"], Value::Null);
        }
    }

    #[tokio::test]
    async fn pos17_a_report_needs_a_real_bounded_period_and_page() {
        let shop = shop(20).await;
        let bearer = testing::seed_bound_bearer(&options().await, &shop.owner, shop.org).await;
        for query in [
            "",
            "from=2026-03-01",
            "to=2026-03-01",
            "from=2026-03-02&to=2026-03-01",
            "from=2026-02-29&to=2026-03-01",
            "from=2025-01-01&to=2026-01-02",
            "from=2026-03-01&to=2026-03-31&branch=B01",
        ] {
            for report in ["sales", "products", "cashiers"] {
                let uri = format!("/v1/reports/{report}?{query}");
                let (status, body) = get(&uri, Some(&bearer)).await;
                assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
                assert_eq!(body["code"], "invalid_request", "{uri}");
            }
        }
        for page in ["limit=0", "limit=201", "limit=x", "cursor=1"] {
            for report in ["products", "cashiers"] {
                let uri = format!("/v1/reports/{report}?{MARCH}&{page}");
                let (status, body) = get(&uri, Some(&bearer)).await;
                assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
                assert_eq!(body["code"], "invalid_request", "{uri}");
            }
        }
    }

    #[tokio::test]
    async fn dec31_reports_need_a_members_token_and_sale_read() {
        let shop = shop(30).await;
        let options = options().await;
        let till = testing::seed_till(&options, shop.org).await;
        let device =
            testing::seed_device(&options, shop.org, till, Uuid::now_v7().as_bytes()).await;
        let terminal = testing::seed_cashier_session(&options, &shop.owner, shop.org, device)
            .await
            .bearer;
        let cashier = testing::seed_bound_bearer(&options, &shop.cashier, shop.org).await;
        for report in ["sales", "products", "cashiers"] {
            let uri = format!("/v1/reports/{report}?{MARCH}");
            for (bearer, status, code) in [
                (None, StatusCode::UNAUTHORIZED, "unauthenticated"),
                (
                    Some(terminal.as_str()),
                    StatusCode::UNAUTHORIZED,
                    "unauthenticated",
                ),
                (
                    Some(shop.owner.bearer.as_str()),
                    StatusCode::FORBIDDEN,
                    "organization_not_selected",
                ),
                (
                    Some(cashier.as_str()),
                    StatusCode::FORBIDDEN,
                    "not_permitted",
                ),
            ] {
                let (got, body) = get(&uri, bearer).await;
                assert_eq!((got, body["code"].as_str()), (status, Some(code)), "{uri}");
            }
        }
    }

    #[tokio::test]
    async fn u6_a_report_can_be_read_for_one_branch() {
        let shop = shop(40).await;
        let options = options().await;
        let bearer = testing::seed_bound_bearer(&options, &shop.owner, shop.org).await;
        let second = Uuid::now_v7();
        let mut conn = PgConnection::connect_with(&options).await.unwrap();
        sqlx::query(
            "INSERT INTO shared.branches \
             (id, organization_id, code, name, status, is_default, created_by_user_id, \
              created_at, version) \
             VALUES ($1, $2, 'B02', 'Second', 'active', false, $2, clock_timestamp(), 1)",
        )
        .bind(second)
        .bind(shop.org.as_uuid())
        .execute(&mut conn)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO retail.daily_member_totals \
               (organization_id, day, currency, branch_ref, user_ref, sales_count, sales_minor) \
             VALUES ($1, '2026-03-10', 'ZMW', $2, $3, 1, 700)",
        )
        .bind(shop.org.as_uuid())
        .bind(second)
        .bind(shop.cashier.user_id)
        .execute(&mut conn)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO retail.daily_product_totals \
               (organization_id, day, currency, branch_ref, product_ref, quantity_sold, \
                sales_minor) \
             VALUES ($1, '2026-03-10', 'ZMW', $2, $3, 1, 700)",
        )
        .bind(shop.org.as_uuid())
        .bind(second)
        .bind(shop.soda)
        .execute(&mut conn)
        .await
        .unwrap();

        let (_, all) = get(&format!("/v1/reports/sales?{MARCH}"), Some(&bearer)).await;
        assert_eq!(all["days"][1]["sales_minor"], 3_200, "{all}");
        let (status, one) = get(
            &format!("/v1/reports/sales?{MARCH}&branch_id={second}"),
            Some(&bearer),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{one}");
        assert_eq!(one["days"].as_array().unwrap().len(), 1, "{one}");
        assert_eq!(one["days"][0]["sales_minor"], 700);
        for (report, key) in [("products", "products"), ("cashiers", "cashiers")] {
            let (status, body) = get(
                &format!("/v1/reports/{report}?{MARCH}&branch_id={second}"),
                Some(&bearer),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body[key].as_array().unwrap().len(), 1, "{report}: {body}");
            assert_eq!(body[key][0]["sales_minor"], 700, "{report}: {body}");
        }
        // A branch that isn't this organization's is 404, not an empty report.
        let (status, body) = get(
            &format!("/v1/reports/sales?{MARCH}&branch_id={}", Uuid::now_v7()),
            Some(&bearer),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["code"], "branch_not_found");
        let (status, body) = get(
            &format!("/v1/reports/sales?{MARCH}&branch_id=main"),
            Some(&bearer),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    }

    async fn post(
        uri: &str,
        bearer: Option<&str>,
        key: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let pool = testing::app_pool(&options().await, 1).await;
        let router = crate::app(routes(Api::for_tests(pool)));
        let mut request = Request::builder().method("POST").uri(uri);
        if let Some(bearer) = bearer {
            request = request.header("authorization", bearer);
        }
        if let Some(key) = key {
            request = request.header("idempotency-key", key);
        }
        let body = match body {
            Some(body) => {
                request = request.header("content-type", "application/json");
                Body::from(body.to_string())
            }
            None => Body::empty(),
        };
        let response = router.oneshot(request.body(body).unwrap()).await.unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap_or_default())
    }

    #[tokio::test]
    async fn pos17_the_owner_rebuilds_the_totals_from_the_records_and_a_retry_replays() {
        let shop = shop(70).await;
        let bearer = testing::seed_bound_bearer(&options().await, &shop.owner, shop.org).await;
        let (status, before) = get(&format!("/v1/reports/sales?{MARCH}"), Some(&bearer)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(before["days"].as_array().unwrap().len(), 2, "seeded totals");

        let key = Uuid::now_v7().to_string();
        let day = Some(json!({ "date": "2026-03-10" }));
        let (status, done) = post(
            "/v1/reports/rebuild",
            Some(&bearer),
            Some(&key),
            day.clone(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{done}");
        // The seeded totals name no sale, return or refund, so that day comes
        // out as the records say: nothing. The 9th is another day.
        assert_eq!(
            done,
            json!({ "rebuilt": { "date": "2026-03-10", "sales": 0, "returns": 0, "refunds": 0, "bills": 0, "ticket_sales": 0, "ticket_refunds": 0, "bill_refunds": 0 } })
        );
        let (_, after) = get(&format!("/v1/reports/sales?{MARCH}"), Some(&bearer)).await;
        assert_eq!(after["days"].as_array().unwrap().len(), 1, "{after}");
        assert_eq!(after["days"][0]["date"], "2026-03-09");
        let (status, again) = post(
            "/v1/reports/rebuild",
            Some(&bearer),
            Some(&key),
            day.clone(),
        )
        .await;
        assert_eq!((status, again), (StatusCode::OK, done), "a retry replays");
        // A second rebuild with a new key, so soon, is too soon.
        let (status, body) = post(
            "/v1/reports/rebuild",
            Some(&bearer),
            Some(&Uuid::now_v7().to_string()),
            Some(json!({ "date": "2026-03-09" })),
        )
        .await;
        assert_eq!(
            (status, body["code"].as_str()),
            (StatusCode::TOO_MANY_REQUESTS, Some("rebuild_too_soon"))
        );
    }

    #[tokio::test]
    async fn dec31_a_rebuild_needs_the_owner_a_key_and_a_session() {
        let shop = shop(80).await;
        let options = options().await;
        let owner = testing::seed_bound_bearer(&options, &shop.owner, shop.org).await;
        let cashier = testing::seed_bound_bearer(&options, &shop.cashier, shop.org).await;
        let key = Uuid::now_v7().to_string();
        let day = Some(json!({ "date": "2026-03-10" }));
        let (status, body) = post(
            "/v1/reports/rebuild",
            Some(&cashier),
            Some(&key),
            day.clone(),
        )
        .await;
        assert_eq!(
            (status, body["code"].as_str()),
            (StatusCode::FORBIDDEN, Some("not_permitted"))
        );
        let (status, body) = post("/v1/reports/rebuild", Some(&owner), None, day.clone()).await;
        assert_eq!(
            (status, body["code"].as_str()),
            (StatusCode::BAD_REQUEST, Some("invalid_idempotency_key"))
        );
        let (status, body) = post(
            "/v1/reports/rebuild",
            Some(&owner),
            Some("not-a-key"),
            day.clone(),
        )
        .await;
        assert_eq!(
            (status, body["code"].as_str()),
            (StatusCode::BAD_REQUEST, Some("invalid_idempotency_key"))
        );
        let (status, body) = post("/v1/reports/rebuild", None, Some(&key), day).await;
        assert_eq!(
            (status, body["code"].as_str()),
            (StatusCode::UNAUTHORIZED, Some("unauthenticated"))
        );
        // A body that is not a real day, or has more in it, is refused.
        for bad in [
            None,
            Some(json!({})),
            Some(json!({ "date": "" })),
            Some(json!({ "date": "tomorrow" })),
            Some(json!({ "date": "2026-02-30" })),
            Some(json!({ "date": 20260310 })),
            Some(json!({ "date": "2026-03-10", "all": true })),
        ] {
            let (status, body) = post(
                "/v1/reports/rebuild",
                Some(&owner),
                Some(&Uuid::now_v7().to_string()),
                bad.clone(),
            )
            .await;
            assert_eq!(
                (status, body["code"].as_str()),
                (StatusCode::BAD_REQUEST, Some("invalid_request")),
                "{bad:?}"
            );
        }
    }
}
