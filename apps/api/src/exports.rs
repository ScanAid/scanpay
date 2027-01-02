//! Data export (Phase 2; POS-18; 05 §2), with a member's own token and
//! `data.export` (Owner, Manager, Finance): `GET /v1/exports/sales`,
//! `/products`, `/returns`, `/cash-refunds`, `/till-sessions` and
//! `/restaurant-bills` and `/restaurant-bill-refunds` (Restaurant only) and `/transit-tickets` (Transit
//! only), each a CSV file of the
//! organization's own records.
//!
//! The file is streamed a page at a time and never stored (D-13). Every
//! export is audited before its first row. A failure before the first row is
//! an ordinary refusal; one after it breaks the download, so a caller never
//! takes part of an export for all of it.

use std::io;

use axum::{
    Router,
    body::Body,
    extract::{Query, State, rejection::QueryRejection},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use futures_util::{StreamExt, stream};
use scanpay_retail::{
    db::RunningExport,
    domain::{export::Export, report::ReportPeriod},
};
use scanpay_tx::CommandError;
use serde::Deserialize;
use tracing::{error, info};
use uuid::Uuid;

use crate::{
    caller::{Api, signed_in},
    error::{self, invalid_request, refuse, request_id, unauthenticated},
};

/// Rows read at a time (Proposed): one short transaction each, and all of an
/// export the API holds in memory.
const ROWS_A_PAGE: u16 = 1_000;

// Kept one route a line: `every_route_is_documented_in_the_openapi_document`
// reads each path from the line that mounts it.
#[rustfmt::skip]
pub fn routes(api: Api) -> Router {
    Router::new()
        .route("/v1/exports/sales", get(sales))
        .route("/v1/exports/products", get(products))
        .route("/v1/exports/returns", get(returns))
        .route("/v1/exports/cash-refunds", get(cash_refunds))
        .route("/v1/exports/till-sessions", get(till_sessions))
        .route("/v1/exports/restaurant-bills", get(restaurant_bills))
        .route("/v1/exports/restaurant-bill-refunds", get(restaurant_bill_refunds))
        .route("/v1/exports/transit-tickets", get(transit_tickets))
        .with_state(api)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PeriodQuery {
    from: String,
    to: String,
    /// U6: only the records made in this branch.
    branch_id: Option<Uuid>,
}

/// Products are exported whole, so a period is refused, not ignored.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NoQuery {}

type Asked<T> = Result<Query<T>, QueryRejection>;

fn period(query: Asked<PeriodQuery>) -> Option<(ReportPeriod, Option<Uuid>)> {
    let Query(PeriodQuery {
        from,
        to,
        branch_id,
    }) = query.ok()?;
    Some((ReportPeriod::parse(&from, &to)?, branch_id))
}

/// The export and the branch to limit it to, from a period query.
fn asked(
    query: Asked<PeriodQuery>,
    export: fn(ReportPeriod) -> Export,
) -> Option<(Export, Option<Uuid>)> {
    period(query).map(|(period, branch)| (export(period), branch))
}

async fn sales(State(api): State<Api>, headers: HeaderMap, query: Asked<PeriodQuery>) -> Response {
    download(api, headers, asked(query, Export::Sales)).await
}

async fn products(State(api): State<Api>, headers: HeaderMap, query: Asked<NoQuery>) -> Response {
    download(api, headers, query.ok().map(|_| (Export::Products, None))).await
}

async fn returns(
    State(api): State<Api>,
    headers: HeaderMap,
    query: Asked<PeriodQuery>,
) -> Response {
    download(api, headers, asked(query, Export::Returns)).await
}

async fn cash_refunds(
    State(api): State<Api>,
    headers: HeaderMap,
    query: Asked<PeriodQuery>,
) -> Response {
    download(api, headers, asked(query, Export::CashRefunds)).await
}

async fn till_sessions(
    State(api): State<Api>,
    headers: HeaderMap,
    query: Asked<PeriodQuery>,
) -> Response {
    download(api, headers, asked(query, Export::TillSessions)).await
}

async fn restaurant_bills(
    State(api): State<Api>,
    headers: HeaderMap,
    query: Asked<PeriodQuery>,
) -> Response {
    download(api, headers, asked(query, Export::RestaurantBills)).await
}

async fn restaurant_bill_refunds(
    State(api): State<Api>,
    headers: HeaderMap,
    query: Asked<PeriodQuery>,
) -> Response {
    download(api, headers, asked(query, Export::RestaurantBillRefunds)).await
}

async fn transit_tickets(
    State(api): State<Api>,
    headers: HeaderMap,
    query: Asked<PeriodQuery>,
) -> Response {
    download(api, headers, asked(query, Export::TransitTickets)).await
}

/// The file, its first page read before the answer starts, so that whatever
/// can be refused is refused as usual.
async fn download(
    Api { pool, limits }: Api,
    headers: HeaderMap,
    export: Option<(Export, Option<Uuid>)>,
) -> Response {
    let signed_in = match signed_in(&pool, &limits, &headers).await {
        Ok(signed_in) => signed_in,
        Err(response) => return *response,
    };
    let Some((export, branch)) = export else {
        return invalid_request(&headers);
    };
    let correlation_id = request_id(&headers);
    let started = RunningExport::start(
        &pool,
        &signed_in,
        correlation_id,
        export,
        branch,
        ROWS_A_PAGE,
    )
    .await;
    let mut running = match started {
        Ok(running) => running,
        Err(err) => return failure(&headers, err),
    };
    let first = match running.next_page().await {
        Ok(page) => page.unwrap_or_default(),
        Err(err) => return failure(&headers, err),
    };
    // The next page is read only once the caller has taken the last.
    let rest = stream::try_unfold(running, |mut running| async move {
        match running.next_page().await {
            Ok(page) => Ok(page.map(|text| (text, running))),
            Err(err) => Err(cut_short(&err)),
        }
    });
    let body = stream::once(async move { Ok::<_, io::Error>(first) }).chain(rest);
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "text/csv; charset=utf-8".to_owned()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{}\"", export.file_name()),
            ),
        ],
        Body::from_stream(body),
    )
        .into_response()
}

/// The status has already gone out, so the only honest answer is to break
/// the download. Logged by code or SQLSTATE only, as everywhere.
fn cut_short(err: &CommandError) -> io::Error {
    match err {
        CommandError::Refused(code) => info!(refusal = code, "export cut short"),
        CommandError::Database(err) => {
            let sqlstate = err.as_database_error().and_then(|e| e.code());
            error!(
                sqlstate = sqlstate.as_deref().unwrap_or("none"),
                "export cut short"
            );
        }
        CommandError::Unauthenticated | CommandError::IdempotencyConflict => {
            error!("export cut short");
        }
    }
    io::Error::other("export cut short")
}

fn failure(headers: &HeaderMap, err: CommandError) -> Response {
    let code = match err {
        CommandError::Refused(code) => code,
        CommandError::Database(err) => return error::internal(headers, &err, "export"),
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
        "product_not_enabled" => "this organization doesn't run Restaurant",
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
    use serde_json::Value;
    use sqlx::{Connection, PgConnection, postgres::PgConnectOptions};
    use tokio::sync::OnceCell;
    use tower::ServiceExt;
    use uuid::Uuid;

    use super::*;

    static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

    async fn options() -> PgConnectOptions {
        PREPARED
            .get_or_init(|| testing::database("scanpay_api_exports_test"))
            .await
            .clone()
    }

    const PERIODIC: [&str; 4] = ["sales", "returns", "cash-refunds", "till-sessions"];
    const MARCH: &str = "from=2026-03-01&to=2026-03-31";

    fn request(uri: &str, bearer: Option<&str>) -> Request<Body> {
        let mut request = Request::builder().uri(uri);
        if let Some(bearer) = bearer {
            request = request.header("authorization", bearer);
        }
        request.body(Body::empty()).unwrap()
    }

    async fn api() -> Api {
        Api::for_tests(testing::app_pool(&options().await, 1).await)
    }

    async fn get(uri: &str, bearer: Option<&str>) -> (StatusCode, HeaderMap, String) {
        let response = crate::app(routes(api().await))
            .oneshot(request(uri, bearer))
            .await
            .unwrap();
        let (status, headers) = (response.status(), response.headers().clone());
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, headers, String::from_utf8(bytes.to_vec()).unwrap())
    }

    /// The status and refusal code of `GET uri`.
    async fn refusal(uri: &str, bearer: Option<&str>) -> (StatusCode, String) {
        let (status, _, body) = get(uri, bearer).await;
        let body: Value = serde_json::from_str(&body).unwrap();
        (status, body["code"].as_str().unwrap().to_owned())
    }

    /// An organization with `products` products.
    async fn shop(n: u32, products: i32) -> (OrganizationId, SeededUser, String) {
        let options = options().await;
        let owner = testing::seed_user(&options, n).await;
        let org = testing::seed_organization(&options, owner.user_id, "active").await;
        let mut conn = PgConnection::connect_with(&options).await.unwrap();
        sqlx::query(
            "INSERT INTO retail.products (id, organization_id, name, active, unit_price_minor, \
               currency, created_by_user_id, created_at, updated_at, version) \
             SELECT gen_random_uuid(), $1, 'Item ' || i, true, 1500, 'ZMW', $2, \
               clock_timestamp(), clock_timestamp(), 1 \
             FROM generate_series(1, $3) i",
        )
        .bind(org.as_uuid())
        .bind(owner.user_id)
        .bind(products)
        .execute(&mut conn)
        .await
        .unwrap();
        let bearer = testing::seed_bound_bearer(&options, &owner, org).await;
        (org, owner, bearer)
    }

    #[tokio::test]
    async fn pos18_an_export_is_a_named_csv_file_however_many_pages_it_takes() {
        let (_, _, bearer) = shop(1, 2_001).await;
        let (status, headers, csv) = get("/v1/exports/products", Some(&bearer)).await;
        assert_eq!(status, StatusCode::OK, "{csv}");
        assert_eq!(headers["content-type"], "text/csv; charset=utf-8");
        assert_eq!(
            headers["content-disposition"],
            "attachment; filename=\"scanpay-products.csv\""
        );
        assert!(csv.starts_with("product_id,name,"), "{csv}");
        let mut lines: Vec<&str> = csv.split_terminator("\r\n").skip(1).collect();
        lines.sort_unstable();
        lines.dedup();
        assert_eq!(lines.len(), 2_001, "every product, once");

        for export in PERIODIC {
            let uri = format!("/v1/exports/{export}?{MARCH}");
            let (status, headers, csv) = get(&uri, Some(&bearer)).await;
            assert_eq!(status, StatusCode::OK, "{csv}");
            assert_eq!(csv.lines().count(), 1, "nothing in March but the header");
            assert_eq!(
                headers["content-disposition"],
                format!("attachment; filename=\"scanpay-{export}-2026-03-01-to-2026-03-31.csv\"")
            );
        }
    }

    /// Without the contract check of `crate::app`, which reads a whole body
    /// first.
    #[tokio::test]
    async fn an_export_that_fails_part_way_breaks_the_download() {
        let (org, owner, bearer) = shop(10, 2_001).await;
        let response = routes(api().await)
            .oneshot(request("/v1/exports/products", Some(&bearer)))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let mut body = response.into_body();
        assert!(body.frame().await.unwrap().is_ok(), "the first page");
        // The organization closes under it, so the next page is refused.
        let mut conn = PgConnection::connect_with(&options().await).await.unwrap();
        sqlx::query("SET session_replication_role = replica")
            .execute(&mut conn)
            .await
            .unwrap();
        sqlx::query(
            "UPDATE organization.memberships SET status = 'suspended' \
             WHERE organization_id = $1 AND user_id = $2",
        )
        .bind(org.as_uuid())
        .bind(owner.user_id)
        .execute(&mut conn)
        .await
        .unwrap();
        assert!(
            body.frame().await.unwrap().is_err(),
            "an error, never a quiet end"
        );
    }

    #[tokio::test]
    async fn pos18_an_export_needs_a_real_bounded_period_and_products_take_none() {
        let (_, _, bearer) = shop(20, 1).await;
        let invalid = (StatusCode::BAD_REQUEST, "invalid_request".to_owned());
        for query in [
            "",
            "from=2026-03-01",
            "from=2026-03-02&to=2026-03-01",
            "from=2026-02-29&to=2026-03-01",
            "from=2025-01-01&to=2026-01-02",
            "from=2026-03-01&to=2026-03-31&format=xlsx",
        ] {
            for export in PERIODIC {
                let uri = format!("/v1/exports/{export}?{query}");
                assert_eq!(refusal(&uri, Some(&bearer)).await, invalid, "{uri}");
            }
        }
        let uri = format!("/v1/exports/products?{MARCH}");
        assert_eq!(refusal(&uri, Some(&bearer)).await, invalid, "{uri}");
    }

    #[tokio::test]
    async fn dec31_exports_need_a_members_token_and_data_export() {
        let (org, owner, bearer) = shop(30, 1).await;
        let options = options().await;
        let viewer = testing::seed_user(&options, 31).await;
        testing::seed_member(&options, org, viewer.user_id, "viewer", "active").await;
        let viewer = testing::seed_bound_bearer(&options, &viewer, org).await;
        let till = testing::seed_till(&options, org).await;
        let device = testing::seed_device(&options, org, till, Uuid::now_v7().as_bytes()).await;
        let terminal = testing::seed_cashier_session(&options, &owner, org, device)
            .await
            .bearer;
        let mut uris: Vec<_> = PERIODIC
            .iter()
            .map(|export| format!("/v1/exports/{export}?{MARCH}"))
            .collect();
        uris.push("/v1/exports/products".to_owned());
        for uri in uris {
            for (bearer, status, code) in [
                (None, StatusCode::UNAUTHORIZED, "unauthenticated"),
                (Some(&terminal), StatusCode::UNAUTHORIZED, "unauthenticated"),
                (
                    Some(&owner.bearer),
                    StatusCode::FORBIDDEN,
                    "organization_not_selected",
                ),
                (Some(&viewer), StatusCode::FORBIDDEN, "not_permitted"),
            ] {
                assert_eq!(
                    refusal(&uri, bearer.map(String::as_str)).await,
                    (status, code.to_owned()),
                    "{uri}"
                );
            }
            assert_eq!(get(&uri, Some(&bearer)).await.0, StatusCode::OK, "{uri}");
        }
    }

    #[tokio::test]
    async fn u6_a_period_export_can_be_limited_to_a_branch_that_exists() {
        let (org, _, bearer) = shop(40, 0).await;
        let default: Uuid = sqlx::query_scalar(
            "SELECT id FROM shared.branches WHERE organization_id = $1 AND is_default",
        )
        .bind(org.as_uuid())
        .fetch_one(&mut PgConnection::connect_with(&options().await).await.unwrap())
        .await
        .unwrap();
        for export in PERIODIC {
            let uri = format!("/v1/exports/{export}?{MARCH}&branch_id={default}");
            let (status, _, csv) = get(&uri, Some(&bearer)).await;
            assert_eq!(status, StatusCode::OK, "{export}: {csv}");
            assert!(csv.trim_end().ends_with("branch_id"), "{export}: {csv}");
            let uri = format!("/v1/exports/{export}?{MARCH}&branch_id={}", Uuid::now_v7());
            assert_eq!(
                refusal(&uri, Some(&bearer)).await,
                (StatusCode::NOT_FOUND, "branch_not_found".to_owned()),
                "{export}"
            );
            let uri = format!("/v1/exports/{export}?{MARCH}&branch_id=main");
            assert_eq!(
                refusal(&uri, Some(&bearer)).await,
                (StatusCode::BAD_REQUEST, "invalid_request".to_owned()),
                "{export}"
            );
        }
        // The catalogue is the organization's, not a branch's.
        let uri = format!("/v1/exports/products?branch_id={default}");
        assert_eq!(
            refusal(&uri, Some(&bearer)).await.0,
            StatusCode::BAD_REQUEST
        );
    }

    #[tokio::test]
    async fn v5_the_restaurant_bills_export_is_a_restaurants_csv_and_refused_for_retail() {
        let options = options().await;
        let owner = testing::seed_user(&options, 60).await;
        let org = testing::seed_organization(&options, owner.user_id, "active").await;
        testing::seed_product(&options, org, scanpay_types::Product::Restaurant).await;
        let bearer = testing::seed_bound_bearer(&options, &owner, org).await;
        let uri = format!("/v1/exports/restaurant-bills?{MARCH}");
        let (status, headers, csv) = get(&uri, Some(&bearer)).await;
        assert_eq!(status, StatusCode::OK, "{csv}");
        assert_eq!(headers["content-type"], "text/csv; charset=utf-8");
        assert_eq!(
            headers["content-disposition"],
            "attachment; filename=\"scanpay-restaurant-bills-2026-03-01-to-2026-03-31.csv\""
        );
        assert!(csv.starts_with("bill_id,receipt_number,"), "{csv}");
        assert!(
            csv.trim_end().ends_with("branch_id,share_receipts"),
            "{csv}"
        );

        let (_, _, retail) = shop(61, 0).await;
        assert_eq!(
            refusal(&uri, Some(&retail)).await,
            (StatusCode::FORBIDDEN, "product_not_enabled".to_owned())
        );
        assert_eq!(refusal(&uri, None).await.0, StatusCode::UNAUTHORIZED);
        assert_eq!(
            refusal(
                "/v1/exports/restaurant-bills?from=2026-03-31&to=2026-03-01",
                Some(&bearer)
            )
            .await,
            (StatusCode::BAD_REQUEST, "invalid_request".to_owned())
        );
    }

    #[tokio::test]
    async fn v5_the_restaurant_bill_refunds_export_is_a_restaurants_csv_and_refused_for_retail() {
        let options = options().await;
        let owner = testing::seed_user(&options, 80).await;
        let org = testing::seed_organization(&options, owner.user_id, "active").await;
        testing::seed_product(&options, org, scanpay_types::Product::Restaurant).await;
        let bearer = testing::seed_bound_bearer(&options, &owner, org).await;
        let uri = format!("/v1/exports/restaurant-bill-refunds?{MARCH}");
        let (status, headers, csv) = get(&uri, Some(&bearer)).await;
        assert_eq!(status, StatusCode::OK, "{csv}");
        assert_eq!(headers["content-type"], "text/csv; charset=utf-8");
        assert_eq!(
            headers["content-disposition"],
            "attachment; filename=\"scanpay-restaurant-bill-refunds-2026-03-01-to-2026-03-31.csv\""
        );
        assert!(
            csv.starts_with("refund_id,bill_id,receipt_number,"),
            "{csv}"
        );
        assert!(
            csv.trim_end().ends_with("branch_id,bill_branch_id"),
            "{csv}"
        );

        let (_, _, retail) = shop(81, 0).await;
        assert_eq!(
            refusal(&uri, Some(&retail)).await,
            (StatusCode::FORBIDDEN, "product_not_enabled".to_owned())
        );
        assert_eq!(refusal(&uri, None).await.0, StatusCode::UNAUTHORIZED);
        assert_eq!(
            refusal(
                "/v1/exports/restaurant-bill-refunds?from=2026-03-31&to=2026-03-01",
                Some(&bearer)
            )
            .await,
            (StatusCode::BAD_REQUEST, "invalid_request".to_owned())
        );
    }

    #[tokio::test]
    async fn v2_the_transit_tickets_export_is_a_transit_csv_and_refused_for_retail() {
        let options = options().await;
        let owner = testing::seed_user(&options, 70).await;
        let org = testing::seed_organization(&options, owner.user_id, "active").await;
        testing::seed_product(&options, org, scanpay_types::Product::Transit).await;
        let bearer = testing::seed_bound_bearer(&options, &owner, org).await;
        let uri = format!("/v1/exports/transit-tickets?{MARCH}");
        let (status, headers, csv) = get(&uri, Some(&bearer)).await;
        assert_eq!(status, StatusCode::OK, "{csv}");
        assert_eq!(headers["content-type"], "text/csv; charset=utf-8");
        assert_eq!(
            headers["content-disposition"],
            "attachment; filename=\"scanpay-transit-tickets-2026-03-01-to-2026-03-31.csv\""
        );
        assert!(csv.starts_with("ticket_id,sale_id,ticket_no,"), "{csv}");
        assert!(csv.trim_end().ends_with("branch_id"), "{csv}");

        let (_, _, retail) = shop(71, 0).await;
        assert_eq!(
            refusal(&uri, Some(&retail)).await,
            (StatusCode::FORBIDDEN, "product_not_enabled".to_owned())
        );
        assert_eq!(refusal(&uri, None).await.0, StatusCode::UNAUTHORIZED);
        assert_eq!(
            refusal(
                "/v1/exports/transit-tickets?from=2026-03-31&to=2026-03-01",
                Some(&bearer)
            )
            .await,
            (StatusCode::BAD_REQUEST, "invalid_request".to_owned())
        );
    }
}
