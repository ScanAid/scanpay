# MTN: Ericsson Wallet Platform Open API document, notes (15 Dec 2026)

**Source:** Ericsson Wallet Platform Open API documentation, revision PA9 (2022). It is marked "Sensitivity: MTN Group – Internal".

**Evidence status:** a platform document, **not MTN Zambia's contract** or configuration. Nothing here is confirmed for MTN Zambia.

**Confidentiality:** because of its sensitivity marking, this note gives section-referenced summaries only.

**Relevance:** Phase 5 input. Cross-checked against the sandbox probe (`docs/findings/2026-12-14-momo-sandbox-probe.md`).

## What the document states

| Section | Summary |
| --- | --- |
| §3.3.3 | Requests are asynchronous: 202, then PENDING. **Callbacks are sent once with no retry**, so every pending item must be polled |
| — | A duplicate reference returns 409 |
| §5.1 | Errors come back as HTTP 500 with an error code in the body |
| §4.3, §5.4 | `/transfer`; errors include `NOT_ENOUGH_FUNDS`, `PAYER_LIMIT_REACHED` and `PAYEE_NOT_FOUND` |
| §4.4 | Account holder active check |
| §4.5 | Balance of the API user's own account |
| §4.7 | Basic user info, which could support a name match if enabled |
| §3.2.2.2 | One account per production API user |
| §3.2.3 | OAuth client credentials; the API key is shown once only |
| §4.14 | Refund exists, but its text is defective. Sandbox refunds failed (probe E16) |
| §4.8 | Delivery notification, up to 140 characters |
| §6.4 | Sandbox test numbers (the probe observed different outcomes; see E08) |

## Evidence boundary: what it does **not** establish

- MTN Zambia's behaviour and configuration
- rate limits
- how long PENDING can last
- the lag before a GET sees a result
- what `financialTransactionId` means
- statement formats
- the ZMW amount format
- whether a submit that got a 5xx was created
- whether one API user can both collect and transfer
