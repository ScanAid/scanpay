//! The run: sign in, set up, measure, clean up, report. Every request is
//! timed; setup and clean-up requests are reported under `setup.*`.
//!
//! Nothing here is unit-tested: it is exercised by running it against a
//! real API, and the report records every failure.

use std::{
    path::{Path, PathBuf},
    process::ExitCode,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime},
};

use base64::{Engine, engine::general_purpose::STANDARD};
use p256::{
    ecdsa::{DerSignature, SigningKey, signature::Signer},
    elliptic_curve::Generate,
    pkcs8::EncodePublicKey,
};
use reqwest::Method;
use serde_json::{Value, json};
use tracing::{error, info, warn};
use uuid::Uuid;

use crate::{
    config::{Flow, LoadConfig, SignIn},
    report::{RunFacts, render},
    stats::{Sample, summarize},
};

const CURRENCY: &str = "ZMW";
const FLOAT_MINOR: i64 = 10_000;
const PRODUCTS: [(&str, i64); 3] = [
    ("Load test item 1", 1_500),
    ("Load test item 2", 2_250),
    ("Load test item 3", 990),
];
/// The steady read beside the cycles happens this often: the owner's sales
/// list, or the kitchen screen's feed.
const STEADY_READ_EVERY: Duration = Duration::from_secs(5);
/// Refresh the owner's access token (15 minutes) well before it expires.
const OWNER_REFRESH_EVERY: Duration = Duration::from_secs(600);

/// A failed step: what the server answered, never a body or a token.
#[derive(Debug)]
struct Failure(String);

type Step<T> = Result<T, Failure>;

#[derive(Clone)]
struct Api {
    http: reqwest::Client,
    base: Arc<str>,
    samples: Arc<Mutex<Vec<Sample>>>,
}

impl Api {
    /// Sends one request that should answer `expect`; records its time
    /// under `op` (when given) and returns the JSON body.
    async fn call(
        &self,
        op: Option<&'static str>,
        expect: u16,
        method: Method,
        path: &str,
        bearer: Option<&str>,
        body: Option<Value>,
    ) -> Step<Value> {
        let mut request = self
            .http
            .request(method.clone(), format!("{}{path}", self.base))
            .header("idempotency-key", Uuid::now_v7().to_string());
        if let Some(bearer) = bearer {
            request = request.header("authorization", format!("Bearer {bearer}"));
        }
        if let Some(body) = body {
            request = request
                .header("content-type", "application/json")
                .body(body.to_string());
        }
        let started = Instant::now();
        let outcome = async {
            let response = request.send().await?;
            let status = response.status().as_u16();
            let bytes = response.bytes().await?;
            Ok::<_, reqwest::Error>((status, bytes))
        }
        .await;
        let elapsed = started.elapsed();
        let (ok, result) = match outcome {
            Ok((status, bytes)) if status == expect => (
                true,
                Ok(serde_json::from_slice(&bytes).unwrap_or(Value::Null)),
            ),
            Ok((status, bytes)) => {
                let code = serde_json::from_slice::<Value>(&bytes)
                    .ok()
                    .and_then(|v| v["code"].as_str().map(str::to_owned))
                    .unwrap_or_default();
                (
                    false,
                    Err(Failure(format!(
                        "{method} {} answered {status} {code}",
                        template(path)
                    ))),
                )
            }
            Err(err) => (
                false,
                Err(Failure(format!(
                    "{method} {}: {}",
                    template(path),
                    if err.is_timeout() {
                        "timed out"
                    } else {
                        "connection failed"
                    }
                ))),
            ),
        };
        if let Some(op) = op {
            self.samples
                .lock()
                .expect("samples lock")
                .push(Sample { op, elapsed, ok });
        }
        result
    }
}

/// A path with its ids, receipt numbers and query left out, for messages.
fn template(path: &str) -> String {
    path.split('?')
        .next()
        .unwrap_or_default()
        .split('/')
        .map(|part| {
            if part.len() > 12 || part.contains('-') {
                "{id}"
            } else {
                part
            }
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn text(body: &Value, field: &str) -> Step<String> {
    body[field]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| Failure(format!("the response had no {field}")))
}

fn number(body: &Value, field: &str) -> Step<i64> {
    body[field]
        .as_i64()
        .ok_or_else(|| Failure(format!("the response had no {field}")))
}

struct Key(SigningKey);

impl Key {
    fn new() -> Step<Self> {
        SigningKey::try_generate()
            .map(Key)
            .map_err(|_| Failure("no randomness for a key".to_owned()))
    }

    fn public_key(&self) -> String {
        let spki = self
            .0
            .verifying_key()
            .to_public_key_der()
            .expect("a P-256 key encodes");
        STANDARD.encode(spki.as_bytes())
    }

    fn sign(&self, message: &str) -> String {
        let signature: DerSignature = self.0.sign(message.as_bytes());
        STANDARD.encode(signature.as_bytes())
    }
}

/// The owner's session: an access token bound to the organization, and
/// where its refresh token is kept.
struct Owner {
    access: String,
    refresh: String,
    token_file: Option<PathBuf>,
    organization: Uuid,
}

impl Owner {
    async fn refresh(&mut self, api: &Api) -> Step<()> {
        let tokens = api
            .call(
                Some("setup.refresh"),
                200,
                Method::POST,
                "/v1/sessions/refresh",
                None,
                Some(json!({ "refresh_token": self.refresh })),
            )
            .await?;
        self.refresh = text(&tokens, "refresh_token")?;
        keep_refresh_token(self.token_file.as_deref(), &self.refresh)?;
        self.access = text(&tokens, "access_token")?;
        if tokens["organization_id"].is_null() {
            self.access = select(api, &self.access, self.organization).await?;
        }
        Ok(())
    }
}

fn keep_refresh_token(file: Option<&Path>, token: &str) -> Step<()> {
    match file {
        Some(file) => std::fs::write(file, token)
            .map_err(|_| Failure("could not write the refresh token file".to_owned())),
        None => Ok(()),
    }
}

async fn select(api: &Api, access: &str, organization: Uuid) -> Step<String> {
    let selected = api
        .call(
            Some("setup.select_organization"),
            200,
            Method::POST,
            "/v1/sessions/organization",
            Some(access),
            Some(json!({ "organization_id": organization })),
        )
        .await?;
    text(&selected, "access_token")
}

async fn sign_in(api: &Api, config: &LoadConfig) -> Step<Owner> {
    let (tokens, token_file) = match &config.sign_in {
        SignIn::FixedCode { phone, code } => {
            let challenge = api
                .call(
                    Some("setup.otp_request"),
                    202,
                    Method::POST,
                    "/v1/auth/otp",
                    None,
                    Some(json!({ "phone": phone })),
                )
                .await?;
            let challenge = text(&challenge, "challenge_id")?;
            let key = Key::new()?;
            let tokens = api
                .call(
                    Some("setup.otp_verify"),
                    200,
                    Method::POST,
                    "/v1/auth/otp/verify",
                    None,
                    Some(json!({
                        "challenge_id": challenge,
                        "phone": phone,
                        "code": code,
                        "device": {
                            "public_key": key.public_key(),
                            "proof": key.sign(&format!("scanpay-enroll-v1:{challenge}")),
                        },
                        "display_name": "Load Test",
                    })),
                )
                .await?;
            (tokens, None)
        }
        SignIn::RefreshTokenFile(file) => {
            let token = std::fs::read_to_string(file)
                .map_err(|_| Failure("could not read the refresh token file".to_owned()))?;
            let tokens = api
                .call(
                    Some("setup.refresh"),
                    200,
                    Method::POST,
                    "/v1/sessions/refresh",
                    None,
                    Some(json!({ "refresh_token": token.trim() })),
                )
                .await?;
            keep_refresh_token(Some(file), &text(&tokens, "refresh_token")?)?;
            (tokens, Some(file.clone()))
        }
    };
    let access = text(&tokens, "access_token")?;
    let refresh = text(&tokens, "refresh_token")?;
    let organization = match config.organization {
        Some(organization) => organization,
        None => {
            // ScanPay registers businesses (decided 27 Dec 2026): staff
            // register one for this phone first, and the tool accepts it.
            let claims = api
                .call(
                    Some("setup.my_founding_claims"),
                    200,
                    Method::GET,
                    "/v1/me/founding-claims",
                    Some(&access),
                    None,
                )
                .await?;
            let claim = claims["founding_claims"]
                .get(0)
                .and_then(|claim| claim["founding_claim_id"].as_str())
                .ok_or_else(|| {
                    Failure(
                        "no organization: set LOADGEN_ORGANIZATION_ID, or have ScanPay staff \
                         register a business for this phone"
                            .to_owned(),
                    )
                })?
                .to_owned();
            let accepted = api
                .call(
                    Some("setup.accept_founding_claim"),
                    200,
                    Method::POST,
                    &format!("/v1/founding-claims/{claim}/accept"),
                    Some(&access),
                    None,
                )
                .await?;
            let organization: Uuid = text(&accepted, "organization_id")?
                .parse()
                .map_err(|_| Failure("organization_id is not a UUID".to_owned()))?;
            info!(%organization, "registration accepted; waiting for the founder's membership");
            organization
        }
    };
    // An accepted claim's owner becomes its Owner through the worker.
    for _ in 0..30 {
        match api
            .call(
                None,
                200,
                Method::POST,
                "/v1/sessions/organization",
                Some(&access),
                Some(json!({ "organization_id": organization })),
            )
            .await
        {
            Ok(selected) => {
                return Ok(Owner {
                    access: text(&selected, "access_token")?,
                    refresh,
                    token_file,
                    organization,
                });
            }
            Err(_) if config.organization.is_none() => {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            Err(failure) => return Err(failure),
        }
    }
    Err(Failure(
        "the founder's membership never became active: is the worker running?".to_owned(),
    ))
}

/// The three products, created if missing: (id, unit price).
async fn products(api: &Api, owner: &str) -> Step<Vec<(String, i64)>> {
    let mut found: Vec<Option<(String, i64)>> = vec![None; PRODUCTS.len()];
    let mut cursor: Option<String> = None;
    for _ in 0..20 {
        let path = match &cursor {
            Some(cursor) => format!("/v1/products?limit=100&active=true&cursor={cursor}"),
            None => "/v1/products?limit=100&active=true".to_owned(),
        };
        let page = api
            .call(
                Some("setup.products_list"),
                200,
                Method::GET,
                &path,
                Some(owner),
                None,
            )
            .await?;
        for product in page["products"].as_array().into_iter().flatten() {
            for (slot, (name, price)) in found.iter_mut().zip(PRODUCTS) {
                if product["name"] == name
                    && product["unit_price_minor"] == price
                    && product["currency"] == CURRENCY
                {
                    *slot = Some((text(product, "product_id")?, price));
                }
            }
        }
        match page["next_cursor"].as_str() {
            Some(next) => cursor = Some(next.to_owned()),
            None => break,
        }
    }
    let mut out = Vec::new();
    for (slot, (name, price)) in found.into_iter().zip(PRODUCTS) {
        let product = match slot {
            Some(product) => product,
            None => {
                let created = api
                    .call(
                        Some("setup.product_create"),
                        201,
                        Method::POST,
                        "/v1/products",
                        Some(owner),
                        Some(json!({
                            "name": name,
                            "unit_price_minor": price,
                            "currency": CURRENCY,
                        })),
                    )
                    .await?;
                (text(&created, "product_id")?, price)
            }
        };
        out.push(product);
    }
    Ok(out)
}

/// The tills `LG01`…, created if missing: (code, till id).
async fn tills(api: &Api, owner: &str, count: u32) -> Step<Vec<(String, String)>> {
    let listed = api
        .call(
            Some("setup.tills_list"),
            200,
            Method::GET,
            "/v1/tills",
            Some(owner),
            None,
        )
        .await?;
    let mut out = Vec::new();
    for n in 1..=count {
        let code = format!("LG{n:02}");
        let existing = listed["tills"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|till| till["code"] == code.as_str() && till["status"] == "active");
        let till = match existing {
            Some(till) => text(till, "till_id")?,
            None => {
                let created = api
                    .call(
                        Some("setup.till_create"),
                        201,
                        Method::POST,
                        "/v1/tills",
                        Some(owner),
                        Some(json!({ "code": code, "name": format!("Load test {code}") })),
                    )
                    .await?;
                text(&created, "till_id")?
            }
        };
        out.push((code, till));
    }
    Ok(out)
}

/// One simulated till: its terminal, cashier session and till session.
struct Terminal {
    code: String,
    device: String,
    pos: String,
    till_session: String,
    /// The till session's expected cash when the measured phase began.
    expected_at_start: i64,
}

async fn set_up_terminal(api: &Api, owner: &str, code: String, till: String) -> Step<Terminal> {
    let key = Key::new()?;
    let issued = api
        .call(
            Some("setup.enrollment_code"),
            201,
            Method::POST,
            "/v1/device-enrollment-codes",
            Some(owner),
            Some(json!({ "till_id": till })),
        )
        .await?;
    let enrollment = text(&issued, "code")?;
    let connect_ref = text(&issued, "connect_ref")?;
    let device = api
        .call(
            Some("setup.device_enroll"),
            201,
            Method::POST,
            "/v1/devices",
            None,
            Some(json!({
                "connect_ref": connect_ref,
                "code": enrollment,
                "public_key": key.public_key(),
                "proof": key.sign(&format!("scanpay-device-enroll-v2:{connect_ref}:{enrollment}")),
                "name": format!("Load {code}"),
                "kind": "countertop",
            })),
        )
        .await?;
    let device = text(&device, "device_id")?;
    let challenge = api
        .call(
            Some("setup.cashier_challenge"),
            201,
            Method::POST,
            &format!("/v1/devices/{device}/challenges"),
            Some(owner),
            None,
        )
        .await?;
    let challenge = text(&challenge, "challenge")?;
    let started = api
        .call(
            Some("setup.cashier_session_start"),
            201,
            Method::POST,
            "/v1/cashier-sessions",
            Some(owner),
            Some(json!({
                "device_id": device,
                "challenge": challenge,
                "signature": key.sign(&format!("scanpay-cashier-session-v1:{challenge}")),
            })),
        )
        .await?;
    let pos = text(&started, "cashier_token")?;
    // An earlier run's till session is carried on, not opened twice. The
    // probe isn't timed: no session (404) is its usual answer.
    let session = match api
        .call(
            None,
            200,
            Method::GET,
            "/v1/till-sessions/current",
            Some(&pos),
            None,
        )
        .await
    {
        Ok(current) => current,
        Err(_) => {
            api.call(
                Some("setup.till_session_open"),
                201,
                Method::POST,
                &format!("/v1/tills/{till}/sessions"),
                Some(&pos),
                Some(json!({ "currency": CURRENCY, "float_minor": FLOAT_MINOR })),
            )
            .await?
        }
    };
    Ok(Terminal {
        code,
        device,
        pos,
        till_session: text(&session, "till_session_id")?,
        // A session just opened expects exactly its float.
        expected_at_start: number(&session, "expected_cash_minor")
            .or_else(|_| number(&session, "float_minor"))?,
    })
}

/// One cycle's sale lines: a product or two, by the cycle number.
fn lines(products: &[(String, i64)], n: usize) -> Vec<Value> {
    let mut lines = vec![json!({ "product_id": products[n % 3].0, "quantity": 1 + n % 2 })];
    if n.is_multiple_of(2) {
        lines.push(json!({ "product_id": products[(n + 1) % 3].0, "quantity": 1 }));
    }
    lines
}

/// The measured cycles at one terminal: the cash taken.
async fn cashier(
    api: Api,
    pos: String,
    products: Arc<Vec<(String, i64)>>,
    cycles: u32,
    interval: Duration,
    offset: Duration,
) -> i64 {
    tokio::time::sleep(offset).await;
    let pos = pos.as_str();
    let mut taken = 0;
    for cycle in 0..cycles {
        let due = Instant::now() + interval;
        let sale = Uuid::now_v7();
        let created = api
            .call(
                Some("sale.create"),
                201,
                Method::POST,
                "/v1/sales",
                Some(pos),
                Some(json!({ "sale_id": sale, "lines": lines(&products, cycle as usize) })),
            )
            .await;
        if let Ok(created) = created
            && let Ok(payable) = number(&created, "payable_minor")
        {
            let received = (payable + 4_999) / 5_000 * 5_000;
            let tendered = api
                .call(
                    Some("sale.tender"),
                    200,
                    Method::POST,
                    &format!("/v1/sales/{sale}/tenders"),
                    Some(pos),
                    Some(json!({
                        "currency": CURRENCY,
                        "payable_minor": payable,
                        "cash_received_minor": received,
                        "change_minor": received - payable,
                    })),
                )
                .await;
            match tendered {
                Ok(tendered) => {
                    taken += payable;
                    if let Ok(receipt) = text(&tendered, "receipt_number") {
                        let path = format!("/v1/receipts/{receipt}");
                        let _ = api
                            .call(
                                Some("receipt.read"),
                                200,
                                Method::GET,
                                &path,
                                Some(pos),
                                None,
                            )
                            .await;
                        if cycle % 10 == 9 {
                            let _ = api
                                .call(
                                    Some("receipt.reprint"),
                                    201,
                                    Method::POST,
                                    &format!("{path}/reprints"),
                                    Some(pos),
                                    None,
                                )
                                .await;
                            let _ = api
                                .call(
                                    Some("products.list"),
                                    200,
                                    Method::GET,
                                    "/v1/products?limit=100&active=true",
                                    Some(pos),
                                    None,
                                )
                                .await;
                        }
                    }
                }
                Err(failure) => {
                    // An open sale would stop the till session closing.
                    warn!(failure = %failure.0, "tender failed; voiding the sale");
                    let _ = api
                        .call(
                            Some("sale.void"),
                            200,
                            Method::POST,
                            &format!("/v1/sales/{sale}/void"),
                            Some(pos),
                            Some(json!({ "reason": "load test: tender failed" })),
                        )
                        .await;
                }
            }
        }
        tokio::time::sleep_until(due.into()).await;
    }
    taken
}

/// The measured cycles at one Restaurant terminal: a takeaway order of two
/// dishes, sent to the kitchen, billed, paid in cash and its receipt read. The
/// cash taken.
async fn waiter(
    api: Api,
    pos: String,
    products: Arc<Vec<(String, i64)>>,
    cycles: u32,
    interval: Duration,
    offset: Duration,
) -> i64 {
    tokio::time::sleep(offset).await;
    let mut taken = 0;
    for cycle in 0..cycles {
        let due = Instant::now() + interval;
        let order = Uuid::now_v7();
        match serve(&api, &pos, &products, order, cycle as usize).await {
            Ok(paid) => taken += paid,
            Err(failure) => {
                // An open order would stop the till session closing.
                warn!(failure = %failure.0, "an order failed; cancelling it");
                let _ = api
                    .call(
                        Some("order.cancel"),
                        200,
                        Method::POST,
                        &format!("/v1/restaurant/orders/{order}/cancel"),
                        Some(&pos),
                        Some(json!({ "reason": "load test: a step failed" })),
                    )
                    .await;
            }
        }
        tokio::time::sleep_until(due.into()).await;
    }
    taken
}

/// One order from opening to receipt: what was paid. A bill that isn't paid
/// is voided, which opens its order again.
async fn serve(
    api: &Api,
    pos: &str,
    products: &[(String, i64)],
    order: Uuid,
    cycle: usize,
) -> Step<i64> {
    let post = async |op, expect, path: String, body| {
        api.call(Some(op), expect, Method::POST, &path, Some(pos), body)
            .await
    };
    let get = async |op, path: &str| {
        api.call(Some(op), 200, Method::GET, path, Some(pos), None)
            .await
    };
    let orders = "/v1/restaurant/orders";
    let body = json!({ "order_id": order });
    post("order.open", 201, orders.to_owned(), Some(body)).await?;
    for n in 0..2 {
        let body = json!({ "product_id": products[(cycle + n) % 3].0, "quantity": 1 + n });
        post(
            "order.line",
            201,
            format!("{orders}/{order}/lines"),
            Some(body),
        )
        .await?;
    }
    post("order.send", 201, format!("{orders}/{order}/tickets"), None).await?;
    let bill = post("bill.make", 201, format!("{orders}/{order}/bill"), None).await?;
    let total = number(&bill, "total_minor")?;
    let bill = format!("/v1/restaurant/bills/{}", text(&bill, "bill_id")?);
    let received = (total + 4_999) / 5_000 * 5_000;
    let cash = json!({
        "currency": CURRENCY,
        "payable_minor": total,
        "cash_received_minor": received,
        "change_minor": received - total,
    });
    let paid = match post("bill.tender", 200, format!("{bill}/tenders"), Some(cash)).await {
        Ok(paid) => paid,
        Err(failure) => {
            let reason = json!({ "reason": "load test: tender failed" });
            let _ = post("bill.void", 200, format!("{bill}/void"), Some(reason)).await;
            return Err(failure);
        }
    };
    // Paid: nothing after this can undo it, and failures are only counted.
    if let Ok(receipt) = text(&paid, "receipt_number") {
        let path = format!("/v1/restaurant/receipts/{receipt}");
        let _ = get("bill_receipt.read", &path).await;
        if cycle % 10 == 9 {
            let _ = post(
                "bill_receipt.reprint",
                201,
                format!("{path}/reprints"),
                None,
            )
            .await;
            let _ = get("menu.read", "/v1/restaurant/menu").await;
            let _ = get("bills.list", "/v1/restaurant/bills?limit=50").await;
        }
    }
    Ok(total)
}

/// Reads the kitchen feed after `after`, as a kitchen screen does: the last
/// feed number it now has.
async fn kitchen_feed(api: &Api, op: &'static str, pos: &str, after: i64) -> Step<i64> {
    let page = api
        .call(
            Some(op),
            200,
            Method::GET,
            &format!("/v1/restaurant/tickets?after={after}&limit=200"),
            Some(pos),
            None,
        )
        .await?;
    let last = page["tickets"]
        .as_array()
        .and_then(|tickets| tickets.last());
    last.map_or(Ok(after), |ticket| number(ticket, "feed_no"))
}

/// Closes a terminal's till session at its expected cash, after checking
/// that figure is exactly the start plus the cash taken; then ends its
/// cashier session and revokes the device. Every step is attempted.
async fn clean_up(api: &Api, owner: &str, terminal: &Terminal, taken: Option<i64>) -> Vec<Failure> {
    let mut failures = Vec::new();
    let current = api
        .call(
            Some("setup.till_session_current"),
            200,
            Method::GET,
            "/v1/till-sessions/current",
            Some(&terminal.pos),
            None,
        )
        .await
        .and_then(|current| number(&current, "expected_cash_minor"));
    match current {
        Ok(expected) => {
            if let Some(taken) = taken
                && expected != terminal.expected_at_start + taken
            {
                failures.push(Failure(format!(
                    "{}: the server expects {expected} ngwee; the sales took {taken} from {}",
                    terminal.code, terminal.expected_at_start
                )));
            }
            if let Err(failure) = api
                .call(
                    Some("setup.till_session_close"),
                    200,
                    Method::POST,
                    &format!("/v1/till-sessions/{}/close", terminal.till_session),
                    Some(&terminal.pos),
                    Some(json!({ "currency": CURRENCY, "counted_cash_minor": expected })),
                )
                .await
            {
                failures.push(failure);
            }
        }
        Err(failure) => failures.push(failure),
    }
    if let Err(failure) = api
        .call(
            Some("setup.cashier_session_end"),
            200,
            Method::DELETE,
            "/v1/cashier-sessions/current",
            Some(&terminal.pos),
            None,
        )
        .await
    {
        failures.push(failure);
    }
    if let Err(failure) = api
        .call(
            Some("setup.device_revoke"),
            200,
            Method::DELETE,
            &format!("/v1/devices/{}", terminal.device),
            Some(owner),
            None,
        )
        .await
    {
        failures.push(failure);
    }
    failures
}

/// Now, UTC, as RFC 3339 to the second.
fn now_rfc3339() -> String {
    let secs = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default();
    let (days, rem) = ((secs / 86_400) as i64, secs % 86_400);
    // The civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rem / 3_600,
        rem % 3_600 / 60,
        rem % 60
    )
}

/// The HTTP client every request uses. It asks for gzip, as a real client
/// must (05 §4), so a large answer such as a sales page is measured at the
/// size a till would receive.
fn http_client() -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
}

pub async fn run(config: LoadConfig) -> ExitCode {
    let Ok(http) = http_client() else {
        error!("could not build the HTTP client");
        return ExitCode::FAILURE;
    };
    let api = Api {
        http,
        base: config.base_url.as_str().into(),
        samples: Arc::default(),
    };
    let (per_terminal, per_organization) = config.planned_rates();
    info!(
        terminals = config.terminals,
        cycles = config.cycles,
        per_terminal_per_minute = per_terminal,
        per_organization_per_minute = per_organization,
        "setting up"
    );

    let mut owner = match sign_in(&api, &config).await {
        Ok(owner) => owner,
        Err(failure) => {
            error!(failure = %failure.0, "sign-in failed");
            return ExitCode::FAILURE;
        }
    };
    let setup = async {
        let products = products(&api, &owner.access).await?;
        let mut terminals = Vec::new();
        for (code, till) in tills(&api, &owner.access, config.terminals).await? {
            terminals.push(set_up_terminal(&api, &owner.access, code, till).await?);
        }
        Ok::<_, Failure>((products, terminals))
    };
    let (products, terminals) = match setup.await {
        Ok(ready) => ready,
        Err(failure) => {
            error!(
                failure = %failure.0,
                "setup failed; anything it made stays (a re-run reuses the tills and till sessions)"
            );
            return ExitCode::FAILURE;
        }
    };

    // The kitchen screen starts from what an earlier run left behind.
    let mut fed = 0;
    if config.flow == Flow::Restaurant {
        loop {
            match kitchen_feed(&api, "setup.kitchen_feed", &terminals[0].pos, fed).await {
                Ok(last) if last > fed => fed = last,
                Ok(_) => break,
                Err(failure) => {
                    error!(failure = %failure.0, "the kitchen feed can't be read");
                    return ExitCode::FAILURE;
                }
            }
        }
    }

    info!("measuring");
    let started_at = now_rfc3339();
    let measured_from = Instant::now();
    let setup_samples = api.samples.lock().expect("samples lock").len();
    let products = Arc::new(products);
    let stagger = config.interval / config.terminals;
    let tasks: Vec<_> = terminals
        .iter()
        .enumerate()
        .map(|(i, terminal)| {
            let (api, pos, products) = (api.clone(), terminal.pos.clone(), products.clone());
            let (cycles, interval, offset) = (config.cycles, config.interval, stagger * i as u32);
            match config.flow {
                Flow::Retail => tokio::spawn(cashier(api, pos, products, cycles, interval, offset)),
                Flow::Restaurant => {
                    tokio::spawn(waiter(api, pos, products, cycles, interval, offset))
                }
            }
        })
        .collect();
    let mut last_refresh = Instant::now();
    let mut next_read = Instant::now() + STEADY_READ_EVERY;
    while !tasks.iter().all(|task| task.is_finished()) {
        if Instant::now() >= next_read {
            if last_refresh.elapsed() >= OWNER_REFRESH_EVERY {
                if let Err(failure) = owner.refresh(&api).await {
                    warn!(failure = %failure.0, "owner refresh failed");
                }
                last_refresh = Instant::now();
            }
            match config.flow {
                Flow::Retail => {
                    let _ = api
                        .call(
                            Some("sales.list"),
                            200,
                            Method::GET,
                            "/v1/sales?limit=50",
                            Some(&owner.access),
                            None,
                        )
                        .await;
                }
                Flow::Restaurant => {
                    let pos = &terminals[0].pos;
                    if let Ok(last) = kitchen_feed(&api, "kitchen.feed", pos, fed).await {
                        fed = last;
                    }
                }
            }
            next_read += STEADY_READ_EVERY;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let elapsed = measured_from.elapsed();
    let mut taken = Vec::new();
    for task in tasks {
        taken.push(task.await.ok());
    }
    let measured: Vec<Sample> = api.samples.lock().expect("samples lock")[setup_samples..]
        .iter()
        .filter(|s| !s.op.starts_with("setup."))
        .copied()
        .collect();

    info!("cleaning up");
    if last_refresh.elapsed() >= OWNER_REFRESH_EVERY
        && let Err(failure) = owner.refresh(&api).await
    {
        warn!(failure = %failure.0, "owner refresh failed");
    }
    let mut failures = Vec::new();
    for (terminal, taken) in terminals.iter().zip(taken) {
        failures.extend(clean_up(&api, &owner.access, terminal, taken).await);
    }
    for failure in &failures {
        error!(failure = %failure.0, "clean-up");
    }

    let all = api.samples.lock().expect("samples lock").clone();
    let mut summaries = summarize(&measured);
    summaries.extend(
        summarize(&all)
            .into_iter()
            .filter(|s| s.op.starts_with("setup.")),
    );
    let target = config
        .base_url
        .split('/')
        .take(3)
        .collect::<Vec<_>>()
        .join("/");
    let facts = RunFacts {
        flow: config.flow.as_str(),
        started_at,
        target,
        terminals: config.terminals,
        cycles: config.cycles,
        interval: config.interval,
        elapsed,
    };
    let report = render(&facts, &summaries);
    if let Some(dir) = config.out.parent()
        && !dir.as_os_str().is_empty()
        && std::fs::create_dir_all(dir).is_err()
    {
        error!("could not create the report's folder");
        return ExitCode::FAILURE;
    }
    if std::fs::write(&config.out, report).is_err() {
        error!("could not write the report");
        return ExitCode::FAILURE;
    }
    let failed: usize = summaries.iter().map(|s| s.errors).sum();
    info!(report = %config.out.display(), failed, "done");
    if failed == 0 && failures.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

#[cfg(test)]
mod tests {
    use super::http_client;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// `{"ok":true}`, gzip-compressed.
    const GZIPPED: [u8; 31] = [
        31, 139, 8, 0, 0, 0, 0, 0, 2, 255, 171, 86, 202, 207, 86, 178, 42, 41, 42, 77, 173, 5, 0,
        144, 95, 212, 167, 11, 0, 0, 0,
    ];

    #[tokio::test]
    async fn the_client_asks_for_gzip_and_decodes_it() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buffer = [0_u8; 1024];
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                let read = socket.read(&mut buffer).await.unwrap();
                assert!(read > 0, "the request ended before its headers did");
                request.extend_from_slice(&buffer[..read]);
            }
            let head = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-encoding: gzip\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                GZIPPED.len()
            );
            socket.write_all(head.as_bytes()).await.unwrap();
            socket.write_all(&GZIPPED).await.unwrap();
            String::from_utf8(request).unwrap().to_ascii_lowercase()
        });

        let answer = http_client()
            .unwrap()
            .get(format!("http://{address}/v1/sales"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        let request = server.await.unwrap();

        assert!(
            request
                .lines()
                .any(|line| line.starts_with("accept-encoding:") && line.contains("gzip")),
            "the request asked for no gzip:\n{request}"
        );
        assert_eq!(answer, r#"{"ok":true}"#);
    }
}
