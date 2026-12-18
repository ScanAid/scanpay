# sms

SMS delivery through Africa's Talking, sandbox or live (owner, 18 Dec 2026). The API uses it for sign-in codes when `AFRICAS_TALKING_API_KEY` and `AFRICAS_TALKING_USERNAME` are set.

- **Sandbox or live is the username**, as in Africa's Talking's official SDKs: `sandbox` sends to `https://api.sandbox.africastalking.com` (messages reach only the simulator); any other username sends to `https://api.africastalking.com` as that live app (real, billed SMS). Going live is configuration only. The API's config refuses `sandbox` when `SCANPAY_ENV=production`.
- `AfricasTalking::new(account).send(phone, message)`: one form-encoded `POST` to `/version1/messaging` (headers `apiKey`, `Accept: application/json`, and `User-Agent: scanpay-sms/<version>`, without which Africa's Talking's gateway answers `403 Forbidden`, seen 18 Dec 2026; fields `username`, `to`, `message`, `bulkSMSMode=1`, and `from` when a sender ID is set), 10 s timeout (Proposed).
- **Sent means the recipient's `statusCode` is 100–102** (Processed, Sent, Queued). Checked against the sandbox on 18 Dec 2026: a sent message is HTTP 201 with `statusCode` 101, an invalid number is also HTTP 201 but with `statusCode` 403. So: non-2xx is `Rejected { status }` (401 is a wrong key); another recipient code is `NotDelivered { status_code }`; a 2xx body without exactly one recognisable recipient is `UnexpectedAnswer`; no answer is `Unreachable`.
- Source of the request shape: Africa's Talking's official Python and Node SDKs (the documentation site refuses automated reads) and the sandbox answers above. Only 101 has been observed; 100 (Processed) and 102 (Queued) are accepted as success but not yet confirmed against Africa's Talking's status-code list: confirm before going live.
- **Open before live use with real users:** the data-protection position on sending phone numbers to Africa's Talking (owner).

Infra crates talk to external services only. They hold no business rules and own no tables; only the backend holds provider credentials, which come from the secret store and are never logged (`ApiKey`'s `Debug` hides the value; errors carry only the kind, the HTTP status or the recipient code).
