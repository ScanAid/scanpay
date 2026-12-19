//! Sends sign-in codes by SMS through Africa's Talking, sandbox or live
//! (owner, 18 Dec 2026).

use scanpay_shared::domain::auth::{OTP_VALID_FOR, OtpCode};
use scanpay_sms::AfricasTalking;
use scanpay_types::PhoneE164;
use tracing::warn;

use crate::sign_in::{CodeNotSent, CodeSender, SendFuture};

pub struct SmsCodeSender(pub AfricasTalking);

/// The text of a sign-in SMS (wording Proposed; owned by 03).
fn message(code: &OtpCode) -> String {
    format!(
        "{} is your Scanpay sign-in code. It expires in {} minutes. Never share it.",
        code.as_str(),
        OTP_VALID_FOR.as_secs() / 60
    )
}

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
}

#[cfg(test)]
mod tests {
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

    #[tokio::test]
    async fn an_accepted_message_is_sent_and_a_rejected_one_is_not() {
        let phone = PhoneE164::parse("+260971234567").unwrap();
        let code: OtpCode = "042917".parse().unwrap();
        let ok = sender(&fake(StatusCode::CREATED).await);
        assert!(ok.send(&phone, &code).await.is_ok());
        let refused = sender(&fake(StatusCode::UNAUTHORIZED).await);
        assert!(refused.send(&phone, &code).await.is_err());
    }
}
