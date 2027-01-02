# Scanpay 01 — Product Requirements Document

Oct 18, 2026 · @TCS · v1.3, 17 Dec 2026

## Document control

This PRD defines what Scanpay must do; it is the parent of the other five rebuild documents and is a draft for review, not a statement of what exists today.

| Field | Value |
| --- | --- |
| Document | 01 of 6 — Product Requirements Document |
| Version | 1.3 draft (17 Dec 2026: POS-first, provider-agnostic, backend-only repo) |
| Audience | Business executives and the engineering team |
| Scope | One POS platform with four products, Retail, Restaurant, Fuel and Transit, one per organization (§2; V1 as amended 17 Dec 2026), built on ten technical domains (Baseline 2.0 §5); other capability areas deferred but kept |
| Initial priority | Retail POS (Phase 1), cash only; payment integrations in Phase 5 (MTN, then Airtel, then Zamtel) |
| Backend direction | Rust-first, PostgreSQL |
| First release gate | POS core (G0) |
| Status | Proposed for review |

**Governing contract.** Money movement, states, evidence and recovery are defined once in **00 Product and Financial Integrity Contract**; this PRD may not redefine them. 00 v1.3 (17 Dec 2026, through CR-00-01) supersedes GD-2: a BoZ licence and the BoZ sandbox are no longer product requirements, and the pilot is the cash-only merchant pilot. Scanpay is a POS platform first; when payments arrive in Phase 5 it is multi-provider (GD-1 as amended by CR-00-01). Scanpay is a greenfield rebuild with no legacy code or data carried forward (GD-3). The stack is a Rust backend, a native Android app in Kotlin (Jetpack Compose; decided by Mwapsam 26 Dec 2026, replacing React Native with Expo; an iOS client is Open), a PostgreSQL database that Scanpay runs itself (decided 21 Oct 2026), and Infratel Zambia hosting, subject to confirmation (GD-4). Requirements here describe the new product, not legacy behaviour.

**What changed in 1.3 (17 Dec 2026).**
- **POS-first and provider-agnostic.** Scanpay is one POS platform: retail first, then restaurants, fuel stations and bus operators (V1). Payments move to Phase 5 (V22). Chat, invoicing, status posts and calls are deferred but kept.
- **Four products, not one sales engine (V1 amended 17 Dec 2026).** Scanpay Retail, Restaurant, Fuel and Transit share one platform but each has its own operating model and transaction lifecycle. Each organization runs exactly one product. The industry modules live inside the `retail` domain, so the ten-domain rule is unchanged. The amended text is **Proposed** until 01–06 are reviewed as a set; it authorises no Phase 4 implementation, no migration and no change to Phase 1.
- **Regulatory position** (§3.10) replaces the BoZ sandbox constraints.
- **New POS requirements.** POS-01 to POS-25 replace the old POS-01 to POS-05; the old MTN tender behaviour is now POS-25.
- **Phases and gates** are restated (§6), with the register in §9.
- **This repo is the backend only.** Requirements are stated as API guarantees.
- **The test for every Phase 1–4 requirement:** Scanpay must be a useful, complete POS product even if no payment provider ever integrates with it.

**What changed in 1.2.** Since 1.1 the full UI has been designed and approved for architecture work, and the architecture has been drafted. This version brings the requirements into line with both:

- New capability areas: business workspace and team roles, approvals, collection eligibility and limits, refunds and reversals, point of sale and cash, reconciliation, status posts and Discover, support and disputes (§2, §3.11–3.18).
- Text conversations with payment cards move into the first release, because the first build slice requests payment from a conversation (§6).
- Payment status labels follow the approved UI (PAY-05). Issued invoices are never edited (INV-01). KYB approval no longer implies a business may collect (KYC-05).
- PostgreSQL is self-managed by Scanpay.
- 21 Oct 2026: consistency fixes (KYC-03 states aligned with Organization 0.4; duplicate priority note removed).
- 21 Oct 2026: G0 and G1 are proven by the MVP, the first build slice (§6, 06 §2A).

Companion documents: [Architecture Baseline 2.0](https://claude.ai/artifact/3TaqDBgNAXW9Y8P6cUW3xS) holds the technical domains and the full decision register; [Organization Draft 0.4](https://claude.ai/artifact/K1jPBwUKMcLFrJxCxbaoRF) and [Workflow Draft 0.3](https://claude.ai/artifact/7Re3AyWYUhyf6Z4fjAbE72) detail two domains; the [approved UI](https://claude.ai/artifact/1r2Uypv2kjvkZugFCGZXyk) shows every screen. Where this PRD and those documents disagree, raise it; neither silently wins.

**How to read this set.** Executives can read sections marked *Business summary* in each document. Engineers should read everything. Every document uses the same labels:

- **Requirement** — agreed behaviour the product must have.
- **Assumption** — a working belief that must be validated; each has an owner in the decisions table.
- **Open decision** — not yet chosen; recorded so it is not silently assumed.
- **Planned** — intended capability; nothing in this set claims a planned feature is built, tested or live.

**The six documents**

1. 01 PRD — what and why (this document)
2. 02 Application Flow — journeys, states, failures and recovery
3. 03 Design Brief — brand, UX, accessibility and screens
4. 04 Backend Schema — domain boundaries, PostgreSQL entities, ledger invariants
5. 05 TRD — Rust architecture, APIs, security, integrations, operations
6. 06 Implementation Plan — phases, migration, testing, gates

## 1. Executive summary and vision

*Business summary.* Scanpay is a Zambia-first **POS platform** with four products on one foundation: **Scanpay Retail** for shops, **Scanpay Restaurant**, **Scanpay Fuel** for fuel stations (including their shop and foodservice), and **Scanpay Transit** for bus operators. Each product has its own workflow, built for how that industry actually trades. A business runs one product. We start with a retail POS that works with cash, pilot it with real merchants, and add the other products in Phase 4. Payment integrations come last, behind legal and provider approval.

> **The test for every Phase 1–4 requirement:** Scanpay must be a useful, complete POS product even if no payment provider ever integrates with it.

> **Regulatory position:** Scanpay is POS software. During Phases 1–4, Scanpay does not initiate payment transactions, receive or hold customer funds. Before any Phase 5 payment integration is enabled beyond sandbox, written legal confirmation and the relevant provider approvals are required.

Businesses will manage products, sales, cash, stock, receipts, cashiers and reports in one place. Later they'll be able to take electronic payments through licensed providers and use the deferred tools (invoicing, conversations).

The backend is rebuilt in Rust, in this repo, as efficient and secure APIs. Clients live in separate repos. The first engineering priorities are sales correctness, tenant isolation, idempotent APIs and auditability.

### Vision

Give every business, whatever its industry, one dependable system for selling and running its operations. Payments, relationships and growth tools are built on top of that foundation.

### Product principles

1. **Correctness before speed.** A fast incorrect sale or payment is a failure.
2. **One financial truth.** Every posted financial movement is traceable and auditable.
3. **Explicit transaction states.** A timeout or missing callback never automatically means a payment failed.
4. **Security by design.** Authentication, authorization, tenant isolation and sensitive-data protection are foundational.
5. **A complete POS without providers.** No POS feature depends on a payment provider (V22).
6. **Progressive delivery.** A feature ships only when its dependencies and acceptance criteria are met.
7. **Verified claims.** Marketing and executive reporting distinguish implemented, tested, pilot-validated and planned capabilities.

### Business objectives

- Give merchants a POS they can run their daily trading and cash-up on.
- Give businesses a reliable, auditable record of every sale, return and cash movement.
- Prove operational use with real merchants (pilot after G1).
- Extend to restaurants, fuel stations and bus operators on the same engine.
- Introduce payment integrations and further tools only when commercially, legally and operationally justified.

## 2. Users and scope

**Business summary.** The POS foundation and its industry modules come first. Payments are Phase 5. Conversations, invoicing, status posts and calls are deferred but stay in scope.

### Target users

| User group | What they need from Scanpay |
| --- | --- |
| Merchants and business owners (retail first; then restaurants, fuel stations, bus operators) | Run sales, products, stock, cash and staff; see reports; export their data |
| Cashiers and supervisors | Open tills, record sales, voids, returns and refunds within their permissions; cash-up |
| Customers (of merchants) | Get a correct receipt; later, pay electronically (Phase 5) |
| Scanpay operations and support | Investigate payment issues, review audit trails, run onboarding and KYC review, monitor platform health |

**Assumption:** these are intended groups, not evidence of an existing user base. User interviews and the pilot must confirm their needs.

### Capability areas

| Area | Intended capability | Priority | Technical domain (Baseline 2.0) |
| --- | --- | --- | --- |
| Point of sale and cash | Tills, devices, sessions, sales, cash tenders, voids, receipts, reprints; then returns, cash refunds, cash-up | P0 (Phase 1–2) | `retail` |
| Product catalogue and inventory | Products and prices (minimum contract), then stock and barcode lookup | P0 (Phase 1 catalogue; Phase 2 stock) | `retail` (V4a, decided 18 Dec 2026); stock: `retail` (V4b, decided 19 Dec 2026) |
| User management | Registration, sign-in, devices, sessions, step-up, account security | P0 (Phase 1) | `shared` |
| Business workspace, branches and team | Business accounts, branches, members, roles, permissions | P0 (Phase 1) | `organization`, `shared` |
| Reporting and export | Sales, products, cashiers, branches; data export | P0 (Phase 2) | read models |
| Approvals | Supervisor approval for refunds and cash-up variances | P0 (Phase 2 minimum) | `workflow` |
| POS reliability | Offline cash sales, sync, device management | P1 (Phase 3) | `retail`, `shared` |
| Industry products | Restaurant, then Transit, then Fuel: each its own module and lifecycle; one product per organization (V30) | P1 (Phase 4) | `retail` modules (V2 for transit) |
| Customers | Customer records and purchase history | P1 (Phase 2+, V24) | `commerce` |
| Payments | Provider-backed tenders, verification, receipts, recovery | P2 (Phase 5) | `payments` |
| Ledger and reconciliation | Accounts, postings, statement matching | P2 (Phase 5; V27) | `finance` |
| Business KYC, collection eligibility and limits | Provider-facing merchant controls | P2 (Phase 5) | `organization`, `payments` |
| Refunds through providers | Provider-confirmed refunds | P2 (Phase 5; V10) | `payments` |
| Conversations | Text chat with record cards | Deferred | `messaging` |
| Notifications | Account and payment events | Deferred (as needed) | `notifications` |
| Invoicing and contacts | Commercial invoices, saved contacts | Deferred | `commerce` |
| Status posts, Discover, support | Business and user status updates, discovery, moderation, disputes and support cases | P2 (status, Discover); P1 (support) | `messaging`, `support` |
| Voice notes, calls and conferences | Audio and video communication | P2, staged | `messaging` (to be designed) |

P0 = Phases 1–2 (G0–G1). P1 = Phases 3–4 (G2–G3). P2 = Phase 5 (G4–G5). Deferred = not yet scheduled. The phase order is decided (V1, V22); individual priorities are **Proposed**. See §6 for gates.

### Explicit exclusions from Phases 1–4

- Initiating, receiving or holding customer funds (Phases 1–4).
- Any POS feature that depends on a payment provider.
- Calling a cashier-recorded or simulated tender "verified".
- Treating an unverified provider callback as proof of payment, or an unresolved timeout as a definite failure (Phase 5 rules, kept).
- Advertising messaging, video, invoicing or third-party services before they are built and accepted.
- Claiming ZRA Smart Invoice compliance before eligibility, integration and certification are established.
- Enabling Airtel Money, Zamtel Kwacha or card payments for users before each passes its own integration gate.

## 3. Functional requirements

Requirement IDs (POS-01, PAY-01, LED-01…) are referenced by 02–06. **Phase labels:** §3.3, §3.12 and §3.16 are Phases 1–4. §3.14 is a Phase 2 minimum. §3.1, §3.2, §3.4, §3.9, §3.13, §3.15 (provider refunds) and §3.17 are Phase 5. §3.5–§3.8, §3.11 and §3.18 are deferred. Phase 5 and deferred requirements are kept unchanged as design input. Each requirement's priority is its domain priority (§2); its acceptance criteria, verification method, evidence and owner are recorded in the traceability table in 06 §5, which must be complete for a requirement before its gate closes.

### 3.1 Payments (Phase 5)

**Customer**

- PAY-01 Scan a merchant QR code or otherwise identify a merchant.
- PAY-02 See the resolved merchant's verified identity before authorizing.
- PAY-03 Enter or confirm the amount and see fees and transaction details.
- PAY-04 Initiate a payment with a supported method: MTN Mobile Money first; Airtel Money, Zamtel Kwacha and cards as each passes its gate.
- PAY-05 See a clear result: requested, pending confirmation, awaiting resolution, completed, failed, voided or reversed. Pending confirmation and awaiting resolution are never shown as paid or failed (labels proposed; C5, C6 Open).
- PAY-06 Get a receipt and see transaction history.
- PAY-07 Retry safely when the outcome is uncertain, with no duplicate financial effect.
- PAY-08 Report a disputed or missing payment.

**System**

- PAY-10 Assign a unique internal payment ID and require an idempotency key.
- PAY-11 Validate merchant status, limits, amount and authorization.
- PAY-12 Authenticate and validate provider notifications using the provider's supported mechanisms.
- PAY-13 Persist provider references and every state transition.
- PAY-14 Post ledger entries exactly once, logically, even when requests or callbacks repeat.
- PAY-15 Reconcile internal records against provider records.
- PAY-16 Support investigation and recovery of unresolved payments.
- PAY-17 Keep an auditable history of status changes and administrative actions.
- PAY-18 Merchant QR codes carry a high-entropy, revocable reference (not an account number); a revoked code or an ineligible merchant blocks payment before confirmation. A QR code identifies a merchant; it is never proof of payment.
- PAY-19 Merchant counter mode shows only payments committed in T4, the same state as the receipt and ledger.

**Required distinction.** A payment request, a provider-confirmed collection, a ledger posting and a merchant payout are four separate concepts with separate state machines (02 §1, 04 §3).

**Added in 1.2:**

- **PAY-20** A business member requests a payment from a customer conversation; the request appears in the chat as a card that updates with the payment's state.
- **PAY-21** A payment request may be linked to an invoice, a point-of-sale sale, or stand alone. A standalone request records the customer, purpose, amount, currency, the member who made it and a unique idempotent reference (N10 Open; proposed yes).
- **PAY-22** A business cannot create a payment request unless it is currently eligible to collect, no restriction blocks it, and the amount is within its limits; when any of these cannot be established, the request is refused (Baseline R10).
- **PAY-23** One open payment request per invoice, and one provider-backed tender per sale (Baseline R2, decided 17 Dec 2026).

### 3.2 Ledger and wallets (Phase 5; V27 decides any earlier scope)

- LED-01 Keep authoritative double-entry records for every supported account type.
- LED-02 Every journal entry balances; every posting is traceable to its cause.
- LED-03 Derive or maintain balances by one defined strategy (04 §3).
- LED-04 Prevent concurrent requests from overspending or duplicating effects.
- LED-05 Reverse with compensating entries; never rewrite posted history.
- LED-06 Separate customer collections, wallet movements, merchant payouts and settlement.
- LED-07 Restrict privileged adjustments; dual approval and audit for each.

A displayed balance is never a substitute for the underlying financial record.

### 3.3 User management (Phase 1)

- USR-01 Customer and business registration. **Decided 27 Dec 2026 (Mwapsam): ScanPay registers every business; there is no self-onboarding.** **Registration and the owner's acceptance built test first 27 Dec 2026 (slice R1; tests `usr_01_*`); corrections, cancellation and reissue built test first the same day (slice R2); staff invitations and `/v1/staff-grants` built test first the same day (slice R2b); the staff list and detail of registered businesses built 28 Dec 2026 (slice R3: `GET /v1/organizations`, `GET /v1/organizations/{id}`); closed sign-up built test first the same day (slice 1a: a code is sent, and a user created, only for a known number or one holding an invitation, staff invitation or founding claim, with one answer for every number; tests `usr_01_*` in `apps/api/src/sign_in.rs`).** ScanPay staff record the business, its owner's phone, first branch and TPIN; the owner signs in, accepts the registration, chooses a PIN and connects the first till; staff join by the owner's invitation only (`docs/decisions/2026-12-27-android-design-alignment.md`; not built yet).
- USR-02 Secure authentication and session management.
- USR-03 Role-based and resource-level authorization.
- USR-04 Account recovery, session revocation and security notifications.
- USR-05 Ownership checks and tenant isolation on every request.
- USR-06 Step-up verification for sensitive financial and administrative actions.

**Open decision:** authentication factors and recovery rules (05 §4).

### 3.4 Business KYC (Phase 5, for provider-facing merchant onboarding)

- KYC-01 Collect required business and representative information.
- KYC-02 Store verification evidence securely with restricted access.
- KYC-03 Track KYB case states: draft, submitted, in review, more information needed, approved, rejected, withdrawn (Organization 0.4). Stopping a business from collecting is a restriction (ELG-03), not a KYB state.
- KYC-04 Record reviewer, decision, reason and timestamp.
- KYC-05 Keep KYB approval separate from permission to collect: approving a business's KYB never by itself lets it collect. Eligibility, restrictions and limits are their own decisions, each needing a second staff approver (§3.13; DEC-34 Open).
- KYC-06 Support periodic review and changes to business details.

**Assumption:** document requirements and retention periods must be validated against Zambian obligations and MTN's merchant arrangements.

### 3.5 Notifications (deferred)

- NOT-01 Deliver critical payment-status and security notifications by push and in-app.
- NOT-02 Track delivery attempts and failures where the channel allows.
- NOT-03 Never treat notification delivery as proof of a financial event.
- NOT-04 Keep sensitive details off lock screens.
- NOT-05 Use durable, retryable event delivery for critical notifications.

### 3.6 Contacts (deferred)

- CON-01 Find and save customer or business identities.
- CON-02 Resolve recipients by verified identifiers and merchant records.
- CON-03 Distinguish verified businesses from unverified names.
- CON-04 Respect discovery permissions and privacy settings; never expose a user's contact list.

### 3.7 Invoicing (deferred)

- INV-01 Create and edit draft invoices, and issue them. An issued invoice is never edited: changes are adjustments or cancellations, recorded as new records and approved by an Owner (DEC-25 Open).
- INV-02 Record line items, quantities, prices, taxes and totals.
- INV-03 Track draft, issued, partially paid, paid and cancelled. Overdue is a flag on an issued invoice, not a separate state.
- INV-04 Link payments to invoices without conflating invoice and payment status.
- INV-05 Produce shareable invoice documents and receipts.
- INV-06 Preserve history of material changes.

**Tax distinction.** A Scanpay commercial invoice is not a certified ZRA Smart Invoice. ZRA eligibility, VSDC integration and certification are a separate workstream (06 §3).

### 3.8 Messaging and calling (deferred)

- MSG-01 Text conversations between authorized users.
- MSG-02 Voice notes: record, upload, deliver, play.
- MSG-03 One-to-one audio calls.
- MSG-04 One-to-one video calls.
- MSG-05 Multi-party conference calls.
- MSG-06 Conversation membership and access control.
- MSG-07 Delivery and read states.
- MSG-08 Call states: inviting, ringing, accepted, declined, ended, failed; reconnection.
- MSG-09 Report, block and abuse controls.
- MSG-10 Microphone, camera and notification permission handling.

Signaling, WebRTC, TURN/STUN, media providers, bandwidth cost and retention are decided in 05 §5.

### 3.9 Payment methods (Phase 5; GD-1)

- PMT-01 One shared payment domain owns states, idempotency, ledger posting, audit, reconciliation and recovery for every method (00 §2–4).
- PMT-02 Each provider is reached through its own adapter that respects that provider's verified contract.
- PMT-03 Each method is enabled per environment and per user group by configuration, only after its gate evidence passes.
- PMT-04 Customers see only methods enabled for them; unavailable methods are not advertised.
- PMT-05 Card payments follow the same lifecycle; card data is handled by the selected acquirer or processor so Scanpay stays out of card-data scope where possible (to confirm when the partner is chosen).

### 3.10 Regulatory position

> Scanpay is POS software. During Phases 1–4, Scanpay does not initiate payment transactions, receive or hold customer funds. Before any Phase 5 payment integration is enabled beyond sandbox, written legal confirmation and the relevant provider approvals are required.

- **REG-01** In Phases 1–4 no API initiates, receives or holds customer funds. Merchants receive their customers' payments directly.
- **REG-02** Limits and eligibility rules (Phase 5) are configurable and enforced server-side (00 I11).
- **REG-03** Customer disclosures, consent and complaints handling follow the conditions in the legal confirmation (V6) and the provider approvals. No regulatory wording is invented in advance.
- **REG-04** Reporting required by a provider or regulator is producible from Scanpay's records.
- **REG-05** Nothing here claims Scanpay needs no authorisation for Phase 5. Licensing, consumer protection, AML/CFT, data protection and tax are each confirmed with qualified Zambian counsel (V6). A provider approval is never a legal opinion, and a legal opinion is never a provider approval.
- **REG-06** ZRA: a receipt position (Smart Invoice) is required for pilot merchants before the pilot (V26). No ZRA compliance is claimed before eligibility, integration and certification are established.

### 3.11 Conversations as the business record (deferred)

- **CNV-01** Every conversation, invoice, payment, receipt and ledger entry for a customer links back to the same business and, where it started in chat, the same conversation. A report line can be traced to its origin.
- **CNV-02** Invoice, payment and receipt cards in a conversation show the authoritative state from payments; a card never shows paid before the payment is verified, and an older update never overwrites a newer one.
- **CNV-03** A business conversation can be assigned to a member; who sent each business message is recorded (DEC-32 Open: acting as yourself or as the business).

### 3.12 Business workspace, team and roles (Phase 1)

- **TEAM-01** Roles (DEC-31, decided 17 Dec 2026): Owner, Manager, Finance, Cashier and Viewer, a fixed list. Manager is the POS supervisor. Permissions per command are in 05 §2. Custom roles are deferred. Where a rule needs a second Owner, the first Owner acts alone until the organization has another member.
- **TEAM-07** Branches belong to a business, and tills belong to branches (U6 decided 23 Dec 2026; branches, the default branch and tills in a branch are built, 24 Dec 2026, slice 1; the branch on sales and till sessions, reports and exports by branch and a member's home branch are not).
- **TEAM-02** Every action is authorized on the server against the member's current role. Hiding a button is not enforcement.
- **TEAM-03** Invitations are sent by SMS, expire (proposed 7 days, N6 Open), and can be accepted only by the person who owns the invited phone number.
- **TEAM-04** A business always has at least one active Owner. The last Owner cannot leave, be removed or be demoted until another Owner exists.
- **TEAM-05** Promoting someone to Owner or Finance needs another Owner's approval and step-up verification. **Rules, decided by Mwapsam 19 Dec 2026:** while a business has two or more active Owners, changing another Owner's role, and any change to or from Finance (inviting included), needs an independent Owner's approval, and the requester never approves their own change; both the requesting and the approving Owner step up. **Two Owners (decided 25 Dec 2026):** the member being changed may approve a demotion of themselves, so two Owners never deadlock; the requester still never approves their own change. **Suspending or removing an Owner (decided 25 Dec 2026):** another Owner approves with step-up, the Owner concerned may not approve it, a sole Owner can't be suspended or removed, and an Owner may remove themselves with step-up while another Owner remains. **Sole-Owner exception:** while a business has exactly one active Owner, that Owner may promote or invite someone as Owner or Finance alone, with an action-bound step-up and an audit record, because no second Owner exists to approve. The exception never applies once a second active Owner exists. Step-up is a fresh signature from the session's sign-in device key, bound to the one command and its idempotency key, consumed by it once, within 2 minutes (CR-5). **Built test first (20 Dec 2026; migrations `20261219000009`–`0010` self-reviews approved by Mwapsam 20 Dec 2026):** the guarded change opens a role-change request that another Owner approves through the approvals inbox; organization rechecks it (the member still holds the role it started from, the requester is still an active Owner) and applies it, or ends it `lapsed`; the requester may withdraw it while pending. **Open for seven days (built 2 Jan 2027; the number is the answer on the project manager's list, task 32; migration `20270104000013`, approved by Mwapsam 2 Jan 2027):** after that nobody can approve it, and the change may be asked for again. Suspending or removing an Owner is not covered by this rule and stays direct (flagged for Mwapsam).
- **TEAM-06** Scanpay staff use a separate operations console and sign-in; staff are never business members.

### 3.13 Collection eligibility, restrictions and limits (Phase 5)

- **ELG-01** Whether a business may collect is an explicit decision recorded by compliance staff and approved by a second staff member. With no decision, the business cannot collect.
- **ELG-02** Collecting while KYB is still under review is off by default (DEC-34 Open).
- **ELG-03** Risk staff can pause a business's collections, with a reason and a second approver. A pause blocks new requests; payments already in progress still complete or resolve normally. Lifting a pause does not by itself allow collection if another requirement is unmet. Emergency pauses before approval: N2 Open.
- **ELG-04** Limits per transaction, per day, per month and in total, by payment method where needed. Values are configuration (DEC-35 Open). If no applicable limits are defined, collection is refused.
- **ELG-05** Changes to eligibility, restrictions and limits can be scheduled ahead and cancelled before they start; their full history is kept, so any past decision can be reproduced.

### 3.14 Approvals (Phase 2 minimum: refunds and cash-up variances)

- **APR-01** Sensitive actions need an independent approver: refunds, invoice adjustments and cancellations, reconciliation decisions, promotions to Owner or Finance, and every staff eligibility, restriction, limit and settlement-account change.
- **APR-02** Nobody approves their own request, including through a second account or role.
- **APR-03** An approval authorizes one exact action, once, within a time window. Approving never moves money: the UI shows "Approved · waiting for MTN" until the provider confirms.
- **APR-04** Thresholds, expiry times and which actions need step-up are configurable policy (DEC-23 Open).
- **APR-05** A business with a single Owner has no second approver for its own refunds. **For POS cash refunds, decided by Mwapsam 27 Dec 2026:** an organization with exactly one active member (suspended and removed members don't count) approves its own cash refunds and till variances and reviews its own held offline sales, each audited as self-approved; a second active member brings the two-person rule (R7) back. N1 stays Open for Phase 5 provider refunds. Confirmed by Mwapsam 28 Dec 2026 over the cash-only rule first recorded in `docs/decisions/2026-12-27-android-design-alignment.md`, which now records this one.

### 3.15 Refunds and reversals through providers (Phase 5; cash refunds are POS-15)

- **RFD-01** A **refund** is money a business chooses to send back to a customer. A **reversal** is money the provider takes back and reports to Scanpay (C1 Open; proposed wording).
- **RFD-02** Several partial refunds are allowed up to the verified payment amount; refunds in progress count against that amount.
- **RFD-03** A refund that times out stays pending until the provider answers; silence never marks it refunded or failed.

### 3.16 Point of sale (Phases 1–4): the core of the product

Each requirement is stated as what the **API guarantees**: this repo is the backend only, and screens belong to the client repos. Every requirement is Proposed. Its acceptance and API tests are named in 06 §5 and written before the code (TDD).

**Phase 1: POS core**
- **POS-01** A cashier with permission (DEC-31) opens a session on a registered till and device, and records sales against it. Tills and devices have an identity of their own, separate from cashier accounts. **PIN sign-in built test first 27 Dec 2026 (slice 1, ADR-018; tests `adr_018_*`):** at a shared till a member signs in with a 4-digit PIN they set themselves on their own phone; five wrong in a row lock only that PIN; ten wrong at one till within 15 minutes pause PIN sign-in there for 15 minutes (Proposed). **PIN unlock at the till built test first 27 Dec 2026 (slice 2 part 3; rules decided by Mwapsam 27 Dec 2026):** a Manager or Owner unlocks another member's locked PIN at a connected till with their own PIN, with nobody signed in; Managers unlock Cashiers and other Managers, only an Owner unlocks an Owner, nobody unlocks their own, and a sole Owner sets a new PIN on their own phone.
- **POS-02** A sale is created **open** with its lines in one request, and completed by its tender in a second; each is one transaction (CR-V20, approved 17 Dec 2026). Each line captures the product id, name and unit price when the sale is created, and the tender is checked against that payable amount. Lines can't be changed on an open sale: void it and create another.
- **POS-03** **Phase 1 is cash only**; recorded and split tenders (V25, built 23 Dec 2026) are off unless the deployment enables them (`POS_RECORDED_TENDERS`). Amount payable, cash received, cash applied and change given are recorded separately. Change never exceeds received minus payable. Overpayment is change, never applied to the sale.
- **POS-04** A sale is **completed** only when the server finds that its allocations equal the payable amount the server computed itself. An underpaid submission is refused and nothing is recorded. A client's claim that the sale was paid is never accepted (V29).
- **POS-05** A completed sale is never edited. Every correction is a new, audited record (R3, R9).
- **POS-06** A void cancels an **open** sale, before any tender. It needs a reason, keeps the original record and is audited. A sale with a tender can't be voided, and a voided sale can't take a tender (V20, decided). If a tender and a void race, exactly one succeeds. A voided sale never gets a receipt number, and a till session can't close while it has open sales.
- **POS-07** The device generates the sale id: a UUID v7, which is also the idempotency key. Same id with the same body returns the original result; same id with a different body is refused. The id identifies the sale and grants nothing. On every submission the server checks the device, till, open session and permission, and takes the organization from the authenticated session, never from the body.
- **POS-08** Receipt numbers are human-readable, issued by the server and unique within the organization (proposed format: branch–till–sequence). They are separate from the sale id. A client never creates a final receipt number (V28).
- **POS-09** A reprint is a recorded event: who, when and which till, referencing the original receipt. It never creates a sale or a new identity. The receipt data marks it as a reprint.
- **POS-10** The minimum product catalogue: id, organization, name, active flag, unit price (integer ngwee plus currency), an optional SKU or barcode, and an optional category reference. It is retail's (V4a, decided by Mwapsam 18 Dec 2026).
- **POS-11** Walk-in sales need no customer record. Customer records exist (V24, 24 Dec 2026) and a sale may name one when it is created (25 Dec 2026).
- **POS-12** Tax lines: V23 is decided and built (25 Dec 2026). Prices include tax; one percentage rate per organization, set by the Owner, start-dated and changeable; a sale keeps the rate it was made at and the tax part of what was paid, rounded half up, shown on the sale and its receipt. With no rate set there is no breakdown. The sales and cashiers reports show the tax part (25 Dec 2026); the sales and returns exports carry it too; exempt items and a rate per product are not built.

**Phase 2: retail operations**
- **POS-13** Inventory: stock levels, adjustments and movements (retail; V4b decided 19 Dec 2026). Lookup by barcode. Built 21–23 Dec 2026 (decided by Mwapsam 21 Dec 2026): a product's stock is tracked from an opening count, in whole units (V3 Open), and may go below zero. A completed sale takes its units out in the same transaction; a return puts back only the lines its recorder marks for restocking, and only while the product's stock is tracked (whenever the sale ran). Owners and Managers record goods received and adjustments (an adjustment always with its reason, audited). Every role sees the level; the history needs `sale.read`.
- **POS-14** A return references the original sale and the specific lines and quantities. It is authorized and audited, and **never creates a refund by itself**. **Restaurant (V5, built 2 Jan 2027, test first; migrations `20270104000014`–`0015`, approved by Mwapsam 2 Jan 2027):** a refund of a paid bill names its dishes, how many of each and why. It is a request, decided and paid out under POS-15, and no dish goes back more often than it was billed.
- **POS-15** A cash refund references one authorized return and can't exceed its remaining refundable amount. This is checked under lock, and the refund carries an idempotency key. Authorization and cash payout are separately audited steps, and the requester never authorizes their own refund (R7). A refund is completed only when its payout is recorded, and the payout records a till cash movement. Until DEC-37 is decided, every refund needs supervisor approval. **Restaurant:** a bill's refund pays back what the dishes cost, never more than the cash the bill kept less its other refunds.
- **POS-16** Cash-up records expected cash, counted cash and the variance. Expected cash counts only cash retained (received − change − returned − refunded). A variance needs supervisor approval (DEC-37 sets the threshold; safe default: every variance).
- **POS-17** Reports (sales, products, cashiers, branches) are served from read models. **Sales, products and cashiers built 21 Dec 2026**, test first (migration `20261221000000`, self-review approved by Mwapsam 21 Dec 2026); by branch waits for U6. **Decided by Mwapsam 21 Dec 2026:** a day is a calendar day in Africa/Lusaka; a sale counts on the day it was completed, a return on the day it was recorded, a refund on the day it was paid out; net sales are sales less returns, with refunds shown beside them, never subtracted as well; readers are those with `sale.read`.
- **POS-18** Merchants can export their sales, products and operational records. **Built 21 Dec 2026**, test first (migrations `20261221000001` and `20261221000002`, self-reviews approved by Mwapsam 21 Dec 2026). **Decided by Mwapsam 21 Dec 2026:** Owner, Manager and Finance export (`data.export`), not a Viewer or Cashier; the exports are sales (one row per line), products, returns, cash refunds and till sessions with their cash-up; staff appear by id only; CSV, streamed and never stored; at most 366 days an export, products whole; every export is audited with who, what and which period.
- **POS-19** Split tenders and `recorded_external` tenders (V25, decided 23 Dec 2026) are accepted only when the deployment enables them (`POS_RECORDED_TENDERS`, off by default; built 23 Dec 2026). A recorded tender is labelled "recorded by cashier" and never counted as verified or as till cash; it needs a method and may carry a reference. Reports and exports total it apart from cash. Change is worked out on the cash part alone. Cash refunds stay within the cash the sale kept.
- **POS-20** A sale with partial allocations stays open, shows what is paid and what is left, and completes on the tender that covers it. An abandoned partial sale records the cash returned to the customer; one holding a recorded tender is never abandoned: it is completed or its goods returned.

**Phase 3: reliability**
- **POS-21** An offline sync endpoint accepts cash sales submitted late, idempotently by sale id, within a maximum offline age (V17).
- **POS-22** Sync conflicts are never silently dropped. A changed price or a deactivated product is accepted at the price paid and flagged. A sale older than the maximum age, or from a closed session, goes to a review queue (V17). A sale whose id an online sale already uses is held for review (`sale_exists`) and never overwrites it. A revoked device is refused (`device_revoked`) and holds nothing: its unsynced sales are not recovered automatically, and an owner-authorized recovery that reconciles the terminal's records and cash is a future requirement, not yet specified (Mwapsam, 26 Dec 2026).
- **POS-23** An offline receipt carries a provisional reference, unique per device. The final number is assigned at sync, and the two stay linked (V28).
- **POS-24** Device registration, revocation and audit trails for every sensitive POS action (R9). **Connecting a till by the branch's connect reference and a 6-digit code built test first 27 Dec 2026 (slice 2b; decided by Mwapsam 27 Dec 2026):** the code can be checked first, the device takes a name and a kind (countertop, handheld or phone), five wrong codes at a branch cancel its codes and pause new ones for 15 minutes, and the Owner can change the reference.

**Phase 4: industry products** (V1 amended 17 Dec 2026; Proposed). In this order: Restaurant, then Transit, then Fuel (order set by Mwapsam, 30 Dec 2026). Each is an independently bounded module within the `retail` domain with its own transaction lifecycle; it shares tills, cash movements, tenders and receipts through documented contracts, and never extends another product's lifecycle (04 §8.4). Nothing here is built until its decisions are made and its tests written.
- **POS-26** Each organization runs exactly one product. The server checks it on every command and refuses another product's commands (`product_not_enabled`). Branches inherit it. Changing it waits for V30.
- **Restaurant** (V5, decided 26 Dec 2026; see §9): tables, open orders, modifiers, kitchen tickets, bills and split bills.
- **Fuel** (V3): attendant-driven; no forecourt automation is assumed. The attendant records the fuel product and the litres actually dispensed; the server prices it from the fuel price in force and keeps that price on the transaction. Payment is taken either at the vehicle or at the kiosk, and both are supported (02 §6.9). Attendant shifts carry their own cash. The station's shop and foodservice sales are part of Scanpay Fuel. Card or mobile money on an external terminal waits for V25; corrections after tender wait for V31. Forecourt controller and tank gauge integration are deferred.
- **Transit** (V2): routes, trips, fares and tickets, with a ticket lifecycle of its own (issued, validated, expired, cancelled), not a retail sale. Contactless and account-based ticketing are Phase 5 or later.

**Phase 5.**
- **POS-25** An electronic tender through a provider (formerly POS-01–POS-03's MTN behaviour). At most one electronic tender per sale (R2). A sale waiting on a provider tender is held. No cash may be taken while its provider tender is unresolved (DEC-37).

**Statuses.** These are four separate concepts, and none implies another:
- **sale status:** open, completed, voided
- **tender status**
- **payment verification:** cash needs none; non-cash only from Phase 5, by the provider's verified answer
- **settlement status:** Phase 5

**Tender origins.** There are four, never interchangeable: `cash`, `recorded_external` (after V25), `simulated` (test, staging and demo only) and `provider_verified` (Phase 5).

**Voids, returns, refunds and reversals** are distinct operations, defined in 04 §8.4.

### 3.17 Reconciliation (Phase 5)

- **REC-01** Import provider statements and match each line to a payment or refund.
- **REC-02** A mismatch opens a reconciliation case. One Finance member proposes a decision and another approves it (an Owner may approve when no Finance member exists: N3 Open).
- **REC-03** A statement line is evidence only: it never itself marks a payment completed or failed (C3 Open; proposed).
- **REC-04** Payment operations staff may close an unresolved payment from the provider's written answer, with a second staff member approving (C2 Open; proposed).

### 3.18 Status posts, Discover and support (deferred)

- **STS-01** Businesses, and users where allowed, post status updates that their contacts can see; the poster chooses how long a post stays up.
- **STS-02** Posts can be reported; reported posts go to a moderation queue. Discover ranking, boosting and moderation rules are DEC-36 Open.
- **SUP-01** Customers and businesses can open support cases and payment disputes; staff work them in the operations console. A dispute never itself changes a payment's state.

## 4. Non-functional requirements

Numeric targets are set from baseline measurement, provider constraints and load tests (06 §5) — none are invented here.

| Area | Requirement |
| --- | --- |
| Correctness | Duplicate requests never create duplicate sales, refunds or postings; the server recomputes every total. |
| API contract | Every endpoint is defined in the published contract: schemas, auth, refusal codes, idempotency, pagination, versioning (05 §2). |
| Tenant isolation | No merchant can read or write another's data; tested on every endpoint with the real roles (R8). |
| Engineering | TDD mandatory; SOLID and KISS (CLAUDE.md). |
| Availability | Service-level objectives defined for sale submission, sync and other critical APIs. |
| Performance | p95 and p99 latency targets per API category; provider latency measured separately. |
| Security | Managed secrets, strong authentication, least privilege, encryption in transit and at rest, audit trails. |
| Consistency | A defined database transaction and concurrency control for every financial state transition. |
| Recovery | Safe recovery from timeouts, crashes, duplicate events and unavailable dependencies. |
| Observability | Requests, provider references, postings and jobs correlated by ID; no secrets in logs. |
| Privacy | Data minimisation; retention and deletion policies per data class. |
| Maintainability | Explicit domain boundaries, documented APIs, automated tests, reproducible builds. |
| Scalability | Scale components on observed bottlenecks, not theory. |

### Rust-first performance strategy

Rust gives efficient execution, memory safety and strong concurrency, but it does not by itself make the platform fast. End-to-end speed also depends on database design, locking, network latency, provider response time, queues and real-time connections. The rebuild therefore:

- Uses Rust for the backend and all core domain logic.
- Chooses the async runtime and web framework in 05 §1.
- Uses PostgreSQL as the authoritative datastore.
- Benchmarks database access, payment workflows and concurrent traffic.
- Never trades financial correctness or recovery guarantees for speed.
- Starts as a modular monolith; no microservices for theoretical gains.

## 5. Success criteria

*Business summary.* We measure verified outcomes, not features shipped. Numeric targets are set before the pilot, each with a measurement window, data source and owner, and within any conditions set by legal confirmation and provider approvals (Phase 5). No adoption, revenue, conversion or performance figures are assumed in this document.

| Category | Measures |
| --- | --- |
| POS operations (pilot) | Daily active merchants and tills, cash-up accuracy (variance against counted cash), owners using reports, duplicate-sale incidents (target: zero) |
| Payment reliability (Phase 5) | Provider-confirmed success rate, duplicate-posting incidents (target: zero), age of unresolved payments, reconciliation discrepancies |
| Customer experience | Time to confirmed outcome, receipt availability, recovery of failed payments, repeat usage |
| Merchant value | Active merchants, transactions per active merchant, repeat customers, invoicing adoption |
| Operational readiness | Incident frequency, time to detect and resolve, support load, reconciliation completion |
| Commercial sustainability | Revenue per active merchant, provider costs, support costs, contribution margin |

## 6. Release gates

The scope is full; delivery is gated by risk and dependency. Finishing a feature does not open the next gate — its tests, operational controls, security requirements and acceptance criteria must also pass. Detailed exit criteria are in 06 §5.

1. **G0 POS core (Phase 1).** Business accounts, branches, users, roles, tills, devices, sessions, the minimum catalogue, cash-only sales, voids, receipts and reprints. Proven end to end on staging, with tests written first and evidence reviewed.
2. **G1 Retail operations (Phase 2).** Inventory, returns, controlled cash refunds, cash-up, reports and export. Split and recorded tenders only after V25; customers only after V24.
3. **G2 POS reliability (Phase 3).** Offline cash sales and sync, duplicate protection, device management (V17, V28 decided first).
4. **G3 Industry products (Phase 4).** Restaurant (G3a), Transit (G3c) and Fuel (G3b, also needs G2), in that order; each its own module and lifecycle on the shared tills, cash, tenders and receipts.
5. **G4 Payment integrations (Phase 5).** Per provider (MTN, then Airtel, then Zamtel): simulated F1–F15, then sandbox, then a declared settlement model.
6. **G5 Production money (Phase 5).** Legal confirmation (V6), provider approval (V7 or equivalent), controls, restore drill, pen test, and the two-approver initiation switch (00 §8).

**Nothing unlocks automatically** when a phase begins: each capability needs its decision and its passing tests.

**Merchant pilot (V26, Proposed).**
- **When:** after G1.
- **Scope:** **cash only** unless V25 is decided. Scanpay never touches the money.
- **Entry conditions:**
  - DEC-31 roles
  - a ZRA receipt position
  - a tested restore
  - data-protection basics
  - tenant-isolation tests passing with the real roles
- **Its aim:** to prove businesses can run on Scanpay as their POS.

**Money rule:** no Scanpay-initiated or Scanpay-held money before G5. Every included feature must be complete and supportable end to end.

## 7. Business model hypotheses

These are hypotheses to test, not established revenue:

- Transaction-linked revenue, where provider and commercial agreements allow.
- Merchant subscriptions for advanced tools.
- Premium reporting, invoicing and staff management.
- Partner services integrated into the platform.

Each is tested against merchant willingness to pay, provider agreements, operating cost, regulation and competing alternatives.

## 8. Risks and mitigations

| Risk | Mitigation |
| --- | --- |
| Duplicate or incorrect payments | Idempotency, ledger invariants, concurrency tests, reconciliation |
| Provider timeouts or missing callbacks | Explicit pending states, status enquiries, recovery jobs |
| Exposed credentials | Secret rotation, managed secret store, restricted access |
| Over-broad first delivery | Release gates, feature flags, bounded first release |
| Costly messaging infrastructure | Staged delivery, media cost estimates, capacity tests |
| Wrong regulatory assumptions | Phases 1–4 move no money; V6 legal confirmation before Phase 5 goes beyond sandbox |
| Old system keeps moving money after the new one goes live | Revoke legacy credentials now; disable old payment initiation before go-live (00 §6) |
| Performance work breaking correctness | Financial invariants as non-negotiable test conditions |
| Pilot merchants need ZRA Smart Invoice receipts | ZRA position before the pilot (V26) |
| Building before decisions settle (no freeze gate) | OPEN-CODE: safe defaults only; V21; migration review |
| POS accidentally depends on a provider | V22 rule; the dependency boundary in 04 §8.4; the review test in §1 |
| Provider behaviour differs between MTN, Airtel, Zamtel and cards | Shared domain with per-provider adapters; each passes the 00 §4 failure matrix before enablement |

## 9. Assumptions and open decisions

| Decision | Proposed starting point | Status |
| --- | --- | --- |
| Initial geography | Zambia | Assumption |
| Initial provider | MTN Mobile Money first, subject to current integration and commercial terms; Airtel Money, Zamtel Kwacha and cards follow (GD-1) | Assumption — confirm |
| Backend language | Rust | Decided |
| Primary datastore | PostgreSQL | Proposed |
| Architecture | Modular monolith with separable domain boundaries | Proposed |
| Mobile app | New native Android app in Kotlin with Jetpack Compose, in a separate client repo (decided by Mwapsam 26 Dec 2026, replacing GD-4's React Native with Expo); an iOS client is Open | Decided (Android); iOS Open |
| Legacy data | None migrated; users re-register; old obligations settled outside the new ledger (GD-3, 00 §6) | Decided |
| Hosting | Infratel Zambia, subject to confirming arrangement, data location, security controls, backups and DR (GD-4) | Selected — confirmation pending |
| ZRA integration | Confirm eligibility and certification before live tax submission | Open |
| Launch targets | Set from pilot size, baselines and business constraints | Open |
| Integration model | Evaluate direct integrations vs a payment aggregator in discovery; Instacom Payment Solutions was previously considered but is not selected or verified | Open — blocks G4 |
| Card acquirer or processor | Select partner; confirm card-data scope | Open — blocks card sub-gate |
| Regulatory pathway | BoZ licence and BoZ sandbox removed as product requirements (15 Dec 2026); V6 legal confirmation and provider approvals before Phase 5 goes beyond sandbox | Decided (product owner); 00 GD-2 to be updated by its owner |
| Pilot scope | Cash-only merchant pilot after G1 (V26) | Proposed — product + compliance |
| Database operation | PostgreSQL run by Scanpay itself, not a provider-managed service | Decided 21 Oct 2026 |
| Business roles (DEC-31) | Owner, Manager, Finance, Cashier, Viewer; custom roles deferred | Decided 17 Dec 2026 (Mwapsam) |
| Collecting during KYB review (DEC-34) | Off by default | Open — product + compliance |
| Limit structure and values (DEC-35) | Per transaction, daily, monthly, cumulative; values as configuration; refuse when undefined | Open — product + compliance |
| Approval policy and sole-Owner businesses (DEC-23, N1) | Versioned policies; sole-Owner fallback only if explicitly approved | Open — product + security; N1 blocks refunds for most pilot merchants · N1 decided for POS cash refunds, variances and held offline sales, 27 Dec 2026 (a sole active member self-approves; confirmed 28 Dec 2026); provider refunds Open |
| Refund vs reversal wording; payment labels (C1, C5, C6) | As in RFD-01 and PAY-05 | Open — product |
| Till, float, cash differences, cash refunds (DEC-37) | No rounding; supervisor approval for every refund and variance; block cash while a provider tender is unresolved (Phase 5) | Open — product + finance · cash in and out decided 27 Dec 2026 (recorded at once, approved before close) |
| Status expiry, Discover, moderation (DEC-36) | Separate policies before G2 | Open — product |
| Chart of accounts; whether Scanpay holds funds (DEC-01, DEC-18) | Phases 1–4 hold no funds. Phase 5 intended MTN design: held in transit, not operational before V6 + V7 (design notes) | DEC-18 decided as intended design; DEC-01 Open — finance |

### POS-first register (copied word for word from 06 §6)

**Decided (product owner):** V1 POS-first, unified platform, retail first (15 Dec 2026), amended 17 Dec 2026: four products (Retail, Restaurant, Fuel, Transit), one per organization, each its own lifecycle as a module inside `retail`; Phase 4 order Restaurant, Transit, Fuel (order amended 30 Dec 2026; amended specs Proposed; Phase 4 started by owner override, 26 Dec 2026) · V22 provider-agnostic, payments in Phase 5 (15 Dec 2026) · freeze process removed (15 Dec 2026) · backend-only repo; TDD, SOLID, KISS (17 Dec 2026) · V20 open-sale lifecycle (17 Dec 2026, CR-V20).

**Proposed:** OPEN-CODE (engineering lead) · PROV (engineering lead + compliance) · V19 destination versioning (Phase 5) · R-7y seven-year transaction records (Phase 5).

| ID | Decision | Owner | Blocks | Safe default until decided |
| --- | --- | --- | --- | --- |
| V4a | Product catalogue and prices: **retail (decided by Mwapsam 18 Dec 2026)**. Minimum Phase 1 product contract defined in 04 §8.4 | Engineering lead + product | — | Decided |
| V4b | Inventory and stock movements: commerce or retail | Engineering lead + product | Phase 2 stock | **Decided 19 Dec 2026 (Mwapsam): retail**, beside its products and sales, so a sale's stock movement is written in the sale's own transaction. Stock itself is not built yet |
| V20 | Void policy. **Decided 17 Dec 2026 by Mwapsam (CR-V20):** an open-sale lifecycle. A sale is created open, completed by its tender, or voided while open with a reason; void permission per DEC-31 (Owner and Manager; a Cashier only their own sales). Reason codes: free-text reason required until a code list is needed | Product | — | — |
| V29 | Sale completion and cash tender semantics (04 §8.4) | Product + finance | Sale completion | 04 §8.4 defaults |
| V23 | Sales tax: inclusive or exclusive; rates; exempt items. **Decided 25 Dec 2026 (Mwapsam), recorded only: prices include tax; one percentage rate per organization, start-dated and changeable, set by the Owner. Exempt and zero-rated items are not decided** | Product + finance | Tax lines | Prices as entered; no tax breakdown until built |
| V24 | Customer records: owner and data-protection basis. **Owner and shape decided 24 Dec 2026 (Mwapsam): commerce, name, optional phone and note, informed flag, erasable; the legal basis is not settled** | Product + security | Customers (Phase 2+) | Walk-in sales unless a sale names a customer (built 25 Dec 2026) |
| V25 | Recording non-cash tenders: who, evidence, label | Product | Recorded tenders, pilot included | **Decided 23 Dec 2026 (Mwapsam, adopting a recommendation):** tender types are cash and `recorded_external`; split tenders are allowed (several tender lines settle one sale); any member who may take a sale's tender records one (cashiers and above, by their sale permissions); the payment method is recorded with an external reference where there is one (not required); labelled "recorded by cashier", never provider-verified and never counted as till cash; reported apart from verified payment totals; change is worked out against the cash portion only; audited and reported separately, with no extra approval or limit. Provider-verified states arrive in Phase 5. **Not built yet:** until it is, cash only |
| V28 | Receipt numbering scope, format, offline provisional references, reprints. **Offline part decided 25 Dec 2026 (Mwapsam): provisional reference `P-<till code>-<device counter>`, linked to the final number** | Product + engineering | Before Phase 3 | Server-issued, organization-unique, online only |
| V17 | Offline sync contract and conflict resolution. **Partly decided 25 Dec 2026 (Mwapsam): 72 hours, review queue resolved by Owner or Manager, flagged conflicts accepted at the price paid; API shape open** | Product + engineering | Phase 3 | Online only |
| U6 | Branches | Product | Branch tables | **Decided 23 Dec 2026 (Mwapsam, adopting a recommendation):** a minimal branch model: an organization has one or more branches and always a default one; users, tills and operational transactions are attributable to a branch; reports and exports can be organization-wide or per branch; branch access respects organization isolation and permissions, and roles stay organization-wide (DEC-31 unchanged: a member sees every branch); creating, changing and assigning branches is audited. Stock stays one level per organization: branch inventory and transfers are a separate later decision. **Slice 1 built 24 Dec 2026** (branches and the default branch, tills in a branch, moving a till); **not built yet:** the branch on sales and till sessions, reports and exports by branch, a member's home branch. Receipts keep `B01` · **Amended 27 Dec 2026 (Mwapsam): stock per branch** (`docs/decisions/2026-12-27-android-design-alignment.md`; not built yet) |
| DEC-31 | Roles: Owner, Manager, Finance, Cashier, Viewer (decided 17 Dec 2026) | Mwapsam | Permissions | Decided |
| DEC-37 | Till and cash rules: rounding, variance and refund thresholds | Product | Cash-up and refunds | No rounding; supervisor approval for every refund and variance · **Partly decided 27 Dec 2026:** cash in and out partway through a shift is recorded straight away and approved before close (`docs/decisions/2026-12-27-android-design-alignment.md`; not built yet) |
| V26 | Merchant pilot: entry conditions, success measures, ZRA | Product + compliance | The pilot | No pilot |
| V27 | Ledger scope before Phase 5 | Product + finance | Finance posting | No posting; reports from read models |
| V21 | Migration stream until G5: resettable or forward-only | Engineering lead + security | Migration policy | Strictly forward-only |
| V5 | Restaurant open orders, bills and split bills (Restaurant module). **Decided 26 Dec 2026 (Mwapsam, adopting every recommended option):** Phase 4 starts by owner override (G1 and G2 not passed); the first slice is the `product` setting, tables and open orders, then modifiers, kitchen tickets, bills and split bills, one slice each. An open order is the work and a bill is the money: a bill is produced from an order, freezes its lines, prices and tax (the V23 rate in force when the bill is produced) and is what tenders attach to; a bill can be voided before any tender, which reopens the order; a fully paid bill completes, gets a receipt number and takes stock out as a retail sale does. Split bills: at billing, by lines or into N equal parts (the last part takes the rounding remainder), each part its own bill with its own receipt, tenders and tax; no re-split once any part has a tender. A table is a named place per branch, free or open; an order sits at one table or none (takeaway); no floor plans, merging or moving. Modifiers are named, carry a price change kept on the line as at that time, and are not stock items. Sending an order writes a kitchen ticket (what, when); lines added later make a new ticket; the API records and lists tickets, and printing, display screens and course timing stay with clients. A tracked menu item (V4a) takes units out when its bill completes; recipes and ingredients are not decided. Not decided: tips and service charges, moving or merging tables, V30. **Corrections after tender, decided 2 Jan 2027 (the project manager's list, task 47: "it works as Retail refunds do"):** dishes of a paid bill are refunded, approved with a manager's PIN, and paid in cash from an open drawer; the bill never changes. | Product + engineering | Phase 4 Restaurant | Decided |
| V3 | Fractional quantities (litres dispensed, Fuel module) | Product + engineering | Phase 4 Fuel | Integer quantities |
| V2 | Where transit ticketing lives (ten-domain rule); recommended: a module inside `retail` | Engineering lead + product | Phase 4 Transit | — |
| V30 | Changing an organization's product after onboarding: migration and historical-data strategy | Product + engineering | Product switching | Not supported; the product is fixed at onboarding |
| V31 | Corrections to a fuel transaction after tender (wrong quantity, wrong transaction or attendant) | Product + finance | Fuel corrections | Not supported; void only before tender (V20) |
| V32 | Restaurant guests' web app: a guest scans the QR code at their table, sees the menu, orders, splits the bill and pays. **Decided 31 Dec 2026 (Mwapsam):** one QR-order till per branch, chosen by the Owner or a Manager, with an open session, and no QR orders while it is closed; staff confirm a sitting's first order and later ones go straight to the kitchen; staff can close a sitting, after which it takes no more orders; guests split by items (a dish can be shared), equally, or one pays all, in several payments that never pass what is owed. Unsent orders are kept on the waiter's phone. Paying in the web app is deferred until G5. Also decided that day: a waiter confirms each new phone's first order; guests at a table a waiter is already serving see the menu and are told to ask them; QR ordering starts again when the same till is next opened (`docs/decisions/2026-12-31-restaurant-menu-guest-ordering-migration-design.md`, approved). **Still open:** the web framework (with ADR-016) | Product + engineering | Table QR codes, guest menu, guest orders, guest bill | `off` in every branch until an Owner or Manager switches it on. The API is built: bill shares (1 Jan 2027, migration `20270101000000`, approved) and guest ordering (2 Jan 2027, migration `20270104000007`, approved by Mwapsam 2 Jan 2027). No payment in the web app |
| V33 | Restaurant menu: groups, made in kitchen or bar, choices the waiter must ask, off today. **Decided 31 Dec 2026 (Mwapsam, approving the drawn screens):** as drawn. A dish is in one group and made in the kitchen or the bar; a choice is a question with answers, and the waiter must pick one; a dish can be taken off the menu for the day. Tables in migration `20261231000000` (approved 31 Dec 2026); commands and endpoints built 31 Dec 2026 (not deployed) | Product + engineering | Menu groups and choices | Extras stay one list for every dish |

**Phase 5 only** (design input: `docs/findings/2026-12-15-payment-settlement-design-notes.md`; none blocks Phases 1–4): SM and DEC-18 (decided as intended design) · V6 legal confirmation · V7 MTN written approval · V8–V16 payout, float, refund, commission, Zamtel, safeguarding, rounding, fraud · V18 Airtel · MTN refund support · DEC-34, DEC-35.


**Dependencies for Phases 1–4:** the Phase 1 entry conditions (06 §2A: 00 updated through CR-00-01, accountable owners for the external documents, DEC-31 and ADR-017 decided, the shared-domain specification written in 04 and reviewed, 01–06 reviewed as a set, then the specs accepted and Phase 1 authorised as separate decisions; migration review enforced before the first migration), the other decisions in the register above, Infratel hosting confirmation, a ZRA position for the pilot. **Dependencies for Phase 5:** written provider contracts (MTN first), completed provider capability matrices (00 §4), finance sign-off on the ledger and settlement model, Infratel hosting confirmation; confirmation of MTN callback authentication and status-enquiry support; applicable KYC, privacy, payments and tax requirements; an operating budget, pilot scope and support capacity.

## 10. Acceptance criteria for this PRD

- [ ] The POS-first scope, phases and priorities (§2, §6) agreed.
- [ ] Phase 1 explicitly bounded (cash only; no customers; no split tenders).
- [ ] Financial and security invariants accepted by business and engineering.
- [ ] Release gates and success measures agreed.
- [ ] Every regulatory and provider assumption has a named owner.
- [ ] Remaining decisions recorded, not silently assumed.

## 11. Cross-references

- **00 Product and Financial Integrity Contract** — canonical states, commit boundary, provider failure matrix, invariants; governs 01–06.

* **02 Application Flow** — journeys, transaction states, retries, failures, recovery.
* **03 Design Brief** — brand, UX, accessibility, screens (owned by the client repos).
* **04 Backend Schema** — entities, ledger invariants, constraints, data ownership.
* **05 TRD** — Rust architecture, APIs, security, performance, integrations.
* **06 Implementation Plan** — sequence, testing, dependencies, gate criteria.
