mod approvals;
mod bearer;
mod branches;
mod caller;
mod client;
mod config;
mod customers;
mod devices;
mod docs;
mod error;
mod exports;
mod guest;
mod limits;
mod organizations;
mod owner_actions;
mod pin;
mod pos;
mod products;
mod receipts;
mod refunds;
mod reports;
mod restaurant_bill_refunds;
mod restaurant_bills;
mod restaurant_guests;
mod restaurant_menu;
mod restaurant_modifiers;
mod restaurant_orders;
mod restaurant_tables;
mod sales;
mod sessions;
mod sign_in;
mod sms;
mod staff;
mod step_up;
mod stock;
mod tax;
mod team;
mod tills;
mod transit_fares;
mod transit_routes;
mod transit_tickets;
mod transit_trips;

use std::{
    future::{Future, IntoFuture},
    process::ExitCode,
    sync::Arc,
    time::Duration,
};

use axum::{
    Router,
    body::Body,
    http::{Extensions, HeaderMap, HeaderName, Request, StatusCode, Version, header},
    routing::get,
};
use scanpay_sms::AfricasTalking;
use scanpay_telemetry::Service;
use tokio::{net::TcpListener, sync::oneshot};
use tower::{ServiceBuilder, util::MapRequestLayer};
use tower_http::{
    compression::{
        CompressionLayer,
        predicate::{DefaultPredicate, Predicate},
    },
    request_id::{MakeRequestUuid, PropagateRequestIdLayer, SetRequestIdLayer},
    trace::{DefaultOnResponse, TraceLayer},
};
use tracing::{Level, error, info, info_span, warn};

use crate::{
    caller::Api,
    client::TrustedProxies,
    config::ApiConfig,
    devices::DevicesState,
    limits::{Limits, SignInLimits},
    pos::PosState,
    sign_in::{OtpDelivery, SignInState},
    sms::SmsCodeSender,
};

const SERVICE: Service = Service {
    name: "scanpay-api",
    version: env!("CARGO_PKG_VERSION"),
};

const X_REQUEST_ID: HeaderName = HeaderName::from_static("x-request-id");
/// Longest caller-supplied request id that is kept.
const MAX_REQUEST_ID_LEN: usize = 128;

/// How long in-flight requests get after the shutdown signal before they are
/// dropped. With the pool close (3 s), runtime stop (2 s) and span flush
/// (5 s) bounds, shutdown fits inside the usual 30 s an orchestrator waits
/// before SIGKILL.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(15);

/// The HTTP router: `/health` plus `routes`. Every request gets an `x-request-id`: the caller's own if
/// it is safe to log (see [`is_loggable_request_id`]), otherwise a new UUID.
/// It is recorded on an `http.request` span with method and path (never
/// headers or bodies, which can carry tokens and personal data), and echoed
/// in the response. Each request span is a trace root, so every request is
/// its own trace.
fn app(routes: Router) -> Router {
    let trace = TraceLayer::new_for_http()
        .make_span_with(|request: &Request<_>| {
            let request_id = request
                .headers()
                .get(&X_REQUEST_ID)
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default();
            info_span!(
                parent: None,
                "http.request",
                method = %request.method(),
                path = request.uri().path(),
                request_id,
            )
        })
        .on_response(DefaultOnResponse::new().level(Level::INFO));

    let router = Router::new()
        .route("/health", get(health))
        .merge(routes)
        .layer(
            ServiceBuilder::new()
                .layer(MapRequestLayer::new(drop_unloggable_request_id))
                .layer(SetRequestIdLayer::new(X_REQUEST_ID, MakeRequestUuid))
                .layer(trace)
                .layer(PropagateRequestIdLayer::new(X_REQUEST_ID)),
        );
    // In tests, every response to a documented operation is checked against
    // the published contract (G0 criterion 7).
    #[cfg(test)]
    let router = router.layer(axum::middleware::from_fn(contract::layer));
    // Outermost, so the contract check above sees the plain answer.
    router.layer(compression())
}

/// gzip for a caller that asks (`Accept-Encoding`), so a large answer such as
/// a sales page crosses every hop compressed, not only the last one. Small
/// answers aren't worth it (tower-http's default predicate skips them), and a
/// `no-store` answer, which carries a token or other secret, is never
/// compressed: a secret compressed beside text the caller chose can leak
/// through the answer's size (BREACH).
fn compression() -> CompressionLayer<impl Predicate> {
    let not_secret = |_: StatusCode, _: Version, headers: &HeaderMap, _: &Extensions| {
        headers
            .get(header::CACHE_CONTROL)
            .is_none_or(|value| !value.as_bytes().eq_ignore_ascii_case(b"no-store"))
    };
    CompressionLayer::new()
        .gzip(true)
        .compress_when(DefaultPredicate::new().and(not_secret))
}

/// A caller's id goes into every log line and span of its request, so only
/// short ids of `[A-Za-z0-9._-]` are kept: no newlines or control characters
/// that could forge log lines, and nothing large.
fn is_loggable_request_id(id: &[u8]) -> bool {
    (1..=MAX_REQUEST_ID_LEN).contains(&id.len())
        && id
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Removes every caller `x-request-id` unless there is exactly one and it is
/// loggable; the next layer then assigns a fresh UUID.
fn drop_unloggable_request_id(mut request: Request<Body>) -> Request<Body> {
    let mut ids = request.headers().get_all(&X_REQUEST_ID).iter();
    let keep = matches!(
        (ids.next(), ids.next()),
        (Some(id), None) if is_loggable_request_id(id.as_bytes())
    );
    if !keep {
        request.headers_mut().remove(&X_REQUEST_ID);
    }
    request
}

/// Liveness only: the process is up and serving. Readiness checks (database,
/// providers) come with the endpoints that need them.
async fn health() -> &'static str {
    "ok"
}

/// Telemetry and configuration first, outside any async runtime; then
/// `scanpay_telemetry::run` owns the runtime and the shutdown order.
fn main() -> ExitCode {
    let (config, telemetry) = match scanpay_telemetry::start(SERVICE, ApiConfig::from_env) {
        Ok(started) => started,
        Err(code) => return code,
    };
    scanpay_telemetry::run(telemetry, run(config))
}

/// What a deployment turns on, each off by default (`ApiConfig`).
#[derive(Default)]
struct Switches {
    recorded_tenders: bool,
    guest_web_origin: Option<axum::http::HeaderValue>,
}

/// The API's server-side secrets: the key that hashes tokens and signs
/// challenges, and the pepper PIN hashes are keyed with.
struct Secrets<'a> {
    auth_key: &'a scanpay_shared::domain::auth::AuthKey,
    pin_pepper: &'a scanpay_shared::domain::pin::PinPepper,
}

/// Every route the API serves, except `/health` (added by [`app`]) and the
/// docs (local and dev only).
fn api_routes(
    pool: &sqlx::PgPool,
    Secrets {
        auth_key: key,
        pin_pepper: pepper,
    }: Secrets<'_>,
    delivery: OtpDelivery,
    trusted_proxies: TrustedProxies,
    limits: Limits,
    sign_in_limits: SignInLimits,
    Switches {
        recorded_tenders,
        guest_web_origin,
    }: Switches,
) -> Router {
    let api = Api {
        pool: pool.clone(),
        limits: limits.clone(),
    };
    sign_in::routes(SignInState {
        pool: pool.clone(),
        key: key.clone(),
        delivery: delivery.clone(),
        limits: sign_in_limits.clone(),
        trusted_proxies: trusted_proxies.clone(),
    })
    .merge(organizations::routes(api.clone()))
    .merge(staff::routes(api.clone()))
    .merge(owner_actions::routes(api.clone(), delivery.clone()))
    .merge(sessions::routes(api.clone()))
    .merge(branches::routes(api.clone()))
    .merge(customers::routes(api.clone()))
    .merge(tills::routes(api.clone()))
    .merge(team::routes(api.clone()))
    .merge(approvals::routes(api.clone(), pepper.clone()))
    .merge(products::routes(api.clone()))
    .merge(stock::routes(api.clone()))
    .merge(tax::routes(api.clone()))
    .merge(restaurant_tables::routes(api.clone()))
    .merge(transit_routes::routes(api.clone()))
    .merge(transit_fares::routes(api.clone()))
    .merge(transit_trips::routes(api.clone()))
    .merge(transit_tickets::routes(
        api.clone(),
        recorded_tenders,
        pepper.clone(),
    ))
    .merge(restaurant_bills::routes(
        api.clone(),
        recorded_tenders,
        pepper.clone(),
    ))
    .merge(restaurant_bill_refunds::routes(api.clone()))
    .merge(restaurant_guests::routes(api.clone(), pepper.clone()))
    .merge(guest::routes(guest::GuestState {
        pool: pool.clone(),
        limits: limits::GuestLimits::default(),
        trusted_proxies: trusted_proxies.clone(),
        recorded_tenders,
        web_origin: guest_web_origin,
    }))
    .merge(restaurant_menu::routes(api.clone()))
    .merge(restaurant_modifiers::routes(api.clone()))
    .merge(restaurant_orders::routes(api.clone(), pepper.clone()))
    .merge(sales::routes(api.clone(), recorded_tenders, pepper.clone()))
    .merge(receipts::routes(api.clone()))
    .merge(refunds::routes(api.clone(), pepper.clone()))
    .merge(reports::routes(api.clone()))
    .merge(exports::routes(api))
    .merge(devices::routes(DevicesState {
        pool: pool.clone(),
        key: key.clone(),
        limits: limits.clone(),
        trusted_proxies: trusted_proxies.clone(),
    }))
    .merge(step_up::routes(step_up::StepUpState {
        pool: pool.clone(),
        key: key.clone(),
        limits: limits.clone(),
    }))
    .merge(pos::routes(PosState {
        pool: pool.clone(),
        key: key.clone(),
        limits,
        pepper: pepper.clone(),
        till_limits: sign_in_limits,
        trusted_proxies,
        delivery,
    }))
}

/// Database first (connect, role, schema), so the server only accepts
/// traffic once it can serve it; then bind and serve until shutdown.
async fn run(config: ApiConfig) -> ExitCode {
    let bind_addr = config.bind_addr;
    let (auth_key, local_otp_code, sms) = (config.auth_key, config.local_otp_code, config.sms);
    let pin_pepper = config.pin_pepper;
    let serve_docs = config.serve_docs;
    let trusted_proxies = config.trusted_proxies;
    let switches = Switches {
        recorded_tenders: config.recorded_tenders,
        guest_web_origin: config.guest_web_origin,
    };
    scanpay_db::with_pool(config.db, async |pool| {
        let checked = match scanpay_db::check_runtime_role(pool).await {
            Ok(()) => scanpay_db::check_schema(pool).await,
            Err(err) => Err(err),
        };
        if let Err(err) = checked {
            error!(error = %err, "database startup failed");
            return ExitCode::FAILURE;
        }
        let listener = match TcpListener::bind(bind_addr).await {
            Ok(listener) => listener,
            Err(err) => {
                error!(%bind_addr, error = %err, "failed to bind");
                return ExitCode::FAILURE;
            }
        };
        info!(%bind_addr, "listening");

        let delivery = match (local_otp_code, sms) {
            (Some(code), _) => {
                warn!("sign-in codes are fixed (AUTH_LOCAL_OTP_CODE, local only)");
                OtpDelivery::LocalFixed(code)
            }
            (None, Some(account)) => match AfricasTalking::new(account) {
                Ok(client) if client.is_sandbox() => {
                    warn!("sign-in codes go by SMS to Africa's Talking's sandbox simulator only");
                    OtpDelivery::Sender(Arc::new(SmsCodeSender(client)))
                }
                Ok(client) => {
                    info!("sign-in codes go by SMS through Africa's Talking (live)");
                    OtpDelivery::Sender(Arc::new(SmsCodeSender(client)))
                }
                Err(err) => {
                    error!(error = %err, "SMS client could not be built");
                    return ExitCode::FAILURE;
                }
            },
            (None, None) => {
                warn!("no sign-in code sender: POST /v1/auth/otp answers otp_unavailable");
                OtpDelivery::Unavailable
            }
        };
        let mut routes = api_routes(
            pool,
            Secrets {
                auth_key: &auth_key,
                pin_pepper: &pin_pepper,
            },
            delivery,
            trusted_proxies,
            Limits::default(),
            SignInLimits::default(),
            switches,
        );
        if serve_docs {
            info!("API docs at http://{bind_addr}/docs (local and dev only)");
            routes = routes.merge(docs::routes());
        }
        match serve(listener, app(routes), shutdown_signal(), SHUTDOWN_GRACE).await {
            Ok(()) => {
                info!("stopped");
                ExitCode::SUCCESS
            }
            Err(err) => {
                error!(error = %err, "server failed");
                ExitCode::FAILURE
            }
        }
    })
    .await
}

/// Serves until `shutdown` resolves, then stops accepting connections and
/// lets in-flight requests finish (05 §6), for at most `grace`. After that
/// the remaining requests are dropped, so a hung request or a client that
/// never finishes sending cannot hold shutdown open until SIGKILL.
async fn serve(
    listener: TcpListener,
    router: Router,
    shutdown: impl Future<Output = ()> + Send + 'static,
    grace: Duration,
) -> std::io::Result<()> {
    let (signalled, on_signal) = oneshot::channel::<()>();
    // The peer address counts enrollment failures (R-06).
    let server = axum::serve(
        listener,
        router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        shutdown.await;
        let _ = signalled.send(());
    })
    .into_future();
    let deadline = async move {
        // An error means the server already finished, so the select below
        // has taken that branch; never fire in that case.
        if on_signal.await.is_err() {
            std::future::pending::<()>().await;
        }
        tokio::time::sleep(grace).await;
    };
    tokio::select! {
        served = server => served,
        () = deadline => {
            warn!(grace_secs = grace.as_secs(), "in-flight requests did not finish in time; dropping them");
            Ok(())
        }
    }
}

/// Resolves on Ctrl-C, or SIGTERM on Unix.
async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(err) = tokio::signal::ctrl_c().await {
            error!(error = %err, "cannot listen for Ctrl-C");
            std::future::pending::<()>().await;
        }
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(err) => {
                error!(error = %err, "cannot listen for SIGTERM");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {}
        () = terminate => {}
    }
    info!("shutdown signal received; finishing in-flight requests");
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use super::{app, is_loggable_request_id, serve};
    use axum::{
        Router,
        body::Body,
        http::{Request, StatusCode},
        routing::get,
    };
    use http_body_util::BodyExt;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
        sync::{Notify, oneshot},
    };
    use tower::ServiceExt;

    /// A server with a `/held` route that reports when a request reaches it
    /// and answers only when released, plus a shutdown trigger that reports
    /// when the server has seen it. No sleeps: each step waits for the last.
    struct Held {
        addr: std::net::SocketAddr,
        started: Arc<Notify>,
        release: Arc<Notify>,
        stop: oneshot::Sender<()>,
        seen: oneshot::Receiver<()>,
        server: tokio::task::JoinHandle<std::io::Result<()>>,
    }

    async fn held_server(grace: Duration) -> Held {
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let route = {
            let (started, release) = (started.clone(), release.clone());
            get(move || async move {
                started.notify_one();
                release.notified().await;
                "done"
            })
        };
        let router = Router::new()
            .route("/held", route)
            .merge(app(Router::new()));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, stopped) = oneshot::channel::<()>();
        let (seen_tx, seen) = oneshot::channel::<()>();
        let shutdown = async move {
            let _ = stopped.await;
            let _ = seen_tx.send(());
        };
        let server = tokio::spawn(serve(listener, router, shutdown, grace));
        Held {
            addr,
            started,
            release,
            stop,
            seen,
            server,
        }
    }

    async fn send_held_request(addr: std::net::SocketAddr) -> TcpStream {
        let mut client = TcpStream::connect(addr).await.unwrap();
        client
            .write_all(b"GET /held HTTP/1.1\r\nHost: test\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        client
    }

    #[tokio::test]
    async fn shutdown_lets_in_flight_requests_finish() {
        let held = held_server(Duration::from_secs(30)).await;
        let mut client = send_held_request(held.addr).await;

        // The handler is running; signal shutdown and wait until the server
        // has seen it, and only then let the handler answer.
        held.started.notified().await;
        held.stop.send(()).unwrap();
        held.seen.await.unwrap();
        held.release.notify_one();

        let mut response = String::new();
        client.read_to_string(&mut response).await.unwrap();
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert!(response.ends_with("done"), "{response}");

        let finished = tokio::time::timeout(Duration::from_secs(5), held.server).await;
        assert!(
            matches!(finished, Ok(Ok(Ok(())))),
            "server did not stop cleanly"
        );
        assert!(
            TcpStream::connect(held.addr).await.is_err(),
            "still accepting after shutdown"
        );
    }

    #[tokio::test]
    async fn shutdown_does_not_wait_past_the_grace_period() {
        let held = held_server(Duration::from_millis(200)).await;
        let _client = send_held_request(held.addr).await;

        held.started.notified().await;
        held.stop.send(()).unwrap();
        // The handler is never released; the deadline must end the server.
        let finished = tokio::time::timeout(Duration::from_secs(5), held.server).await;
        assert!(
            matches!(finished, Ok(Ok(Ok(())))),
            "server did not stop at the deadline"
        );
    }

    /// A JSON answer big enough to be worth compressing, like a sales page.
    fn big_json() -> String {
        format!(
            "[{}]",
            vec![r#"{"sale_id":"0192","state":"completed"}"#; 100].join(",")
        )
    }

    /// A router with a large answer at `/big` and the same answer marked
    /// `no-store` at `/secret`, as token responses are.
    fn compressible() -> Router {
        Router::new()
            .route(
                "/big",
                get(|| async { ([("content-type", "application/json")], big_json()) }),
            )
            .route(
                "/secret",
                get(|| async {
                    (
                        [
                            ("content-type", "application/json"),
                            ("cache-control", "no-store"),
                        ],
                        big_json(),
                    )
                }),
            )
    }

    async fn get_with(uri: &str, accept_encoding: Option<&str>) -> axum::response::Response {
        let mut builder = Request::builder().uri(uri);
        if let Some(value) = accept_encoding {
            builder = builder.header("accept-encoding", value);
        }
        app(compressible())
            .oneshot(builder.body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_large_answer_is_gzipped_when_the_client_asks() {
        let response = get_with("/big", Some("gzip")).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["content-encoding"], "gzip");
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        assert!(bytes.len() < big_json().len() / 4, "{} bytes", bytes.len());
        let mut plain = String::new();
        std::io::Read::read_to_string(&mut flate2::read::GzDecoder::new(&bytes[..]), &mut plain)
            .unwrap();
        assert_eq!(plain, big_json());
    }

    #[tokio::test]
    async fn an_answer_is_not_compressed_when_the_client_does_not_ask() {
        let response = get_with("/big", None).await;
        assert!(response.headers().get("content-encoding").is_none());
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(bytes, big_json().as_bytes());
    }

    /// Compressing a secret next to text a caller chose can leak the secret
    /// through the answer's size (BREACH), so no-store answers, which carry
    /// tokens, are sent as they are.
    #[tokio::test]
    async fn a_no_store_answer_is_never_compressed() {
        let response = get_with("/secret", Some("gzip")).await;
        assert!(response.headers().get("content-encoding").is_none());
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(bytes, big_json().as_bytes());
    }

    fn request(uri: &str, request_ids: &[&str]) -> Request<Body> {
        let mut builder = Request::builder().uri(uri);
        for id in request_ids {
            builder = builder.header("x-request-id", *id);
        }
        builder.body(Body::empty()).expect("valid request")
    }

    async fn response_request_id(request_ids: &[&str]) -> String {
        let response = app(Router::new())
            .oneshot(request("/health", request_ids))
            .await
            .unwrap();
        response.headers()["x-request-id"]
            .to_str()
            .unwrap()
            .to_owned()
    }

    fn is_uuid(id: &str) -> bool {
        id.len() == 36 && id.matches('-').count() == 4
    }

    #[tokio::test]
    async fn health_endpoint_returns_ok() {
        let response = app(Router::new())
            .oneshot(request("/health", &[]))
            .await
            .expect("router should respond");

        assert_eq!(response.status(), StatusCode::OK);

        let body = response
            .into_body()
            .collect()
            .await
            .expect("body should be readable")
            .to_bytes();

        assert_eq!(&body[..], b"ok");
    }

    #[tokio::test]
    async fn every_response_carries_a_uuid_request_id() {
        assert!(is_uuid(&response_request_id(&[]).await));
    }

    #[tokio::test]
    async fn a_loggable_caller_request_id_is_kept() {
        assert_eq!(
            response_request_id(&["caller-id_1.2"]).await,
            "caller-id_1.2"
        );
    }

    #[tokio::test]
    async fn unloggable_caller_request_ids_are_replaced() {
        let long = "a".repeat(129);
        for ids in [
            vec!["has space"],
            vec!["line\tbreak"],
            vec!["semi;colon"],
            vec![long.as_str()],
            vec!["first", "second"],
        ] {
            let id = response_request_id(&ids).await;
            assert!(is_uuid(&id), "{ids:?} gave {id}");
        }
    }

    #[test]
    fn loggable_request_id_rule() {
        assert!(is_loggable_request_id(b"abc-123_X.y"));
        assert!(is_loggable_request_id("a".repeat(128).as_bytes()));
        assert!(!is_loggable_request_id(b""));
        assert!(!is_loggable_request_id("a".repeat(129).as_bytes()));
        assert!(!is_loggable_request_id(b"a\nb"));
        assert!(!is_loggable_request_id("é".as_bytes()));
    }

    /// Swagger UI at `/docs` shows nothing but a parser error when the
    /// document isn't valid YAML, and the route check below reads it as
    /// text, so it would not notice.
    #[test]
    fn the_openapi_document_is_valid_yaml() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let spec = std::fs::read_to_string(root.join("../../docs/api/openapi.yaml"))
            .expect("docs/api/openapi.yaml exists");
        let docs = yaml_rust2::YamlLoader::load_from_str(&spec)
            .unwrap_or_else(|error| panic!("docs/api/openapi.yaml: {error}"));
        assert_eq!(docs.len(), 1);
        assert!(docs[0]["openapi"].as_str().is_some());
        assert!(docs[0]["paths"].as_hash().is_some_and(|p| !p.is_empty()));
    }

    /// The API contract (05 §2) is kept in step with the code: every route
    /// the API mounts is documented in `docs/api/openapi.yaml`, with each of
    /// its methods, and the document names no route the API doesn't mount.
    #[test]
    fn every_route_is_documented_in_the_openapi_document() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let spec = std::fs::read_to_string(root.join("../../docs/api/openapi.yaml"))
            .expect("docs/api/openapi.yaml exists");
        let mut mounted = Vec::new();
        for entry in std::fs::read_dir(root.join("src")).unwrap() {
            let source = std::fs::read_to_string(entry.unwrap().path()).unwrap();
            // Routes in test modules (fake servers, the shutdown test) are
            // not the API's.
            let served = source.split("#[cfg(test)]").next().unwrap();
            for part in served.split(".route(\"").skip(1) {
                let (path, rest) = part.split_once('"').unwrap();
                let method = rest
                    .split_once('(')
                    .map(|(m, _)| m.trim_start_matches([',', ' ', '\n', '\r']))
                    .unwrap_or_default()
                    .to_owned();
                mounted.push((path.to_owned(), method));
            }
        }
        assert!(!mounted.is_empty());

        let documented: Vec<&str> = spec
            .lines()
            .filter(|line| line.starts_with("  /") && line.ends_with(':'))
            .map(|line| line.trim().trim_end_matches(':'))
            .collect();
        for (path, method) in &mounted {
            assert!(
                documented.contains(&path.as_str()),
                "{path} is not documented"
            );
            let section = spec.split(&format!("\n  {path}:")).nth(1).unwrap();
            let section = section.split("\n  /").next().unwrap();
            assert!(
                section.contains(&format!("\n    {method}:")),
                "{path} has no {method} operation"
            );
        }
        for path in documented {
            assert!(
                mounted.iter().any(|(p, _)| p == path),
                "{path} is documented but not mounted"
            );
        }
    }
}

/// Ordering by a restaurant's guests, through the router the server mounts.
#[cfg(test)]
mod guest_ordering;

/// R8's cross-organization suite over the whole router.
#[cfg(test)]
mod isolation;

/// Request limits through the whole router.
#[cfg(test)]
mod limited;

/// The published API contract as a test oracle (G0 criterion 7).
#[cfg(test)]
mod contract;

/// Every documented operation, down its success path.
#[cfg(test)]
mod contract_walk;
