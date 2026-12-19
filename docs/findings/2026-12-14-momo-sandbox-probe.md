# MTN MoMo sandbox probe — findings (14–15 Dec 2026)

> **Since 15 Dec 2026 this is Phase 5 input.** Scanpay is now built POS-first and provider-agnostic; these findings don't shape Phases 1–4. Related: [MTN Open API notes](../providers/mtn-momo/2026-12-15-open-api-doc-notes.md), [MTN contract template terms](../providers/mtn-momo/2026-12-15-contract-template-terms.md), [payment settlement design notes](2026-12-15-payment-settlement-design-notes.md).

Observed by the throwaway probe in `spikes/momo-sandbox/` against `https://sandbox.momodeveloper.mtn.com` (the global MoMo developer sandbox, currency EUR), in five runs. Each run created its own throwaway sandbox API user. Runs 1 and 2 (14 Dec 2026) used the Python probe; run 2 had the fixes described in `spikes/README.md`. Runs 3 and 4 (15 Dec 2026) used the Rust conversion of run 2's probe, with the same experiments. Run 5 (15 Dec 2026) used the probe as corrected against the Ericsson Open API documentation (see that section below): it reads the API user back, sends payouts to `…470` with a `…460` and a wrong-host comparison, reads the balance before refunding, and adds E17. Raw reports: `spikes/momo-sandbox/report-2026-12-14-run1.json`, `…-run2.json`, `report-2026-12-15-run3.json`, `…-run4.json`, `…-run5.json`.

**Runs 3, 4 and 5 repeated run 2 exactly** for every collection experiment (E01–E10): same statuses, reasons and successful numbers. Only E11 and E13 differed, noted in their rows. Where the Run 2 column says something, runs 3–5 saw the same unless stated.

**These are sandbox observations, not MTN Zambia's contract.** They show how the sandbox API is shaped and where it is unreliable. Nothing here is confirmed. An adapter is built only from what MTN Zambia confirms in writing (05 §3, `docs/providers/README.md`). Experiment IDs (E00–E17) and the questionnaire IDs in brackets are the probe's; the questionnaire itself is held outside this repo.

## Observations

| # | Question [questionnaire] | Run 1 | Run 2 | What it shows |
| --- | --- | --- | --- | --- |
| E00/E01/E12 | Sandbox API user and tokens [A3, K1] | User and key created with the disbursement subscription key; collection and disbursement tokens issued from an empty POST body, `expires_in` 3600 s | Same | Token lifetime in the sandbox is 1 h. The production lifetime and refresh rules still need confirming. Run 5 read the API user back (Ericsson §3.2.2.1.3): stored `providerCallbackHost` `example.com`, `targetEnvironment` `sandbox`, as sent. |
| E02 | Request to pay, "normal" numbers [C1, C2, D1] | `46733123460`: POST 202, then FAILED `INVALID_CURRENCY` | `46733123460` twice: both FAILED `INVALID_CURRENCY`. `46733123470` and `46733123499`: SUCCESSFUL | EUR is accepted. The failure belongs to the number `…460`, not to the currency. The docs' "any other number succeeds" does not hold for every number. A sandbox number can produce a misleading reason code. |
| E03 | Same reference re-sent, same body [B2] | 409 `RESOURCE_ALREADY_EXIST` | Same | The reference is unique on the provider side. |
| E04 | Same reference re-sent, different amount [B2] | 409; original unchanged | 409; original still amount 5, still FAILED | A duplicate never replaces the original. A 409 says nothing about the original's outcome, so it must still be queried. |
| E05 | GET a reference never sent [C3] | 404 `RESOURCE_NOT_FOUND` | Same | — |
| E06 | Reference reused after a validation failure [B2, B4] | Invalid POST → **500** `INVALID_CURRENCY`; GET → 404; reusing the reference → 202 | Same | The sandbox reports a validation error as a 5xx, and the rejected request does not hold its reference. From the status code alone, a 500 cannot be told apart from a server fault. |
| E07 | Amount as a JSON number (`5.5`) instead of a string [D1] | Not followed to an outcome | Accepted; CREATED, then SUCCESSFUL. Read back as the string `"5.5"` | The sandbox accepts a fractional amount sent as a number and echoes it back as a string. |
| E08 | Documented test numbers [D1, D2, D3] | See below | See below | Outcomes did not match the documented meanings; see the next table. |
| E09 | Re-read every reference at the end (≈1–2 min later) [D2] | No final status changed | No final status changed; `46733123453` still PENDING | A final status stayed final within the run. Nothing longer was tested. |
| E10 | 15 status reads in ~4 s [C4] | All 200; no rate-limit headers | Same | Says nothing about production limits. |
| E11 | Collection token on a disbursement endpoint [K1] | **200**, balance `0` EUR | **404** `RESOURCE_NOT_FOUND`. Run 3: **500** `NOT_ALLOWED` ("Authorization failed. Insufficient permissions."). Run 4: **500** `NOT_ALLOWED_TARGET_ENVIRONMENT`. Run 5: **503** `SERVICE_UNAVAILABLE` | Five runs, five answers. Runs 3 and 4 refused the collection token outright; Ericsson §5.1 documents the refusal as 500 `NOT_ALLOWED`. The sandbox doesn't settle whether tokens are tied to one product. An authorization refusal came back as a 5xx. |
| E13 | Disbursement balance [F4] | 200, `1000` EUR | **503** `SERVICE_UNAVAILABLE`. Run 3: **500** `NOT_ALLOWED_TARGET_ENVIRONMENT` ("Access to target environment is forbidden."), with the disbursement token, while transfers and refunds sent with the same token and `X-Target-Environment: sandbox` were accepted (202) in the same run. Run 4: 200, `0` EUR. Run 5: **500** `NOT_ALLOWED_TARGET_ENVIRONMENT` again, and a second read just before the refunds **500** `INTERNAL_PROCESSING_ERROR`, while two transfers with the same token succeeded | The balance read is unreliable in the sandbox and cannot be used to explain other results. Each error was a 5xx: a transient fault in run 2, a permission refusal in run 3. The balance itself went from 1000 to 0 between runs. |
| E14 | Transfer to a normal number [F2, B5] | FAILED `INVALID_CALLBACK_URL_HOST` (no callback header) | FAILED `INVALID_CALLBACK_URL_HOST`, both without a callback header and with one on the registered host. Runs 3 and 4 the same. All runs 1–4 sent to `…460` | **Resolved in run 5: the number caused it, not the callback.** To `…470`: SUCCESSFUL in about 2.2 s both without a callback and with one on the registered host, with a `financialTransactionId`. To `…460`, no callback: FAILED `INVALID_CALLBACK_URL_HOST` again. So the sandbox gives `…460` a canned failure whose reason code is unrelated to the real cause (`INVALID_CURRENCY` on collections, `INVALID_CALLBACK_URL_HOST` on payouts). A genuinely wrong callback host (`example.org`) behaves as Ericsson §5.1 documents but at a different point: the **POST itself** is refused with 500 `INVALID_CALLBACK_URL_HOST` ("Callback URL does not match the configured value."), and GET then gives 404, so nothing was created. Duplicate transfer reference → 409 in every run. |
| E15 | Transfer to `46733123452` (documented: timeout) [F2, F3] | FAILED `EXPIRED` | Same | Same shape as the collection test number. |
| E16 | Partial refund (2 of 5) [G1, G2] | Not a real test: it pointed at a collection that had failed (500 `TRANSACTION_NOT_FOUND`) | Pointed at the SUCCESSFUL `46733123470` collection. `POST /disbursement/v1_0/refund` and `POST /disbursement/v2_0/refund` both → 202, then FAILED `INTERNAL_PROCESSING_ERROR`. Both readable at `GET /disbursement/v1_0/refund/{ref}` | Runs 4 and 5 the same. The refund endpoints exist and take a request, but no refund succeeded in the sandbox. `INTERNAL_PROCESSING_ERROR` is the code used "when there is no specific error mapping" (Ericsson §5.1), so the reason says nothing. Ericsson §4.14 says a refund pays out of the provider account; the disbursement balance was 0 in run 4, In run 5 the balance could not be read (500), but two 5 EUR transfers from the same account succeeded minutes earlier, so an empty account is an unlikely cause. Whether MTN Zambia supports refunds at all is still Open (CLAUDE.md, "MTN refund API support"). |
| E17 | Validate account holder (Ericsson §4.4) | — | — | Run 5: `…460` → 200 `{"result":true}`; `…470` → 200 `{"result":true}`; `…450` → **404** `RESOURCE_NOT_FOUND`. `…460` is an active account in the sandbox, so its failures are a canned outcome, not a missing account. The "failed" test number `…450` is unknown to the account-holder check, yet a request to pay to it is accepted (202) and only then fails: an accepted submit says nothing about whether the payer exists. |

### Documented test numbers (E08)

| Number | Documented (Ericsson §6.4) | Run 1 | Run 2 | Run 3 | Run 4 | Run 5 |
| --- | --- | --- | --- | --- | --- | --- |
| `46733123450` | failed | FAILED `INTERNAL_PROCESSING_ERROR` | Same | Same | Same | Same |
| `46733123451` | rejected | FAILED `APPROVAL_REJECTED` | Same | Same | Same | Same |
| `46733123452` | timeout | FAILED `EXPIRED`, first read 1.4 s | Same | Same | Same | Same |
| `46733123453` | ongoing: pending, then success after ~30 s | PENDING, still PENDING ≈2 min later | PENDING, still PENDING ≈2 min later | Same | Same | Same |
| `46733123454` | pending | CREATED, then SUCCESSFUL by 10.5 s | CREATED, then first seen SUCCESSFUL at 61.6 s | CREATED, then first seen SUCCESSFUL at 60.5 s (and 61.9 s for E07's request to the same number) | First seen SUCCESSFUL at 63.3 s (61.8 s for E07) | First seen SUCCESSFUL at 61.8 s (62.9 s for E07) |

**Timing caveat.** In run 2 the probe polled ten references in turn at about 1.3 s per read. The first read of each therefore came 14–24 s after its POST. Run 2's times are upper bounds, not provider latency. Run 1 read most references within about 1.5 s. Run 3's requests took about 0.4 s each instead of 1.1–1.5 s (the Rust client reuses its connection; Python opened a new one per request), so its first reads came 4.5–7.4 s after the POST and its times are tighter upper bounds. `46733123454` went SUCCESSFUL by 10.5 s in run 1 and only after about 55–63 s in runs 2–5. Sandbox timing is not a basis for any timeout.

**Fields.** `financialTransactionId` appeared only once a collection or transfer was SUCCESSFUL. While CREATED or PENDING, or on FAILED, it was absent.

## What the Ericsson Open API documentation says

Source: "Ericsson Wallet Platform Open API Solution Documentation", rev PA9, 2022-01-14 (32 pages), supplied on 15 Dec 2026. It is marked "Sensitivity: MTN Group - Internal", so it is cited here, not copied into the repo. It is the generic Open API guide for every MTN market, **not** MTN Zambia's written contract, so it settles nothing for Zambia (CLAUDE.md). It explains several observations:

- **5xx for business errors is by design (§5.1).** `NOT_ALLOWED`, `NOT_ALLOWED_TARGET_ENVIRONMENT`, `INVALID_CALLBACK_URL_HOST`, `INVALID_CURRENCY` and `INTERNAL_PROCESSING_ERROR` are all documented as HTTP 500, and `SERVICE_UNAVAILABLE` as 503. Only 400, 401, 404 and 409 are 4xx. So E06, E11 and E13 behaved as documented, and the status class alone can never separate "refused" from "server fault". Run 5 added one more: a callback URL on the wrong host is refused at submit with 500 and nothing is created.
- **Callbacks are sent once, with no retry (§3.3.3, §4.1 step 9).** If the callback is missed, the partner uses GET. This is R1 exactly: a callback is a hint and GET decides. Callbacks are sent only when the request carries a callback URL.
- **Status values (§3.3.1).** A new resource "will get status PENDING", then SUCCESSFUL or FAILED. The sandbox also returns `CREATED` (`…454`), which the document does not mention.
- **Duplicate reference → duplication error (§3.3.1)**, matching E03/E04.
- **Test numbers (§6.4)**: as in the table above, with "any other number results in success". `…460` contradicts that, and `…453` never left PENDING.
- **Refund (§4.14)**: `POST /v1_0/refund` (deprecated) or `/v2_0/refund` with the payment reference and an amount, then `GET /refund/{referenceid}`. The amount field suggests partial refunds, and the money comes from the provider account. Refund was added in rev PA9 as part of "Shoprite APIs", so it may be a customer-specific feature, not a standard one. The document does not say which product (collection or disbursement) carries it.
- **Callback method differs by version (§4.12–4.14)**: v1_0 calls back with POST, v2_0 with PUT.
- **Production credentials (§3.2.2.2)**: the API user and key are created in the Partner Portal after go-live, with a callback host and a "Payment Server URL" (the callback URL); the key cannot be retrieved later, only regenerated. Tokens are reused until they expire and may be renewed before expiry (§3.2.3).
- **Validate account holder (§4.4)**: `GET /accountholder/{type}/{id}/active`, 200 if active, 404 if not found. Run 5 called it (E17); see that row.

## Consequences (Proposed, not yet carried into any document)

These are recommendations from the observations. Each needs the named document's owner to accept it.

1. **A 5xx at submission is an unknown outcome (R1).** E06 returned 500 for a request that was never created, E13 returned 503 on a read, and in runs 3 and 4 permission refusals (E11, E13) also came back as 500. Ericsson §5.1 documents these business errors as 500 on purpose, so the status class says little; the `code` field says more, but MTN Zambia has not confirmed its values. The adapter must treat a 5xx on submit as "uncertain": check by GET with the same reference, and never mark the payment failed. This belongs in the provider failure matrix (00 §4, F1–F15) and 05 §3.
2. **A 404 right after a submit is not proof of "never created".** The sandbox showed no visibility lag, but two runs are too few to rely on. Until MTN confirms how soon a request becomes readable, "404 after a 5xx or a timeout" stays uncertain for a bounded window and is queried again. 05 §3 and F-matrix.
3. **Never resubmit with the same reference to find out what happened (R2).** A 409 confirms the reference exists and nothing else (E03, E04). The adapter's retry path is GET only. This matches 05 §3 as written.
4. **The simulated provider must not copy MTN's test-number table.** Model the outcomes observed here instead, including a request that stays PENDING indefinitely (`46733123453`) and outcomes whose timing varies widely. Those are exactly the R1 cases G0 has to prove.
5. **Amounts go out as decimal strings built from minor units.** E07 shows the sandbox accepts a JSON number, but Scanpay never uses floating point. The adapter formats `Money` as a string. Which decimal places ZMW allows is a question for MTN.
6. **Settle only on a provider-reported SUCCESSFUL, and record `financialTransactionId` as evidence.** It is the only field that distinguishes a completed transaction in these runs. Whether it is unique and appears on statements is a question for MTN (C3).
7. **A provider reason code is a hint, not a diagnosis.** The sandbox's `…460` fails collections with `INVALID_CURRENCY` and payouts with `INVALID_CALLBACK_URL_HOST`, neither of which was the cause (E02, E14, E17). Store the code as evidence, map it to a small set of states conservatively, and never show it to a customer or operator as the reason without MTN Zambia confirming the code list.
8. **The callback URL must match the registered host before anything is sent.** A mismatched `X-Callback-Url` makes every submit fail with 500 (E14 run 5). Startup config should check that the configured callback URL's host equals the provider callback host registered with MTN, so a misconfiguration stops the service rather than failing every payment. 05 §3 and `crates/config`.
9. **Tokens are per product.** E11 accepted a collection token on a disbursement endpoint in run 1, returned 404 in run 2 and refused it in run 3. The adapter must request and cache one token per product.

## Questions for MTN Zambia (written answers needed)

- Can a request-to-pay or transfer submit return 5xx after the request was created? How soon is a new request readable by GET?
- Is a validation or authorization error always 4xx in production, or can it be 5xx as in the sandbox? Is the `code` field (`INVALID_CURRENCY`, `NOT_ALLOWED`, `NOT_ALLOWED_TARGET_ENVIRONMENT`, …) a stable, documented list?
- Rate limits for status queries and submits, and how they are signalled (status code, headers).
- Token lifetime, and whether a token is limited to one product.
- Callback authentication, and confirmation that callbacks are sent once with no retry (Ericsson §3.3.3). Is the callback host checked at submit in production too (E14: sandbox refuses a mismatched host with 500 and creates nothing), and can it be changed after go-live?
- Does MTN Zambia support refunds of collections through the API (Ericsson §4.14 lists it as a Shoprite addition)? Which product and version, partial or full, and what evidence does a refund produce?
- ZMW amount format: decimal places, minimum and maximum amounts.
- Is `financialTransactionId` unique, and does it appear on settlement statements?
- How long can a request stay PENDING, and does it ever leave PENDING without the payer acting? Can production return `CREATED`, which the documentation does not list?

## Not covered

- Callbacks: no callback receiver was set up, so delivery, retries and body format were not observed.
- Real MTN Zambia: everything above is the global sandbox, in EUR.
- Behaviour over longer periods (hours) and under load.

The spike stays active until these findings are carried into 05 §3, the F-matrix and the payments chunk draft. Then it is deleted (06 §2A).
