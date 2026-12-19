//! Scanpay - MTN MoMo sandbox behaviour probe (throwaway spike, see spikes/README.md)
//!
//! Runs a fixed set of experiments against the MoMo *sandbox* and writes a report
//! that answers parts of the MTN Zambia provider questionnaire (question IDs in
//! brackets). Sandbox results show how the API is shaped; they are NOT production
//! guarantees. MTN must still confirm each answer in writing.
//!
//! Your keys stay on your machine:
//!   - Keys are read from environment variables, never from this file.
//!   - The probe creates its own throwaway sandbox API user, so you don't
//!     share an existing one.
//!   - The report redacts keys, tokens and the Authorization header.
//!
//! Callbacks: unless you set MOMO_CALLBACK_URL, the sandbox API user is registered
//! with the reserved host example.com and callbacks (where the probe asks for one)
//! go to https://example.com/momo/callback, so nothing reaches a real server.
//!
//! Reference: "Ericsson Wallet Platform Open API Solution Documentation", rev PA9,
//! 2022-01-14 (section numbers cited as "Ericsson §x"). It is the generic Open API
//! guide, not MTN Zambia's contract: where it and the sandbox disagree, the report
//! shows both, and neither settles a Zambia question.
//!
//! Target: only the MoMo sandbox. MOMO_BASE may point at a local mock on a loopback
//! address (127.0.0.1, ::1 or localhost); any other host is refused.
//!
//! Usage (PowerShell), from the repository root:
//!   $env:MOMO_COLLECTION_KEY="<key>"
//!   $env:MOMO_DISBURSEMENT_KEY="<key>"                       # optional
//!   $env:MOMO_CALLBACK_URL="https://<your-host>/momo/callback" # optional
//!   cargo run --manifest-path spikes/momo-sandbox/Cargo.toml
//!
//! Output: report-latest.json next to this crate's Cargo.toml, and a summary on screen.
//! Run time: about 4-5 minutes, most of it waiting for the sandbox's delayed outcomes.

use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;
use std::process::ExitCode;
use std::thread::sleep;
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use reqwest::Method;
use reqwest::blocking::Client;
use reqwest::header::HeaderMap;
use serde_json::{Map, Value, json};
use uuid::Uuid;

const SANDBOX_BASE: &str = "https://sandbox.momodeveloper.mtn.com";
const TARGET_ENV: &str = "sandbox";
const CURRENCY: &str = "EUR"; // sandbox currency per MTN docs (p. 31)
const TIMEOUT: Duration = Duration::from_secs(30); // every request has an explicit timeout
const REPORT_FILE: &str = "report-latest.json";

/// What Ericsson §6.4 SAYS each number does. Runs 1-4 (14-15 Dec 2026) did not
/// match these, so the report shows documented and observed side by side; never treat
/// the documented meaning as the outcome.
const TEST_NUMBERS: [(&str, &str); 5] = [
    ("46733123450", "failed"),
    ("46733123451", "rejected"),
    ("46733123452", "timeout"),
    ("46733123453", "ongoing (pending, then success after ~30s)"),
    ("46733123454", "pending"),
];
/// "Any other Number results in Success" (Ericsson §6.4). 46733123460 failed with
/// INVALID_CURRENCY in all four runs while other normal numbers succeeded in EUR, so
/// several normal numbers (one of them twice) keep that comparison visible.
const NORMAL_NUMBERS: [(&str, &str); 4] = [
    ("normal-a1", "46733123460"),
    ("normal-a2", "46733123460"),
    ("normal-b", "46733123470"),
    ("normal-c", "46733123499"),
];
const NUMBER_FOR_SUCCESS: &str = "46733123454"; // succeeded with EUR in runs 1 and 2
/// Payee for the payout experiments (E14, E16 checks): a normal number that succeeded
/// as a payer in runs 2-4. Runs 1-4 sent payouts to 46733123460 instead, which may be
/// why they all failed; E14 now sends one payout there on purpose to compare.
const PAYOUT_NUMBER: &str = "46733123470";
/// A callback host that is deliberately NOT the API user's registered host. Ericsson
/// §5.1 says this gives INVALID_CALLBACK_URL_HOST; E14 checks the sandbox agrees.
/// example.org is reserved (RFC 2606), so nothing reaches a real server.
const WRONG_CALLBACK_URL: &str = "https://example.org/momo/callback";
const FINAL_STATUSES: [&str; 4] = ["SUCCESSFUL", "FAILED", "REJECTED", "TIMEOUT"];
const SECRET_HEADERS: [&str; 2] = ["authorization", "ocp-apim-subscription-key"];
const INTERESTING_HEADER_PREFIXES: [&str; 5] =
    ["x-ratelimit", "ratelimit", "retry-after", "x-request", "x-correlation"];

type Headers = Vec<(String, String)>;

// --------------------------------------------------------------------------- settings

struct Settings {
    base: String,
    coll_key: String,
    disb_key: String,
    prov_key: String,
    callback_url: Option<String>,
    callback_host: String,
    /// Used only by the experiments that test whether a callback URL is required.
    probe_callback_url: String,
    api_user: String,
    api_key: String,
    report_path: PathBuf,
}

fn env(name: &str) -> String {
    std::env::var(name).map(|v| v.trim().to_owned()).unwrap_or_default()
}

impl Settings {
    fn from_env() -> Result<Self, String> {
        let coll_key = env("MOMO_COLLECTION_KEY");
        if coll_key.is_empty() {
            return Err("Set MOMO_COLLECTION_KEY first (see the top of src/main.rs).".into());
        }
        let base = match env("MOMO_BASE") {
            b if b.is_empty() => SANDBOX_BASE.to_owned(),
            b => b.trim_end_matches('/').to_owned(),
        };
        check_base(&base)?;

        let callback_url = Some(env("MOMO_CALLBACK_URL")).filter(|u| !u.is_empty());
        let callback_host = match &callback_url {
            Some(u) => url::Url::parse(u)
                .ok()
                .and_then(|p| p.host_str().map(str::to_owned))
                .ok_or_else(|| "MOMO_CALLBACK_URL is not a valid URL with a host.".to_owned())?,
            None => Some(env("MOMO_CALLBACK_HOST"))
                .filter(|h| !h.is_empty())
                .unwrap_or_else(|| "example.com".to_owned()),
        };
        let probe_callback_url = callback_url
            .clone()
            .unwrap_or_else(|| format!("https://{callback_host}/momo/callback"));

        Ok(Self {
            base,
            coll_key,
            disb_key: env("MOMO_DISBURSEMENT_KEY"),
            prov_key: env("MOMO_SUBSCRIPTION_KEY"),
            callback_url,
            callback_host,
            probe_callback_url,
            api_user: env("MOMO_API_USER"),
            api_key: env("MOMO_API_KEY"),
            report_path: PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(REPORT_FILE),
        })
    }
}

/// The probe talks to the MoMo sandbox, or to a mock on this machine. Nothing else.
fn check_base(base: &str) -> Result<(), String> {
    let refuse = || {
        format!("This probe only runs against {SANDBOX_BASE} (or a mock on a loopback address). Refusing to run against {base}")
    };
    if base == SANDBOX_BASE {
        return Ok(());
    }
    let parsed = url::Url::parse(base).map_err(|_| refuse())?;
    let loopback = match parsed.host() {
        Some(url::Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    };
    if loopback { Ok(()) } else { Err(refuse()) }
}

// --------------------------------------------------------------------------- calls and timelines

/// One HTTP exchange as recorded in the report. Secrets are redacted when it is built.
struct Call {
    label: String,
    method: String,
    path: String,
    headers: Headers,
    body: Option<Value>,
    status: Option<u16>,
    ms: u128,
    error: Option<String>,
    response: Option<Value>,
    interesting: Map<String, Value>,
}

impl Call {
    fn obj(&self) -> Option<&Map<String, Value>> {
        self.response.as_ref()?.as_object()
    }

    /// A string field of a JSON object response (`status`, `reason`), if present.
    fn field(&self, key: &str) -> Option<String> {
        self.obj()?.get(key)?.as_str().map(str::to_owned)
    }

    /// Any field of a JSON object response, as text ("None" when absent).
    fn field_text(&self, key: &str) -> String {
        match self.obj().and_then(|o| o.get(key)) {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Null) | None => "None".into(),
            Some(v) => v.to_string(),
        }
    }

    fn status_text(&self) -> String {
        opt_u16(self.status)
    }

    fn response_text(&self) -> String {
        self.response.as_ref().map_or_else(|| "None".into(), Value::to_string)
    }

    fn to_json(&self) -> Value {
        let headers: Map<String, Value> =
            self.headers.iter().map(|(k, v)| (k.clone(), json!(v))).collect();
        json!({
            "label": self.label,
            "request": {"method": self.method, "path": self.path, "headers": headers, "body": self.body},
            "status": self.status,
            "ms": self.ms,
            "error": self.error,
            "response": self.response,
            "response_headers_of_interest": self.interesting,
        })
    }
}

fn calls_json<'a>(calls: impl IntoIterator<Item = &'a Call>) -> Vec<Value> {
    calls.into_iter().map(Call::to_json).collect()
}

fn opt_u16(v: Option<u16>) -> String {
    v.map_or_else(|| "None".into(), |n| n.to_string())
}

fn opt_str(v: &Option<String>) -> String {
    v.as_ref().map_or_else(|| "None".into(), |s| format!("'{s}'"))
}

/// One change in a status timeline: seconds since the POST, HTTP status, `status`, `reason`.
#[derive(Clone)]
struct Point {
    t: f64,
    http: Option<u16>,
    status: Option<String>,
    reason: Option<String>,
}

impl Point {
    fn same_state(&self, other: &Point) -> bool {
        self.http == other.http && self.status == other.status && self.reason == other.reason
    }
}

impl fmt::Display for Point {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "({:.1}, {}, {}, {})", self.t, opt_u16(self.http), opt_str(&self.status), opt_str(&self.reason))
    }
}

struct Timeline<'a>(&'a [Point]);

impl fmt::Display for Timeline<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let parts: Vec<String> = self.0.iter().map(Point::to_string).collect();
        write!(f, "[{}]", parts.join(", "))
    }
}

fn last_status(tl: &[Point]) -> Option<&str> {
    tl.last()?.status.as_deref()
}

fn last_reason(tl: &[Point]) -> Option<&str> {
    tl.last()?.reason.as_deref()
}

fn h(sub_key: &str, token: &str, reference: Option<&str>, callback_url: Option<&str>) -> Headers {
    let mut d: Headers = vec![
        ("Ocp-Apim-Subscription-Key".into(), sub_key.into()),
        ("Authorization".into(), format!("Bearer {token}")),
        ("X-Target-Environment".into(), TARGET_ENV.into()),
    ];
    if let Some(r) = reference {
        d.push(("X-Reference-Id".into(), r.into()));
    }
    if let Some(cb) = callback_url.filter(|c| !c.is_empty()) {
        d.push(("X-Callback-Url".into(), cb.into()));
    }
    d
}

fn external_id() -> String {
    Uuid::new_v4().simple().to_string()[..12].to_owned()
}

fn rtp_body(number: &str, amount: &str) -> Value {
    json!({"amount": amount, "currency": CURRENCY, "externalId": external_id(),
           "payer": {"partyIdType": "MSISDN", "partyId": number},
           "payerMessage": "Scanpay sandbox probe", "payeeNote": "Scanpay sandbox probe"})
}

fn transfer_body(number: &str) -> Value {
    json!({"amount": "5", "currency": CURRENCY, "externalId": external_id(),
           "payee": {"partyIdType": "MSISDN", "partyId": number},
           "payerMessage": "Scanpay sandbox probe", "payeeNote": "Scanpay sandbox probe"})
}

fn new_ref() -> String {
    Uuid::new_v4().to_string()
}

fn truncate(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// Requests submitted in one batch, polled together afterwards.
#[derive(Default)]
struct Batch {
    refs: Vec<(String, String)>, // (key, reference), in submission order
    posts: HashMap<String, Call>,
    t0s: HashMap<String, Instant>,
}

type Polled = (HashMap<String, Vec<Point>>, HashMap<String, Vec<Call>>);
/// (token, all collection refs [(label, ref)], labels that ended SUCCESSFUL).
type Collected = (String, Vec<(String, String)>, Vec<String>);

// --------------------------------------------------------------------------- probe

struct Probe {
    s: Settings,
    http: Client,
    secrets: Vec<String>,
    report: Map<String, Value>,
}

impl Probe {
    fn new(s: Settings, http: Client) -> Self {
        let mut secrets: Vec<String> = Vec::new();
        for k in [&s.coll_key, &s.disb_key] {
            if !k.is_empty() {
                secrets.push(k.clone());
            }
        }
        let mut report = Map::new();
        report.insert("base".into(), json!(s.base));
        report.insert("target_environment".into(), json!(TARGET_ENV));
        report.insert("callback_host".into(), json!(s.callback_host));
        report.insert("started_at".into(), json!(now()));
        report.insert("experiments".into(), json!([]));
        Self { s, http, secrets, report }
    }

    fn redact(&self, text: &str) -> String {
        let mut out = text.to_owned();
        for s in self.secrets.iter().filter(|s| !s.is_empty()) {
            out = out.replace(s.as_str(), "<redacted>");
        }
        out
    }

    fn redact_value(&self, v: &Value) -> Value {
        serde_json::from_str(&self.redact(&v.to_string()))
            .unwrap_or_else(|_| json!("<redaction made this value unreadable>"))
    }

    /// Send one request. HTTP error statuses are returned, not raised; only a
    /// transport failure (timeout, DNS, TLS, connection) is an `Err`.
    fn send(&self, method: Method, path: &str, headers: &Headers, body: Option<Vec<u8>>)
        -> Result<(u16, HeaderMap, String), String> {
        let mut req = self.http.request(method, format!("{}{}", self.s.base, path));
        for (k, v) in headers {
            req = req.header(k.as_str(), v.as_str());
        }
        if let Some(b) = body {
            req = req.body(b);
        }
        let resp = req.send().map_err(|e| describe(&e))?;
        let status = resp.status().as_u16();
        let headers = resp.headers().clone();
        let text = resp.text().unwrap_or_default();
        Ok((status, headers, text))
    }

    /// One HTTP call with timing, recorded with secrets redacted.
    fn call(&self, method: Method, path: &str, headers: &Headers, body: Option<&Value>, label: &str) -> Call {
        let mut hdrs = headers.clone();
        if body.is_some() && !hdrs.iter().any(|(k, _)| k.eq_ignore_ascii_case("content-type")) {
            hdrs.push(("Content-Type".into(), "application/json".into()));
        }
        let data = body.map(|b| b.to_string().into_bytes());
        let t0 = Instant::now();
        let result = self.send(method.clone(), path, &hdrs, data);
        let ms = t0.elapsed().as_millis();
        let (status, resp_headers, text, error) = match result {
            Ok((s, h, t)) => (Some(s), h, t, None),
            Err(e) => (None, HeaderMap::new(), String::new(), Some(e)),
        };
        let response = (!text.is_empty()).then(|| {
            let mut v = serde_json::from_str::<Value>(&text).unwrap_or_else(|_| json!(truncate(&text, 500)));
            if let Some(o) = v.as_object_mut() {
                for k in ["access_token", "apiKey"] {
                    if o.contains_key(k) {
                        o.insert(k.into(), json!("<redacted>"));
                    }
                }
            }
            self.redact_value(&v)
        });
        let interesting = resp_headers
            .iter()
            .filter(|(k, _)| INTERESTING_HEADER_PREFIXES.iter().any(|p| k.as_str().starts_with(p)))
            .map(|(k, v)| (k.as_str().to_owned(), json!(String::from_utf8_lossy(v.as_bytes()))))
            .collect();
        Call {
            label: label.into(),
            method: method.to_string(),
            path: path.into(),
            headers: hdrs
                .into_iter()
                .map(|(k, v)| {
                    let secret = SECRET_HEADERS.contains(&k.to_ascii_lowercase().as_str());
                    (k, if secret { "<redacted>".into() } else { v })
                })
                .collect(),
            body: body.map(|b| self.redact_value(b)),
            status,
            ms,
            error: error.map(|e| self.redact(&e)),
            response,
            interesting,
        }
    }

    fn get(&self, path: &str, headers: &Headers, label: &str) -> Call {
        self.call(Method::GET, path, headers, None, label)
    }

    fn post(&self, path: &str, headers: &Headers, body: &Value, label: &str) -> Call {
        self.call(Method::POST, path, headers, Some(body), label)
    }

    fn record(&mut self, id: &str, questions: &[&str], title: &str, calls: Vec<Value>, finding: String) {
        println!("\n[{id}] {title}\n      -> {finding}");
        let entry = json!({"id": id, "questions": questions, "title": title, "finding": finding, "calls": calls});
        if let Some(Value::Array(list)) = self.report.get_mut("experiments") {
            list.push(entry);
        }
    }

    /// Poll several status URLs round-robin until each is final or time runs out.
    /// Timeline times are seconds since that item's POST (`t0s`), else since polling
    /// began; one point per change.
    fn poll_many(&self, paths: &[(String, String)], headers: &Headers, seconds: f64, every: f64,
                 t0s: &HashMap<String, Instant>, label: &str) -> Polled {
        let start = Instant::now();
        let mut timelines: HashMap<String, Vec<Point>> = HashMap::new();
        let mut calls: HashMap<String, Vec<Call>> = HashMap::new();
        let mut done: Vec<&str> = Vec::new();
        loop {
            for (k, path) in paths {
                if done.contains(&k.as_str()) {
                    continue;
                }
                let c = self.get(path, headers, &format!("{label} {k}"));
                let t0 = t0s.get(k).copied().unwrap_or(start);
                let point = Point {
                    t: (t0.elapsed().as_secs_f64() * 10.0).round() / 10.0,
                    http: c.status,
                    status: c.field("status"),
                    reason: c.field("reason"),
                };
                let tl = timelines.entry(k.clone()).or_default();
                let finished = point.status.as_deref().is_some_and(|s| FINAL_STATUSES.contains(&s));
                if tl.last().is_none_or(|p| !p.same_state(&point)) {
                    tl.push(point);
                    calls.entry(k.clone()).or_default().push(c);
                }
                if finished {
                    done.push(k);
                }
            }
            if done.len() == paths.len() || start.elapsed().as_secs_f64() > seconds {
                return (timelines, calls);
            }
            sleep(Duration::from_secs_f64(every));
        }
    }

    fn poll(&self, path: &str, headers: &Headers, seconds: f64, every: f64, t0: Option<Instant>, label: &str)
        -> (Vec<Point>, Vec<Call>) {
        let paths = [("x".to_owned(), path.to_owned())];
        let t0s: HashMap<String, Instant> = t0.map(|t| ("x".to_owned(), t)).into_iter().collect();
        let (mut tls, mut calls) = self.poll_many(&paths, headers, seconds, every, &t0s, label);
        (tls.remove("x").unwrap_or_default(), calls.remove("x").unwrap_or_default())
    }

    // ----------------------------------------------------------------------- setup

    /// Create a throwaway sandbox API user + key. The API key stays in memory only.
    fn create_api_user(&mut self, sub_key: &str, which: &str) -> (Option<String>, Option<String>, Vec<Value>) {
        let reference = new_ref();
        let headers: Headers = vec![
            ("X-Reference-Id".into(), reference.clone()),
            ("Ocp-Apim-Subscription-Key".into(), sub_key.into()),
        ];
        let c1 = self.post("/v1_0/apiuser", &headers,
                           &json!({"providerCallbackHost": self.s.callback_host}),
                           &format!("create api user ({which} key)"));
        println!("  create API user with {which} key -> HTTP {} {} {}", c1.status_text(),
                 c1.error.clone().unwrap_or_default(), c1.response.as_ref().map(Value::to_string).unwrap_or_default());
        if c1.status != Some(201) {
            return (None, None, vec![c1.to_json()]);
        }

        let key_headers: Headers = vec![("Ocp-Apim-Subscription-Key".into(), sub_key.into())];
        let (status, api_key, detail) =
            match self.send(Method::POST, &format!("/v1_0/apiuser/{reference}/apikey"), &key_headers, Some(Vec::new())) {
                Ok((s, _, text)) if (200..300).contains(&s) => {
                    match serde_json::from_str::<Value>(&text).ok().and_then(|v| v["apiKey"].as_str().map(str::to_owned)) {
                        Some(k) => (Some(s), Some(k), None),
                        None => (Some(s), None, Some("2xx but no apiKey in a JSON body".to_owned())),
                    }
                }
                Ok((s, _, text)) => (Some(s), None, Some(truncate(&self.redact(&text), 500))),
                Err(e) => (None, None, Some(e)),
            };
        println!("  create API key  with {which} key -> HTTP {} {}", opt_u16(status), detail.clone().unwrap_or_default());
        if let Some(k) = &api_key {
            self.secrets.push(k.clone());
        }
        let c2 = json!({"label": format!("create api key ({which} key)"), "status": status,
                        "detail": detail, "note": "key kept in memory only"});
        (api_key.as_ref().map(|_| reference), api_key, vec![c1.to_json(), c2])
    }

    fn token_once(&mut self, product: &str, sub_key: &str, api_user: &str, api_key: &str, variant: &str)
        -> (Option<String>, Map<String, Value>) {
        let mut headers: Headers = vec![
            ("Ocp-Apim-Subscription-Key".into(), sub_key.into()),
            ("Authorization".into(), format!("Basic {}", BASE64.encode(format!("{api_user}:{api_key}")))),
        ];
        let data = if variant == "empty body" {
            Vec::new()
        } else {
            // what the old Scanpay code sent
            headers.push(("Content-Type".into(), "application/json".into()));
            br#"{"grant_type": "client_credentials"}"#.to_vec()
        };
        let mut info = Map::new();
        info.insert("variant".into(), json!(variant));
        match self.send(Method::POST, &format!("/{product}/token/"), &headers, Some(data)) {
            Ok((s, _, text)) if (200..300).contains(&s) => {
                info.insert("status".into(), json!(s));
                match serde_json::from_str::<Value>(&text) {
                    Ok(d) => {
                        let tok = d["access_token"].as_str().map(str::to_owned);
                        if let Some(t) = &tok {
                            self.secrets.push(t.clone());
                        }
                        info.insert("token_type".into(), d["token_type"].clone());
                        info.insert("expires_in".into(), d["expires_in"].clone());
                        (tok, info)
                    }
                    Err(_) => {
                        info.insert("body".into(), json!(truncate(&self.redact(&text), 300)));
                        info.insert("note".into(), json!("HTTP 2xx but body is not JSON"));
                        (None, info)
                    }
                }
            }
            Ok((s, _, text)) => {
                info.insert("status".into(), json!(s));
                info.insert("body".into(), json!(truncate(&self.redact(&text), 500)));
                (None, info)
            }
            Err(e) => {
                info.insert("status".into(), Value::Null);
                info.insert("error".into(), json!(e));
                (None, info)
            }
        }
    }

    /// Try both request styles, with a short wait for a brand-new API user to become usable.
    fn get_token(&mut self, product: &str, sub_key: &str, api_user: &str, api_key: &str) -> (Option<String>, Value) {
        let mut attempts: Vec<Value> = Vec::new();
        for wait in [0u64, 5, 15] {
            if wait > 0 {
                println!("  waiting {wait}s before retrying the {product} token ...");
                sleep(Duration::from_secs(wait));
            }
            for variant in ["empty body", "json body (old code)"] {
                let (tok, mut info) = self.token_once(product, sub_key, api_user, api_key, variant);
                info.insert("after_wait_s".into(), json!(wait));
                attempts.push(Value::Object(info.clone()));
                let extra = info.get("body").or_else(|| info.get("error")).and_then(Value::as_str).unwrap_or("");
                println!("  {product} token [{variant}] -> HTTP {} {extra}", info_text(&info, "status"));
                if tok.is_some() {
                    info.insert("attempts".into(), json!(attempts));
                    return (tok, Value::Object(info));
                }
            }
        }
        let last = attempts.last().map(|a| a["status"].clone()).unwrap_or(Value::Null);
        (None, json!({"status": last, "attempts": attempts}))
    }

    // ----------------------------------------------------------------------- experiments

    fn submit(&self, batch: &mut Batch, tok: &str, key: &str, body: &Value, callback_url: Option<&str>, label: &str) {
        let reference = new_ref();
        batch.t0s.insert(key.into(), Instant::now());
        let c = self.post("/collection/v1_0/requesttopay",
                          &h(&self.s.coll_key, tok, Some(&reference), callback_url), body, &format!("{label} {key}"));
        batch.posts.insert(key.into(), c);
        batch.refs.push((key.into(), reference));
    }

    fn collection_experiments(&mut self, api_user: &str, api_key: &str) -> Option<Collected> {
        let coll_key = self.s.coll_key.clone();
        let (tok, tinfo) = self.get_token("collection", &coll_key, api_user, api_key);
        self.record("E01", &["K1"], "Collection token", vec![tinfo.clone()],
                    format!("token issued: {}; expires_in={}s; type={}", py_bool(tok.is_some()),
                            value_text(&tinfo["expires_in"]), value_text(&tinfo["token_type"])));
        let tok = tok?;
        let read = h(&coll_key, &tok, None, None);
        let mut batch = Batch::default();

        // E02: normal numbers. The first carries the user's callback URL, if one was given.
        let user_cb = self.s.callback_url.clone();
        for (i, (key, number)) in NORMAL_NUMBERS.iter().enumerate() {
            let cb = if i == 0 { user_cb.as_deref() } else { None };
            self.submit(&mut batch, &tok, key, &rtp_body(number, "5"), cb, "rtp");
        }
        let r1 = batch.refs[0].1.clone();
        let first_number = NORMAL_NUMBERS[0].1;

        // E03: duplicate reference, same body
        let c_dup = self.post("/collection/v1_0/requesttopay", &h(&coll_key, &tok, Some(&r1), None),
                              &rtp_body(first_number, "5"), "duplicate ref same body");
        self.record("E03", &["B2"], "Same X-Reference-Id re-sent with same body", calls_json([&c_dup]),
                    format!("HTTP {}; body: {}", c_dup.status_text(), c_dup.response_text()));

        // E04: duplicate reference, different amount
        let c_dup2 = self.post("/collection/v1_0/requesttopay", &h(&coll_key, &tok, Some(&r1), None),
                               &rtp_body(first_number, "6"), "duplicate ref different amount");
        let c_orig = self.get(&format!("/collection/v1_0/requesttopay/{r1}"), &read, "re-read original");
        self.record("E04", &["B2"], "Same X-Reference-Id re-sent with a different amount", calls_json([&c_dup2, &c_orig]),
                    format!("HTTP {}; original afterwards: HTTP {}, amount={}, status={}", c_dup2.status_text(),
                            c_orig.status_text(), c_orig.field_text("amount"), c_orig.field_text("status")));

        // E05: unknown reference
        let c_404 = self.get(&format!("/collection/v1_0/requesttopay/{}", new_ref()), &read, "unknown ref");
        self.record("E05", &["C3"], "GET a reference that was never sent", calls_json([&c_404]),
                    format!("HTTP {}; body: {}", c_404.status_text(), c_404.response_text()));

        // E06: does a request rejected at validation reserve its reference?
        let r2 = new_ref();
        let mut bad = rtp_body(first_number, "5");
        bad["currency"] = json!("XXX");
        let c_bad = self.post("/collection/v1_0/requesttopay", &h(&coll_key, &tok, Some(&r2), None), &bad, "invalid currency");
        let c_get_bad = self.get(&format!("/collection/v1_0/requesttopay/{r2}"), &read, "get after invalid");
        let c_reuse = self.post("/collection/v1_0/requesttopay", &h(&coll_key, &tok, Some(&r2), None),
                                &rtp_body(first_number, "5"), "reuse ref after invalid");
        self.record("E06", &["B2", "B4"], "Reference reused after the first request failed validation",
                    calls_json([&c_bad, &c_get_bad, &c_reuse]),
                    format!("invalid POST -> {} {}; GET -> {}; reuse POST -> {}", c_bad.status_text(),
                            c_bad.response_text(), c_get_bad.status_text(), c_reuse.status_text()));

        // E07: amount as a JSON number, sent to the number that succeeded with a string
        // amount, so its outcome is meaningful. E08's 46733123454 is the string-amount control.
        let mut num_body = rtp_body(NUMBER_FOR_SUCCESS, "5");
        num_body["amount"] = json!(5.5);
        self.submit(&mut batch, &tok, "amount-number", &num_body, None, "amount as JSON number");

        // E08: sandbox test numbers
        for (number, _) in TEST_NUMBERS {
            self.submit(&mut batch, &tok, number, &rtp_body(number, "5"), None, "rtp");
        }

        // Poll everything together: up to 60s, so a slow "ongoing" number has time to settle.
        let paths: Vec<(String, String)> =
            batch.refs.iter().map(|(k, r)| (k.clone(), format!("/collection/v1_0/requesttopay/{r}"))).collect();
        let (tls, calls) = self.poll_many(&paths, &read, 60.0, 2.0, &batch.t0s, "poll");
        let with_post = |key: &str| -> Vec<Value> {
            let mut v = calls_json(batch.posts.get(key));
            v.extend(calls_json(calls.get(key).into_iter().flatten()));
            v
        };
        let tl = |key: &str| tls.get(key).map(Vec::as_slice).unwrap_or(&[]);

        for (key, number) in NORMAL_NUMBERS {
            let p = &batch.posts[key];
            let finding = format!("POST {} in {}ms; timeline (s since POST, http, status, reason): {}",
                                  p.status_text(), p.ms, Timeline(tl(key)));
            self.record("E02", &["C1", "C2", "D1"], &format!("Request to Pay, normal number {number} [{key}]"),
                        with_post(key), finding);
        }

        let p = &batch.posts["amount-number"];
        let finding = format!("POST {} body {}; timeline: {}; compare E08 {NUMBER_FOR_SUCCESS} (string amount)",
                              p.status_text(), p.response_text(), Timeline(tl("amount-number")));
        self.record("E07", &["D1"], &format!("Amount sent as JSON number 5.5 to {NUMBER_FOR_SUCCESS}"),
                    with_post("amount-number"), finding);

        for (number, documented) in TEST_NUMBERS {
            let finding = format!("POST {}; observed timeline (s since POST, http, status, reason): {}",
                                  batch.posts[number].status_text(), Timeline(tl(number)));
            self.record("E08", &["D1", "D2", "D3"], &format!("Test number {number} (documented: {documented})"),
                        with_post(number), finding);
        }

        // Refund sources: string-amount collections first; the E07 numeric-amount one only as a last resort.
        let mut successful: Vec<String> = batch.refs.iter().map(|(k, _)| k.clone())
            .filter(|k| last_status(tl(k)) == Some("SUCCESSFUL")).collect();
        successful.sort_by_key(|k| k == "amount-number");
        self.report.insert("successful_collections".into(), json!(successful));
        Some((tok, batch.refs, successful))
    }

    /// Re-read every reference at the end to see whether any 'final' status changed.
    fn stability_check(&mut self, tok: &str, refs: &[(String, String)]) {
        let read = h(&self.s.coll_key, tok, None, None);
        let mut out: Vec<String> = Vec::new();
        let mut calls: Vec<Call> = Vec::new();
        for (label, reference) in refs {
            let c = self.get(&format!("/collection/v1_0/requesttopay/{reference}"), &read, &format!("final re-read {label}"));
            out.push(format!("'{label}': ({}, {}, {})", c.status_text(), opt_str(&c.field("status")), opt_str(&c.field("reason"))));
            calls.push(c);
        }
        self.record("E09", &["D2"], "Re-read all references at the end of the run (did any final status change?)",
                    calls_json(&calls), format!("{{{}}}", out.join(", ")));
    }

    /// E17 (Ericsson §4.4): is the account holder active? 200 = active, 404 = not found
    /// (§5.5). Run for the number that keeps failing, one that succeeds, and a test number,
    /// to see whether 46733123460 is treated as a missing or inactive account.
    fn account_holder_probe(&mut self, tok: &str) {
        let read = h(&self.s.coll_key, tok, None, None);
        for number in [NORMAL_NUMBERS[0].1, PAYOUT_NUMBER, "46733123450"] {
            let c = self.get(&format!("/collection/v1_0/accountholder/msisdn/{number}/active"), &read,
                             &format!("account holder {number}"));
            self.record("E17", &[], &format!("Validate account holder {number}"), calls_json([&c]),
                        format!("HTTP {}; body: {}", c.status_text(), c.response_text()));
        }
    }

    fn rate_limit_probe(&mut self, tok: &str, reference: &str) {
        let read = h(&self.s.coll_key, tok, None, None);
        let mut kept: Vec<Call> = Vec::new();
        let mut codes: Vec<String> = Vec::new();
        for _ in 0..15 {
            let c = self.get(&format!("/collection/v1_0/requesttopay/{reference}"), &read, "burst");
            codes.push(c.status_text());
            if !c.interesting.is_empty() || c.status == Some(429) {
                kept.push(c);
            }
            sleep(Duration::from_millis(200));
        }
        let finding = format!("status codes: [{}]; rate-limit headers seen: {} (sandbox only: says nothing about production limits)",
                              codes.join(", "), py_bool(!kept.is_empty()));
        self.record("E10", &["C4"], "15 status reads in ~4 seconds (rate-limit signals)", calls_json(&kept), finding);
    }

    fn disbursement_experiments(&mut self, api_user: &str, api_key: &str, coll_token: Option<&str>,
                                coll_refs: &[(String, String)], successful: &[String]) {
        let disb_key = self.s.disb_key.clone();

        // E11: is a collection token accepted on disbursement?
        if let Some(ct) = coll_token {
            let c = self.get("/disbursement/v1_0/account/balance", &h(&disb_key, ct, None, None),
                             "collection token on disbursement");
            self.record("E11", &["K1"], "Collection token used on a disbursement endpoint", calls_json([&c]),
                        format!("HTTP {}; body: {} (documented, Ericsson §5.1: 500 NOT_ALLOWED)",
                                c.status_text(), c.response_text()));
        }

        let (tok, tinfo) = self.get_token("disbursement", &disb_key, api_user, api_key);
        self.record("E12", &["K1"], "Disbursement token with the same API user", vec![tinfo.clone()],
                    format!("token issued: {}; expires_in={}s", py_bool(tok.is_some()), value_text(&tinfo["expires_in"])));
        let Some(tok) = tok else { return };
        let read = h(&disb_key, &tok, None, None);

        let c_bal = self.get("/disbursement/v1_0/account/balance", &read, "balance");
        self.record("E13", &["F4"], "Disbursement balance", calls_json([&c_bal]),
                    format!("HTTP {}; body: {}", c_bal.status_text(), c_bal.response_text()));

        // E14: runs 1-4 sent every transfer to 46733123460 and all failed with
        // INVALID_CALLBACK_URL_HOST, with or without a callback. Ericsson §5.1 says that code
        // means "callback URL with a different host than configured for the API user", and
        // §3.3.3 says a callback is only sent when a URL is given. So: send to a number that
        // succeeds (no callback, matching host, wrong host), plus one to 46733123460 to
        // check whether that number alone produces the error.
        let probe_cb = self.s.probe_callback_url.clone();
        let variants: [(&str, &str, Option<&str>); 4] = [
            ("no-callback", PAYOUT_NUMBER, None),
            ("with-callback", PAYOUT_NUMBER, Some(&probe_cb)),
            ("wrong-host (documented: INVALID_CALLBACK_URL_HOST)", PAYOUT_NUMBER, Some(WRONG_CALLBACK_URL)),
            ("to-46733123460", NORMAL_NUMBERS[0].1, None),
        ];
        let mut batch = Batch::default();
        for (key, number, cb) in variants {
            let reference = new_ref();
            batch.t0s.insert(key.into(), Instant::now());
            let c = self.post("/disbursement/v1_0/transfer", &h(&disb_key, &tok, Some(&reference), cb),
                              &transfer_body(number), &format!("transfer {key}"));
            batch.posts.insert(key.into(), c);
            batch.refs.push((key.into(), reference));
        }
        let paths: Vec<(String, String)> =
            batch.refs.iter().map(|(k, r)| (k.clone(), format!("/disbursement/v1_0/transfer/{r}"))).collect();
        let (tls, calls) = self.poll_many(&paths, &read, 20.0, 1.5, &batch.t0s, "poll transfer");
        let c_dup = self.post("/disbursement/v1_0/transfer", &h(&disb_key, &tok, Some(&batch.refs[0].1), None),
                              &transfer_body(PAYOUT_NUMBER), "transfer duplicate ref");
        let tl = |key: &str| tls.get(key).map(Vec::as_slice).unwrap_or(&[]);
        for (key, number, _) in variants {
            let p = &batch.posts[key];
            let mut v = calls_json([p]);
            v.extend(calls_json(calls.get(key).into_iter().flatten()));
            self.record("E14", &["F2", "B5"], &format!("Transfer to {number} [{key}]"), v,
                        format!("POST {}; timeline {}", p.status_text(), Timeline(tl(key))));
        }
        self.record("E14", &["B5"], "Transfer reference re-sent", calls_json([&c_dup]),
                    format!("duplicate POST -> {}", c_dup.status_text()));

        let callback_problem = |key: &str| last_reason(tl(key)) == Some("INVALID_CALLBACK_URL_HOST");
        let use_cb = (callback_problem("no-callback") && !callback_problem("with-callback")).then_some(probe_cb.as_str());
        self.report.insert("disbursement_callback_header_used_after_E14".into(), json!(use_cb.is_some()));

        // E15: transfer to the 'timeout' test number
        let tr_timeout = new_ref();
        let t0 = Instant::now();
        let c_t = self.post("/disbursement/v1_0/transfer", &h(&disb_key, &tok, Some(&tr_timeout), use_cb),
                            &transfer_body("46733123452"), "transfer timeout number");
        let (tl_t, calls_t) = self.poll(&format!("/disbursement/v1_0/transfer/{tr_timeout}"), &read, 45.0, 3.0, Some(t0), "poll");
        let mut v = calls_json([&c_t]);
        v.extend(calls_json(&calls_t));
        self.record("E15", &["F2", "F3"], "Transfer to test number 46733123452 (documented: timeout)", v,
                    format!("POST {}; callback header sent: {}; timeline {}", c_t.status_text(), py_bool(use_cb.is_some()), Timeline(&tl_t)));

        // E16: partial refund (2 of 5) of a collection that actually ended SUCCESSFUL. The
        // path is a best guess, so both versions are tried, each with its own reference.
        let Some(source) = successful.first() else {
            self.record("E16", &["G1", "G2"], "Partial refund of a successful collection", vec![],
                        "skipped: no collection ended SUCCESSFUL in this run".into());
            return;
        };
        let Some((_, source_ref)) = coll_refs.iter().find(|(k, _)| k == source) else { return };
        // Ericsson §4.14: a refund pays out of the provider (disbursement) account, so a
        // zero balance could explain a failure. Record the balance right before refunding.
        let c_bal2 = self.get("/disbursement/v1_0/account/balance", &read, "balance before refund");
        self.record("E16", &["G1", "F4"], "Disbursement balance just before the refunds", calls_json([&c_bal2]),
                    format!("HTTP {}; body: {}", c_bal2.status_text(), c_bal2.response_text()));
        for version in ["v1_0", "v2_0"] {
            let rr = new_ref();
            let body = json!({"amount": "2", "currency": CURRENCY, "externalId": external_id(),
                              "payerMessage": "Scanpay sandbox probe refund", "payeeNote": "Scanpay sandbox probe refund",
                              "referenceIdToRefund": source_ref});
            let t0 = Instant::now();
            let c = self.post(&format!("/disbursement/{version}/refund"), &h(&disb_key, &tok, Some(&rr), use_cb),
                              &body, &format!("refund {version}"));
            let (tl_r, calls_r) = self.poll(&format!("/disbursement/v1_0/refund/{rr}"), &read, 20.0, 2.0, Some(t0),
                                            "poll refund v1_0 path");
            let mut v = calls_json([&c]);
            v.extend(calls_json(&calls_r));
            self.record("E16", &["G1", "G2"],
                        &format!("Partial refund (2 of 5) of successful collection [{source}] via {version}"), v,
                        format!("POST {} {}; callback header sent: {}; status via GET v1_0 path: {}",
                                c.status_text(), c.response_text(), py_bool(use_cb.is_some()), Timeline(&tl_r)));
        }
    }

    // ----------------------------------------------------------------------- run

    fn run(&mut self) -> ExitCode {
        println!("Scanpay MoMo sandbox probe -> {} (callback host {})", self.s.base, self.s.callback_host);
        let (mut api_user, mut api_key) = (self.s.api_user.clone(), self.s.api_key.clone());
        if !api_user.is_empty() && !api_key.is_empty() {
            self.secrets.push(api_key.clone());
            println!("Using the existing sandbox API user from MOMO_API_USER / MOMO_API_KEY.");
            self.record("E00", &["A3", "K1"], "Sandbox API user", vec![],
                        "existing sandbox API user supplied; its registered callback host is unknown to the probe, \
                         so E14's with-callback variant may not match it".into());
        } else {
            println!("Creating a throwaway sandbox API user ...");
            let mut setup_calls: Vec<Value> = Vec::new();
            if !self.s.prov_key.is_empty() {
                self.secrets.push(self.s.prov_key.clone());
            }
            let keys = [("provisioning", self.s.prov_key.clone()), ("disbursement", self.s.disb_key.clone()),
                        ("collection", self.s.coll_key.clone())];
            let mut created = None;
            let mut created_with = String::new();
            for (which, key) in keys.iter().filter(|(_, k)| !k.is_empty()) {
                let (user, k, calls) = self.create_api_user(key, which);
                setup_calls.extend(calls);
                if let (Some(u), Some(k)) = (user, k) {
                    created = Some((u, k));
                    created_with = key.clone();
                    break;
                }
            }
            // Ericsson §3.2.2.1.3: read the API user back to see the callback host and
            // target environment the sandbox actually stored (E14's callback check relies on it).
            let mut stored = String::from("not read");
            if let Some((u, _)) = &created {
                let c = self.get(&format!("/v1_0/apiuser/{u}"),
                                 &vec![("Ocp-Apim-Subscription-Key".into(), created_with.clone())],
                                 "read api user back");
                stored = format!("GET -> {}; stored providerCallbackHost={}, targetEnvironment={}",
                                 c.status_text(), opt_str(&c.field("providerCallbackHost")), opt_str(&c.field("targetEnvironment")));
                setup_calls.push(c.to_json());
            }
            self.record("E00", &["A3", "K1"], "Sandbox API user and key provisioning", setup_calls,
                        format!("api user created: {}; providerCallbackHost sent={}; {stored}",
                                py_bool(created.is_some()), self.s.callback_host));
            let Some((u, k)) = created else {
                self.write_report();
                eprintln!("\nCould not create a sandbox API user. The HTTP status above says why:\n\
                           \x20 401 = the subscription key is not valid or not active for this product\n\
                           \x20 403 = the subscription is not active / quota exceeded\n\
                           \x20 error/timeout = network or proxy problem on this machine\n\
                           Report saved to {}.", self.s.report_path.display());
                return ExitCode::FAILURE;
            };
            (api_user, api_key) = (u, k);
        }

        let coll = self.collection_experiments(&api_user, &api_key);
        if let Some((tok, refs, _)) = &coll {
            self.rate_limit_probe(tok, &refs[0].1);
            self.account_holder_probe(tok);
        }
        if self.s.disb_key.is_empty() {
            println!("\n(MOMO_DISBURSEMENT_KEY not set: skipping payout and refund experiments E11-E16)");
        } else {
            let (tok, refs, ok) = match &coll {
                Some((t, r, s)) => (Some(t.as_str()), r.as_slice(), s.as_slice()),
                None => (None, &[][..], &[][..]),
            };
            self.disbursement_experiments(&api_user, &api_key, tok, refs, ok);
        }
        if let Some((tok, refs, _)) = &coll {
            println!("\nWaiting 30s before the final stability re-read ...");
            sleep(Duration::from_secs(30));
            self.stability_check(tok, refs);
        }

        if let Some(cb) = &self.s.callback_url {
            let note = format!("The first E02 request asked for a callback to {cb}. Check that endpoint: \
                                did a callback arrive, how many times, and with what body?");
            self.report.insert("callback_note".into(), json!(note));
        }
        if !self.write_report() {
            return ExitCode::FAILURE;
        }
        println!("\nDone. Report written to {} (keys and tokens redacted).", self.s.report_path.display());
        println!("Please glance through it before sending, then share the file.");
        ExitCode::SUCCESS
    }

    fn write_report(&mut self) -> bool {
        self.report.insert("finished_at".into(), json!(now()));
        let text = match serde_json::to_string_pretty(&self.report) {
            Ok(t) => self.redact(&t),
            Err(e) => {
                eprintln!("Could not serialise the report: {e}");
                return false;
            }
        };
        match std::fs::write(&self.s.report_path, text) {
            Ok(()) => true,
            Err(e) => {
                eprintln!("Could not write {}: {e}", self.s.report_path.display());
                false
            }
        }
    }
}

fn info_text(info: &Map<String, Value>, key: &str) -> String {
    info.get(key).map_or_else(|| "None".into(), value_text)
}

/// Booleans in finding text are written as earlier reports wrote them (True/False).
fn py_bool(b: bool) -> &'static str {
    if b { "True" } else { "False" }
}

fn value_text(v: &Value) -> String {
    match v {
        Value::Null => "None".into(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// A transport failure, by kind (the message names the URL, which holds no secret).
fn describe(e: &reqwest::Error) -> String {
    let kind = if e.is_timeout() {
        "Timeout"
    } else if e.is_connect() {
        "ConnectError"
    } else if e.is_request() {
        "RequestError"
    } else {
        "Error"
    };
    format!("{kind}: {e}")
}

fn now() -> String {
    jiff::Zoned::now().strftime("%Y-%m-%dT%H:%M:%S%z").to_string()
}

fn main() -> ExitCode {
    let settings = match Settings::from_env() {
        Ok(s) => s,
        Err(msg) => {
            eprintln!("{msg}");
            return ExitCode::FAILURE;
        }
    };
    let http = match Client::builder().timeout(TIMEOUT).build() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("Could not build the HTTP client: {e}");
            return ExitCode::FAILURE;
        }
    };
    Probe::new(settings, http).run()
}
