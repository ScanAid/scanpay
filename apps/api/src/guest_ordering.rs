//! V32, M3 through the router the server mounts: what each guest and staff
//! endpoint answers for success, a retry, each refusal, another organization
//! and a role that may not. The rules themselves are tested in the retail
//! crate (`restaurant_guests.rs`).

use std::net::SocketAddr;

use axum::{
    Router,
    body::Body,
    extract::connect_info::MockConnectInfo,
    http::{HeaderMap, HeaderValue, Request, header},
};
use http_body_util::BodyExt;
use scanpay_shared::domain::{auth::AuthKey, pin::PinPepper};
use scanpay_tx::testing;
use scanpay_types::Product;
use serde_json::{Value, json};
use sqlx::{Connection, PgConnection, postgres::PgConnectOptions};
use tokio::sync::OnceCell;
use tower::ServiceExt;
use uuid::Uuid;

use crate::{
    client::TrustedProxies,
    limits::{GuestLimits, GuestQuotas, Limits, SignInLimits},
    sign_in::OtpDelivery,
};

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn options() -> PgConnectOptions {
    PREPARED
        .get_or_init(|| testing::database("scanpay_api_guest_ordering_test"))
        .await
        .clone()
}

async fn router() -> Router {
    router_for(None).await
}

/// The router, with the guests' web app served at `web_app`.
async fn router_for(web_app: Option<&'static str>) -> Router {
    let pool = testing::app_pool(&options().await, 2).await;
    let routes = crate::api_routes(
        &pool,
        crate::Secrets {
            auth_key: &AuthKey::new(&[7; 32]).unwrap(),
            pin_pepper: &PinPepper::new(&[8; 32]).unwrap(),
        },
        OtpDelivery::Unavailable,
        TrustedProxies::default(),
        Limits::unlimited(),
        SignInLimits::unlimited(),
        crate::Switches {
            recorded_tenders: true,
            guest_web_origin: web_app.map(HeaderValue::from_static),
        },
    );
    crate::app(routes).layer(MockConnectInfo(SocketAddr::from(([10, 8, 0, 1], 4000))))
}

fn key() -> String {
    Uuid::now_v7().to_string()
}

/// A response: its status and JSON body.
type Answer = (u16, Value);

/// A successful answer's field.
fn text((status, body): &Answer, field: &str) -> String {
    assert!((200..300).contains(status), "{status} {body}");
    body[field].as_str().unwrap().to_owned()
}

fn code((status, body): &Answer) -> (u16, &str) {
    (*status, body["code"].as_str().unwrap_or("none"))
}

/// One request with these headers.
async fn send(
    router: &Router,
    method: &str,
    uri: &str,
    headers: &[(&str, &str)],
    body: Option<Value>,
) -> Answer {
    let mut request = Request::builder().method(method).uri(uri);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let body = match body {
        Some(body) => {
            request = request.header("content-type", "application/json");
            Body::from(body.to_string())
        }
        None => Body::empty(),
    };
    let answer = router.clone().oneshot(request.body(body).unwrap());
    let answer = answer.await.unwrap();
    let status = answer.status();
    if status.is_success() && (uri.contains("guest") || uri.contains("sittings")) {
        assert_eq!(answer.headers()[header::CACHE_CONTROL], "no-store", "{uri}");
    }
    let bytes = answer.into_body().collect().await.unwrap().to_bytes();
    (status.as_u16(), serde_json::from_slice(&bytes).unwrap())
}

struct Cafe {
    owner: String,
    /// A Cashier's own token, which may not manage tables or tills.
    clerk: String,
    /// Opened the till that takes guests' orders.
    pos: String,
    soda: Uuid,
    branch: Uuid,
    till: Uuid,
    till_session: String,
    table: String,
    code: String,
}

impl Cafe {
    /// Staff, by bearer, with a fresh key.
    async fn staff(
        &self,
        router: &Router,
        bearer: &str,
        method: &str,
        uri: &str,
        body: Option<Value>,
    ) -> Answer {
        let headers = [("authorization", bearer), ("idempotency-key", &*key())];
        send(router, method, uri, &headers, body).await
    }
}

const SETTINGS: &str = "/v1/restaurant/guest-settings";
const CODES: &str = "/v1/restaurant/guest-codes";
const WAITING: &str = "/v1/restaurant/guest-orders";

/// A Restaurant whose guests order at its till, with users `n` to `n + 2`.
async fn cafe(router: &Router, n: u32) -> Cafe {
    let options = options().await;
    let owner_user = testing::seed_user(&options, n).await;
    let org = testing::seed_organization(&options, owner_user.user_id, "active").await;
    testing::seed_product(&options, org, Product::Restaurant).await;
    let till = testing::seed_till(&options, org).await;
    let owner = testing::seed_bound_bearer(&options, &owner_user, org).await;
    let clerk_user = testing::seed_user(&options, n + 1).await;
    testing::seed_member(&options, org, clerk_user.user_id, "cashier", "active").await;
    let clerk = testing::seed_bound_bearer(&options, &clerk_user, org).await;
    let device = testing::seed_device(&options, org, till, Uuid::now_v7().as_bytes()).await;
    let pos = testing::seed_cashier_session(&options, &clerk_user, org, device)
        .await
        .bearer;
    let soda = Uuid::now_v7();
    let mut conn = PgConnection::connect_with(&options).await.unwrap();
    sqlx::query(
        "INSERT INTO retail.products (id, organization_id, name, active, unit_price_minor, \
           currency, created_by_user_id, created_at, updated_at, version) \
         VALUES ($1, $2, 'Soda', true, 1500, 'ZMW', $1, clock_timestamp(), clock_timestamp(), 1)",
    )
    .bind(soda)
    .bind(org.as_uuid())
    .execute(&mut conn)
    .await
    .unwrap();
    let branch: Uuid = sqlx::query_scalar("SELECT branch_ref FROM retail.tills WHERE id = $1")
        .bind(till)
        .fetch_one(&mut conn)
        .await
        .unwrap();
    let mut cafe = Cafe {
        owner,
        clerk,
        pos,
        soda,
        branch,
        till,
        till_session: String::new(),
        table: String::new(),
        code: String::new(),
    };
    let float = json!({ "currency": "ZMW", "float_minor": 0 });
    let uri = format!("/v1/tills/{till}/sessions");
    let opened = cafe
        .staff(router, &cafe.pos, "POST", &uri, Some(float))
        .await;
    cafe.till_session = text(&opened, "till_session_id");
    let name = json!({ "name": "Table 1" });
    let uri = "/v1/restaurant/tables";
    let made = cafe
        .staff(router, &cafe.owner, "POST", uri, Some(name))
        .await;
    cafe.table = text(&made, "table_id");
    let setting = json!({ "branch_id": branch, "mode": "order", "till_id": till, "version": 0 });
    let set = cafe
        .staff(router, &cafe.owner, "PUT", SETTINGS, Some(setting))
        .await;
    assert_eq!(set.0, 200, "{}", set.1);
    let body = json!({ "table_id": cafe.table });
    let made = cafe
        .staff(router, &cafe.owner, "POST", CODES, Some(body))
        .await;
    cafe.code = text(&made, "code");
    cafe
}

/// A phone's token of its own, `n` in the test binary.
fn token(n: u32) -> String {
    format!("{n:0>43}")
}

/// One request from a guest's phone, with the table's code.
async fn guest(
    router: &Router,
    cafe: &Cafe,
    token: &str,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> Answer {
    let key = key();
    let headers = [
        ("guest-code", &*cafe.code),
        ("guest-token", token),
        ("idempotency-key", &*key),
    ];
    send(router, method, uri, &headers, body).await
}

fn sodas(cafe: &Cafe, id: Uuid, quantity: i64) -> Value {
    json!({ "guest_order_id": id,
            "lines": [{ "product_id": cafe.soda, "quantity": quantity }] })
}

/// A new phone's first order: its id.
async fn ordered(router: &Router, cafe: &Cafe, token: &str) -> String {
    let body = sodas(cafe, Uuid::now_v7(), 1);
    let sent = guest(router, cafe, token, "POST", "/v1/guest/orders", Some(body)).await;
    text(&sent, "guest_order_id")
}

#[tokio::test]
async fn v32_a_guest_reads_orders_and_holds_a_share_with_no_sign_in() {
    let router = router().await;
    let cafe = cafe(&router, 10).await;
    let (phone, id) = (token(10), Uuid::now_v7());
    let menu = guest(&router, &cafe, &phone, "GET", "/v1/guest/menu", None).await;
    assert_eq!(menu.0, 200, "{}", menu.1);
    assert_eq!(menu.1["ordering"], "open");
    let orders = "/v1/guest/orders";
    let send_it = async |quantity| {
        let body = Some(sodas(&cafe, id, quantity));
        guest(&router, &cafe, &phone, "POST", orders, body).await
    };
    let first = send_it(1).await;
    assert_eq!((first.0, &first.1["state"]), (201, &json!("waiting")));
    assert_eq!(send_it(1).await, first, "a retry returns it");
    assert_eq!(code(&send_it(2).await), (409, "idempotency_conflict"));

    let confirm = format!("{WAITING}/{id}/confirm");
    let waiting = cafe.staff(&router, &cafe.pos, "GET", WAITING, None).await;
    assert_eq!(waiting.1["orders"][0], first.1);
    let same = key();
    let headers = [("authorization", &*cafe.pos), ("idempotency-key", &*same)];
    let confirmed = send(&router, "POST", &confirm, &headers, None).await;
    assert_eq!(
        (confirmed.0, &confirmed.1["state"]),
        (200, &json!("accepted"))
    );
    assert_eq!(
        send(&router, "POST", &confirm, &headers, None).await,
        confirmed
    );

    let shares = "/v1/guest/bill-shares";
    let all = || Some(json!({ "kind": "all" }));
    let early = guest(&router, &cafe, &phone, "POST", shares, all()).await;
    assert_eq!(code(&early), (404, "bill_not_found"));
    let feed = "/v1/restaurant/tickets";
    let feed = cafe.staff(&router, &cafe.pos, "GET", feed, None).await;
    let order = feed.1["tickets"][0]["order_id"].as_str().unwrap();
    let bill = format!("/v1/restaurant/orders/{order}/bill");
    cafe.staff(&router, &cafe.pos, "POST", &bill, None).await;
    let key = key();
    let headers = [("guest-token", &*phone), ("idempotency-key", &*key)];
    let held = send(&router, "POST", shares, &headers, all()).await;
    assert_eq!((held.0, &held.1["amount_minor"]), (201, &json!(1_500)));
    assert_eq!(send(&router, "POST", shares, &headers, all()).await, held);
    let other = Some(json!({ "kind": "equal", "people": 2 }));
    let other = send(&router, "POST", shares, &headers, other).await;
    assert_eq!(code(&other), (409, "idempotency_conflict"));
    let again = guest(&router, &cafe, &phone, "POST", shares, all()).await;
    assert_eq!(code(&again), (409, "share_already_held"));
    let mine = guest(&router, &cafe, &phone, "GET", "/v1/guest/sitting", None).await;
    assert_eq!(mine.1["bills"][0]["shares"][0]["mine"], true);
    assert_eq!(mine.1["bills"][0]["remaining_minor"], 1_500, "nothing paid");
}

#[tokio::test]
async fn v32_what_a_guest_presents_or_sends_wrong_is_refused() {
    let router = router().await;
    let cafe = cafe(&router, 20).await;
    let (menu, orders) = ("/v1/guest/menu", "/v1/guest/orders");
    let unknown = "A".repeat(22);
    for bad in [
        &[][..],
        &[("guest-code", "x")],
        &[("guest-code", &*unknown)],
    ] {
        let answer = send(&router, "GET", menu, bad, None).await;
        assert_eq!(code(&answer), (404, "code_not_found"));
    }
    let body = || Some(sodas(&cafe, Uuid::now_v7(), 1));
    let no_token = [("guest-code", &*cafe.code)];
    let answer = send(&router, "POST", orders, &no_token, body()).await;
    assert_eq!(code(&answer), (401, "unauthenticated"));
    let phone = token(20);
    let no_code = [("guest-token", &*phone)];
    let answer = send(&router, "POST", orders, &no_code, body()).await;
    assert_eq!(code(&answer), (404, "code_not_found"));
    for uri in ["/v1/guest/sitting", "/v1/guest/bill-shares"] {
        let method = if uri.ends_with("sitting") {
            "GET"
        } else {
            "POST"
        };
        let answer = guest(&router, &cafe, &phone, method, uri, None).await;
        assert_eq!(code(&answer), (401, "unauthenticated"), "never ordered");
    }

    let line = json!({ "product_id": cafe.soda, "quantity": 1 });
    let with = |name: &str, value: Value| {
        let mut line = line.clone();
        line[name] = value;
        json!([line])
    };
    let twice = Uuid::now_v7();
    for (lines, status, want) in [
        (json!([]), 400, "order_lines_invalid"),
        (json!(vec![&line; 21]), 400, "order_lines_invalid"),
        (with("quantity", json!(100)), 400, "quantity_invalid"),
        (with("note", json!("a".repeat(141))), 400, "note_invalid"),
        (
            with("option_ids", json!([twice, twice])),
            400,
            "answer_repeated",
        ),
        (
            with("modifier_ids", json!([twice, twice])),
            400,
            "modifier_repeated",
        ),
        (
            with("modifier_ids", json!([twice])),
            404,
            "modifier_not_found",
        ),
        (with("option_ids", json!([twice])), 404, "option_not_found"),
        (with("product_id", json!(twice)), 404, "product_not_found"),
        (with("price_minor", json!(1)), 400, "invalid_request"),
    ] {
        let body = json!({ "guest_order_id": Uuid::now_v7(), "lines": lines });
        let answer = guest(&router, &cafe, &phone, "POST", orders, Some(body)).await;
        assert_eq!(code(&answer), (status, want), "{}", answer.1);
    }
    let old: Uuid = "0193b3a7-0000-7000-8000-000000000001".parse().unwrap();
    let old = Some(sodas(&cafe, old, 1));
    let answer = guest(&router, &cafe, &phone, "POST", orders, old).await;
    assert_eq!(code(&answer), (400, "order_id_invalid"));

    ordered(&router, &cafe, &phone).await;
    let answer = guest(&router, &cafe, &phone, "POST", orders, body()).await;
    assert_eq!(code(&answer), (409, "order_waiting"));
    let shares = "/v1/guest/bill-shares";
    let nothing = Some(json!({ "kind": "nothing" }));
    let answer = guest(&router, &cafe, &phone, "POST", shares, nothing).await;
    assert_eq!(code(&answer), (400, "invalid_request"));
    let all = Some(json!({ "kind": "all" }));
    let answer = send(&router, "POST", shares, &no_code, all).await;
    assert_eq!(code(&answer), (400, "invalid_idempotency_key"));
}

#[tokio::test]
async fn v32_settings_decide_what_a_scan_opens() {
    let router = router().await;
    let cafe = cafe(&router, 30).await;
    let setting = |mode: &str, till: Value, version: i64| {
        Some(
            json!({ "branch_id": cafe.branch, "mode": mode, "till_id": till,
                     "version": version }),
        )
    };
    let set = async |bearer: &str, body| cafe.staff(&router, bearer, "PUT", SETTINGS, body).await;
    let till = json!(cafe.till);
    for (body, status, want) in [
        (setting("order", Value::Null, 1), 400, "guest_till_required"),
        (setting("menu", till.clone(), 1), 400, "guest_till_required"),
        (setting("pay", Value::Null, 1), 400, "invalid_request"),
        (setting("off", Value::Null, 0), 409, "version_conflict"),
        (
            setting("order", json!(Uuid::now_v7()), 1),
            404,
            "till_not_found",
        ),
        (None, 400, "invalid_request"),
    ] {
        assert_eq!(code(&set(&cafe.owner, body).await), (status, want));
    }
    let elsewhere = json!({ "branch_id": Uuid::now_v7(), "mode": "off", "version": 0 });
    let answer = set(&cafe.owner, Some(elsewhere)).await;
    assert_eq!(code(&answer), (404, "branch_not_found"));
    let answer = set(&cafe.clerk, setting("off", Value::Null, 1)).await;
    assert_eq!(code(&answer), (403, "not_permitted"));

    let same = key();
    let headers = [("authorization", &*cafe.owner), ("idempotency-key", &*same)];
    let off = setting("off", Value::Null, 1);
    let first = send(&router, "PUT", SETTINGS, &headers, off.clone()).await;
    assert_eq!((first.0, &first.1["version"]), (200, &json!(2)));
    assert_eq!(send(&router, "PUT", SETTINGS, &headers, off).await, first);
    let menu = setting("menu", Value::Null, 2);
    let other = send(&router, "PUT", SETTINGS, &headers, menu.clone()).await;
    assert_eq!(code(&other), (409, "idempotency_conflict"));
    let phone = token(30);
    let read = async || guest(&router, &cafe, &phone, "GET", "/v1/guest/menu", None).await;
    assert_eq!(code(&read().await), (409, "guest_menu_off"));
    assert_eq!(set(&cafe.owner, menu).await.0, 200);
    assert_eq!(read().await.1["ordering"], "menu_only");
    let body = Some(sodas(&cafe, Uuid::now_v7(), 1));
    let answer = guest(&router, &cafe, &phone, "POST", "/v1/guest/orders", body).await;
    assert_eq!(code(&answer), (409, "ordering_closed"));
    let listed = cafe
        .staff(&router, &cafe.owner, "GET", SETTINGS, None)
        .await;
    assert_eq!(listed.1["settings"][0]["mode"], "menu");
    let listed = cafe
        .staff(&router, &cafe.clerk, "GET", SETTINGS, None)
        .await;
    assert_eq!(code(&listed), (403, "not_permitted"));
}

#[tokio::test]
async fn v32_codes_are_made_replaced_and_listed_by_who_manages_tables() {
    let router = router().await;
    let cafe = cafe(&router, 40).await;
    let make =
        async |bearer: &str, body| cafe.staff(&router, bearer, "POST", CODES, Some(body)).await;
    let table = json!({ "table_id": cafe.table });
    for (bearer, body, status, want) in [
        (&cafe.owner, json!({}), 400, "invalid_request"),
        (
            &cafe.owner,
            json!({ "table_id": cafe.table, "menu_branch_id": cafe.branch }),
            400,
            "invalid_request",
        ),
        (
            &cafe.owner,
            json!({ "table_id": key() }),
            404,
            "table_not_found",
        ),
        (
            &cafe.owner,
            json!({ "menu_branch_id": key() }),
            404,
            "branch_not_found",
        ),
        (&cafe.clerk, table.clone(), 403, "not_permitted"),
        (&cafe.pos, table.clone(), 401, "unauthenticated"),
    ] {
        assert_eq!(code(&make(bearer, body).await), (status, want));
    }
    let same = key();
    let headers = [("authorization", &*cafe.owner), ("idempotency-key", &*same)];
    let new = send(&router, "POST", CODES, &headers, Some(table.clone())).await;
    assert_eq!(new.0, 201, "{}", new.1);
    let again = send(&router, "POST", CODES, &headers, Some(table)).await;
    assert_eq!(again, new, "a retry makes no third code");
    let board = json!({ "menu_branch_id": cafe.branch });
    let other = send(&router, "POST", CODES, &headers, Some(board.clone())).await;
    assert_eq!(code(&other), (409, "idempotency_conflict"));
    let board = make(&cafe.owner, board).await;
    let phone = token(40);
    let old = guest(&router, &cafe, &phone, "GET", "/v1/guest/menu", None).await;
    assert_eq!(code(&old), (404, "code_not_found"), "the replaced one");
    let by_board = [
        ("guest-code", board.1["code"].as_str().unwrap()),
        ("guest-token", &*phone),
    ];
    let body = Some(sodas(&cafe, Uuid::now_v7(), 1));
    let answer = send(&router, "POST", "/v1/guest/orders", &by_board, body).await;
    assert_eq!(code(&answer), (409, "table_code_required"));
    let list = format!("{CODES}?branch_id={}", cafe.branch);
    let listed = cafe.staff(&router, &cafe.owner, "GET", &list, None).await;
    assert_eq!(listed.1["codes"], json!([board.1, new.1]));
    let listed = cafe.staff(&router, &cafe.clerk, "GET", &list, None).await;
    assert_eq!(code(&listed), (403, "not_permitted"));
    let listed = cafe.staff(&router, &cafe.owner, "GET", CODES, None).await;
    assert_eq!(code(&listed), (400, "invalid_request"));
}

#[tokio::test]
async fn v32_staff_refuse_block_and_end_a_sitting_and_the_till_waits_for_them() {
    let router = router().await;
    let cafe = cafe(&router, 50).await;
    let phone = token(50);
    let order = ordered(&router, &cafe, &phone).await;
    let staff = async |uri: &str, body| cafe.staff(&router, &cafe.pos, "POST", uri, body).await;
    let count = Some(json!({ "currency": "ZMW", "counted_cash_minor": 0 }));
    let close = format!("/v1/till-sessions/{}/close", cafe.till_session);
    let held = staff(&close, count.clone()).await;
    assert_eq!(code(&held), (409, "guest_orders_waiting"));
    let table = format!("/v1/restaurant/tables/{}/close", cafe.table);
    let version = Some(json!({ "version": 1 }));
    let held = cafe
        .staff(&router, &cafe.owner, "POST", &table, version)
        .await;
    assert_eq!(code(&held), (409, "guest_orders_waiting"));

    let refuse = format!("{WAITING}/{order}/refuse");
    for (body, want) in [
        (json!({ "reason": " " }), "reason_required"),
        (json!({ "reason": "a".repeat(201) }), "reason_too_long"),
        (json!({}), "invalid_request"),
    ] {
        assert_eq!(code(&staff(&refuse, Some(body)).await), (400, want));
    }
    let body = json!({ "reason": "No one there", "block_phone": true });
    let clerk = cafe.staff(&router, &cafe.clerk, "POST", &refuse, Some(body.clone()));
    assert_eq!(
        code(&clerk.await),
        (403, "not_permitted"),
        "away from a till"
    );
    let same = key();
    let headers = [("authorization", &*cafe.pos), ("idempotency-key", &*same)];
    let refused = send(&router, "POST", &refuse, &headers, Some(body.clone())).await;
    assert_eq!((refused.0, &refused.1["state"]), (200, &json!("refused")));
    let again = send(&router, "POST", &refuse, &headers, Some(body)).await;
    assert_eq!(again, refused);
    let other = Some(json!({ "reason": "Another" }));
    let other = send(&router, "POST", &refuse, &headers, other).await;
    assert_eq!(code(&other), (409, "idempotency_conflict"));
    let late = staff(&format!("{WAITING}/{order}/confirm"), None).await;
    assert_eq!(code(&late), (409, "guest_order_decided"));
    let body = Some(sodas(&cafe, Uuid::now_v7(), 1));
    let answer = guest(&router, &cafe, &phone, "POST", "/v1/guest/orders", body).await;
    assert_eq!(code(&answer), (409, "sitting_closed"));

    // The next guests; an Owner refuses from their own phone (slice 2c).
    let order = ordered(&router, &cafe, &token(51)).await;
    let refuse = format!("{WAITING}/{order}/refuse");
    let body = Some(json!({ "reason": "Closing" }));
    let by_owner = cafe
        .staff(&router, &cafe.owner, "POST", &refuse, body)
        .await;
    assert_eq!(by_owner.0, 200, "{}", by_owner.1);
    let pin = json!({ "reason": "x", "approver": { "user_id": key(), "pin": "2580" } });
    let with_pin = cafe
        .staff(&router, &cafe.owner, "POST", &refuse, Some(pin))
        .await;
    assert_eq!(
        code(&with_pin),
        (400, "invalid_request"),
        "a PIN is for a till"
    );

    // And a sitting ended by hand.
    let third = token(52);
    ordered(&router, &cafe, &third).await;
    let mine = guest(&router, &cafe, &third, "GET", "/v1/guest/sitting", None).await;
    let end = format!(
        "/v1/restaurant/sittings/{}/close",
        text(&mine, "sitting_id")
    );
    let reason = || Some(json!({ "reason": "Left" }));
    let ended = staff(&end, reason()).await;
    assert_eq!((ended.0, &ended.1["state"]), (200, &json!("closed")));
    assert_eq!(code(&staff(&end, reason()).await), (409, "sitting_closed"));
    let nowhere = format!("/v1/restaurant/sittings/{}/close", key());
    let nowhere = staff(&nowhere, reason()).await;
    assert_eq!(code(&nowhere), (404, "sitting_not_found"));
    for uri in [&*end, &*refuse, &*format!("{WAITING}/{order}/confirm")] {
        let no_key = [("authorization", &*cafe.pos)];
        let answer = send(&router, "POST", uri, &no_key, reason()).await;
        assert_eq!(code(&answer), (400, "invalid_idempotency_key"));
        let answer = send(&router, "POST", uri, &[], reason()).await;
        assert_eq!(code(&answer), (401, "unauthenticated"));
    }
    assert_eq!(staff(&close, count).await.0, 200, "nothing waits now");
}

#[tokio::test]
async fn v32_a_guest_takes_back_a_waiting_order() {
    let router = router().await;
    let cafe = cafe(&router, 100).await;
    let phone = token(100);
    let order = ordered(&router, &cafe, &phone).await;
    let uri = format!("/v1/guest/orders/{order}/withdraw");
    let none = send(&router, "POST", &uri, &[], None).await;
    assert_eq!(code(&none), (401, "unauthenticated"));
    let never = guest(&router, &cafe, &token(101), "POST", &uri, None).await;
    assert_eq!(code(&never), (401, "unauthenticated"), "never ordered");
    let no_key = [("guest-token", &*phone)];
    let answer = send(&router, "POST", &uri, &no_key, None).await;
    assert_eq!(code(&answer), (400, "invalid_idempotency_key"));
    let friends = token(102);
    ordered(&router, &cafe, &friends).await;
    let theirs = guest(&router, &cafe, &friends, "POST", &uri, None).await;
    assert_eq!(code(&theirs), (404, "guest_order_not_found"));
    for nowhere in [key(), "x".to_owned()] {
        let uri = format!("/v1/guest/orders/{nowhere}/withdraw");
        let answer = guest(&router, &cafe, &phone, "POST", &uri, None).await;
        assert_eq!(code(&answer), (404, "guest_order_not_found"));
    }

    let same = key();
    let headers = [("guest-token", &*phone), ("idempotency-key", &*same)];
    let back = send(&router, "POST", &uri, &headers, None).await;
    assert_eq!((back.0, &back.1["state"]), (200, &json!("withdrawn")));
    assert_eq!(send(&router, "POST", &uri, &headers, None).await, back);
    let next = ordered(&router, &cafe, &phone).await;
    let uri = format!("/v1/guest/orders/{next}/withdraw");
    let other = send(&router, "POST", &uri, &headers, None).await;
    assert_eq!(code(&other), (409, "idempotency_conflict"));
    let confirm = format!("{WAITING}/{next}/confirm");
    let confirmed = cafe.staff(&router, &cafe.pos, "POST", &confirm, None).await;
    assert_eq!(confirmed.0, 200, "{}", confirmed.1);
    let late = guest(&router, &cafe, &phone, "POST", &uri, None).await;
    assert_eq!(code(&late), (409, "guest_order_decided"));
}

/// Review of PR 35: staff answer a whole table at once.
#[tokio::test]
async fn v32_staff_refuse_every_order_waiting_at_a_table() {
    let router = router().await;
    let cafe = cafe(&router, 80).await;
    let first = ordered(&router, &cafe, &token(80)).await;
    let staff = async |uri: &str, body| cafe.staff(&router, &cafe.pos, "POST", uri, body).await;
    let confirmed = staff(&format!("{WAITING}/{first}/confirm"), None).await;
    let uri = format!(
        "/v1/restaurant/sittings/{}/refuse-orders",
        text(&confirmed, "sitting_id")
    );
    for n in 81..91 {
        ordered(&router, &cafe, &token(n)).await;
    }
    let body = Some(sodas(&cafe, Uuid::now_v7(), 1));
    let late = guest(&router, &cafe, &token(91), "POST", "/v1/guest/orders", body).await;
    assert_eq!(code(&late), (409, "too_many_orders_waiting"));

    for (body, want) in [
        (json!({ "reason": " " }), "reason_required"),
        (json!({ "reason": "a".repeat(201) }), "reason_too_long"),
        (json!({ "reason": "a\u{7}" }), "reason_invalid"),
        (json!({}), "invalid_request"),
        (json!({ "reason": "x", "approver": 1 }), "invalid_request"),
    ] {
        assert_eq!(code(&staff(&uri, Some(body)).await), (400, want));
    }
    let body = json!({ "reason": "Not seated", "block_phones": true });
    for (headers, want) in [
        (&[][..], (401, "unauthenticated")),
        (&[("authorization", &*cafe.owner)], (401, "unauthenticated")),
        (
            &[("authorization", &*cafe.pos)],
            (400, "invalid_idempotency_key"),
        ),
    ] {
        let answer = send(&router, "POST", &uri, headers, Some(body.clone())).await;
        assert_eq!(code(&answer), want);
    }
    let nowhere = format!("/v1/restaurant/sittings/{}/refuse-orders", key());
    for nowhere in [&*nowhere, "/v1/restaurant/sittings/x/refuse-orders"] {
        let answer = staff(nowhere, Some(body.clone())).await;
        assert_eq!(code(&answer), (404, "sitting_not_found"));
    }

    let same = key();
    let headers = [("authorization", &*cafe.pos), ("idempotency-key", &*same)];
    let all = send(&router, "POST", &uri, &headers, Some(body.clone())).await;
    assert_eq!((all.0, &all.1["refused_count"]), (200, &json!(10)));
    assert_eq!(all.1["state"], "open");
    let again = send(&router, "POST", &uri, &headers, Some(body)).await;
    assert_eq!(again, all);
    let other = Some(json!({ "reason": "Not seated" }));
    let other = send(&router, "POST", &uri, &headers, other).await;
    assert_eq!(code(&other), (409, "idempotency_conflict"));
    let waiting = cafe.staff(&router, &cafe.pos, "GET", WAITING, None).await;
    assert_eq!(waiting.1["orders"], json!([]));
}

/// Review of PR 35: a used token with another table's working code.
#[tokio::test]
async fn v32_a_guest_who_moved_tables_is_told_to_start_again() {
    let router = router().await;
    let mut cafe = cafe(&router, 95).await;
    let phone = token(95);
    let first = ordered(&router, &cafe, &phone).await;
    cafe.staff(
        &router,
        &cafe.pos,
        "POST",
        &format!("{WAITING}/{first}/confirm"),
        None,
    )
    .await;
    let orders = "/v1/guest/orders";
    let table = json!({ "name": "Table 2" });
    let table = cafe
        .staff(
            &router,
            &cafe.owner,
            "POST",
            "/v1/restaurant/tables",
            Some(table),
        )
        .await;
    let table = json!({ "table_id": text(&table, "table_id") });
    let moved = cafe
        .staff(&router, &cafe.owner, "POST", CODES, Some(table))
        .await;
    let own = std::mem::replace(&mut cafe.code, text(&moved, "code"));
    let body = || Some(sodas(&cafe, Uuid::now_v7(), 1));
    let answer = guest(&router, &cafe, &phone, "POST", orders, body()).await;
    assert_eq!(code(&answer), (409, "other_table_code"));
    for fine in [&*own, "x", &"A".repeat(22)] {
        let headers = [("guest-code", fine), ("guest-token", &*phone)];
        let answer = send(&router, "POST", orders, &headers, body()).await;
        assert_eq!((answer.0, &answer.1["state"]), (201, &json!("accepted")));
    }
}

#[tokio::test]
async fn v32_an_organization_that_runs_another_product_has_none_of_it() {
    let router = router().await;
    let cafe = cafe(&router, 60).await;
    let phone = token(60);
    let order = ordered(&router, &cafe, &phone).await;
    let org: Uuid = sqlx::query_scalar("SELECT organization_id FROM retail.tills WHERE id = $1")
        .bind(cafe.till)
        .fetch_one(&mut PgConnection::connect_with(&options().await).await.unwrap())
        .await
        .unwrap();
    let org = org.try_into().unwrap();
    testing::clear_product(&options().await, org).await;
    testing::seed_product(&options().await, org, Product::Retail).await;
    let refused = (403, "product_not_enabled");
    let off = json!({ "branch_id": cafe.branch, "mode": "off", "version": 1 });
    let codes = format!("{CODES}?branch_id={}", cafe.branch);
    let reason = json!({ "reason": "x" });
    for (bearer, method, uri, body) in [
        (&cafe.owner, "GET", SETTINGS.to_owned(), None),
        (&cafe.owner, "PUT", SETTINGS.to_owned(), Some(off)),
        (&cafe.owner, "GET", codes, None),
        (
            &cafe.owner,
            "POST",
            CODES.to_owned(),
            Some(json!({ "table_id": cafe.table })),
        ),
        (&cafe.pos, "GET", WAITING.to_owned(), None),
        (
            &cafe.pos,
            "POST",
            format!("{WAITING}/{order}/confirm"),
            None,
        ),
        (
            &cafe.pos,
            "POST",
            format!("{WAITING}/{order}/refuse"),
            Some(reason.clone()),
        ),
        (
            &cafe.pos,
            "POST",
            format!("/v1/restaurant/sittings/{}/close", key()),
            Some(reason.clone()),
        ),
        (
            &cafe.pos,
            "POST",
            format!("/v1/restaurant/sittings/{}/refuse-orders", key()),
            Some(reason),
        ),
    ] {
        let answer = cafe.staff(&router, bearer, method, &uri, body).await;
        assert_eq!(code(&answer), refused, "{method} {uri}");
    }
    let withdraw = format!("/v1/guest/orders/{order}/withdraw");
    for (method, uri, body) in [
        ("GET", "/v1/guest/menu", None),
        ("GET", "/v1/guest/sitting", None),
        (
            "POST",
            "/v1/guest/orders",
            Some(sodas(&cafe, Uuid::now_v7(), 1)),
        ),
        (
            "POST",
            "/v1/guest/bill-shares",
            Some(json!({ "kind": "all" })),
        ),
        ("POST", &*withdraw, None),
    ] {
        let answer = guest(&router, &cafe, &phone, method, uri, body).await;
        assert_eq!(code(&answer), refused, "{method} {uri}");
    }
}

/// A browser's request: its status and headers.
async fn browser(
    router: &Router,
    method: &str,
    uri: &str,
    headers: &[(&str, &str)],
) -> (u16, HeaderMap) {
    let mut request = Request::builder().method(method).uri(uri);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let request = request.body(Body::empty()).unwrap();
    let answer = router.clone().oneshot(request).await.unwrap();
    (answer.status().as_u16(), answer.headers().clone())
}

/// A browser may call the guest endpoints from the web app's own address, and
/// no other; nothing else in the API answers a page elsewhere.
#[tokio::test]
async fn v32_a_browser_calls_the_guest_endpoints_from_the_web_apps_address_only() {
    const APP: &str = "https://menu.example.com";
    const ALLOWED: &str = "access-control-allow-origin";
    let (on, off) = (router_for(Some(APP)).await, router().await);
    let cafe = cafe(&on, 90).await;
    let menu = "/v1/guest/menu";
    let asks = |origin: &'static str| {
        [
            ("origin", origin),
            ("access-control-request-method", "POST"),
            (
                "access-control-request-headers",
                "content-type,guest-code,guest-token,idempotency-key",
            ),
        ]
    };
    for uri in [
        "/v1/guest/orders",
        "/v1/guest/orders/0193b3a0-0000-7000-8000-000000000001/withdraw",
        "/v1/guest/bill-shares",
    ] {
        let (status, headers) = browser(&on, "OPTIONS", uri, &asks(APP)).await;
        assert_eq!(
            (status, &headers[ALLOWED]),
            (200, &HeaderValue::from_static(APP))
        );
        let names = headers["access-control-allow-headers"].to_str().unwrap();
        for name in [
            "content-type",
            "guest-code",
            "guest-token",
            "idempotency-key",
        ] {
            assert!(names.contains(name), "{uri}: {names}");
        }
        assert!(headers.get("access-control-allow-credentials").is_none());
    }
    for other in [
        "https://evil.example.com",
        "http://menu.example.com",
        "https://menu.example.com.evil.com",
        "null",
    ] {
        let (_, headers) = browser(&on, "OPTIONS", menu, &asks(other)).await;
        assert!(
            headers.get(ALLOWED).is_none_or(|v| v != other && v != "*"),
            "{other}"
        );
    }
    // The answer itself, and a refusal, can be read there.
    let code = [("origin", APP), ("guest-code", &*cafe.code)];
    let (status, headers) = browser(&on, "GET", menu, &code).await;
    assert_eq!(
        (status, &headers[ALLOWED]),
        (200, &HeaderValue::from_static(APP))
    );
    assert!(headers["vary"].to_str().unwrap().contains("origin"));
    let (status, headers) = browser(&on, "GET", menu, &[("origin", APP)]).await;
    assert_eq!(
        (status, &headers[ALLOWED]),
        (404, &HeaderValue::from_static(APP))
    );
    let exposed = headers["access-control-expose-headers"].to_str().unwrap();
    assert!(exposed.contains("retry-after"), "{exposed}");

    // Staff's endpoints never, and nothing at all unless it is set.
    for uri in [WAITING, "/v1/auth/otp", "/v1/products"] {
        let (_, headers) = browser(&on, "OPTIONS", uri, &asks(APP)).await;
        assert!(headers.get(ALLOWED).is_none(), "{uri}");
    }
    let (_, headers) = browser(&off, "OPTIONS", menu, &asks(APP)).await;
    assert!(headers.get(ALLOWED).is_none());
    let (status, headers) = browser(&off, "GET", menu, &code).await;
    assert_eq!(status, 200);
    assert!(headers.get(ALLOWED).is_none());
}

/// Each address, code and phone has its own quota, and a refused request does
/// nothing.
#[tokio::test]
async fn v32_guests_are_limited_by_address_code_and_phone() {
    let cafe = cafe(&router().await, 70).await;
    let limited = async |per_address, per_code, per_phone| {
        let quotas = GuestQuotas {
            per_address,
            per_code,
            per_phone,
            ..GuestQuotas::APPROVED
        };
        let routes = crate::guest::routes(crate::guest::GuestState {
            pool: testing::app_pool(&options().await, 2).await,
            limits: GuestLimits::new(quotas),
            trusted_proxies: TrustedProxies::default(),
            recorded_tenders: true,
            web_origin: None,
        });
        crate::app(routes).layer(MockConnectInfo(SocketAddr::from(([10, 8, 0, 2], 4000))))
    };
    let menu = "/v1/guest/menu";
    let few = (limited(1, 9, 9).await, token(70));
    let unknown = send(&few.0, "GET", menu, &[], None).await;
    assert_eq!(code(&unknown), (404, "code_not_found"));
    let over = guest(&few.0, &cafe, &few.1, "GET", menu, None).await;
    assert_eq!(code(&over), (429, "rate_limited"), "the address");
    let by_code = limited(9, 1, 9).await;
    assert_eq!(
        guest(&by_code, &cafe, &few.1, "GET", menu, None).await.0,
        200
    );
    let over = guest(&by_code, &cafe, &token(71), "GET", menu, None).await;
    assert_eq!(code(&over), (429, "rate_limited"), "the code");
    let by_phone = limited(9, 9, 1).await;
    ordered(&by_phone, &cafe, &few.1).await;
    let sitting = "/v1/guest/sitting";
    let read = guest(&by_phone, &cafe, &few.1, "GET", sitting, None).await;
    assert_eq!(read.0, 200);
    let over = guest(&by_phone, &cafe, &few.1, "GET", sitting, None).await;
    assert_eq!(code(&over), (429, "rate_limited"), "the phone");
}
