//! Sends sign-in codes, and alerts to managers, by SMS through Africa's Talking, sandbox or live
//! (owner, 18 Dec 2026).

use std::time::Duration;

use scanpay_shared::domain::auth::{OTP_VALID_FOR, OtpCode};
use scanpay_sms::{AfricasTalking, SendError};
use scanpay_types::PhoneE164;
use tracing::{info, warn};

use crate::sign_in::{CodeNotSent, CodeSender, MovedNumber, SendFuture};

pub struct SmsCodeSender(pub AfricasTalking);

/// The text of a sign-in SMS (wording Proposed; owned by 03).
fn message(code: &OtpCode) -> String {
    format!(
        "{} is your Scanpay sign-in code. It expires in {} minutes. Never share it.",
        code.as_str(),
        OTP_VALID_FOR.as_secs() / 60
    )
}

/// What a manager is texted when a till can't close (wording Proposed; owned
/// by 03). No name, number, amount or shop: a phone may be read by others.
const REVIEW_ALERT: &str = "Scanpay: a till can't close until an offline sale is checked. \
     Open Scanpay, or go to the till, to accept or reject it.";

/// What a moved account's two numbers are texted (slice S; wording
/// approved by Mwapsam 2 Jan 2027; owned by 03). Neither names the other number, the person or the business.
const MOVED_FROM: &str = "Scanpay: this number no longer signs in to its Scanpay account. \
     If you didn't ask for this, contact Scanpay now.";
const MOVED_TO: &str = "Scanpay: your account now uses this number. Sign in with it, then set \
     your PIN again. If you didn't ask for this, contact Scanpay now.";

/// What the other Owners of a moved person's businesses are texted (wording
/// approved by Mwapsam 2 Jan 2027; owned by 03). It names neither the person nor the business.
const MOVED_IN_BUSINESS: &str = "Scanpay: we changed the sign-in number of someone in a \
     business you own. If you didn't expect this, contact Scanpay now.";

/// How long after each failed try a moved number's text is sent again
/// (Proposed): three tries in about a minute.
const SECURITY_TEXT_WAITS: [Duration; 2] = [Duration::from_secs(10), Duration::from_secs(45)];

impl CodeSender for SmsCodeSender {
    fn send<'a>(&'a self, phone: &'a PhoneE164, code: &'a OtpCode) -> SendFuture<'a> {
        Box::pin(async move {
            self.0.send(phone, &message(code)).await.map_err(|err| {
                // The kind and HTTP status only: never the phone, code or key.
                warn!(provider = "africas_talking", error = %err, "sign-in code not sent");
                CodeNotSent
            })
        })
    }

    fn alert<'a>(&'a self, phone: &'a PhoneE164) -> SendFuture<'a> {
        Box::pin(async move {
            self.0.send(phone, REVIEW_ALERT).await.map_err(|err| {
                warn!(provider = "africas_talking", error = %err, "review alert not sent");
                CodeNotSent
            })
        })
    }

    fn number_moved<'a>(&'a self, phone: &'a PhoneE164, which: MovedNumber) -> SendFuture<'a> {
        let text = match which {
            MovedNumber::Old => MOVED_FROM,
            MovedNumber::New => MOVED_TO,
            MovedNumber::CoOwner => MOVED_IN_BUSINESS,
        };
        Box::pin(async move {
            match send_security_text(&self.0, phone, text, &SECURITY_TEXT_WAITS).await {
                Ok(tries) => {
                    info!(provider = "africas_talking", tries, "moved number told");
                    Ok(())
                }
                Err(err) => {
                    warn!(provider = "africas_talking", error = %err, "moved number not told");
                    Err(CodeNotSent)
                }
            }
        })
    }
}

/// Sends `text`, and again after each of `waits` while it certainly wasn't
/// sent and may be next time: never once it was, or may have been, sent.
/// Answers how many tries it took, or why it wasn't sent.
async fn send_security_text(
    client: &AfricasTalking,
    phone: &PhoneE164,
    text: &str,
    waits: &[Duration],
) -> Result<usize, SendError> {
    let mut tries = 1;
    for wait in waits {
        match client.send(phone, text).await {
            Err(err) if err.worth_sending_again() => {}
            sent => return sent.map(|()| tries),
        }
        tokio::time::sleep(*wait).await;
        tries += 1;
    }
    client.send(phone, text).await.map(|()| tries)
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use axum::Router;
    use axum::http::StatusCode;
    use axum::routing::post;
    use scanpay_sms::{Account, ApiKey};
    use tokio::net::TcpListener;

    use super::*;

    /// Africa's Talking's answer for one sent message (sandbox, 18 Dec 2026).
    const SENT: &str =
        r#"{"SMSMessageData":{"Recipients":[{"status":"Success","statusCode":101}]}}"#;

    async fn fake(status: StatusCode) -> String {
        let app = Router::new().route(
            "/version1/messaging",
            post(move || async move { (status, SENT) }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}/version1/messaging")
    }

    fn sender(url: &str) -> SmsCodeSender {
        let account = Account {
            username: "sandbox".to_owned(),
            api_key: ApiKey::new("k").unwrap(),
            sender_id: None,
        };
        SmsCodeSender(AfricasTalking::at(url, account).unwrap())
    }

    #[test]
    fn the_message_carries_the_code_and_its_lifetime_only() {
        let code: OtpCode = "042917".parse().unwrap();
        assert_eq!(
            message(&code),
            "042917 is your Scanpay sign-in code. It expires in 5 minutes. Never share it."
        );
    }

    #[test]
    fn the_review_alert_is_one_plain_message() {
        assert!(REVIEW_ALERT.is_ascii() && REVIEW_ALERT.len() <= 160);
        assert!(!REVIEW_ALERT.contains(|c: char| c.is_ascii_digit()));
    }

    #[test]
    fn slice_s_the_moved_number_texts_are_one_plain_message_each() {
        for text in [MOVED_FROM, MOVED_TO, MOVED_IN_BUSINESS] {
            assert!(text.is_ascii() && text.len() <= 160, "{}", text.len());
            assert!(!text.contains(|c: char| c.is_ascii_digit()));
        }
    }

    /// Answers each request with the next status, the last one for good, and
    /// counts them.
    async fn answering(statuses: &'static [StatusCode]) -> (String, Arc<AtomicUsize>) {
        let asked = Arc::new(AtomicUsize::new(0));
        let count = asked.clone();
        let app = Router::new().route(
            "/version1/messaging",
            post(move || async move {
                let n = count.fetch_add(1, Ordering::SeqCst);
                (statuses[n.min(statuses.len() - 1)], SENT)
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{addr}/version1/messaging"), asked)
    }

    #[tokio::test]
    async fn slice_s_a_security_text_is_sent_again_only_until_it_is_sent() {
        const BUSY: StatusCode = StatusCode::SERVICE_UNAVAILABLE;
        const TAKEN: StatusCode = StatusCode::CREATED;
        let cases: [(&'static [StatusCode], usize, Result<usize, SendError>); 5] = [
            (&[TAKEN], 1, Ok(1)),
            (&[BUSY, TAKEN], 2, Ok(2)),
            (&[BUSY], 3, Err(SendError::Rejected { status: 503 })),
            // It may have been sent, or never will be: not again.
            (
                &[StatusCode::BAD_GATEWAY],
                1,
                Err(SendError::Rejected { status: 502 }),
            ),
            (
                &[StatusCode::UNAUTHORIZED],
                1,
                Err(SendError::Rejected { status: 401 }),
            ),
        ];
        let phone = PhoneE164::parse("+260971234567").unwrap();
        for (statuses, tries, expected) in cases {
            let (url, asked) = answering(statuses).await;
            let waits = [Duration::ZERO; 2];
            let sent = send_security_text(&sender(&url).0, &phone, "hi", &waits).await;
            assert_eq!(sent, expected, "{statuses:?}");
            assert_eq!(asked.load(Ordering::SeqCst), tries, "{statuses:?}");
        }
    }

    #[tokio::test]
    async fn an_accepted_message_is_sent_and_a_rejected_one_is_not() {
        let phone = PhoneE164::parse("+260971234567").unwrap();
        let code: OtpCode = "042917".parse().unwrap();
        let ok = sender(&fake(StatusCode::CREATED).await);
        assert!(ok.send(&phone, &code).await.is_ok());
        assert!(ok.alert(&phone).await.is_ok());
        let refused = sender(&fake(StatusCode::UNAUTHORIZED).await);
        assert!(refused.send(&phone, &code).await.is_err());
        assert!(refused.alert(&phone).await.is_err());
    }
}
