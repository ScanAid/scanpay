# Scanpay 02 — Application Flow

Oct 18, 2026 · @TCS · v1.3, 17 Dec 2026

## Purpose, actors and conventions

This document defines every Scanpay journey, step by step, including what happens when things go wrong; it is the behavioural contract between the PRD (01) and the schema (04) and APIs (05).

**Governed by 00.** States, transitions, evidence rules and recovery come from the 00 Product and Financial Integrity Contract; this document shows them as journeys and may not redefine them. Flows are written provider-neutrally: MTN Mobile Money is the first adapter (Phase 5, G4); Airtel Money, Zamtel Kwacha and cards use the same flows once their adapters pass their gates. Phase 5 payment flows are subject to the conditions of legal confirmation and provider approval (V6, V7; 00 GD-2 is to be updated by its owner). These are the journeys the new system must implement from scratch; no legacy behaviour is assumed (00 GD-3).

*Business summary.* A customer must always know where their money is. Every journey below ends in a definite state, and every uncertain state has an owner and a recovery path.

**Version 1.3 (17 Dec 2026): POS-first.**
- **Core journeys.** The POS journeys (§6) are the core of Phases 1–4. Each step names its API call and its possible answers. Screens are owned by the client repos, because this repo is the backend only.
- **Phase 5.** The payment journeys (§1, §1A and the provider refund) are kept unchanged as Phase 5 design.
- **Deferred.** Conversations (§1A, §3), status posts (§7) and the other deferred areas are kept unchanged.

**Version 1.2 (21 Oct 2026). Aligned with PRD 1.2, the approved UI and [Architecture Baseline 2.0](https://claude.ai/artifact/3TaqDBgNAXW9Y8P6cUW3xS). New journeys: payment requests from a conversation (§1A), team and approvals (§5), point of sale and refunds (§6), status posts (§7). Merchant onboarding now separates KYB approval from permission to collect. Status: draft for review; nothing here is built. 21 Oct 2026: consistency fix (§2 lead no longer implies KYB approval enables collection).

### State and label alignment (Open)

This document keeps the state names defined in 00, which governs. Baseline 2.0 and the approved UI use different names for some of the same states, and the word "reversal" currently has three meanings. Until the product owner decides (C1, C5, C6, plus the new item N13 below), read them as follows:

| 00 state (this document) | Baseline 2.0 state | UI label |
| --- | --- | --- |
| `rejected` (validation failed, no money moved) | refused at gate A; nothing created | "This business can't accept payments right now" or the limit message |
| `submitting`, `pending_customer` | `requested`, `processing` | Requested / Waiting for the customer |
| `uncertain` | `pending_confirmation` | Pending confirmation |
| `under_review` | `awaiting_resolution` | Awaiting resolution |
| `succeeded` | `completed` | Completed |
| `failed` | `failed` | Failed |
| (no 00 equivalent) | `voided`: closed before any provider attempt | Voided |

| Word | 00 meaning | Approved UI meaning | Baseline 2.0 meaning |
| --- | --- | --- | --- |
| Refund | Money returned to the customer through a provider | (the UI calls this a reversal) | Same as 00 |
| Reversal | Internal ledger correction, no money moves (00 §2.7) | Money the business asks MTN to send back | Money the provider pulls back and reports |

**N13 (new, Open): one vocabulary.** Product owner, with finance. Recommended: refund as in 00; *provider reversal* for money the provider pulls back; *ledger correction* for 00's internal reversal; then 00, 02, 03, 04 and Baseline 2.0 are amended together.

### Actors

| Actor | Role in flows |
| --- | --- |
| Customer | Pays, views receipts and history, saves contacts, messages businesses |
| Merchant owner | Onboards, completes KYC, receives payments, issues invoices, manages staff |
| Merchant staff | Acts within assigned permissions |
| Ops / support agent | Reviews KYC, investigates payments, resolves disputes |
| Scanpay backend | Validates, records state, posts ledger entries, emits events |
| Payment providers (MTN first; Airtel, Zamtel, card acquirer later) | Executes collections and disbursements; sends callbacks; answers status enquiries |
| Background workers | Reconciliation, status polling, notification delivery, expiry |

### Conventions

- States are written in `snake_case` and match the enums in 04.
- Each flow lists its PRD requirement IDs (01 §3).
- **Uncertain** means Scanpay does not yet know the provider outcome. Uncertain is never shown or treated as failed.
- Every client write carries an idempotency key; replays return the original result (05 §2).
- Assumptions about MTN behaviour are marked and must be checked against current MTN API documentation.

## 1. Customer pays a merchant (PAY-01 to PAY-17): Phase 5

A payment moves through eight states; only a verified MTN outcome can make it `succeeded` or `failed`, and every timeout lands in `uncertain`, never `failed`.

### Happy path

1. Customer opens Scanpay and scans the merchant QR code (PAY-01).
2. Backend resolves the QR to a business and checks that it is currently eligible to collect, that no restriction blocks it, and that the amount is within its limits (PAY-22). KYB approval alone is not enough.
3. App shows the verified business name, logo and verification badge; the customer confirms the recipient (PAY-02).
4. Customer enters or confirms the amount and sees any fee and total (PAY-03).
5. Customer confirms; the app sends the request with a client-generated idempotency key. Payment is `created` (PAY-10).
6. Backend validates limits, amount, authorization and sandbox eligibility (PAY-11, REG-02). Invalid → `rejected` with a reason; no money moves.
7. Backend persists the provider reference, then calls the provider (MTN request-to-pay, the first provider); payment is `submitting`. On provider acknowledgement it becomes `pending_customer`.
8. Customer approves in the provider's own prompt (MTN PIN prompt for the first provider; Airtel, Zamtel and card authentication defined per adapter). Credentials are entered with the provider, never in Scanpay.
9. The provider sends a callback. Backend stores it, then confirms the outcome by status query with the same reference and records the evidence (T3, 00 §3) (PAY-12). The callback alone never moves money (00 §2.3).
10. From recorded evidence, in one database transaction (T4): payment → `succeeded`, balanced ledger entries posted, outbox event written (PAY-14).
11. Customer sees success and a receipt; merchant receives a notification (PAY-06, NOT-01).

&#91;embedded content: payment collection state machine · 8 states\]

Read left to right for the normal route; everything that drops into `uncertain` is resolved by status enquiry or, failing that, by an operations review.

### Failure and recovery

| Situation | Resulting state | What the customer sees | Recovery |
| --- | --- | --- | --- |
| Merchant inactive or unverified | `rejected` | “This business can’t accept payments right now” | None needed; no money moved |
| Amount over limit | `rejected` | Limit message and the allowed maximum | Customer adjusts amount |
| Network drop before request reaches Scanpay | none created | Retry prompt | Retry with the same idempotency key |
| Customer taps Pay twice | single payment | One payment in progress | Idempotency key returns the first result |
| MTN call times out | `uncertain` | “We’re confirming your payment” | Status enquiry job; never auto-fail |
| Customer declines or ignores MTN prompt | `failed` once MTN verifies | “Payment not completed” | Customer may start a new payment |
| No callback by deadline | `uncertain` | “We’re confirming your payment” | Status enquiry with backoff |
| Duplicate callback | unchanged | Nothing new | Ignored after first verified transition |
| Callback fails authentication | unchanged | Nothing new | Logged as security event; enquiry decides |
| Enquiry attempts exhausted | `under_review` | “Under review — we’ll update you” with case reference | Ops case opened (§4) |
| Customer reports missing payment | dispute case linked | Case reference and expected response time | Ops investigation (§4) |

Each row is an instance of the provider failure matrix in 00 §4 (F1–F15), which governs retry limits, stop rules and escalation owners.

Branches the table above does not show, all governed by 00 §4:

- **Worker crash after T1** (F13): the request may or may not have reached the provider. The payment becomes Confirming, and the provider's ambiguous-dispatch rule applies; a "not found" query never triggers a fresh request.
- **Provider accepted but the response was lost** (F2): resolved by query with the same reference.
- **Status query stale or unavailable** (F7): Confirming persists within stop rules, then under review.
- **Late success after an apparent failure** (F14): the payment stays as recorded, a case opens, and money is corrected only by refund or reversal with approval.
- **Duplicate provider reference** (F4/F14): treated as an integrity incident, never as a second payment.
- **Statement contradicts an earlier query** (F14): reconciliation case; no automatic change.

`failed` and `rejected` are used only when their evidence criteria in 00 §2.1 are met.

**Assumption (per provider):** each provider, starting with MTN, supports a status query by Scanpay's reference for collections, payouts and refunds, and documents its callback authentication; rows it cannot support get a documented compensating control, and its callback authentication method is documented. To be confirmed in 05 §3.

### 1A. Business requests payment from a conversation (PAY-20, PAY-21, CNV-01, CNV-02): deferred

This is the journey the first build slice proves end to end.

1. A business member with `payment.request` opens a customer conversation and taps Request payment, optionally from an issued invoice (for example SP-INV-2048: 850.00 total, 300.00 paid, 550.00 outstanding).
2. The app sends the amount, currency, customer, purpose and a client idempotency key. Backend checks the member's permission, the business's eligibility, restrictions and limits, and that no other request is open for that invoice; it reserves limit capacity in the same transaction. If any check fails, nothing is created and the member sees the reason (PayOff, PayLimit screens).
3. A payment card appears in the conversation for both sides, showing Requested.
4. The customer approves in MTN's prompt. The card moves to Completed only after the payment is verified (§1 steps 9–10); a receipt card follows, and the invoice balance updates.
5. If MTN does not answer, the card shows Pending confirmation, and the business sees "Don't request it again": Request payment is blocked for that invoice while the payment is unresolved.
6. If the business is paused, or becomes ineligible, after the request is created but before it reaches MTN, the request is voided; nothing was sent, so no money can have moved.

| Situation | Card shows | What happens |
| --- | --- | --- |
| Member taps Request twice | One card | Same idempotency key returns the first request |
| Second request for the same invoice while one is open | Refused | "A payment request is already open for this invoice" |
| MTN times out | Pending confirmation | Status enquiry; never shown as failed |
| Inquiry attempts exhausted | Awaiting resolution | Payment operations case (§4) |
| Verified amount differs from requested (1,200.00 asked, 1,000.00 confirmed) | Completed, 1,000.00 | Receipt, invoice and ledger all use the verified amount |
| Late duplicate confirmation | Unchanged | Ignored; recorded |

### Separate lifecycles

A collection, its ledger posting, the merchant payout and any reversal each have their own state and records (04 §3):

- **Collection** — payment intent states above (00 §2.1); each provider interaction is a separate provider attempt (00 §2.2).
- **Posting** — committed only in T4, keyed once per effect; never edited (00 §2.4).
- **Payout** — `scheduled` → `reserved` → `submitting` → `pending_provider` → `paid` / `failed` / `uncertain` → `under_review`; never `paid` without verified evidence (00 §2.5).
- **Refund** — money returned to the customer through a provider; own key, reference, evidence and states; cumulative refunds never exceed the original (00 §2.6).
- **Reversal** — internal ledger correction with no provider money movement; proposed, approved by a second person, then posted (00 §2.7).

The original payment stays `succeeded`; its net position is derived from linked refunds and reversals.

### Resilience on the device

| Event | Behaviour |
| --- | --- |
| App killed or restarted mid-payment | App resumes from the stored payment ID and fetches current state; never re-submits |
| Connectivity lost after tapping Pay | Retry uses the same idempotency key; the screen shows Confirming, not an error |
| Duplicate submission | Same key returns the existing payment |
| Confirmation delayed | Confirming screen persists; push or poll updates it; history shows the item pinned as unconfirmed |
| Offline history | Cached items are labelled with last-updated time and never shown as live confirmation |

### Conditions from legal confirmation and provider approval (Phase 5; replaces the BoZ sandbox steps)

- Eligibility check for pilot users and merchants before onboarding completes.
- Required disclosures and consent captured and recorded before first payment.
- Transaction and volume limits enforced at validation (`rejected` with a clear reason).
- Complaints and escalation path available from every payment detail and receipt.
- Exact wording and limits are inserted only once the V6 and V7 conditions are confirmed.

## 2. Onboarding, authentication and business KYC (USR, KYC)

Customers can pay within minutes of sign-up; merchants can receive payments only after KYB approval **and** a separate eligibility decision approved by a second staff member (KYC-05, ELG-01).

### Customer registration and sign-in

1. Customer enters their mobile number; Scanpay sends a one-time code (USR-01). Sign-up is closed (27 Dec 2026): a code goes only to a known, invited or registered number; see "Signing in on one's own phone" below.
2. Customer verifies the code, sets a name and creates an app passcode or enables device biometrics.
3. Device is registered; a session is issued (USR-02).
4. Later sign-ins use passcode or biometrics on a registered device; a new device requires a one-time code and notifies the old device (USR-04).
5. Sensitive actions (changing number, adding a payout account, approving large payments) require step-up verification (USR-06).

**Open decision:** exact factors, code channel (SMS vs WhatsApp) and lockout rules (05 §4).

| Failure | Behaviour |
| --- | --- |
| Code not received | Resend after cooldown; alternative channel if configured |
| Too many wrong codes or passcodes | Temporary lockout; security notification |
| Lost phone | Recovery via verified number + support check; all sessions revoked |
| Session stolen or suspicious | User or ops revokes sessions; re-authentication required |

### Merchant onboarding and KYC

> **Business creation changed 27 Dec 2026 (Mwapsam):** ScanPay registers every business; nobody chooses "Create a business" themselves. See §2A. Step 1 below now describes what ScanPay staff do; KYB (steps 2–7) is still Phase 5.

1. Owner registers as a customer (everyone registers fresh; no accounts carry over from the old system), then chooses “Create a business”. Business is created in `draft` (KYC-01).
2. Owner enters business details, representative details and the settlement account money is paid out to, with its name-match result. Whether Scanpay pays out at all depends on DEC-18, so this item is provisional.
3. Owner uploads required documents; files are stored encrypted with restricted access (KYC-02).
4. Owner submits → `submitted`. A compliance reviewer picks it up → `in_review`. Each document is a separate submission; a resubmitted document is added, and the earlier one stays on record.
5. Reviewer decides: `approved`, `rejected` (with reason) or `more_info_needed` (with a specific request) (KYC-04). The owner may withdraw a draft or a case waiting for more information. A decided case never reopens; a later review opens a new case.
6. KYB approval does not switch payments on. A compliance staff member then records the business as eligible to collect, and a second staff member approves it; only then is a QR code issued and collection enabled, within the business's limits (KYC-05, ELG-01). Collecting during review is off by default (DEC-34 Open).
7. Material changes (owner, payout destination, legal name) require owner step-up verification, return the business to review, and need independent approval by an ops reviewer who did not raise the change; payouts to a new destination are held until approved (KYC-06).

**Assumption:** the required document list and tiered limits come from Zambian requirements and MTN merchant terms; to be confirmed before collection is enabled (Phase 5, before G4). Whether merchants on the cash-only POS pilot need KYB first is not decided (V26).

### Staff invitation

1. Owner invites a member by phone number and assigns one of five roles: Owner, Manager, Finance, Cashier or Viewer (DEC-31, decided 17 Dec 2026). A Manager may invite Cashiers and Viewers only. Inviting someone as Owner or Finance needs another Owner's approval and step-up (§5) while the organization has two or more active Owners; a sole Owner invites alone, with step-up (01 TEAM-05, decided 19 Dec 2026). With two or more Owners the invitation is sent only once another Owner approves it.
2. The invitee receives an SMS link, signs in or registers, and accepts. Acceptance works only if their verified phone number is the invited one; a forwarded link fails. Invitations expire (proposed 7 days, N6 Open); resending cancels the old link.
3. Staff see only the business data and actions their role allows (USR-03, USR-05). Removing staff revokes access immediately.

### 2A. Android POS journeys (decided 26–27 Dec 2026; not built)

Decided by Mwapsam while aligning the Android POS design with the backend (`docs/decisions/2026-12-27-android-design-alignment.md`). Each journey names the slice that builds it. Until then the API behaves as the sections above and §6 describe.

**Business registration (slice R; step 1 and the owner's acceptance built 27 Dec 2026, slice R1).**
1. A ScanPay staff member holding `register_business` records the business name, product, owner's phone and TPIN (`POST /v1/organizations`, staff only; anyone else `not_permitted`). This creates the organization, its default branch `B01` (named "Main branch"; the Owner renames it with `PATCH /v1/branches/{id}`) and a founding claim for the owner's phone, valid 30 days. Audited with the staff member, who never becomes a member. The first branch's address and phone wait for slice 2d.
2. The owner signs in with that phone, sees the registered details (`GET /v1/me/founding-claims`) and accepts (`POST /v1/founding-claims/{id}/accept`); moments later the worker makes them the founding Owner, and `POST /v1/sessions/organization` succeeds. An unknown, someone else's, cancelled, expired or already accepted claim gets one answer, `claim_not_found`.
   On any later sign-in, `GET /v1/me/organizations` lists the organizations the person belongs to, with their role, and the client selects one (`POST /v1/sessions/organization`). A suspended membership or organization is listed with its status, and selecting it is refused (built 29 Dec 2026; its migrations await approval).
3. Before the claim is accepted, staff may correct the details, which cancels the open claim and reissues it to the same phone (`PATCH /v1/organizations/{id}/registration`), or cancel the claim with a reason (`POST /v1/founding-claims/{id}/cancel`) and issue a new one (`POST /v1/organizations/{id}/founding-claims`), also after one expires (built 27 Dec 2026, slice R2). Only one claim is open at a time (`claim_pending`); once the owner accepts, the registration is final (`already_founded`). A cancelled, replaced or unknown claim gets one answer for the owner.

**Signing in on one's own phone (slice 1a, built test first 27 Dec 2026).**
1. The person enters their number (`POST /v1/auth/otp`). Every number gets the same answer, with the same timing: "If this number is registered or invited, a code is on its way. No code? Ask your owner for an invite, or contact ScanPay." An SMS goes only to a known user, or a number holding a pending invitation, staff invitation or founding claim. A failed send isn't reported: no code means asking again after a minute.
2. They enter the code (`POST /v1/auth/otp/verify`). A new person whose code is right but who gave no name is asked for it (`display_name_required`); the code stays valid, and they send it again with the name. A number nobody invited never becomes a user (`otp_invalid`).
3. **Owner's first sign-in:** the owner sees the registered details and an "accept by" date, accepts the business (or contacts ScanPay if something is wrong), chooses a 4-digit PIN, then connects the first till.

**Connecting a till (slice 2b; built test first 27 Dec 2026).**
1. A Manager or Owner makes a code for a branch. It shows the branch's connect reference (5 characters) and 6 digits, works once and lasts 10 minutes.
2. On the new device the person types both. The device can check them first and shows the business and branch to confirm. Then the device enrolls with a name and a kind: countertop, handheld or phone.
3. **Failures:** a wrong or unknown code gets one answer. After 5 wrong tries the branch's codes are cancelled and new ones pause for 15 minutes; the Owner can change the connect reference to end the pause. A client address that gets 30 wrong in 15 minutes waits out the 15 minutes (`rate_limited`).

**Cashier sign-in with a PIN (slice 1; built test first 27 Dec 2026).**
0. **Setting a PIN:** the person signs in on their own phone with an SMS code and, within 15 minutes, sets a 4-digit PIN (`POST /v1/me/pin`). An easy one (0000, 1234, 9876 and the like) is refused. One PIN works at every business where they can sell.
1. The till asks for a challenge with no one signed in and signs it with its own key. It shows who can sell there: every Owner, Manager and Cashier of the business, those whose home branch is this one first (`POST /v1/devices/{id}/sign-in-list`), each marked if they have no PIN yet or it's locked. The member picks their name and enters their PIN; a cashier session starts on that device (`POST /v1/cashier-sessions/pin`). Sign-in needs a connection.
2. **Failures:** a wrong PIN, or someone who can't sell here, gets one answer ("that PIN isn't right"). A wrong PIN counts against the member and the terminal. After 5 in a row, only that member's PIN is locked; they set it again after signing in fully on their phone, or a Manager or Owner unlocks it at the till with their own PIN, with nobody needing to be signed in there (built 27 Dec 2026, slice 2 part 3). Managers unlock Cashiers and other Managers; only an Owner unlocks an Owner; nobody unlocks their own PIN, so a sole Owner sets a new PIN on their phone. Ten wrong PINs at one till within 15 minutes pause PIN sign-in there for 15 minutes; full sign-in on a phone still works. No PIN yet: the member sets one on their phone first.

**Approving at the till (slice 2; approvals and returns built test first 27 Dec 2026).**
1. A refund, cash difference, held sale or PIN unlock is approved by a Manager or Owner entering their PIN on the till where a cashier is signed in. The till sends the PIN with that one action, so it authorizes only that action; the PIN is checked and counted on the till as at sign-in. Built: the till finds the pending request for its till session or a refund it asked for (`GET /v1/approvals?subject_id=`) the manager sees it, with a cash difference's amount, with their PIN (`/v1/approvals/{id}/view`, 1 Jan 2027: the cashier's own view leaves that amount out), then approves or rejects it with their PIN (`/approve`, `/reject`), and a return is authorized with the manager's PIN (`POST /v1/returns`). PIN unlock is built (`POST /v1/devices/{id}/pin-unlock`) and, unlike the others, needs no cashier signed in at the till. Held sales are not built yet.
2. The person who asked never approves their own request. A sole Owner's own refund waits for another Manager or Owner (R7, APR-05). Cash differences and cash movements follow the cash-only N1 rule.

**Selling with no stock left (slice 4).** The cashier may sell anyway. The sale completes, and the product's count is flagged for a manager to check. This works offline too.

**Cash in and out partway through a shift (slice 5).** Cash to the safe, paying someone from the drawer, or adding change is recorded straight away with a reason. Each needs approval before the till session closes. Expected cash adds a top-up and subtracts the others.

**A till disconnected mid-shift (slice 2c).** After an Owner or Manager disconnects the device, they count and close its open till session from another till with their PIN, or from their own phone. Its pending approvals can be decided the same ways. A sole Owner with a difference steps up twice: once to close, once to approve. A sale, order, bill or ticket sale left open there still blocks the close: they void or cancel each first, the same ways (decided by Mwapsam 2 Jan 2027). Built 2 Jan 2027.

**Held offline sales at cash-up (slice 2f).**
1. Before cash-up the app uploads every unsent sale. A till session can't close while an offline sale of the cashier who opened it is held and could still go on it (`held_sales_remain`; decided by Mwapsam 1 Jan 2027, built 2 Jan 2027, Retail and Transit). Another cashier's held sale, or one whose maker isn't clear, never stops the close, and no held sale stops a recount. The first time this happens in a till session, each Owner and each Manager with `sync.review` gets one SMS, sent after the answer (built 2 Jan 2027).
2. A Manager or Owner decides each held sale with a step-up: at the till with their PIN, or from their phone. The member who made the sale never decides it; a Manager's own sale needs an Owner, except an Owner working alone (flagged). Another Manager can't get around that by naming a cashier: the Owner is needed when a Manager is the one named, the one presumed, or, when nobody is presumed, any of those who may have made it (review of PR 35, 2 Jan 2027).
   Its cash goes only on a till session opened by the cashier who made it (built 1 Jan 2027, Retail and Transit): until they open the till it stays held (`session_not_makers`). Who made a held sale is never taken from who uploaded it or from the device's clock alone: each held sale lists who may have (`possible_maker_user_ids`: the uploader, and whoever had the till open then, give or take 10 minutes), and when there are several the reviewer names one. Since 2 Jan 2027 the app can name the till session the sale was made in (`till_session_id`, kept with the sale from the start, never filled in at upload): its opener made the sale, unless the reviewer names another. A session that isn't this till's, or that the sale's time is more than 10 minutes outside, holds the sale as `made_by_unverified`, and it is nobody's until the reviewer names someone (`made_by_user_id`, kept in the audit; `maker_unclear`, `not_a_possible_maker`). Nobody who may have made it decides whose it is (`self_review`), and they reject it or call it a duplicate only when no other Owner or Manager could review it, marked in the audit. A sale made before its till moved to another branch is accepted only with the till back in that branch (`till_in_another_branch`), or rejected.
3. A rejected sale needs a reason. Its cash shows as over at cash-up, and every rejected sale is named at cash-up and in reports, even when the drawer matches.

**ScanPay staff actions on Owners (slice S; built 2 Jan 2027).** Staff who belong to the business, in any role and even while suspended, may neither ask, approve nor turn down a request; who asked may still withdraw. When a moved number's person belongs to other businesses too, the other active Owners of each get one SMS, which names neither the person nor the business (both decided by Mwapsam 2 Jan 2027 and built that day; the SMS wording approved by Mwapsam that day). Staff find the business by its exact TPIN or the number an active Owner signs in with; every lookup is audited. With exactly two active Owners, ScanPay staff may suspend or remove one. For a sole Owner who has lost their number, staff may move the account to a new number. Each needs an identity check (an ID document plus a call back to the number on record, or an in-person check) and a second staff member's approval. Never the last active Owner. For a number move, the old number's sessions and devices are revoked, and both numbers get an SMS.

## 3. Notifications, contacts, invoicing and messaging

These flows build on verified payments and identities; none of them can change a payment's state.

### Notifications (NOT-01 to NOT-05): deferred

1. A state change commits together with an outbox event in the same transaction.
2. A worker reads the outbox and creates notification jobs per recipient and channel.
3. Push is sent; lock-screen text is generic (“Payment received”), amounts and names appear only in-app (NOT-04).
4. Delivery result is recorded; failures retry with backoff, then fall back to in-app inbox.
5. The app always reads payment state from the API, never from the notification (NOT-03).

### Contacts (CON-01 to CON-04): deferred

1. After a successful payment, the customer may save the merchant as a contact.
2. Customer searches businesses by name, Scanpay ID or QR; results show verification badges (CON-03).
3. Customer–customer discovery by phone number is opt-in on both sides; no contact list is uploaded without explicit consent (CON-04).
4. Paying a saved contact still re-resolves and shows the verified identity before confirmation (PAY-02).

### Invoicing and payment requests (INV-01 to INV-06): deferred

1. Merchant creates an invoice in `draft`: customer, line items, taxes, due date (INV-01, INV-02).
2. Merchant issues it → `issued`; the customer gets a notification and an invoice card in their conversation. An issued invoice is never edited: a change is an adjustment, requested by any invoicing member and approved by an Owner (INV-06, DEC-25 Open).
3. Customer pays through the standard payment flow (§1). The payment carries the invoice ID.
4. Only a `succeeded` payment updates the invoice: `partially_paid` or `paid` (INV-04).
5. Past due date with a balance → the overdue flag is set; the state stays `issued` or `partially_paid`. Cancelling an issued invoice with nothing paid against it needs Owner approval.
6. Receipt and invoice PDF are available to both parties (INV-05).

A failed or uncertain payment never changes invoice status. ZRA Smart Invoice submission is not part of this flow until the separate ZRA workstream is approved (06 §3).

### Messaging and calling (MSG-01 to MSG-10): deferred

**Text and record cards** (first, when messaging resumes)

1. A conversation opens from a contact, a payment receipt or an invoice; only members can read it (MSG-06).
2. Messages are sent with a client ID so retries don't duplicate; states: `sending` → `sent` → `delivered` → `read` (MSG-07).
3. Payment requests and receipts can be shared into a conversation as structured cards; tapping one opens the real record.
4. Users can block or report; blocked users cannot message or call (MSG-09).

**Voice notes** (after text; deferred with calls)

1. User records; the app uploads the audio, then sends a message referencing it.
2. Upload failure keeps the note locally with a retry option; nothing is sent half-uploaded.

**Audio, video and conference calls** (after text; deferred, no gate assigned)

1. Caller starts a call; permissions are requested at that moment (MSG-10).
2. Callee devices ring via push; states: `inviting` → `ringing` → `accepted` / `declined` / `missed` → `ended` or `failed` (MSG-08).
3. Media flows peer-to-peer or via a relay server when needed (05 §5).
4. On network loss, the app attempts reconnection for a short window before ending the call.
5. Conferences add a participant list with join/leave events; the host can remove participants (MSG-05).

## 4. Operations, support and background processes

Every uncertain or disputed payment becomes an owned case with an audit trail; no one edits a balance directly.

### Background jobs

| Job | Trigger | What it does | Never does |
| --- | --- | --- | --- |
| Status enquiry | Payment in `uncertain` or `pending_customer` past deadline | Queries the provider by the same reference within stop rules (00 §4); records evidence; applies via T4 | Mark failed without MTN confirmation |
| Escalation | Enquiry attempts exhausted | Moves payment to `under_review`, opens ops case | Close the case |
| Reconciliation | Daily, plus on demand | Matches internal records to each enabled provider's statements; records breaks as cases with amount, provenance and owner | Auto-correct balances |
| Payout run | Per merchant settlement schedule (open decision) | Creates payouts from available merchant balances | Mark `paid` before MTN confirms |
| Notification delivery | Outbox event | Sends and retries notifications | Change financial state |
| Invoice ageing | Daily | Sets the overdue flag on past-due invoices | Touch payments |
| Session and code expiry | Scheduled | Expires codes, idle sessions, stale drafts | Delete financial records |

### Payment investigation

1. Case is opened by escalation, a customer report (PAY-08) or a reconciliation break.
2. Agent sees the payment timeline: requests, MTN references, callbacks, enquiries, postings, notifications.
3. Agent attaches provider evidence obtained by the system (query result or statement line). Agents cannot type in or upload evidence that the system treats as provider-verified.
4. Agent proposes a resolution: apply verified evidence, issue a refund, or post a reversal (00 §2.6–2.7).
5. A second authorized person approves any resolution that posts or reverses money (LED-07).
6. System applies the transition and postings in one transaction; customer and merchant are notified; case closes with a reason.

### Reconciliation breaks

| Break | Meaning | Handling |
| --- | --- | --- |
| MTN success, Scanpay not succeeded | Missed or rejected callback | Apply verified outcome via investigation |
| Scanpay succeeded, not in MTN statement | Possible timing difference or serious defect | Hold; re-check next cycle; escalate if persists |
| Amount mismatch | Defect or data issue | Freeze affected merchant payouts; incident |
| Duplicate MTN reference | Duplicate processing attempt | Incident; confirm a single posting exists |

### Administrative access

The operations console has its own sign-in. Phase 1 has one staff role, platform admin (DEC-31, decided 17 Dec 2026); payment operations, compliance, risk and support are decided with Phase 5; each final payment state, eligibility decision, restriction and limit change needs a second staff member. Every view of KYC documents and every financial action is audit-logged with actor, reason and time (PAY-17).

## 5. Team, approvals and business controls (TEAM: Phase 1; APR: Phase 2 minimum; ELG: Phase 5)

### Approval of a sensitive action

1. A member asks for an action that needs approval (for example a refund). The owning area records the request and sends it to approval; nothing changes yet.
2. Eligible approvers see it in Approvals on every device. The requester can see it in My requests and can withdraw it.
3. An approver who is not the requester, and not the person the action is about, approves or rejects, with step-up where the policy requires it.
4. On approval, the owning area rechecks everything (still permitted, nothing changed meanwhile, same details as approved, still within the time window) and only then acts. If a check fails, the action is refused and the requester is told why.
5. Approval never moves money: a refund shows "Approved · waiting for MTN" until MTN confirms.

| Situation | Outcome |
| --- | --- |
| Requester tries to approve their own request | Refused |
| No one other than the requester can approve (a business with one Owner) | Request can't be created (N1 Open) |
| Approval window passes | Expired; ask again |
| Approved but not acted on in time | Lapsed; ask again |
| Requester leaves the business | Waiting requests are withdrawn |

### Team changes

- **Invitation (built 19 Dec 2026; decided by Mwapsam: invite by phone, the invitee accepts).**
  1. An Owner, or a Manager for a Cashier or Viewer, invites a phone with a role: `POST /v1/invitations`. Refusals: `invalid_phone`, `invalid_role`, `invitation_pending` (one pending invitation per phone), `not_permitted`, `step_up_required` (an Owner or Finance invitation without the caller's step-up for this command and key), `role_change_pending` (one waits for this phone). With two or more active Owners an Owner or Finance invitation answers 202 `pending_approval` with a `request_id`, and the invitation is sent when another Owner approves it (TEAM-05).
  2. The invitee signs in by OTP with that phone and, with no organization selected, sees their invitations: `GET /v1/me/invitations`.
  3. They accept: `POST /v1/invitations/{id}/accept`. Only then is the membership active; they then select the organization (`POST /v1/sessions/organization`). Refusals: `invitation_not_found`, `invitation_not_pending`, `invitation_expired` (7 days, Proposed), `already_member`, `organization_inactive`.
  4. The inviter can withdraw a pending invitation: `POST /v1/invitations/{id}/revoke`.
- Role changes, suspension, reinstatement and removal: `POST /v1/members/{id}/role`, `/suspend`, `/reinstate`, `/remove` (built 19 Dec 2026), by an Owner, or a Manager for Cashier and Viewer members, never on one's own membership. With two or more active Owners, changing another Owner's role and any change to or from Finance needs an independent Owner's approval, never the requester's, with step-up by both; a sole Owner promotes to Owner or Finance alone, with step-up (01 TEAM-05, decided 19 Dec 2026). Step-up: `POST /v1/sessions/step-up/challenges` naming the command and its idempotency key, then `POST /v1/sessions/step-up` with the signed challenge, then the command with that key within 2 minutes (built 19 Dec 2026). With two or more active Owners the guarded change answers 202 `pending_approval` with a `request_id` (built 20 Dec 2026): `GET /v1/role-change-requests` lists those waiting (Owner); another Owner, neither the requester nor the member it changes, approves it through `POST /v1/approvals/{id}/approve` after stepping up for `decide_approval`, or rejects it; the worker rechecks and applies it, or ends it `lapsed` (`member_changed`, `requester_not_owner`, `invitation_pending`); the requester may withdraw it, `POST /v1/role-change-requests/{id}/withdraw`. **Open for seven days (built 2 Jan 2027; the number is the answer on the project manager's list, task 32; migration `20270104000013`, approved by Mwapsam 2 Jan 2027):** it then leaves the list, deciding it is refused `approval_expired`, and the change may be asked for again. Refusals: `step_up_required`, `role_change_pending`, `self_approval`, `approval_expired`, `request_not_found`, `request_not_pending`.
- The last active Owner cannot leave, be suspended, removed or demoted; the screen says another Owner is needed first.
- A suspended or removed member's next action is refused at once. Their cashier sessions end shortly after, when the worker consumes the membership change; a role that keeps tills keeps them.
- An Owner or Manager sees the active cashier sessions and ends one, for example for a lost terminal: `GET /v1/cashier-sessions`, `POST /v1/cashier-sessions/{id}/revoke` (built 19 Dec 2026).

### Eligibility, restrictions and limits (staff)

1. A staff member proposes a change with a reason in the operations console; a second staff member approves it.
2. The change can take effect now or at a set future time; a scheduled change can be cancelled, with approval, before it starts.
3. A collections pause stops new payment requests and voids requests not yet sent to MTN; payments already with MTN still complete or resolve; refunds, provider reversals and reconciliation continue.

## 6. Point of sale (POS-01 to POS-25): Phases 1–4, the core of the product

Every step names the API call it makes (05 §2) and the answers it can get:
- **success**
- **stored refusal:** a retry with the same key returns the same refusal
- **conflict:** the same key with a different body is refused (`idempotency_conflict`)
- **retry:** after a lost connection, the client resends with the same key; the server returns the stored result or performs the command once

Screens belong to the client repos. The server checks the device binding, the open session and the permission on every call, and takes the organization from the session.

**API statuses keep four concepts apart:**

| Concept | Values |
| --- | --- |
| Sale status | open, completed, voided |
| Tender status | |
| Payment verification | Cash: none. Recorded: "recorded by cashier". Provider: Phase 5 |
| Settlement status | Phase 5 |

Nothing is reported as just "paid".

### 6.1 Open till (Phase 1)

1. Register the device once, as an admin: `POST /v1/devices`. Refusal: `device_already_bound`.
2. Open a session as a cashier, on a bound device, with a float: `POST /v1/tills/{id}/sessions`. Refusals: `session_already_open`, `device_not_bound`, `permission_denied`.
   One cashier per till session (R-10, decided 17 Dec 2026): signing a different cashier in on the device is refused `till_session_open` until the session is counted and closed. An Owner or Manager may sign in anyway, to count and close it (a takeover, audited; decided 18 Dec 2026, Proposed addition to R-10).
   **Built 18 Dec 2026:** the cashier signs in at the terminal with `POST /v1/devices/{id}/challenges`, signs the challenge with the terminal's key, then `POST /v1/cashier-sessions` with their own token; POS requests then carry the `cashier_token`. The device's till session: `GET /v1/till-sessions/current`.
3. Closing the session (`POST /v1/till-sessions/{id}/close`) is refused with `open_sales_remain` while it has open sales: each is tendered or voided first. Nothing is voided automatically. **Built 18 Dec 2026.**
   The cashier sends the counted cash. With no variance the session closes. With a variance the count is recorded and the session is held in `counting` (`409 variance_needs_approval`, with the figures) until an Owner or Manager approves it (DEC-37 safe default; built 19 Dec 2026, see 6.6); a recount with no variance closes it.

### 6.2 Cash sale (Phase 1)

Two requests: create the sale open, then tender it (CR-V20, approved 17 Dec 2026).

1. The device generates the sale id (UUID v7) and builds the lines from the product catalogue it has cached.
   **Built 18 Dec 2026:** the terminal loads the catalogue with `GET /v1/products?active=true` and its cashier token, a page at a time (`next_cursor`). An Owner or Manager adds products with `POST /v1/products` and changes them with `PATCH /v1/products/{id}`, sending the version last read (`409 version_conflict` if someone changed it since); products are deactivated, never deleted.
2. **Create:** `POST /v1/sales` with the sale id and the lines.
   - The server recomputes and snapshots each line's name and unit price and the payable amount, and stores the sale as **open**. It returns the sale with the server's payable amount. No receipt number yet.
   - **Refusals:** `empty_sale`, `quantity_invalid`, `price_invalid`, `currency_mismatch`, `amount_out_of_range` (malformed lines), `product_inactive`, `session_closed`.
   - **Built 18 Dec 2026:** each line is `{product_id, quantity}` (decided 18 Dec 2026; so `price_invalid` can't occur), only the cashier who opened the till session sells, and the sale id must be a UUID v7 at most 10 minutes old (`sale_id_invalid`). Also `too_many_lines` (over 200), `product_not_found`, `not_permitted`.
3. **Tender:** `POST /v1/sales/{id}/tenders` with an idempotency key, the payable amount the client shows, and cash received, applied and change.
   - The server locks the sale, requires it to be open, and checks the figures against the payable amount stored at creation (not current prices). In Phase 1 the one cash tender must cover the payable amount exactly.
   - **Refusals:** `underpaid` (nothing recorded; the sale stays open), `total_mismatch` or `change_mismatch` (the client's figures differ from the server's), `sale_not_open` (already completed or voided).
   - **Success:** the sale is **completed**, a receipt number is issued (branch–till–sequence), and the till's expected cash rises by the net retained amount.
   - **Built 18 Dec 2026:** the receipt number is `B01-<till code>-<sequence>` (B01 until U6), returned with the sale; `underpaid` is 422, the mismatches 409. `GET /v1/sales/{id}` reads it back.
4. **Lost connection:** the device resends with the same sale id (create) or the same key (tender) and gets the stored result. The same id or key with a different body gets `idempotency_conflict`. Nothing is duplicated.
5. **Example:** goods K85, cash K100: applied K85, change K15, net retained K85.

### 6.3 Void (Phase 1)

1. Void a sale that is still open (created, not yet tendered), with a reason: `POST /v1/sales/{id}/void` (CR-V20, approved 17 Dec 2026).
2. The server locks the sale first, so a void racing a tender has exactly one winner; the other gets `sale_has_tender` or `sale_not_open`.
3. **Refusals:**
   - `sale_has_tender`: a completed sale can't be voided. In Phase 1 there is no correction path; returns arrive in Phase 2.
   - `reason_required`
   - `sale_not_open`: the sale is already voided
   - `permission_denied` (DEC-31: Owner and Manager; a Cashier only their own sales)
4. The voided sale keeps its record and audit trail, and never gets a receipt number.
5. **Built 18 Dec 2026**, at a terminal of the sale's till only (decided 18 Dec 2026): an Owner or Manager there, also in a takeover, voids any open sale, so a till whose cashier left can be cleared and closed; a Cashier only their own. The refusal is `not_permitted`. Also `reason_too_long`, `reason_invalid`.

### 6.4 Reprint (Phase 1)

1. Record a reprint: `POST /v1/receipts/{number}/reprints`.
2. The server records who, when and which till, and returns the receipt data flagged as a reprint, with the original reference. No new sale and no new number.
3. **Built 18 Dec 2026** (decided by Mwapsam the same day): only with the cashier token, so the till is the device's; the till needs no open session. An Owner or Manager reprints any receipt of the organization, a Cashier only receipts from till sessions they opened (`not_permitted`). Each reprint of a receipt takes its next number, returned as `reprint.reprint_no` (print "REPRINT 2"); a retry with the same Idempotency-Key returns the same reprint. `GET /v1/receipts/{number}` reads the receipt without recording anything, and `GET /v1/sales` lists sale summaries, newest first.
4. **A Restaurant bill's receipt (built 27 Dec 2026, decided by Mwapsam the same day):** `GET /v1/restaurant/receipts/{number}` reads a paid bill's receipt and `POST /v1/restaurant/receipts/{number}/reprints` records a reprint, by the same rules as a sale's receipt (the session opener with `sale.read_own`, or `sale.read`); Retail's `/v1/receipts` is unchanged, and the two share a till's number series. Refused `product_not_enabled` outside Restaurant.

### 6.5 Return and cash refund (Phase 2, built 19 Dec 2026): three separately audited steps

1. **Return authorization:** an Owner or Manager (`return.authorize`, a member's token) sends `POST /v1/returns` with the completed sale, its line numbers and the quantity of each coming back, and a reason. The server prices it from the sale.
   - Refusals: `sale_not_found`, `line_not_found`, `sale_not_completed`, `exceeds_returnable` (more than sold, counting earlier returns; checked under lock), and the request-shape codes (`empty_return`, `quantity_invalid`, `duplicate_line`, `reason_required`…).
   - The return is authorized as it is recorded. It never creates a refund by itself. There is no return window (the refund policy is Open).
2. **Refund authorization:** at a till, an Owner, Manager or Cashier (`refund.request`) sends `POST /v1/cash-refunds` with the return and the amount. The refund is `requested`.
   - Refusals: `return_not_found`, `currency_mismatch`, `amount_invalid`, `exceeds_refundable` (more than the return is worth, counting its other refunds; checked under lock).
   - workflow opens a `cash_refund` approval request: `GET /v1/approvals`. An Owner or Manager who isn't the requester approves or rejects it with a reason through `/v1/approvals/{id}/approve` or `/reject` (`self_approval` otherwise, R7). An organization with exactly one active member approves its own refund, audited as self-approved (decided by Mwapsam 27 Dec 2026); a second active member brings the rule back. Every refund needs approval until DEC-37 is decided.
   - On the decision the worker marks the refund `authorized` or `rejected` (`GET /v1/cash-refunds/{id}`). Approval moves no money (R4).
3. **Cash execution:** the cashier who opened the till's open session sends `POST /v1/cash-refunds/{id}/execute`, which records a `refund_out` cash movement in that session.
   - Refusals: `refund_not_authorized` (requested, rejected or already paid out), `session_closed`, `not_permitted` (not the session's opener), `insufficient_cash` (the till's expected cash is less than the refund; nothing is paid, and the refund stays `authorized`).
   - Only `executed` means the cash left the till. A refund that is never paid out stays `authorized`, never reported as paid.
   - The sale stays `completed`. `GET /v1/sales` and its receipt then say how much was paid back (`refunded_minor`, `executed` refunds only), and the receipt how many of each line came back (`returned_quantity`), so a refunded sale can be shown as one.

### 6.6 Cash-up (variance approval Phase 1; refunds Phase 2; both built 19 Dec 2026)

1. Count the drawer: `POST /v1/till-sessions/{id}/close` with the counted cash.
2. The server computes expected cash: float + net retained − refunds paid out. It records counted cash and the variance. A cashier isn't shown the expected cash or the variance until the session closes; an Owner or Manager is (1 Jan 2027).
3. **Refusal:** `variance_needs_approval`, until an Owner or Manager approves (DEC-37; safe default: every variance). The held count becomes a pending request: `GET /v1/approvals`. A newer count replaces it.
4. An Owner or Manager who isn't the counter approves or rejects it with a reason: `POST /v1/approvals/{id}/approve` or `/reject`. Refusals: `self_approval` (for a variance, unless the organization has a single member), `approval_not_pending`, `approval_not_found`, `reason_required`.
5. On approval the worker closes the session with the approved count, if it is still the session's latest; otherwise nothing closes and the cashier counts again. A rejection leaves the session in `counting`. Approval never moves money.

### 6.6A Reports (Phase 2, built 21 Dec 2026)

1. An Owner, Manager, Finance or Viewer (`sale.read`, a member's token) asks for a period of whole days: `GET /v1/reports/sales`, `/products` or `/cashiers` with `from` and `to`.
2. The worker adds each completed sale, recorded return and paid-out refund to the daily totals once, so a report trails the till, normally by seconds. If the worker is stopped, figures are missing until it catches up.
3. **Refusals:** `invalid_request` (a missing, unreal or reversed period, or one over 366 days), `not_permitted` (a Cashier). Reports by branch wait for U6.

### 6.6B Data export (Phase 2, built 21 Dec 2026)

1. An Owner, Manager or Finance member (`data.export`, a member's token) asks for a CSV file: `GET /v1/exports/sales`, `/returns`, `/cash-refunds` or `/till-sessions` with `from` and `to`, or `/products` for the whole catalogue. A Restaurant organization also has `/restaurant-bills`, one row a paid bill (27 Dec 2026; `product_not_enabled` for any other product). A Restaurant organization also has `/restaurant-bill-refunds`, one row a refunded dish, on the day the refund was paid out (2 Jan 2027).
2. The export is audited first (who, what and which period), then streamed. It holds records that finished in the period, on the same days as the reports: completed sales, recorded returns, paid-out refunds and closed till sessions. Open and voided sales are left out.
3. **Refusals:** `invalid_request` (a bad period, or any period for products), `not_permitted` (a Viewer or Cashier; audited too).
4. **Failure part-way:** the download breaks off. It is not a complete export; the member asks again. If they lose their access while it runs, it stops at the next page.

### 6.7 Split tenders and recorded non-cash tenders (Phase 2, only after V25)

1. Unless the deployment enables recorded and split tenders (`POS_RECORDED_TENDERS`, off by default), the API refuses non-cash allocations, and any cash tender short of the whole amount, with `tender_kind_disabled`.
2. Once it is enabled (V25, decided 23 Dec 2026):
   - A non-cash allocation is recorded with origin `recorded_external` and labelled "recorded by cashier". It is never counted as verified.
   - A sale with partial allocations stays **open**.
   - An abandoned partial sale records the cash returned to the customer (`abandon_out`). A sale holding a recorded tender can't be abandoned: the cashier completes it or the goods are returned (`sale_has_recorded_tender`).
   - Each tender is its own request with its own key. A tender over what is left is refused (`amount_exceeds_remaining`), never turned into change; change is worked out on the cash part alone.
   - Cash refunds stop at the cash the sale kept (`exceeds_cash_paid`); the part paid by a recorded tender is refunded outside Scanpay.

### 6.8 Offline sync (Phase 3, V17 and V28 decided first)

1. Submit late cash sales: `POST /v1/sync/sales`, with per-item results.
2. **Per item:**
   - **Duplicate sale id:** idempotent.
   - **Price changed while offline:** accepted at the price paid and flagged.
   - **Product deactivated while offline:** accepted and flagged.
   - **Older than the maximum age, or from a closed session:** goes to the review queue. **From a revoked device:** refused (`device_revoked`); nothing is held, and the unsynced sales are not recovered automatically (a future, owner-authorized recovery; Mwapsam, 26 Dec 2026).
   - Nothing is silently dropped.
3. The offline receipt's provisional reference (device code + sequence) is linked to the final number assigned at sync.

### 6.9 Industry products (Phase 4; outline, Proposed)

V1 as amended on 17 Dec 2026: each organization runs one product, and each product has its own transaction lifecycle, built as a module inside `retail` (04 §8.4). Restaurant comes first, then Transit, then Fuel (order set by Mwapsam, 30 Dec 2026). The journeys below are outlines. Nothing is built until each product's decisions are made and its tests are written.

**Every product:**
- Each command is refused with `product_not_enabled` if the organization runs a different product. Branches inherit the organization's product, and changing the product waits for V30.
- Tills and till sessions, cash movements, tenders and receipts are shared infrastructure. Each product decides when a tender may attach to its own transaction.
- Non-cash tenders are refused with `tender_kind_disabled` unless the deployment enables them, as in §6.7.

**Restaurant (V5):** open a table or order, add items with modifiers, send kitchen tickets, produce a bill, split it if needed, take tenders against the bill or its parts, then close. A bill is the Restaurant lifecycle's own record, not a retail sale. Decided 26 Dec 2026 (V5): the order holds the work and the bill the money; a bill freezes the lines, prices and tax and can be voided before any tender, which reopens the order; a split makes one bill per part, by lines or equal parts, each with its own receipt and tenders.

*Built so far (26 Dec 2026): tables, open orders, whole-order bills and split bills.* *A host or waiter lists the branch's open orders from any till there (`GET /v1/restaurant/orders`, 27 Dec 2026): oldest first, a summary each (call number, table, till, opener, line count, total); billed and cancelled orders are left out, and an order is still read and changed only at its own till.* *Billed orders not yet paid are in a list of their own (`GET /v1/restaurant/bills`, 31 Dec 2026), each with every part of its bill, so a till that restarts in the middle of a split finds the parts still to pay.* *An Owner or Manager can cancel an open order from the business workspace with their own token (`till.manage`, with a reason), so a stuck order no longer needs someone at its till; lines still change only at the till. When the kitchen has any of a cancelled order, it gets one last ticket, marked `cancel` with the reason, removing everything it has, on the order's tickets and the branch feed (27 Dec 2026).* Any cashier at the order's till produces the bill; the order is then `billed` and takes no line change. Only the till session's opener takes tenders, by a sale's rules; the covering tender pays the bill, gives its receipt number, closes the order and frees the table. Failure and recovery: a refused tender (`total_mismatch`, `change_mismatch`, `underpaid`, `amount_exceeds_remaining`, `tender_kind_disabled`) records nothing, so the till reads the bill again and retries with a new key; a lost answer is retried with the same key and returns the stored result; a wrong bill is voided by its producer or a Manager or Owner at the till before any tender, which reopens the order for changes and a new bill; once a tender is on it, it can't be voided (`bill_has_tender`) and is paid out; a till session with an unpaid bill can't close (`open_bills_remain`). A table that pays separately is billed as a split instead: by lines (each line whole on one part) or into 2 to 20 equal parts (the last part takes the remainder); each part is paid on its own receipt, and the order closes and stock moves only when the last part is paid. Failure and recovery: a split that doesn't place every live line once (`split_lines_mismatch`), has the wrong number of parts (`split_parts_invalid`) or would make a part under 1 ngwee (`split_too_small`) records nothing; a wrong split is voided whole (any part voids every part) while no part has a tender, which reopens the order to be billed again, whole or split; once any part has a tender, every part is paid out. Modifiers (built 26 Dec 2026): an Owner or Manager keeps a list of modifiers, each a name and a price change of zero or more; a line is added with up to 10 of them, and changing them later is a new record; the unit price is the product's price plus the modifiers' changes as they were when put on the line, and a bill freezes them. Failure and recovery: a retired or unknown modifier (`modifier_not_found`), a repeat (`modifier_repeated`), more than 10 (`too_many_modifiers`) or a unit over K1,000,000 (`unit_price_too_high`) records nothing, so the till reads the list again and retries with a new key; a retired modifier stays on the lines that carry it, also when their quantity or answers change (fixed 31 Dec 2026), until the line's modifiers are chosen again. The menu (V33, built 31 Dec 2026): an Owner or Manager, in the workspace or signed in at a till, keeps groups, puts each dish in one or none, says whether the kitchen or the bar makes it, and gives it up to 5 questions, each with 1 to 20 options that add zero or more to the price. A cashier adding a dish answers each of its questions once; the answers stay with the line until changed, and a bill freezes them. A dish taken off for today can't be added in that branch until it is put back or the day ends in Lusaka; lines already ordered stay. Failure and recovery: a question unanswered (`choice_required`), an option the dish doesn't offer or no longer has (`option_not_found`), two options for one question (`answer_repeated`) or a dish off today (`dish_off_today`) records nothing, so the till reads the menu again and retries with a new key; two people changing the same group, dish, question or option at once: the second is refused `version_conflict` and reads the menu again. Kitchen tickets (built 27 Dec 2026): any cashier at the order's till sends it; the ticket holds only what changed since the last one (new lines, changed quantities, modifiers or answers with what the kitchen had, each line saying whether the kitchen or the bar makes it, removed lines), and the kitchen reads one order's tickets or the branch's feed after the last feed number it has. Billing doesn't wait for the kitchen. Failure and recovery: a send with nothing new (`nothing_to_send`) or for a cancelled order (`order_cancelled`) records nothing; a lost answer is retried with the same key and returns the same ticket; cutting a line the kitchen has needs a Manager or Owner at the till (`not_permitted`) and a reason (`reason_required`), which the next ticket carries. Ready or done status, printing and screens stay with clients. Splitting a bill by its payments (V32, M2, built 1 Jan 2027): a cashier at the till makes a share for each person, by dishes (one dish can be shared), equally, or all that is owed; the server works out the amount and holds it for 10 minutes (decided by Mwapsam 1 Jan 2027). The cashier who opened the till session records its payment, made outside ScanPay by card or mobile money, and the person gets a receipt of their own. The bill stays open until the last payment, which closes the order and frees the table. Failure and recovery: a person who leaves has their share released and its amount is owed again; someone else is paying the same dish (`item_taken`) or everything is already in a share (`nothing_to_share`), so the till reads the bill again; more is owed than when an equal split was made (`split_changed`), so it is split again; a lost answer is retried with the same key and pays once.

**Restaurant guests at their table (V32, M3; built 2 Jan 2027, migration `20270104000007` approved by Mwapsam 2 Jan 2027).** Off in every branch until an Owner or Manager turns it on, sets what guests can do (`menu` or `order`) and names the till that takes their orders.
1. A guest scans the code on the table and reads the menu (`GET /v1/guest/menu`), with no sign-in.
2. They send an order (`POST /v1/guest/orders`). A phone's first order waits: staff confirm or refuse it at a till (`/v1/restaurant/guest-orders`), or refuse every one waiting at a table at once (`POST /v1/restaurant/sittings/{id}/refuse-orders`). Once confirmed, that phone's later orders go straight to the kitchen on the table's order.
3. They read what they sent and the table's bill, every unpaid or paid part of it (`GET /v1/guest/sitting`), and can hold a share of it (`POST /v1/guest/bill-shares`). Only a phone staff confirmed and haven't blocked is shown the bill. They pay a cashier. Paying in the web app waits for G5.
4. Failure and recovery: with the till's session closed, orders are refused (`ordering_closed`) and the menu still reads. A dish whose price or name changed while the order waited is not confirmed (`guest_order_changed`); staff refuse it and the guest orders again. An order sent twice with the same id gives the stored answer. A guest can take back an order staff haven't answered (`POST /v1/guest/orders/{id}/withdraw`) and order again; if staff answer at the same moment, one of the two wins (`guest_order_decided`). Once staff have opened the table's order themselves, its phones are told to order with them (`table_served_by_staff`). Staff can refuse an order and block that phone, or replace the table's code. At most ten orders wait at a table (approved by Mwapsam 2 Jan 2027); the next phone is refused `too_many_orders_waiting` until staff answer some. The staff's list holds 100 and takes each table's oldest first, so full tables don't hide another. A guest who moves and scans another table's code is refused `other_table_code`, so nothing goes to the old table; the phone makes a new token and starts again there. A till's session does not close while guests' orders wait (`guest_orders_waiting`). If that till is lost, an Owner or Manager refuses them from their own phone or another till.

**Fuel (V3, V31): attendant-driven.** No forecourt automation is assumed. The attendant works on a handheld or phone, in a till session (the attendant's shift) with its own float and cash.

*Path 1: payment at the vehicle.*
1. The attendant opens a fuel transaction for a fuel product and a pump reference, with a device-generated id, which is also its idempotency key.
2. After dispensing, the attendant records the litres actually dispensed, not the amount the customer asked for.
3. The server prices it from the fuel price in force at the command's evaluation instant, snapshots that price on the transaction, and returns the amount due.
4. The attendant collects payment and records the tender. The transaction is **completed**, and the cash joins the attendant's till session.

*Path 2: payment at the kiosk.*
1. Steps 1–3 of Path 1. The transaction is left **awaiting payment** under the attendant's session.
2. The customer pays at the kiosk.
3. The kiosk cashier finds that fuel transaction by its reference and records the tender against it, in the kiosk's own till session. The cash joins the kiosk till, and the transaction is **completed**.

*Failure and recovery:*

| Case | What happens |
| --- | --- |
| Fuel price changes during a shift | Recorded transactions keep their snapshot price; new ones use the new price. If the client's expected amount or price differs from the server's, the command is refused with `price_changed` and the current price is returned. A price is never silently replaced |
| Attendant records the wrong quantity | Before any tender: void with a reason (V20). After a tender: nothing is edited (R3), and the correction waits for V31 (safe default: not supported) |
| Shift closes with a transaction still outstanding | Closing is refused with `outstanding_transactions` until each one is completed or voided |
| Customer pays but the external terminal or network gives no confirmation | Silence never settles (R1). The attendant records only what was actually received. External-terminal tenders wait for V25. A `recorded_external` tender, once enabled, is the cashier's record and never means Scanpay verified the payment or that settlement occurred |
| Kiosk payment recorded against the wrong transaction or attendant | Nothing is edited (R3). The correction waits for V31 |
| Attendant loses connectivity after recording | The device resends with the same id and gets the stored result. Recording while offline follows V17, which is why Fuel's gate needs G2 |

Shop and foodservice sales at the station belong to Scanpay Fuel. Forecourt controller and tank gauge integration are deferred.

**Refunding a paid Restaurant bill (V5, POS-14, POS-15; built 2 Jan 2027; migrations `20270104000014`–`0015`, approved by Mwapsam 2 Jan 2027).**

1. A cashier at any till finds the bill by the number on the customer's receipt, whoever took the payment. They see its dishes and how many of each can still be refunded, and nothing else of a colleague's bill.
2. They name the dishes, how many of each, and why. The API answers with what the dishes cost and the cash to pay back. That is less when part of the bill was paid by card or mobile money: the rest is given back outside Scanpay.
3. An Owner or Manager other than the one who asked approves or rejects it, on their own phone or with their PIN at the till. A business's only active member may approve their own, audited as self-approved. Approval pays nothing.
4. The cashier who opened an open till session pays it out. The cash leaves that drawer and its cash-up.

Failure and recovery: a retry with the same key never asks or pays twice. Two people refunding the same dish at once: the second is refused `exceeds_returnable`. A rejected refund frees its dishes and its cash. Too little cash in the drawer is refused `insufficient_cash`; the refund stays approved, to be paid out of another till or later. No cash of the bill left is refused `exceeds_cash_paid`. If another refund still waiting for a manager holds cash this one needs, it is refused `other_refund_pending`, so it is never cut short for good: they ask again once the other is decided. An equal split is refunded once every part is paid (`bill_not_paid` before).

**Transit (V2, decided 27 Dec 2026):** routes, trips and fares; a ticket is issued, validated, and then expires or is cancelled. This is the ticket's own lifecycle, not a retail sale. An Owner or Manager sets up a route with its stops in order (2 to 50, fixed once created), may rename it and retires it when it is no longer run; any till reads the routes (built 27 Dec 2026). An Owner or Manager sets a fare per origin and destination stop, forward along the route (the return is its own route), now or from a later time, and can cancel a scheduled fare before it starts; schedules trips with their seats; anyone holding `till.manage` marks a trip departed, and an Owner or Manager can cancel one before departure while it has no ticket (built 27 Dec 2026). At a till, a cashier creates a sale of 1 to 20 tickets for one trip, priced from the fares in force, which holds their seats; the till session's opener takes the payment, which makes the tickets valid and prints the receipt; before payment the cashier who created it, or a Manager at the till, voids it and the seats are free. At boarding, any till of the business validates a ticket once; after the trip departs an unvalidated ticket is expired (built 27 Dec 2026). Cancelling a paid ticket before departure is an approved refund (built 27 Dec 2026): a cashier at any till asks for it and the ticket can't board meanwhile; the refund is the fare, but only up to the cash the sale kept (a recorded part is refunded outside Scanpay, and a ticket with no cash left to give back is refused `exceeds_cash_paid`); another member approves or rejects it in Approvals (the requester never decides it, unless they are the business's only active member); then the cashier who opened a till's session pays it out while the trip is still scheduled, the ticket shows cancelled and its seat is free. If the trip departs first, the refund can't be paid (`trip_departed`). In reports (built 27 Dec 2026), a paid ticket sale counts as a sale in the sales and cashiers reports on the day it was paid, for the cashier who took the payment, and a paid-out ticket refund as a cash refund for who paid it out; tickets are not products, so the products report doesn't show them. An Owner, Manager or Finance member downloads the tickets of paid sales in a period as CSV. A paid ticket sale's receipt is found by its number and reprinted at a till, like a sale's. A trip's seats may be numbered when it is scheduled; then each ticket is sold for a free seat, and a seat already taken is refused. Offline (V17 for Transit, built 27 Dec 2026): a conductor's or office's device that has lost its connection keeps selling cash tickets, marking each as boarded or not, and prints a provisional receipt; an offline ticket can't be validated until its sale syncs. When the device reconnects each sale syncs: a routine one becomes a paid sale with a receipt, a boarded ticket already validated; one that is too old, not at the fare in force when it was sold, for a full trip or a taken seat, for a trip that has departed (unless every passenger boarded before it left) or was cancelled, or with no session of that cashier to go on, waits for an Owner or Manager, who accepts it at the price paid (it may take the trip over its seats; a taken seat is dropped) or rejects it, leaving the operator to settle the provisional receipt. Contactless and account-based ticketing are Phase 5 or later.

### 6.10 Provider tender (Phase 5)

1. A sale with a provider tender is held until the provider's verified answer arrives. While it is unresolved, the sale can't be abandoned, no cash can be added, and the till can't close (POS-25, DEC-37).
2. The retail–payments event rules (04 §8.4) apply:
   - Cash never enters payments.
   - Payment requests have their own keys.
   - Duplicate or late answers are harmless.
   - An undelivered event leaves the allocation "verification pending" with an alert.

### Refund through a provider (Phase 5)

1. A member requests a refund of a completed payment, up to the amount not already refunded or being refunded.
2. An Owner approves with step-up (§5).
3. Payments rechecks, records the refund as authorized, then sends it to MTN.
4. The refund becomes refunded only when MTN confirms; a timeout shows Refund pending, never refunded or failed.
5. The invoice balance, the ledger and the payment card update only on the confirmed refund.

Whether MTN Zambia supports refunds through its API is still being confirmed (MTN questionnaire); until it is, this flow is blocked for MTN.

## 7. Status posts and Discover: deferred

1. A business Owner, or a member the Owner has allowed, posts a status update and picks how long it stays up.
2. The business's contacts see it in Status; it ends at the chosen time or when the author removes it.
3. Anyone who sees a post can report it; reported posts go to a moderation queue in the operations console, where staff can take it down.
4. Discover ranking, boosting and moderation rules are DEC-36 Open; they are designed before this journey is built.

## 8. Open questions and cross-references

- [ ] For each provider (MTN first): callback authentication, status-query rate limits, refund support and statement format.
- [ ] What are the status-enquiry deadline and maximum attempts before `under_review`? (Set per provider from testing; recorded as stop rules in 00 §4.)
- [ ] Merchant settlement (Phase 5): see `docs/findings/2026-12-15-payment-settlement-design-notes.md` (V8).
- [ ] POS decisions that shape these journeys: V20 voids, V25 recorded tenders, V28 receipt numbering, V17 offline conflicts, DEC-37 cash rules (01 §9).
- [ ] Refund policy: who can initiate, within what window, and who bears fees?
- [ ] Customer authentication factors and recovery checks.
- [ ] KYC document list and limits per tier.
- [ ] Phase 5 legal and provider conditions (V6, V7): eligibility, limits, disclosures, consent, complaints and reporting.

* One vocabulary for states and for refund and reversal (N13, above).
* Who approves a provider refund in a business with a single Owner (N1, Phase 5; POS cash refunds decided 27 Dec 2026).

**Cross-references:** requirements in 01 §3 · API contract in 05 §2 · client screens in the client repos (03) · state enums and tables in 04 §3 · idempotency, callbacks and enquiry design in 05 §2–3 · test cases for every row of the failure tables in 06 §5.
