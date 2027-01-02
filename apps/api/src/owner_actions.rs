//! ScanPay staff actions on Owners (slice S; decided by Mwapsam 27 Dec 2026).
//! Staff holding `manage_owners`, never a business's own members:
//!
//! - `POST /v1/business-lookups`: find a business by its exact TPIN or an
//!   Owner's number; audited.
//! - `GET /v1/organizations/{id}/owners`: its active Owners and their numbers.
//! - `POST /v1/organizations/{id}/owner-actions`: ask to suspend or remove one
//!   of exactly two, or to move a sole Owner to a new number, saying how the
//!   person's identity was checked.
//! - `GET /v1/owner-actions`: the newest actions.
//! - `POST /v1/owner-actions/{id}/approve`, `/reject`: a second staff member.
//! - `POST /v1/owner-actions/{id}/withdraw`: the one who asked.
//!
//! Phones, names and bodies are never logged.

use std::sync::Arc;

use axum::{
    Extension, Json, Router,
    extract::{
        DefaultBodyLimit, Path, State,
        rejection::{JsonRejection, PathRejection},
    },
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use scanpay_shared::{
    db,
    domain::{
        business_lookup::BusinessLookup, owner_action::OwnerActionRequest, registration::EndReason,
    },
};
use scanpay_tx::{CommandError, Completed, Outcome, SignedIn};
use scanpay_types::PhoneE164;
use serde::Deserialize;
use serde_json::json;
use sqlx::PgPool;
use tokio::task::JoinSet;
use tracing::{error, info, warn};
use uuid::Uuid;

use crate::{
    bearer::idempotency_key,
    caller::{Api, signed_in},
    error::{self, invalid_request, refuse, request_id, unauthenticated},
    sign_in::{CodeSender, MovedNumber, OtpDelivery},
};

const BODY_LIMIT: usize = 4 * 1024;

pub fn routes(api: Api, delivery: OtpDelivery) -> Router {
    Router::new()
        .route("/v1/business-lookups", post(look_up))
        .route("/v1/organizations/{id}/owners", get(owners))
        .route("/v1/organizations/{id}/owner-actions", post(request))
        .route("/v1/owner-actions", get(list))
        .route("/v1/owner-actions/{id}/approve", post(approve))
        .route("/v1/owner-actions/{id}/reject", post(reject))
        .route("/v1/owner-actions/{id}/withdraw", post(withdraw))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .layer(Extension(delivery))
        .with_state(api)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RequestBody {
    owner_user_id: Uuid,
    kind: String,
    new_phone: Option<String>,
    identity_check: String,
    reason: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RejectBody {
    reason: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LookupBody {
    tpin: Option<String>,
    owner_phone: Option<String>,
}

fn bad_request(headers: &HeaderMap, code: &str, message: &str) -> Response {
    refuse(headers, StatusCode::BAD_REQUEST, code, message)
}

fn missing_key(headers: &HeaderMap) -> Response {
    bad_request(
        headers,
        "invalid_idempotency_key",
        "send an Idempotency-Key header: a lower-case UUID",
    )
}

/// A refusal's response, logged by command and code only.
fn refusal(headers: &HeaderMap, command_key: &'static str, code: &str) -> Response {
    info!(command_key, refusal = code);
    let (status, message) = match code {
        "not_permitted" => (
            StatusCode::FORBIDDEN,
            "only ScanPay staff who manage Owners can do that, and only who asked can withdraw",
        ),
        "user_held" => (StatusCode::FORBIDDEN, "this account can't do that now"),
        "self_approval" => (
            StatusCode::FORBIDDEN,
            "another staff member decides this, not who asked nor the Owner concerned",
        ),
        "own_account" => (
            StatusCode::FORBIDDEN,
            "ask another staff member: this is your own account",
        ),
        "own_business" => (
            StatusCode::FORBIDDEN,
            "ask another staff member: you belong to this business",
        ),
        "organization_not_found" => (StatusCode::NOT_FOUND, "no such business"),
        "owner_action_not_found" => (StatusCode::NOT_FOUND, "no such request"),
        "owner_not_found" => (
            StatusCode::NOT_FOUND,
            "this person is not an active Owner of this business",
        ),
        "not_two_owners" => (
            StatusCode::CONFLICT,
            "staff act only when a business has exactly two active Owners",
        ),
        "not_sole_owner" => (
            StatusCode::CONFLICT,
            "staff move a number only for a business's only active Owner",
        ),
        "phone_in_use" => (
            StatusCode::CONFLICT,
            "the new number already has a Scanpay account",
        ),
        "number_already_changed" => (
            StatusCode::CONFLICT,
            "the number on record has changed since this was asked",
        ),
        "owner_action_open" => (
            StatusCode::CONFLICT,
            "this business already has a request waiting",
        ),
        "owner_action_not_pending" => (StatusCode::CONFLICT, "this request was already decided"),
        "idempotency_conflict" => (
            StatusCode::CONFLICT,
            "this Idempotency-Key was used for a different request",
        ),
        _ => {
            error!(command_key, "unexpected refusal");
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

fn failure(headers: &HeaderMap, command_key: &'static str, err: CommandError) -> Response {
    match err {
        CommandError::Refused(code) => refusal(headers, command_key, code),
        CommandError::IdempotencyConflict => refusal(headers, command_key, "idempotency_conflict"),
        CommandError::Unauthenticated => unauthenticated(headers),
        CommandError::Database(err) => error::internal(headers, &err, command_key),
    }
}

/// Answers a command: `status` with its result, or its refusal.
fn answer(
    headers: &HeaderMap,
    command_key: &'static str,
    status: StatusCode,
    result: Result<Completed, CommandError>,
) -> Response {
    match result {
        Ok(Completed {
            outcome: Outcome::Succeeded(result),
            replayed,
        }) => {
            info!(command_key, outcome = "succeeded", replayed);
            (status, Json(result)).into_response()
        }
        Ok(Completed {
            outcome: Outcome::Refused(code),
            ..
        }) => refusal(headers, command_key, &code),
        Err(err) => failure(headers, command_key, err),
    }
}

async fn look_up(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    body: Result<Json<LookupBody>, JsonRejection>,
) -> Response {
    const COMMAND: &str = "look_up_business";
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
    let lookup = match BusinessLookup::new(body.tpin.as_deref(), body.owner_phone.as_deref()) {
        Ok(lookup) => lookup,
        Err(err) => return bad_request(&headers, err.code(), &err.to_string()),
    };
    match db::look_up_business(&pool, &signed_in, key, request_id(&headers), &lookup).await {
        Ok(found) => {
            info!(command_key = COMMAND, outcome = "succeeded");
            Json(found).into_response()
        }
        Err(err) => failure(&headers, COMMAND, err),
    }
}

async fn owners(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    id: Result<Path<Uuid>, PathRejection>,
) -> Response {
    const READ: &str = "organization_owners";
    let signed_in = match signed_in(&pool, &limits, &headers).await {
        Ok(signed_in) => signed_in,
        Err(response) => return *response,
    };
    let Ok(Path(id)) = id else {
        return refusal(&headers, READ, "organization_not_found");
    };
    match db::organization_owners(&pool, &signed_in, id).await {
        Ok(owners) => Json(owners).into_response(),
        Err(err) => failure(&headers, READ, err),
    }
}

async fn list(State(Api { pool, limits }): State<Api>, headers: HeaderMap) -> Response {
    let signed_in = match signed_in(&pool, &limits, &headers).await {
        Ok(signed_in) => signed_in,
        Err(response) => return *response,
    };
    match db::owner_actions(&pool, &signed_in).await {
        Ok(actions) => Json(json!({ "owner_actions": actions })).into_response(),
        Err(err) => failure(&headers, "owner_actions", err),
    }
}

async fn request(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    id: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<RequestBody>, JsonRejection>,
) -> Response {
    const COMMAND: &str = "request_owner_action";
    let signed_in = match signed_in(&pool, &limits, &headers).await {
        Ok(signed_in) => signed_in,
        Err(response) => return *response,
    };
    let Some(key) = idempotency_key(&headers) else {
        return missing_key(&headers);
    };
    let Ok(Path(id)) = id else {
        return refusal(&headers, COMMAND, "organization_not_found");
    };
    let Ok(Json(body)) = body else {
        return invalid_request(&headers);
    };
    let Ok(new_phone) = body.new_phone.as_deref().map(PhoneE164::parse).transpose() else {
        return bad_request(
            &headers,
            "invalid_phone",
            "the phone is an E.164 number, such as +260971234567",
        );
    };
    let reason = match EndReason::parse(&body.reason) {
        Ok(reason) => reason,
        Err(err) => return bad_request(&headers, err.code(), &err.to_string()),
    };
    let request = match OwnerActionRequest::new(
        body.owner_user_id,
        &body.kind,
        new_phone,
        &body.identity_check,
        &reason,
    ) {
        Ok(request) => request,
        Err(err) => return bad_request(&headers, err.code(), &err.to_string()),
    };
    let correlation = request_id(&headers);
    let result = db::request_owner_action(&pool, &signed_in, key, correlation, id, &request).await;
    answer(&headers, COMMAND, StatusCode::CREATED, result)
}

async fn approve(
    State(Api { pool, limits }): State<Api>,
    Extension(delivery): Extension<OtpDelivery>,
    headers: HeaderMap,
    id: Result<Path<Uuid>, PathRejection>,
) -> Response {
    const COMMAND: &str = "approve_owner_action";
    let signed_in = match signed_in(&pool, &limits, &headers).await {
        Ok(signed_in) => signed_in,
        Err(response) => return *response,
    };
    let Some(key) = idempotency_key(&headers) else {
        return missing_key(&headers);
    };
    let Ok(Path(id)) = id else {
        return refusal(&headers, COMMAND, "owner_action_not_found");
    };
    let result = db::approve_owner_action(&pool, &signed_in, key, request_id(&headers), id).await;
    if let Ok(Completed {
        outcome: Outcome::Succeeded(approved),
        replayed: false,
    }) = &result
        && approved["kind"] == "move_number"
    {
        tell_of_move(pool, signed_in, delivery, id);
    }
    answer(&headers, COMMAND, StatusCode::OK, result)
}

/// Texts the old and the new number that the account moved, and the other
/// Owners of every business the person belongs to. In its own task: a
/// failure, or a shutdown, loses the text, never the move.
fn tell_of_move(pool: PgPool, signed_in: SignedIn, delivery: OtpDelivery, action: Uuid) {
    let OtpDelivery::Sender(sender) = delivery else {
        return;
    };
    tokio::spawn(async move {
        let mut people = Vec::new();
        match db::moved_numbers(&pool, &signed_in, action).await {
            Ok(Some((old, new))) => {
                people.extend([(old, MovedNumber::Old), (new, MovedNumber::New)]);
            }
            Ok(None) | Err(_) => warn!("the numbers of a moved account were not told"),
        }
        match db::co_owner_phones(&pool, &signed_in, action).await {
            Ok(phones) => people.extend(phones.into_iter().map(|p| (p, MovedNumber::CoOwner))),
            Err(_) => warn!("the other Owners of a moved account were not told"),
        }
        tell_all(sender, people).await;
    });
}

/// Texts everyone at the same time, so a number that has to be tried again
/// holds up nobody else. The sender logs a failure, without the number.
async fn tell_all(sender: Arc<dyn CodeSender>, people: Vec<(PhoneE164, MovedNumber)>) {
    let mut texts = JoinSet::new();
    for (phone, which) in people {
        let sender = sender.clone();
        texts.spawn(async move {
            let _ = sender.number_moved(&phone, which).await;
        });
    }
    texts.join_all().await;
}

async fn reject(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    id: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<RejectBody>, JsonRejection>,
) -> Response {
    const COMMAND: &str = "reject_owner_action";
    let signed_in = match signed_in(&pool, &limits, &headers).await {
        Ok(signed_in) => signed_in,
        Err(response) => return *response,
    };
    let Some(key) = idempotency_key(&headers) else {
        return missing_key(&headers);
    };
    let Ok(Path(id)) = id else {
        return refusal(&headers, COMMAND, "owner_action_not_found");
    };
    let Ok(Json(body)) = body else {
        return invalid_request(&headers);
    };
    let reason = match EndReason::parse(&body.reason) {
        Ok(reason) => reason,
        Err(err) => return bad_request(&headers, err.code(), &err.to_string()),
    };
    let correlation = request_id(&headers);
    let result = db::reject_owner_action(&pool, &signed_in, key, correlation, id, &reason).await;
    answer(&headers, COMMAND, StatusCode::OK, result)
}

async fn withdraw(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    id: Result<Path<Uuid>, PathRejection>,
) -> Response {
    const COMMAND: &str = "withdraw_owner_action";
    let signed_in = match signed_in(&pool, &limits, &headers).await {
        Ok(signed_in) => signed_in,
        Err(response) => return *response,
    };
    let Some(key) = idempotency_key(&headers) else {
        return missing_key(&headers);
    };
    let Ok(Path(id)) = id else {
        return refusal(&headers, COMMAND, "owner_action_not_found");
    };
    let result = db::withdraw_owner_action(&pool, &signed_in, key, request_id(&headers), id).await;
    answer(&headers, COMMAND, StatusCode::OK, result)
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use axum::{
        body::Body,
        http::{Request, Response, StatusCode},
    };
    use http_body_util::BodyExt;
    use scanpay_shared::domain::auth::OtpCode;
    use scanpay_tx::testing::{self, SeededUser};
    use serde_json::{Value, json};
    use sqlx::postgres::PgConnectOptions;
    use tokio::sync::OnceCell;
    use tower::ServiceExt;

    use super::*;
    use crate::sign_in::SendFuture;

    static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

    async fn options() -> PgConnectOptions {
        PREPARED
            .get_or_init(|| testing::database("scanpay_api_owner_actions_test"))
            .await
            .clone()
    }

    /// Records who was texted.
    #[derive(Default)]
    struct Texts(Mutex<Vec<(String, MovedNumber)>>);

    impl CodeSender for Texts {
        fn send<'a>(&'a self, _: &'a PhoneE164, _: &'a OtpCode) -> SendFuture<'a> {
            unreachable!("no codes here")
        }

        fn alert<'a>(&'a self, _: &'a PhoneE164) -> SendFuture<'a> {
            unreachable!("no alerts here")
        }

        fn number_moved<'a>(&'a self, phone: &'a PhoneE164, which: MovedNumber) -> SendFuture<'a> {
            let told = (phone.as_str().to_owned(), which);
            self.0.lock().unwrap().push(told);
            Box::pin(async { Ok(()) })
        }
    }

    /// As [`Texts`], but a text to the old number never finishes.
    #[derive(Default)]
    struct OldNumberStuck(Texts);

    impl CodeSender for OldNumberStuck {
        fn send<'a>(&'a self, phone: &'a PhoneE164, code: &'a OtpCode) -> SendFuture<'a> {
            self.0.send(phone, code)
        }

        fn alert<'a>(&'a self, phone: &'a PhoneE164) -> SendFuture<'a> {
            self.0.alert(phone)
        }

        fn number_moved<'a>(&'a self, phone: &'a PhoneE164, which: MovedNumber) -> SendFuture<'a> {
            if which == MovedNumber::Old {
                return Box::pin(std::future::pending());
            }
            self.0.number_moved(phone, which)
        }
    }

    #[tokio::test]
    async fn slice_s_one_number_that_cannot_be_texted_holds_up_nobody_else() {
        let sender = Arc::new(OldNumberStuck::default());
        let people = [
            ("+260971000001", MovedNumber::Old),
            ("+260971000002", MovedNumber::New),
            ("+260971000003", MovedNumber::CoOwner),
        ]
        .map(|(phone, which)| (PhoneE164::parse(phone).unwrap(), which));
        let telling = tell_all(sender.clone(), people.to_vec());
        let waited = tokio::time::timeout(std::time::Duration::from_millis(500), telling).await;
        assert!(waited.is_err(), "the old number is still being tried");
        let told = sender.0.0.lock().unwrap().len();
        assert_eq!(told, 2, "the new number and the other Owner");
    }

    struct Setup {
        router: Router,
        texts: Arc<Texts>,
        org: Uuid,
        owners: Vec<SeededUser>,
        one: String,
        two: String,
    }

    /// A business with `count` active Owners, users `n` onwards, and two
    /// staff members who manage Owners.
    async fn setup(n: u32, count: u32) -> Setup {
        let options = options().await;
        let first = testing::seed_user(&options, n).await;
        let org = testing::seed_organization(&options, first.user_id, "active").await;
        let mut owners = vec![first];
        for offset in 1..count {
            let owner = testing::seed_user(&options, n + offset).await;
            testing::seed_member(&options, org, owner.user_id, "owner", "active").await;
            owners.push(owner);
        }
        let mut staff = Vec::new();
        for offset in [5, 6] {
            let seeded = testing::seed_user(&options, n + offset).await;
            testing::seed_staff_grant(&options, seeded.user_id, "manage_owners").await;
            staff.push(seeded.bearer);
        }
        let texts = Arc::new(Texts::default());
        let api = Api::for_tests(testing::app_pool(&options, 2).await);
        let two = staff.pop().unwrap();
        Setup {
            router: crate::app(routes(api, OtpDelivery::Sender(texts.clone()))),
            texts,
            org: org.as_uuid(),
            owners,
            one: staff.pop().unwrap(),
            two,
        }
    }

    fn key() -> String {
        Uuid::now_v7().to_string()
    }

    impl Setup {
        async fn send(
            &self,
            method: &str,
            uri: &str,
            bearer: &str,
            key: Option<&str>,
            body: Option<Value>,
        ) -> Response<Body> {
            let mut request = Request::builder()
                .method(method)
                .uri(uri)
                .header("x-request-id", "req-owners")
                .header("content-type", "application/json")
                .header("authorization", bearer);
            if let Some(key) = key {
                request = request.header("idempotency-key", key);
            }
            let body = body.map_or_else(Body::empty, |b| Body::from(b.to_string()));
            let request = request.body(body).unwrap();
            self.router.clone().oneshot(request).await.unwrap()
        }

        async fn ask(&self, bearer: &str, key: &str, body: Value) -> Response<Body> {
            let uri = format!("/v1/organizations/{}/owner-actions", self.org);
            self.send("POST", &uri, bearer, Some(key), Some(body)).await
        }

        async fn decide(&self, bearer: &str, key: &str, action: &str, how: &str) -> Response<Body> {
            let uri = format!("/v1/owner-actions/{action}/{how}");
            let body = (how == "reject").then(|| json!({ "reason": "couldn't check" }));
            self.send("POST", &uri, bearer, Some(key), body).await
        }

        fn suspends(&self) -> Value {
            json!({
                "owner_user_id": self.owners[0].user_id,
                "kind": "suspend",
                "identity_check": "document_and_call_back",
                "reason": "asked by the other Owner",
            })
        }

        fn moves(&self, to: u32) -> Value {
            json!({
                "owner_user_id": self.owners[0].user_id,
                "kind": "move_number",
                "new_phone": testing::seeded_phone(to),
                "identity_check": "document_in_person",
                "reason": "lost the phone",
            })
        }
    }

    async fn json_body(response: Response<Body>) -> Value {
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    }

    async fn refused(response: Response<Body>, status: StatusCode) -> String {
        assert_eq!(response.status(), status);
        json_body(response).await["code"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    async fn asked(response: Response<Body>) -> String {
        assert_eq!(response.status(), StatusCode::CREATED);
        let body = json_body(response).await;
        body["owner_action_id"].as_str().unwrap().to_owned()
    }

    #[tokio::test]
    async fn slice_s_an_owner_is_suspended_only_with_a_second_staff_members_approval() {
        let shop = setup(10, 2).await;
        let uri = format!("/v1/organizations/{}/owners", shop.org);
        let seen = shop.send("GET", &uri, &shop.one, None, None).await;
        assert_eq!(seen.status(), StatusCode::OK);
        assert_eq!(json_body(seen).await["owners"].as_array().unwrap().len(), 2);

        let same = key();
        let action = asked(shop.ask(&shop.one, &same, shop.suspends()).await).await;
        assert_eq!(
            asked(shop.ask(&shop.one, &same, shop.suspends()).await).await,
            action
        );
        let mut different = shop.suspends();
        different["kind"] = json!("remove");
        let different = shop.ask(&shop.one, &same, different).await;
        assert_eq!(
            refused(different, StatusCode::CONFLICT).await,
            "idempotency_conflict"
        );
        let second = shop.ask(&shop.two, &key(), shop.suspends()).await;
        assert_eq!(
            refused(second, StatusCode::CONFLICT).await,
            "owner_action_open"
        );

        for how in ["approve", "reject"] {
            let own = shop.decide(&shop.one, &key(), &action, how).await;
            assert_eq!(refused(own, StatusCode::FORBIDDEN).await, "self_approval");
        }
        let same = key();
        let approved = shop.decide(&shop.two, &same, &action, "approve").await;
        assert_eq!(approved.status(), StatusCode::OK);
        let approved = json_body(approved).await;
        assert_eq!(approved["status"], "approved");
        let again = shop.decide(&shop.two, &same, &action, "approve").await;
        assert_eq!(json_body(again).await, approved);
        let other = shop.decide(&shop.two, &same, &key(), "approve").await;
        assert_eq!(
            refused(other, StatusCode::NOT_FOUND).await,
            "owner_action_not_found"
        );
        let late = shop.decide(&shop.two, &key(), &action, "reject").await;
        assert_eq!(
            refused(late, StatusCode::CONFLICT).await,
            "owner_action_not_pending"
        );
        let listed = shop
            .send("GET", "/v1/owner-actions", &shop.one, None, None)
            .await;
        let listed = json_body(listed).await;
        let mine = listed["owner_actions"].as_array().unwrap().iter();
        let mine = mine
            .filter(|a| a["owner_action_id"] == json!(action))
            .count();
        assert_eq!(mine, 1);
        assert!(shop.texts.0.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn slice_s_both_numbers_are_texted_once_when_an_account_moves() {
        let shop = setup(20, 1).await;
        let action = asked(shop.ask(&shop.one, &key(), shop.moves(29)).await).await;
        let same = key();
        for _ in 0..2 {
            let moved = shop.decide(&shop.two, &same, &action, "approve").await;
            assert_eq!(moved.status(), StatusCode::OK);
            assert_eq!(json_body(moved).await["status"], "applied");
        }
        for _ in 0..100 {
            if shop.texts.0.lock().unwrap().len() == 2 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let mut told = shop.texts.0.lock().unwrap().clone();
        told.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(
            told,
            [
                (testing::seeded_phone(20), MovedNumber::Old),
                (testing::seeded_phone(29), MovedNumber::New),
            ]
        );
        let old = shop.send(
            "GET",
            "/v1/owner-actions",
            &shop.owners[0].bearer,
            None,
            None,
        );
        assert_eq!(
            refused(old.await, StatusCode::UNAUTHORIZED).await,
            "unauthenticated"
        );
    }

    #[tokio::test]
    async fn slice_s_other_owners_are_texted_once_and_staff_in_the_business_are_refused() {
        let shop = setup(60, 1).await;
        let options = options().await;
        let person = shop.owners[0].user_id;
        let co_owner = testing::seed_user(&options, 61).await.user_id;
        for _ in 0..2 {
            let other = testing::seed_organization(&options, co_owner, "active").await;
            testing::seed_member(&options, other, person, "owner", "active").await;
        }
        let member = testing::seed_user(&options, 62).await;
        testing::seed_staff_grant(&options, member.user_id, "manage_owners").await;
        let org = scanpay_types::OrganizationId::try_from(shop.org).unwrap();
        testing::seed_member(&options, org, member.user_id, "manager", "active").await;

        let forbidden = StatusCode::FORBIDDEN;
        let asks = shop.ask(&member.bearer, &key(), shop.moves(69)).await;
        assert_eq!(refused(asks, forbidden).await, "own_business");
        let action = asked(shop.ask(&shop.one, &key(), shop.moves(69)).await).await;
        for how in ["approve", "reject"] {
            let decides = shop.decide(&member.bearer, &key(), &action, how).await;
            assert_eq!(refused(decides, forbidden).await, "own_business", "{how}");
        }

        let same = key();
        for _ in 0..2 {
            let moved = shop.decide(&shop.two, &same, &action, "approve").await;
            assert_eq!(moved.status(), StatusCode::OK);
        }
        for _ in 0..100 {
            if shop.texts.0.lock().unwrap().len() >= 3 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let mut told = shop.texts.0.lock().unwrap().clone();
        told.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(
            told,
            [
                (testing::seeded_phone(60), MovedNumber::Old),
                (testing::seeded_phone(61), MovedNumber::CoOwner),
                (testing::seeded_phone(69), MovedNumber::New),
            ]
        );
    }

    #[tokio::test]
    async fn slice_s_requests_are_refused_as_documented() {
        let (two, sole) = (setup(30, 2).await, setup(40, 1).await);
        let conflict = StatusCode::CONFLICT;
        let taken = sole.ask(&sole.one, &key(), sole.moves(30)).await;
        assert_eq!(refused(taken, conflict).await, "phone_in_use");
        let alone = sole.ask(&sole.one, &key(), sole.suspends()).await;
        assert_eq!(refused(alone, conflict).await, "not_two_owners");
        let not_sole = two.ask(&two.one, &key(), two.moves(39)).await;
        assert_eq!(refused(not_sole, conflict).await, "not_sole_owner");
        let mut stranger = two.suspends();
        stranger["owner_user_id"] = json!(sole.owners[0].user_id);
        let stranger = two.ask(&two.one, &key(), stranger).await;
        assert_eq!(
            refused(stranger, StatusCode::NOT_FOUND).await,
            "owner_not_found"
        );

        for (field, value, code) in [
            ("kind", json!("close"), "invalid_kind"),
            ("identity_check", json!("tpin"), "invalid_identity_check"),
            ("new_phone", json!("+260970000039"), "invalid_new_phone"),
            ("new_phone", json!("0971"), "invalid_phone"),
            ("reason", json!(" "), "reason_required"),
            ("extra", json!(1), "invalid_request"),
        ] {
            let mut body = two.suspends();
            body[field] = value;
            let answer = two.ask(&two.one, &key(), body).await;
            assert_eq!(refused(answer, StatusCode::BAD_REQUEST).await, code);
        }
        let mut called_back = sole.moves(49);
        called_back["identity_check"] = json!("document_and_call_back");
        let called_back = sole.ask(&sole.one, &key(), called_back).await;
        assert_eq!(
            refused(called_back, StatusCode::BAD_REQUEST).await,
            "identity_check_in_person"
        );
        let uri = format!("/v1/organizations/{}/owner-actions", two.org);
        let keyless = two
            .send("POST", &uri, &two.one, None, Some(two.suspends()))
            .await;
        assert_eq!(
            refused(keyless, StatusCode::BAD_REQUEST).await,
            "invalid_idempotency_key"
        );

        // The Owner's own token is no staff grant.
        let owner = two.owners[1].bearer.clone();
        let forbidden = StatusCode::FORBIDDEN;
        let denied = two.ask(&owner, &key(), two.suspends()).await;
        assert_eq!(refused(denied, forbidden).await, "not_permitted");
        let action = asked(two.ask(&two.one, &key(), two.suspends()).await).await;
        for how in ["approve", "reject", "withdraw"] {
            let denied = two.decide(&owner, &key(), &action, how).await;
            assert_eq!(refused(denied, forbidden).await, "not_permitted", "{how}");
        }
        for uri in [
            "/v1/owner-actions".to_owned(),
            format!("/v1/organizations/{}/owners", two.org),
        ] {
            let denied = two.send("GET", &uri, &owner, None, None).await;
            assert_eq!(refused(denied, forbidden).await, "not_permitted", "{uri}");
        }
        let withdrawn = two.decide(&two.one, &key(), &action, "withdraw").await;
        assert_eq!(json_body(withdrawn).await["status"], "withdrawn");
        let action = asked(two.ask(&two.one, &key(), two.suspends()).await).await;
        let rejected = two.decide(&two.two, &key(), &action, "reject").await;
        assert_eq!(json_body(rejected).await["status"], "rejected");
    }

    #[tokio::test]
    async fn slice_s_staff_look_up_a_business_by_tpin_or_an_owners_number() {
        let shop = setup(50, 2).await;
        let uri = "/v1/business-lookups";
        let look = async |bearer: &str, key: Option<&str>, body: Value| {
            shop.send("POST", uri, bearer, key, Some(body)).await
        };
        let by_phone = json!({ "owner_phone": testing::seeded_phone(51) });
        let same = key();
        let found = look(&shop.one, Some(&same), by_phone.clone()).await;
        assert_eq!(found.status(), StatusCode::OK);
        let found = json_body(found).await;
        let businesses = found["businesses"].as_array().unwrap();
        assert_eq!(businesses.len(), 1);
        assert_eq!(businesses[0]["organization_id"], json!(shop.org));
        assert_eq!(businesses[0]["owners"].as_array().unwrap().len(), 2);
        assert_eq!(found["more"], false);
        let again = look(&shop.one, Some(&same), by_phone.clone()).await;
        assert_eq!(json_body(again).await, found);

        let by_tpin = json!({ "tpin": "5550005550" });
        let changed = look(&shop.one, Some(&same), by_tpin.clone()).await;
        assert_eq!(
            refused(changed, StatusCode::CONFLICT).await,
            "idempotency_conflict"
        );
        let nothing = look(&shop.one, Some(&key()), by_tpin).await;
        assert_eq!(nothing.status(), StatusCode::OK);
        assert_eq!(json_body(nothing).await["businesses"], json!([]));

        for (body, code) in [
            (json!({}), "invalid_request"),
            (
                json!({ "tpin": "5550005550", "owner_phone": "+260971234567" }),
                "invalid_request",
            ),
            (json!({ "name": "Shop" }), "invalid_request"),
            (json!({ "tpin": "555" }), "invalid_tpin"),
            (json!({ "owner_phone": "0971" }), "invalid_phone"),
        ] {
            let bad = look(&shop.one, Some(&key()), body).await;
            assert_eq!(refused(bad, StatusCode::BAD_REQUEST).await, code);
        }
        let keyless = look(&shop.one, None, by_phone.clone()).await;
        assert_eq!(
            refused(keyless, StatusCode::BAD_REQUEST).await,
            "invalid_idempotency_key"
        );
        let owner = look(&shop.owners[0].bearer, Some(&key()), by_phone.clone()).await;
        assert_eq!(refused(owner, StatusCode::FORBIDDEN).await, "not_permitted");
        let nobody = look("Bearer nobody", Some(&key()), by_phone).await;
        assert_eq!(
            refused(nobody, StatusCode::UNAUTHORIZED).await,
            "unauthenticated"
        );
    }
}
