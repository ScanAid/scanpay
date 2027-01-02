//! SMS delivery through Africa's Talking (owner, 18 Dec 2026), sandbox or
//! live. As in Africa's Talking's official SDKs, the account username picks
//! the host: `sandbox` is the sandbox (messages reach only its simulator),
//! any other username is that live app.
//!
//! The request follows those SDKs (the documentation site refuses automated
//! reads): a form-encoded `POST` to `/version1/messaging` with an `apiKey`
//! header. The answer was checked against the sandbox on 18 Dec 2026: an
//! invalid number still gets HTTP 201, with the failure only in the
//! recipient's `statusCode` (403, `InvalidPhoneNumber`), so a message counts
//! as sent only when the one recipient's `statusCode` is 100–102 (Processed,
//! Sent, Queued; only 101 has been observed, so confirm 100 and 102 against
//! Africa's Talking's status-code list before going live). Anything
//! unrecognised is not sent.

use std::fmt;
use std::time::Duration;

use scanpay_types::PhoneE164;
use serde::Deserialize;

pub const SANDBOX_URL: &str = "https://api.sandbox.africastalking.com/version1/messaging";
pub const LIVE_URL: &str = "https://api.africastalking.com/version1/messaging";
/// The username of every sandbox app.
pub const SANDBOX_USERNAME: &str = "sandbox";

/// Sent with every request: Africa's Talking's gateway refuses one without a
/// `User-Agent` (HTTP 403, seen 18 Dec 2026).
pub const USER_AGENT: &str = concat!("scanpay-sms/", env!("CARGO_PKG_VERSION"));

/// How long one send may take before it counts as not sent (Proposed).
pub const SEND_TIMEOUT: Duration = Duration::from_secs(10);

/// An Africa's Talking API key. Its `Debug` never shows the value.
pub struct ApiKey(String);

#[derive(Debug, PartialEq, Eq)]
pub struct EmptyApiKey;

impl ApiKey {
    pub fn new(raw: &str) -> Result<Self, EmptyApiKey> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(EmptyApiKey);
        }
        Ok(Self(trimmed.to_owned()))
    }
}

impl fmt::Debug for ApiKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ApiKey(..)")
    }
}

/// Which Africa's Talking app sends, and as whom.
#[derive(Debug)]
pub struct Account {
    /// `sandbox`, or the live app's username.
    pub username: String,
    pub api_key: ApiKey,
    /// The registered sender ID or short code (`from`); Africa's Talking's
    /// default when `None`.
    pub sender_id: Option<String>,
}

impl Account {
    pub fn is_sandbox(&self) -> bool {
        self.username == SANDBOX_USERNAME
    }
}

/// Why a message wasn't sent. Carries no phone number, message or key.
#[derive(Debug, PartialEq, Eq)]
pub enum SendError {
    /// Africa's Talking answered with this non-2xx HTTP status (401: wrong
    /// key or username).
    Rejected { status: u16 },
    /// Accepted over HTTP, but the recipient's `statusCode` says it won't be
    /// delivered (403 invalid number, 405 insufficient balance, …).
    NotDelivered { status_code: u16 },
    /// A 2xx answer without exactly one recognisable recipient.
    UnexpectedAnswer,
    /// The connection could not be made, so nothing was sent.
    Unreachable,
    /// Connected, but no whole answer came before [`SEND_TIMEOUT`]: it may
    /// have been sent.
    NoAnswer,
    /// The HTTP client could not be built (no TLS roots, for example).
    Client,
}

impl fmt::Display for SendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Rejected { status } => write!(f, "rejected with HTTP {status}"),
            Self::NotDelivered { status_code } => {
                write!(f, "not delivered, recipient statusCode {status_code}")
            }
            Self::UnexpectedAnswer => f.write_str("unexpected answer"),
            Self::Unreachable => f.write_str("unreachable"),
            Self::NoAnswer => f.write_str("no answer, so it may have been sent"),
            Self::Client => f.write_str("HTTP client could not be built"),
        }
    }
}

impl SendError {
    /// Whether the message certainly wasn't sent and may be if tried again
    /// soon: no connection, or Africa's Talking was too busy to take it.
    pub fn worth_sending_again(&self) -> bool {
        matches!(
            self,
            Self::Unreachable | Self::Rejected { status: 429 | 503 }
        )
    }
}

pub struct AfricasTalking {
    http: reqwest::Client,
    url: String,
    account: Account,
}

impl fmt::Debug for AfricasTalking {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AfricasTalking")
            .field("url", &self.url)
            .field("username", &self.account.username)
            .finish_non_exhaustive()
    }
}

impl AfricasTalking {
    /// The sandbox host for username `sandbox`, the live host otherwise.
    pub fn new(account: Account) -> Result<Self, SendError> {
        let url = if account.is_sandbox() {
            SANDBOX_URL
        } else {
            LIVE_URL
        };
        Self::at(url, account)
    }

    /// A client for another URL; tests point it at a local server.
    #[doc(hidden)]
    pub fn at(url: &str, account: Account) -> Result<Self, SendError> {
        let http = reqwest::Client::builder()
            .timeout(SEND_TIMEOUT)
            .user_agent(USER_AGENT)
            .build()
            .map_err(|_| SendError::Client)?;
        Ok(Self {
            http,
            url: url.to_owned(),
            account,
        })
    }

    pub fn is_sandbox(&self) -> bool {
        self.account.is_sandbox()
    }

    /// Sends one message to one phone.
    pub async fn send(&self, to: &PhoneE164, message: &str) -> Result<(), SendError> {
        let mut form = vec![
            ("username", self.account.username.as_str()),
            ("to", to.as_str()),
            ("message", message),
            ("bulkSMSMode", "1"),
        ];
        if let Some(sender_id) = &self.account.sender_id {
            form.push(("from", sender_id));
        }
        let response = self
            .http
            .post(&self.url)
            .header("apiKey", &self.account.api_key.0)
            .header("Accept", "application/json")
            .form(&form)
            .send()
            .await
            .map_err(|err| {
                if err.is_connect() {
                    SendError::Unreachable
                } else {
                    SendError::NoAnswer
                }
            })?;
        let status = response.status();
        if !status.is_success() {
            return Err(SendError::Rejected {
                status: status.as_u16(),
            });
        }
        let body = response.bytes().await.map_err(|_| SendError::NoAnswer)?;
        recipient_outcome(&body)
    }
}

#[derive(Deserialize)]
struct Answer {
    #[serde(rename = "SMSMessageData")]
    data: AnswerData,
}

#[derive(Deserialize)]
struct AnswerData {
    #[serde(rename = "Recipients")]
    recipients: Vec<Recipient>,
}

#[derive(Deserialize)]
struct Recipient {
    #[serde(rename = "statusCode")]
    status_code: u16,
}

/// The one recipient's `statusCode`: 100 Processed, 101 Sent, 102 Queued.
fn recipient_outcome(body: &[u8]) -> Result<(), SendError> {
    let answer: Answer = serde_json::from_slice(body).map_err(|_| SendError::UnexpectedAnswer)?;
    let [recipient] = answer.data.recipients.as_slice() else {
        return Err(SendError::UnexpectedAnswer);
    };
    match recipient.status_code {
        100..=102 => Ok(()),
        status_code => Err(SendError::NotDelivered { status_code }),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use axum::extract::State;
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::post;
    use axum::{Form, Router};
    use tokio::net::TcpListener;

    use super::*;

    /// The sandbox's answers, 18 Dec 2026 (message ids shortened).
    const SENT: &str = r#"{"SMSMessageData":{"Message":"Sent to 1/1 Total Cost: ZMK 105.0405 Message parts: 1","Recipients":[{"cost":"USD 0.0200","messageId":"ATXid_e212","number":"+260970000001","status":"Success","statusCode":101}]}}"#;
    const INVALID_NUMBER: &str = r#"{"SMSMessageData":{"Message":"Sent to 0/1 Total Cost: 0 Message parts: 1","Recipients":[{"cost":"0","messageId":"None","number":"+2601","status":"InvalidPhoneNumber","statusCode":403}]}}"#;

    type Request = (HeaderMap, HashMap<String, String>);

    #[derive(Clone, Default)]
    struct Seen(Arc<Mutex<Vec<Request>>>);

    /// A local server answering every POST to `/version1/messaging` with
    /// `status` and `body`, recording what it was sent.
    async fn fake(status: StatusCode, body: &'static str) -> (String, Seen) {
        let seen = Seen::default();
        let app = Router::new()
            .route(
                "/version1/messaging",
                post(
                    move |State(seen): State<Seen>,
                          headers: HeaderMap,
                          Form(form): Form<HashMap<String, String>>| async move {
                        seen.0.lock().unwrap().push((headers, form));
                        (status, body)
                    },
                ),
            )
            .with_state(seen.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{addr}/version1/messaging"), seen)
    }

    fn phone() -> PhoneE164 {
        PhoneE164::parse("+260971234567").unwrap()
    }

    fn account(username: &str, sender_id: Option<&str>) -> Account {
        Account {
            username: username.to_owned(),
            api_key: ApiKey::new("test-key").unwrap(),
            sender_id: sender_id.map(str::to_owned),
        }
    }

    async fn send_with(status: StatusCode, body: &'static str) -> Result<(), SendError> {
        let (url, _) = fake(status, body).await;
        let client = AfricasTalking::at(&url, account("sandbox", None)).unwrap();
        client.send(&phone(), "hi").await
    }

    #[tokio::test]
    async fn sends_one_form_encoded_message_with_the_api_key() {
        let (url, seen) = fake(StatusCode::CREATED, SENT).await;
        let client = AfricasTalking::at(&url, account("sandbox", None)).unwrap();
        client.send(&phone(), "Your code is 123456").await.unwrap();

        let seen = seen.0.lock().unwrap();
        let [(headers, form)] = seen.as_slice() else {
            panic!("expected one request, got {}", seen.len());
        };
        assert_eq!(headers["apikey"], "test-key");
        // Africa's Talking's gateway answers 403 to a request without one.
        assert_eq!(headers["user-agent"], USER_AGENT);
        assert!(USER_AGENT.starts_with("scanpay-sms/"));
        assert_eq!(headers["accept"], "application/json");
        assert_eq!(headers["content-type"], "application/x-www-form-urlencoded");
        assert_eq!(form["username"], "sandbox");
        assert_eq!(form["to"], "+260971234567");
        assert_eq!(form["message"], "Your code is 123456");
        assert_eq!(form["bulkSMSMode"], "1");
        assert_eq!(form.len(), 4);
    }

    #[tokio::test]
    async fn a_live_account_sends_its_username_and_sender_id() {
        let (url, seen) = fake(StatusCode::CREATED, SENT).await;
        let client = AfricasTalking::at(&url, account("scanpay", Some("SCANPAY"))).unwrap();
        client.send(&phone(), "hi").await.unwrap();
        let seen = seen.0.lock().unwrap();
        let form = &seen[0].1;
        assert_eq!(form["username"], "scanpay");
        assert_eq!(form["from"], "SCANPAY");
        assert_eq!(form.len(), 5);
    }

    #[test]
    fn the_username_picks_the_host() {
        let sandbox = AfricasTalking::new(account("sandbox", None)).unwrap();
        assert!(sandbox.is_sandbox());
        assert!(format!("{sandbox:?}").contains(SANDBOX_URL));
        let live = AfricasTalking::new(account("scanpay", None)).unwrap();
        assert!(!live.is_sandbox());
        assert!(format!("{live:?}").contains(LIVE_URL));
        assert_eq!(
            SANDBOX_URL,
            "https://api.sandbox.africastalking.com/version1/messaging"
        );
        assert_eq!(
            LIVE_URL,
            "https://api.africastalking.com/version1/messaging"
        );
    }

    #[tokio::test]
    async fn sent_only_when_the_recipient_status_code_is_100_to_102() {
        assert_eq!(send_with(StatusCode::CREATED, SENT).await, Ok(()));
        for code in ["100", "102"] {
            let body = SENT.replace("101", code).leak();
            assert_eq!(send_with(StatusCode::CREATED, body).await, Ok(()));
        }
        assert_eq!(
            send_with(StatusCode::CREATED, INVALID_NUMBER).await,
            Err(SendError::NotDelivered { status_code: 403 })
        );
    }

    #[tokio::test]
    async fn an_unrecognisable_2xx_answer_is_not_sent() {
        for body in [
            "",
            "Sent",
            r#"{"SMSMessageData":{"Recipients":[]}}"#,
            r#"{"SMSMessageData":{"Recipients":[{"statusCode":101},{"statusCode":101}]}}"#,
        ] {
            assert_eq!(
                send_with(StatusCode::CREATED, body).await,
                Err(SendError::UnexpectedAnswer),
                "{body}"
            );
        }
    }

    #[tokio::test]
    async fn another_http_status_is_rejected_with_only_the_status() {
        assert_eq!(
            send_with(
                StatusCode::UNAUTHORIZED,
                "The supplied authentication is invalid"
            )
            .await,
            Err(SendError::Rejected { status: 401 })
        );
        assert_eq!(
            send_with(StatusCode::INTERNAL_SERVER_ERROR, "").await,
            Err(SendError::Rejected { status: 500 })
        );
    }

    #[tokio::test]
    async fn no_server_is_unreachable() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let url = format!("http://{addr}/version1/messaging");
        let client = AfricasTalking::at(&url, account("sandbox", None)).unwrap();
        assert_eq!(
            client.send(&phone(), "hi").await,
            Err(SendError::Unreachable)
        );
    }

    #[tokio::test]
    async fn a_server_that_hangs_up_may_have_sent_it() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                // Takes the request, then closes without a word.
                let (socket, _) = listener.accept().await.unwrap();
                socket.readable().await.unwrap();
                let _ = socket.try_read(&mut [0; 4096]);
            }
        });
        let url = format!("http://{addr}/version1/messaging");
        let client = AfricasTalking::at(&url, account("sandbox", None)).unwrap();
        assert_eq!(client.send(&phone(), "hi").await, Err(SendError::NoAnswer));
    }

    #[test]
    fn only_a_message_that_certainly_wasnt_sent_is_worth_sending_again() {
        for again in [
            SendError::Unreachable,
            SendError::Rejected { status: 429 },
            SendError::Rejected { status: 503 },
        ] {
            assert!(again.worth_sending_again(), "{again}");
        }
        for not in [
            SendError::NoAnswer,
            SendError::UnexpectedAnswer,
            SendError::Client,
            SendError::Rejected { status: 401 },
            SendError::Rejected { status: 500 },
            SendError::Rejected { status: 504 },
            SendError::NotDelivered { status_code: 403 },
        ] {
            assert!(!not.worth_sending_again(), "{not}");
        }
    }

    #[test]
    fn the_key_is_required_and_never_shown() {
        assert_eq!(ApiKey::new("").unwrap_err(), EmptyApiKey);
        assert_eq!(ApiKey::new("   ").unwrap_err(), EmptyApiKey);
        let account = Account {
            username: "sandbox".to_owned(),
            api_key: ApiKey::new(" secret-value ").unwrap(),
            sender_id: None,
        };
        assert!(!format!("{account:?}").contains("secret"));
        let client = AfricasTalking::new(account).unwrap();
        assert!(!format!("{client:?}").contains("secret"));
    }
}
