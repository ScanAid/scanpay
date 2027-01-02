# Scanpay 04 — Backend Schema

Oct 18, 2026 · @TCS · v1.3, 17 Dec 2026

## 1. Conventions and domain boundaries

This is the proposed PostgreSQL data model for the new, greenfield Rust modular monolith; nothing is inherited from the old database (00 GD-3). It is a design to review. The ledger part is built only after finance signs off the accounting model (00 §5), in Phase 5 (V27).

**Governed by 00.** States, commit boundary (T1–T4) and invariants I1–I11 are defined in the 00 Product and Financial Integrity Contract; this schema is how they are enforced. Payment tables are provider-neutral (00 GD-1): MTN Mobile Money is the first adapter; Airtel Money, Zamtel Kwacha and cards add rows, not tables. Limits and eligibility (Phase 5) are configuration (00 GD-2).

*Business summary.* Money is recorded in a double-entry ledger that cannot be edited, only added to. Every payment, payout and reversal can be traced from the customer's tap to the ledger line and the MTN reference.

**Version 1.3 (17 Dec 2026): POS-first.**
- **Retail first.** Retail (§8.4) is the core of Phases 1–4 and owns the sale and its allocations.
- **Phase 5 tables.** The payment, ledger and settlement tables (§3, §8.1, §8.3) are kept unchanged as Phase 5 design.
- **Settlement design.** Collect-then-disburse, payables and disbursements are **not** in these tables. They are Phase 5 input in `docs/findings/2026-12-15-payment-settlement-design-notes.md`, added only when a provider integration is built.
- **No freeze gate.** Rule OPEN-CODE applies (06 §2A).

**Version 1.2 (21 Oct 2026).** The data model is now organized by the ten domains of [Architecture Baseline 2.0](https://claude.ai/artifact/3TaqDBgNAXW9Y8P6cUW3xS). Sections 2–6 keep the payment, ledger and integrity design from 1.1, which 00 governs, but their module names predate the domains: the mapping below governs wherever they differ. Section 7 indexes the detailed domain drafts; section 8 specifies the seven domains not yet drafted, at design level. Nothing here is approved for migration; each domain is built under rule OPEN-CODE (06 §2A). PostgreSQL is self-managed by Scanpay. 21 Oct 2026: consistency fixes (cross-schema FKs removed from §3 SQL, tenant column, overdue derived, messaging gate).

### Module-to-domain mapping (governs)

| 1.1 module or table | Baseline 2.0 domain and record | Change |
| --- | --- | --- |
| `identity.users`, credentials, devices, sessions, otp\_challenges | `shared` | §8.0 (Draft 0.1, Proposed). Memberships and roles are not here: `organization` |
| `identity.businesses` | `shared.organizations` | Column `business_id` everywhere becomes `organization_id` |
| `identity.memberships` (roles owner, manager, finance, cashier) | `organization.memberships` | Five roles: Owner, Manager, Finance, Cashier, Viewer (DEC-31, decided 17 Dec 2026; Manager is the POS supervisor). Organization 0.4 §3 needs the same change. **Built 18 Dec 2026** (migration `20261218000000`; self-review approved by Mwapsam 18 Dec 2026, merges once CI passes on the pull request): `org_access_heads`, `memberships`, `membership_transitions`, `roles`, `permissions`, `role_permissions`, `command_keys` and `member_permissions_v1` as 0.4 §3.1–3.3, §3.5, §3.8 and §7, except: roles are keyed by their text code (`memberships.role_code`), not a uuid (decided 18 Dec 2026); permission codes are 05 §2's (Proposed); no invitations (CR-4 lookup first), no delegable grants (0.4 §3.6) and no `branch_scope` yet (U6, decided 23 Dec 2026, keeps roles organization-wide). The founder's Owner membership is written by `activate_founding_membership`, a system command keyed by the `organization.created` event id. **Invitations and the team built 19 Dec 2026** (migration `20261219000002`, self-review approved by Mwapsam 19 Dec 2026, merges once CI passes on the pull request): `invitations` (`organization_name` snapshot for the invitee, `phone_e164`, `role_code`, `status` `pending`, `accepted`, `revoked` or `expired`, inviter, `expires_at` 7 days on (Proposed), the ending columns and the accepted `membership_id`; one pending invitation per phone and organization; ends once). The invitee reads, through policy `invitee_read`, pending invitations to their own verified phone (`shared.user_identifiers_v1`) and the ones they accepted. Commands: `invite_member`, `revoke_invitation`, `accept_invitation` (keyed to the user, on the runner `run_for_invitee`; publishes `membership.activated`), `change_member_role` (`membership.role_changed`) and `change_member_status` to suspend, reinstate or remove (`membership.status_changed`), each locking the access head and moving it by one. **TEAM-05 built 20 Dec 2026** (migration `20261219000009`, self-review approved by Mwapsam 20 Dec 2026): permission `team.approve` (Owner) and `role_change_requests` (`kind` `role_change`, naming the membership and the role it changes from, or `invitation`, naming the phone; `to_role_code`; requester; `status` `pending`, `applied`, `rejected`, `lapsed` with a `lapse_reason`, or `withdrawn`; the deciding `approval_ref`; one pending request per member and per phone; ends once). A change to or from Owner or Finance, invitations included, consumes the caller's step-up (§8.0); a sole active Owner then applies it, and with two or more active Owners it opens a request and publishes `role_change.requested`. `apply_role_change`, a system command keyed by workflow's `approval.decided`, rechecks the request (the requester still an active Owner; the member still in the role it started from; no pending invitation to the phone) and applies it with a `system` history row naming the approval, or ends it `rejected` or `lapsed`. `withdraw_role_change` (the requester) publishes `role_change.withdrawn`. **Open for seven days (built 2 Jan 2027; the number is the answer on the project manager's list, task 32; migration `20270104000013`, approved by Mwapsam 2 Jan 2027):** a request made seven days ago or more is not listed, and workflow refuses to decide it (`approval_expired`). workflow alone judges the time, when the decision is made: `role_change.requested` carries `requested_at`, which becomes the approval's `created_at`, so an approval given in time is applied however late the worker brings it. The request ends `expired`, with no approval, when a new request for the same member or phone replaces it, as an invitation does, and publishes `role_change.expired`, on which workflow supersedes its approval; until it is replaced both rows stay `pending`, undecidable. The ending trigger refuses `expired` before the seven days are over |
| `identity.payout_destinations` | `organization.settlement_accounts` | Provisional on DEC-18; never edited in place (Organization 0.4 §4.6) |
| `identity.merchant_qr_codes` | `payments.qr_codes` | Moved to payments (§8.1) |
| `kyc.*` | `organization.kyb_*` | States: draft, submitted, in\_review, more\_info\_needed, approved, rejected, withdrawn; KYB approval never enables collection (Organization 0.4 §4.2) |
| `ledger.*` | `finance` | Same tables and invariants; schema renamed (§8.3) |
| `contacts.*`, `invoicing.*` | `commerce` | Issued invoices never edited: revisions after issue become approved adjustments (§8.2) |
| `notify.*` | `notifications` | §8.6 |
| `messaging.*` | `messaging` | Adds record cards, assignment and status posts (§8.5) |
| `ops.approvals` | `workflow` | Workflow Draft 0.3. **Built for cash-up variances only (19 Dec 2026, migration `20261219000003`, self-review approved by Mwapsam 19 Dec 2026, merges once CI passes on the pull request):** `workflow.approval_requests` (`kind` `till_variance`; `subject_id` the till session, `subject_ref` the count it approves; `currency`, `amount_minor` the variance; `requested_by_user_id` the counter; `status` `pending`, `approved`, `rejected` or `superseded`; decided once, with `decided_by_user_id` and a reason of 1–500 characters when a person decides; one pending request per session, one request per count) and `workflow.command_keys`. Opened by consuming retail's `till_session.variance_held`; ended `superseded` by a newer held count or by consuming `till_session.variance_cleared` (a matching recount closed the session); decided by `approve_request` or `reject_request` (`cash.approve`; never the counter, R7, unless the organization has a single member), which publish `approval.decided`. An approval moves no money (R4). **Kind `member_role_change` (TEAM-05, built 20 Dec 2026, migration `20261219000010`, self-review approved by Mwapsam 20 Dec 2026):** opened by consuming organization's `role_change.requested`, with no currency or amount and the `subject_user_id` the change is about; decided only with `team.approve`, never by the requester or that member, approval only with the approver's step-up; superseded by consuming `role_change.withdrawn` |
| `ops.cases` | `support` (cases, disputes); `payments.escalations` (unresolved payments) | §8.1, §8.6 |
| `ops.reconciliation_*` | `finance` (statements, matches, reconciliation cases) | §8.3 |
| `platform.outbox_events`, `audit_log`, jobs | `shared` | Contract requirements CR-1, CR-8, CR-9; §8.0.6–§8.0.7 (Draft 0.1, Proposed) |
| `platform.idempotency_keys` | Per-domain `command_keys` | Organization 0.4 §3.8 is the reference design |
| `platform.limit_policies`, `pilot_eligibility` | `organization.limit_definitions`, `limit_requirements`, `eligibility_decisions`; `payments.limit_windows`, `limit_reservations` | Policy in organization, atomic enforcement in payments (§8.1) |
| `platform.regulatory_reports` | Reporting read models | Not a domain; never writes business records |

### Conventions

- One PostgreSQL database, one schema per Baseline 2.0 domain (shared, organization, workflow, messaging, commerce, payments, retail, finance, notifications, support), each with its own producer role that writes only that schema.
- Primary keys: UUIDv7 (time-ordered) generated in Rust.
- Money: `amount_minor BIGINT` (ngwee) + `currency CHAR(3)`; never floating point. ZMW only at launch.
- Timestamps: `TIMESTAMPTZ`, stored UTC, displayed Africa/Lusaka.
- States: PostgreSQL enums or `TEXT` with `CHECK` constraints mirrored by Rust enums; transitions enforced in the domain layer and guarded in SQL (`UPDATE … WHERE state = $expected`).
- Every mutable table has `created_at`, `updated_at`, and `version INT` for optimistic concurrency where needed. Tenant tables carry organization\_id; row-level security keyed to `SET LOCAL app.organization_id` is forced on every base table (I9; ADR-015, Proposed). There are no cross-schema foreign keys (Baseline 2.0 §5.3): references to another domain are stored as refs and checked at command time through that domain's contract views.
- Financial and audit tables are append-only: no `UPDATE` or `DELETE` grants for the application role.
- PII columns flagged in a data catalogue with retention class (05 §4).

### Domain ownership

| Module | Owns | Reads from (via module API, not direct joins) |
| --- | --- | --- |
| identity | users, devices, sessions, businesses, memberships, roles | — |
| kyc | KYC applications, documents, decisions | identity |
| payments | payment intents, provider attempts, callbacks, payouts, refunds | identity, kyc, ledger |
| ledger | accounts, journal entries, postings, balances | — |
| notify | notifications, deliveries, preferences | identity |
| contacts | contacts, discovery settings | identity |
| invoicing | invoices, lines, revisions, allocations | identity, payments |
| messaging | conversations, members, messages, media, calls | identity |
| ops | cases, approvals, reconciliation runs and breaks | all (read) |
| platform | outbox, idempotency keys, audit log, jobs | — |

Superseded by the mapping above and Baseline 2.0 §5: domains interact only through commands, outbox events and read-only contract views; no cross-schema foreign keys; no domain writes another's tables.

## 2. Identity, businesses and KYC

Users are people; businesses are tenants that users join through memberships with roles, so every business-scoped row carries `business_id` for isolation.

| Table | Key columns | Constraints and notes |
| --- | --- | --- |
| `identity.users` | id, phone\_e164, display\_name, status (`active`, `locked`, `closed`), created\_at | `UNIQUE(phone_e164)`; phone is PII |
| `identity.credentials` | user\_id, kind (`passcode`, `device_key, passkey), secret_hash or public_key`, updated\_at | Argon2id hashes or public keys only; biometric data is never received or stored — biometrics only unlock a device-held key |
| `identity.devices` | id, user\_id, platform, push\_token, trusted\_at, revoked\_at | One active trust per device |
| `identity.sessions` | id, user\_id, device\_id, refresh\_token\_hash, expires\_at, revoked\_at | Index `(user_id) WHERE revoked_at IS NULL` |
| `identity.otp_challenges` | id, phone\_e164, purpose, code\_hash, attempts, expires\_at | Short TTL; attempt cap |
| `identity.businesses` | id, legal\_name, trading\_name, scanpay\_handle, status (`draft`, `active`, `suspended`, `closed`), kyc\_tier, created\_by | `UNIQUE(scanpay_handle)`; `active` requires approved KYC |
| `identity.memberships` | business\_id, user\_id, role (`owner`, `manager`, `finance`, `cashier`), status | `PRIMARY KEY(business_id, user_id)`; at least one owner |
| `identity.merchant_qr_codes` | id, business\_id, payload\_ref, status, issued\_at, revoked\_at | QR encodes a reference, never an account number |
| `identity.payout_destinations` | id, business\_id, provider, msisdn\_e164, verified\_at, status | Changes trigger KYC re-review (02 §2) |
| `kyc.applications` | id, business\_id, state (`draft`, `submitted`, `under_review`, `more_info_required`, `approved`, `rejected`, `suspended`), tier\_requested, submitted\_at | One open application per business (partial unique index) |
| `kyc.documents` | id, application\_id, doc\_type, storage\_key, sha256, uploaded\_by, uploaded\_at | Files in encrypted object storage; DB holds reference + hash |
| `kyc.decisions` | id, application\_id, reviewer\_id, decision, reason, decided\_at | Append-only |
| `kyc.document_access_log` | document\_id, actor\_id, reason, at | Every view logged |

**Assumption:** the KYC document types and tier limits are configuration (`kyc.tier_policies`), not hard-coded, until confirmed against Zambian requirements and MTN terms.

## 3. Payments and ledger (Phase 5)

> **Phase 5 design.** Kept as input; nothing here is built in Phases 1–4. Settlement models, payables and disbursements are in the design notes, not here.

The ledger is the single financial truth: balanced, append-only journal entries, written in the same transaction as the payment state change that causes them, with database constraints that make a double posting impossible.

### Payment tables

| Table | Purpose | Key constraints |
| --- | --- | --- |
| `payments.providers` | Registry: provider code (`mtn_momo`, `airtel_money`, `zamtel_kwacha`, `card_{partner}`), method, enabled environments, stop-rule settings | Enabled per environment only after its gate |
| `payments.payment_intents` | One customer payment to one business | `UNIQUE(payer_user_id, idempotency_key)`; state per 00 §2.1; `amount_minor > 0` |
| `payments.provider_attempts` | Each external interaction (request, query, disbursement, refund) | Separate columns for `request_reference` (ours), `provider_transaction_id`, `correlation_id`; `UNIQUE(provider, request_reference, kind)` |
| `payments.provider_callbacks` | Every inbound callback, raw, with authentication result | Stored before processing; dedupe by `(provider, payload_hash)` |
| `payments.provider_evidence` | Verified outcomes (00 §2.3) | Immutable; `UNIQUE(provider, request_reference, outcome_source, source_ref)`; `no status column — processing decisions live in payments.evidence_dispositions` |
| `payments.state_transitions` | Append-only history for intents, payouts, refunds | Never updated |
| `payments.payouts` | Disbursement to a merchant payout destination | State per 00 §2.5; `UNIQUE(business_id, idempotency_key)` |
| `payments.refunds` | Money returned to the customer through a provider | State per 00 §2.6; own idempotency key and request reference; cumulative ≤ original (I8) |
| `ledger.reversals` | Internal corrections (00 §2.7) | Requires case ID and approval ID; approver ≠ proposer |
| payments.evidence\_dispositions | Append-only processing decisions per evidence row: verified, applied, superseded, conflicting, rejected | Actor, reason, time; latest row is current status; evidence row itself never changes (00 §2.3) |
| payments.provider\_capabilities | Versioned capability declaration per provider (00 §4 matrix): idempotent re-submission, not-found meaning, finality, stop rules | Read by the adapter at runtime; changes reviewed and audit-logged |

```sql
CREATE TYPE payments.intent_state AS ENUM (
  'created','submitting','pending_customer','uncertain',
  'under_review','succeeded','failed','rejected');

CREATE TABLE payments.payment_intents (
  id                     UUID PRIMARY KEY,
  payer_user_id          UUID NOT NULL,      -- ref to shared users; checked via contract view, no cross-schema FK
  business_id            UUID NOT NULL,      -- ref to the organization; checked via contract view, no cross-schema FK
  amount_minor           BIGINT NOT NULL CHECK (amount_minor > 0),
  fee_minor              BIGINT NOT NULL DEFAULT 0 CHECK (fee_minor >= 0),
  currency               CHAR(3) NOT NULL DEFAULT 'ZMW',
  provider               TEXT NOT NULL REFERENCES payments.providers(code),
  request_reference      UUID NOT NULL,      -- persisted in T1, reused for every query
  state                  payments.intent_state NOT NULL DEFAULT 'created',
  idempotency_key        TEXT NOT NULL,
  request_fingerprint    BYTEA NOT NULL,     -- 00 §4 idempotency
  invoice_id             UUID NULL,
  refunded_minor         BIGINT NOT NULL DEFAULT 0,
  refund_reserved_minor  BIGINT NOT NULL DEFAULT 0,
  next_check_at          TIMESTAMPTZ NULL,
  check_attempts         INT NOT NULL DEFAULT 0,
  created_at             TIMESTAMPTZ NOT NULL DEFAULT now(),
  updated_at             TIMESTAMPTZ NOT NULL DEFAULT now(),
  UNIQUE (payer_user_id, idempotency_key),
  UNIQUE (provider, request_reference),
  CHECK (refunded_minor >= 0 AND refund_reserved_minor >= 0
         AND refunded_minor + refund_reserved_minor <= amount_minor)  -- I8 backstop
);
-- state, refunded_minor and refund_reserved_minor change only through
-- transition and refund functions that lock this row (00 §5 privilege model).
CREATE INDEX ON payments.payment_intents (next_check_at)
  WHERE state IN ('submitting','pending_customer','uncertain');
CREATE INDEX ON payments.payment_intents (business_id, created_at DESC);
```

There is no `reversed` flag: refunds and reversals are their own records, and an intent's net position is derived from them (00 R5).

### Ledger tables

| Table | Purpose |
| --- | --- |
| `ledger.accounts` | id, code, kind (`asset`, `liability`, `revenue`, `expense`), owner\_type, owner\_id, currency, status |
| `ledger.journal_entries` | id, source\_type, source\_id, purpose, effective\_at, created\_by — one business event |
| `ledger.postings` | id, journal\_entry\_id, account\_id, amount\_minor (signed: + debit, − credit), currency |
| `ledger.account_balances` | account\_id, balance\_minor, last\_posting\_id, version — maintained in the same transaction |

```sql
CREATE TABLE ledger.journal_entries (
  id           UUID PRIMARY KEY,
  source_type  TEXT NOT NULL,   -- 'payment_intent','payout','refund','reversal','reconciliation'
  source_id    UUID NOT NULL,
  effect       TEXT NOT NULL,   -- 'collection_success','payout_reserve','refund_complete',...
  fingerprint  BYTEA NOT NULL,  -- hash of lines, accounts, currency, evidence
  evidence_id  UUID NULL,       -- ref to payments evidence; no cross-schema FK
  approval_id  UUID NULL,       -- ref to a workflow approval; no cross-schema FK
  effective_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  created_by   UUID NULL,
  UNIQUE (source_type, source_id, effect),                    -- I3
  CHECK (evidence_id IS NOT NULL OR approval_id IS NOT NULL)  -- I10
);

CREATE TABLE ledger.postings (
  id               UUID PRIMARY KEY,
  journal_entry_id UUID NOT NULL REFERENCES ledger.journal_entries(id),
  account_id       UUID NOT NULL REFERENCES ledger.accounts(id),
  amount_minor     BIGINT NOT NULL CHECK (amount_minor <> 0),  -- sign convention set by finance
  currency         CHAR(3) NOT NULL
);

-- I1: balancing enforced at commit
CREATE CONSTRAINT TRIGGER journal_balanced
  AFTER INSERT ON ledger.postings
  DEFERRABLE INITIALLY DEFERRED
  FOR EACH ROW EXECUTE FUNCTION ledger.assert_entry_balanced();

-- I2 / P0-2: tables owned by scanpay_ledger; scanpay_app has no direct
-- INSERT/UPDATE/DELETE. All writes go through:
--   ledger.post_entry(source_type, source_id, effect, evidence_id,
--                     approval_id, lines jsonb) RETURNS uuid
-- SECURITY DEFINER, fixed search_path. On a duplicate effect key it
-- compares fingerprints: identical -> return existing id (replay);
-- different -> RAISE integrity incident.
```

### Account map (proposed)

| Account | Kind | Meaning |
| --- | --- | --- |
| `provider_cash:{provider}:collection` | asset | Funds held in Scanpay's collection account at each provider (MTN first) |
| `provider_cash:{provider}:disbursement` | asset | Funds available for payouts and refunds at each provider |
| `merchant_payable:{business}` | liability | Owed to a merchant; cannot go negative (I6) |
| `merchant_payout_reserved:{business}` | liability | Reserved for an in-flight payout |
| `refund_reserved:{business}` | liability | Reserved for an in-flight refund |
| `fee_revenue` | revenue | Scanpay fees, if a fee model is adopted |
| `suspense` | liability | Unexplained differences; every balance here has an open case |

Account names, directions and settlement treatment are placeholders until finance approves the accounting model (00 §5). Customer stored-value wallets are **not** enabled: holding customer balances likely requires regulatory authorisation. The account model supports them (`customer_wallet:{user}`) if that is later confirmed.

### Example postings (illustrative amounts; fee model is an open decision)

| Event | Debit | Credit |
| --- | --- | --- |
| Collection succeeds (T4), K 100.00, fee K 1.00 | provider\_cash:mtn\_momo:collection 100.00 | merchant\_payable 99.00; fee\_revenue 1.00 |
| Payout reserved | merchant\_payable 99.00 | merchant\_payout\_reserved 99.00 |
| Payout verified paid | merchant\_payout\_reserved 99.00 | provider\_cash:mtn\_momo:disbursement 99.00 |
| Payout verified failed | merchant\_payout\_reserved 99.00 | merchant\_payable 99.00 |
| Refund approved, K 99.00 | merchant\_payable 99.00 | refund\_reserved 99.00 |
| Refund verified complete | refund\_reserved 99.00 | provider\_cash:mtn\_momo:disbursement 99.00 |
| Reversal of a wrong posting | mirror of the original entry | mirror of the original entry |

Who bears the fee on a refund is an open commercial decision; the table shows the merchant's net amount only.

### Ledger invariants (tested in 06 §5)

1. **I1 Balanced** — deferred constraint trigger above.
2. **I2 Immutable** — ledger, evidence, dispositions and audit writable only through owner-role functions; no UPDATE/DELETE for any service role.
3. **I3 Exactly once** — unique effect key plus fingerprint comparison in `ledger.post_entry`.
4. **I4 Matching amounts** — amounts read from the locked source row inside T4; nightly verification.
5. **I5 Projection = journal** — projections updated only by the posting function under row lock; nightly recompute, mismatch pages on-call.
6. **I6 No overdraft** — reservation functions lock the merchant projection and reject if available < amount; `CHECK (balance_minor >= 0)` as backstop.
7. **I7 Legal transitions** — transition functions only; guarded update plus history row in one transaction.
8. **I8 Refund cap** — refund-approval function locks the payment row; completed + reserved ≤ original; row CHECK as backstop.
9. **I9 Tenant isolation** — tenant set per transaction with `SET LOCAL app.organization_id` after authorization; row-level security forced on every base table reads it; cross-tenant suite as proof (Organization 0.4 §7.2).
10. **I10 Evidence before money** — evidence or approval FK on every journal entry.
11. **I11 Limits** — limits defined by organization and enforced by payments, which reserves capacity under lock in the transaction that creates the intent; collection is refused when no limit policy is defined (§8.1).

Cross-table rules (I4, I6, I8) cannot be guaranteed by a row CHECK alone; the named functions are the enforcement and the CHECKs are backstops. Tests for each are in 00 §5.

The test for each is listed in 00 §5.

## 4. Notifications, contacts, invoicing and messaging

These domains reference payments and identities but never write financial tables; invoices learn about payments only through `payments` events.

### Notifications (deferred)

| Table | Key columns | Notes |
| --- | --- | --- |
| `notify.notifications` | id, user\_id, kind, payload (non-sensitive), source\_event\_id, created\_at | `UNIQUE(user_id, source_event_id, kind)` prevents duplicate sends |
| `notify.deliveries` | id, notification\_id, channel (`push`, `in_app`, `sms`), state (`queued`, `sent`, `delivered`, `failed`), attempts, last\_error | Retry with backoff |
| `notify.preferences` | user\_id, kind, channel, enabled | Critical security and payment kinds cannot be disabled |

### Contacts (deferred)

| Table | Key columns | Notes |
| --- | --- | --- |
| `contacts.contacts` | owner\_user\_id, target\_type (`user`, `business`), target\_id, nickname, created\_at | `PRIMARY KEY(owner_user_id, target_type, target_id)` |
| `contacts.discovery_settings` | user\_id, discoverable\_by\_phone, updated\_at | Default off for customers |

### Invoicing (deferred)

| Table | Key columns | Notes |
| --- | --- | --- |
| `invoicing.invoices` | id, business\_id, customer\_user\_id NULL, customer\_name, number, state (`draft`, `issued`, `partially_paid`, `paid`, `cancelled`; overdue is derived, §8.2), currency, total\_minor, paid\_minor, due\_date, current\_revision | `UNIQUE(business_id, number)`; `paid_minor ≤ total_minor` |
| `invoicing.invoice_revisions` | invoice\_id, revision, lines snapshot (JSONB), totals, created\_by, created\_at | Append-only; issued revisions immutable |
| `invoicing.invoice_lines` | invoice\_id, revision, line\_no, description, quantity, unit\_price\_minor, tax\_code, tax\_minor, line\_total\_minor | Belongs to a revision |
| `invoicing.payment_allocations` | invoice\_id, payment\_intent\_id, amount\_minor | `UNIQUE(payment_intent_id, invoice_id)`; created only from a `succeeded` event |
| `invoicing.zra_submissions` | invoice\_id, revision, state, zra\_reference, response | **Reserved; unused** until the ZRA workstream is approved |

### Messaging and calls (deferred; text and cards before media)

| Table | Key columns | Notes |
| --- | --- | --- |
| `messaging.conversations` | id, kind (`direct`, `business`, `group`), created\_by, created\_at |  |
| `messaging.members` | conversation\_id, user\_id, role, joined\_at, left\_at, muted | Membership checked on every read |
| `messaging.messages` | id, conversation\_id, sender\_id, client\_message\_id, kind (`text`, `voice_note`, `payment_card`, `invoice_card`, `system`), body, media\_id, created\_at, deleted\_at | `UNIQUE(sender_id, client_message_id)`; partition by month when volume requires |
| `messaging.receipts` | message\_id, user\_id, delivered\_at, read\_at |  |
| `messaging.media` | id, owner\_id, storage\_key, mime, bytes, duration\_ms, sha256 | Object storage; retention policy open |
| `messaging.blocks` | blocker\_id, blocked\_id, created\_at |  |
| `messaging.reports` | id, reporter\_id, target\_type, target\_id, reason, state | Feeds ops |
| `messaging.calls` | id, conversation\_id, kind (`audio`, `video`, `conference`), state, started\_by, started\_at, ended\_at, end\_reason | Signaling state only; media never stored by default |
| `messaging.call_participants` | call\_id, user\_id, state, joined\_at, left\_at |  |

## 5. Platform: outbox, idempotency, audit and operations

Cross-cutting tables make retries safe and every action traceable.

| Table | Purpose | Key constraints |
| --- | --- | --- |
| `platform.idempotency_keys` | Stores request fingerprint and response for each client key | `PRIMARY KEY(scope, actor_id, key)`; scope = operation kind + tenant (00 §4 namespaces); request hash must match on replay; TTL cleanup |
| `platform.outbox_events` | Events written in the business transaction, published by a worker | `id` ordered; `published_at` NULL until sent; consumers dedupe by event id |
| `platform.jobs` | Durable background jobs (enquiry, payouts, reconciliation) | `SELECT … FOR UPDATE SKIP LOCKED`; `run_at`, attempts, max\_attempts, lease\_until and lease\_version fencing token checked on every write (expired leases reclaimed after a crash; stale workers' writes rejected), dead\_lettered\_at for poison jobs (alerted, never silently dropped) |
| `platform.audit_log` | Every privileged or sensitive action | Append-only; actor, action, target, reason, request id, at |
| `ops.cases` | Investigations and disputes | Links to intent/payout; state, assignee, resolution |
| `ops.approvals` | Second-person approval for money-moving actions | Approver ≠ requester (CHECK) |
| `ops.reconciliation_runs` | Each reconciliation execution | Period, source file hash, counts |
| `ops.reconciliation_breaks` | Mismatches found | Type, references, state, linked case |
| platform.limit\_policies | Configurable limits: per transaction, per day, per user, per merchant, per provider, per sandbox cohort | Versioned; changes audit-logged and dual-approved (I11) |
| platform.pilot\_eligibility | Users and businesses admitted to the sandbox pilot, with consent and disclosure records | Consent timestamp and disclosure version required |
| platform.regulatory\_reports | Generated reports required by a regulator or provider, once specified | Immutable once submitted; source query and data hash stored |

### Index and partitioning plan

- Hot lookups: intent by id, by `(payer_user_id, created_at DESC)`, by `(business_id, created_at DESC)`, by provider reference.
- Worker scans use partial indexes on non-terminal states only.
- Postings indexed by `(account_id, id)` for statements.
- Partition `ledger.postings`, `messaging.messages` and `platform.audit_log` by month only when measured volume justifies it (06 §5 load tests).

## 6. Clean start, open questions and cross-references

The schema is created empty by forward-only migrations; no legacy schema, data or balances are imported (00 GD-3, §6).

### Setup

1. Roles (`scanpay_owner`, `scanpay_ledger`, `scanpay_app`, `scanpay_worker`, `scanpay_ops_read`) and grants are created by the first migration and tested in CI.
2. Ledger tables, posting and transition functions are created only after finance approves the account model.
3. Every migration is reviewed, forward-only and run against a real PostgreSQL instance in CI.
4. Seed data is limited to configuration (providers, limit policies, account templates); no customer or financial data is seeded in production.

### Open questions

- [ ] Finance approval of account meanings, sign convention and settlement treatment (00 §5).
- [ ] Settlement model (instant vs batch payouts) changes payout volume and account design.
- [ ] Fee model and who bears MTN charges.
- [ ] Retention periods for KYC documents, messages and voice notes.
- [ ] Whether customer stored-value wallets are permitted.

**Cross-references:** requirements 01 §3 · state machines 02 §1 · status labels 03 §3 · data access, encryption and retention 05 §4 · clean start and invariant tests 06 §4–5.

## 7. Domain index

| Chunk | Domain | Specification | State |
| --- | --- | --- | --- |
| 1 | shared | §8.0 (replaces Shared draft 0.7, superseded 17 Dec 2026) | Draft 0.1, Proposed (17 Dec 2026); not reviewed. CR-1 to CR-11 traced in §8.0.10; Phase 1 entry condition 5 (06 §2A) |
| 2 | organization | [Organization Draft 0.4](https://claude.ai/artifact/K1jPBwUKMcLFrJxCxbaoRF) | Proposed; reviewed twice |
| 3 | commerce | §8.2 | Design level, Draft 0.1 |
| 4 | workflow | [Workflow Draft 0.3](https://claude.ai/artifact/7Re3AyWYUhyf6Z4fjAbE72) | Proposed; reviewed twice |
| 5 | retail | §8.4 | Design level, Draft 0.2 (17 Dec 2026, POS-first; Phase 4 industry modules added the same day after V1 was amended) |
| 6 | payments | §3 (intent, evidence, refund, payout tables) and §8.1 | Design level, Draft 0.1 |
| 7 | finance | §3 (ledger) and §8.3 | Design level, Draft 0.1 |
| 8 | messaging | §8.5 | Design level, Draft 0.1 |
| 9 | notifications, support | §8.6 | Design level, Draft 0.1 |

"Design level" means records, key fields, constraints, states, events and open decisions. Each design-level domain still needs a full draft in the form of Organization 0.4 (field types, command contracts, contract views, error classes, acceptance tests) before its tables are built. The acceptance tests are written before the code (TDD), and Open decisions are built only as safe defaults (OPEN-CODE). Every domain follows the shared conventions set there: command keys with stored refusals (§3.8), one evaluation instant per command, forced row-level security, owner-privilege contract views, and start-dated series for time-based policy.

## 8. Remaining domains (design level, Draft 0.1)

### 8.0 shared (chunk 1): Draft 0.1, Proposed (17 Dec 2026; not reviewed)

**Status.** Draft 0.1, written 17 Dec 2026 to replace Shared draft 0.7, which was superseded and whose text was never available. Everything here is **Proposed** until reviewed by the engineering lead with security review (Phase 1 entry condition 5, 06 §2A). It must meet CR-1 to CR-11 (Baseline 2.0 §10.5); the matrix in §8.0.10 shows where each is met. It is a contract and architecture specification: it doesn't require every shared capability to be built before other work.

**Built (17 Dec 2026, migration `20261217000010`; self-review approved by Mwapsam 17 Dec 2026, merges once CI passes on the pull request):** `organizations`, `audit_records`, `outbox_events` and `organization_v1`. Choices made with it (owner, 17 Dec 2026): every producer has USAGE on `shared` (table grants limit it to INSERT on audit and outbox and SELECT on contract views); contract views are handed to `<domain>_contract` by the migration; organization status moves only forward (`active → suspended → closed`, or `active → closed`), with no reinstatement until it has its own command. `correlation_id` is text, because it carries the request id (05 §4); audit `outcome` is `succeeded` or `refused`, and `refusal_code` is present exactly when refused. Command keys come with `CommandTx`, `processed_events` and jobs with the worker.

**Built (17 Dec 2026, migration `20261217000011`; self-review approved by Mwapsam 17 Dec 2026, merges once CI passes on the pull request):** `users`, `user_identifiers`, `user_credentials`, `user_sessions` and `otp_challenges`, with five `shared_auth` lookup functions (`issue_otp`, `verify_otp`, `user_by_phone`, `session_by_access_token`, `session_by_refresh_token`). Decided with it (owner, 17 Dec 2026): access tokens are opaque and checked in the database on every request; sign-in looks up through the functions, then writes as `shared_producer` with `app.user_id` set, under RLS keyed to that user; OTP challenges are reached only through two functions; `user_identifiers_v1` waits for invitations and will be an exact lookup, not a list. Columns differ from the table above as follows: `user_sessions.device_id` is `device_credential_id` (the app's key in `user_credentials`, not a POS device) and gains `access_token_hash`, `access_expires_at`, `created_at` and `rotated_at` (a refresh makes a new row in the family and marks the old one rotated); `user_credentials` has no `secret_hash` until ADR-018 allows PINs; `otp_challenges` gains `created_at` and `consumed_at`, and `purpose` is `sign_in` only. Revocation, rotation, verification and OTP use are final once set.

**Built (17 Dec 2026, migration `20261217000014`; self-review approved by Mwapsam 17 Dec 2026, merges once CI passes on the pull request):** `request_otp` replaces `issue_otp` and limits codes per phone (one per 60 seconds, five per hour; Proposed, 05 §4) under a transaction-scoped advisory lock, with an index on `otp_challenges (identifier_hash, created_at)`. Only `shared_producer` may execute it, as before.

**Built (27 Dec 2026, slice 1a, migrations `20261228000004`–`0005`; self-reviews approved by Mwapsam 27 Dec 2026):** closed sign-up. `shared.phone_may_sign_in(phone)`, a definer function owned by `shared_auth` and executable by `shared_producer` only, is true for a user's verified number or a pending, unexpired organization invitation, staff invitation or founding claim, and false otherwise. `shared_auth` reads pending `staff_invitations` and `founding_claims` under its own policies, and organization's invitations through `organization.pending_invitation_phones_v1` (phone numbers only, owned by `organization_contract`, readable by `shared_auth` alone). Sign-in sends a code, and creates a user, only when it is true (05 §4).

**Built (19 Dec 2026, migrations `20261219000000` and `20261219000001`, self-review approved by Mwapsam 19 Dec 2026, merges once CI passes on the pull request):** a cashier session also ends `revoked` with reason `revoked` (an administrator's `revoke_cashier_session`) or `membership_changed` (the system command `end_member_cashier_sessions`, run when shared consumes organization's `membership.status_changed` or `membership.role_changed`, keyed by the event, ending the member's active sessions unless they still hold `till.operate`); `shared.command_keys.user_id` may be null for such a system command, which then names an organization. `user_identifiers_v1` is built: the context user's own verified phones, for organization's invitations (CR-4). Recorded deviation from the option chosen on 19 Dec 2026 ("in the same transaction"): sessions end through the event, because writing shared's table from organization's transaction would need a definer function and an ADR; POS requests are refused at once regardless, since every POS command checks the membership.

**Takes from, never restates:** the role set and the permission for each command come from **DEC-31**; the PostgreSQL roles, ownership and grants come from **ADR-017** (accepted 17 Dec 2026, option B). Where either is still Open, this section names the dependency and its safe default (OPEN-CODE).

**In scope:** organizations (the tenant entity), branches (built 24 Dec 2026, U6 slice 1), users and their identifiers and credentials, user sessions, POS devices and their credentials, cashier sessions on a device, step-up results, staff grants, audit records, the outbox, consumer deduplication, jobs, and the database-security and transaction rules every domain uses.

**Out of scope, and who owns it:**
- **Memberships and role assignment belong to `organization`** (Organization 0.4 §3 and §5; 04 §1 mapping). shared never stores a member's role. Authorization reads organization's membership contract view.
- Business profile, settings, KYB and eligibility: `organization`.
- Tills and till sessions (cash accountability): `retail` (§8.4). A cashier session (who is at the device) is not a till session (whose cash is in the drawer).
- Approvals: `workflow`.

> **Conflict resolved 17 Dec 2026:** `CLAUDE.md` used to say shared writes the `organizations` entity *and its membership*. 04 §1 and Organization 0.4 put memberships in `organization`, and they govern; `CLAUDE.md` now says the same.

#### 8.0.1 Identity model

| Layer | Identifies | Established by | Carried on every POS command as |
| --- | --- | --- | --- |
| Organization | The tenant boundary | The authenticated session; never the request body | `organization_id` |
| Registered POS device | The physical terminal, whoever is using it | Device credential (a key held on the device) | `device_id` |
| Cashier session | The responsible human actor on that device | Cashier sign-in on an enrolled device | `cashier_session_id` and `user_id` |
| Membership | What that human may do in this organization | organization's membership contract view, checked per command (DEC-31) | Checked, not carried |

A POS command is accepted only when all four agree: the device is active and bound to the organization (and till), the cashier session is active on that same device, the user has an active membership in that organization, and the membership's role permits the command. A supervisor override records the supervisor's user and session **and** the original cashier's session; neither replaces the other.

#### 8.0.2 Records

All tables are in schema `shared`, owned per ADR-017 (not by a runtime role), with RLS forced on every tenant table. Primary keys are UUIDv7 generated in Rust. Columns marked PII are listed in the data catalogue (05 §4).

| Table | Key columns | Constraints and notes |
| --- | --- | --- |
| `organizations` | `id`, `legal_name`, `trading_name`, `status` (`active`, `suspended`, `closed`), `created_by_user_id`, `created_at`, `version`, `tpin` | `id` is immutable and never reused. **ScanPay registers businesses (decided by Mwapsam 27 Dec 2026; built 27 Dec 2026, slice R1, migration `20261228000001`, self-review approved by Mwapsam 27 Dec 2026):** only staff holding `register_business` create one, and `created_by_user_id` is that staff member, who never becomes a member. `tpin` is the ZRA TPIN, 10 digits, format only (NULL for organizations created before). Creating one emits `organization.created` **v2** naming its founding claim and the product it runs, and no founder; the owner becomes the founding Owner when they accept the claim (`founding_claim.accepted`, which organization consumes). v1 (before 27 Dec 2026) named the founding user and the product (`product`, POS-26; absent means retail) (CR-3). Whether `verification_status` exists here is CR-2 (§8.0.10) |
| `founding_claims` | `id`, `organization_id`, `phone_e164` (PII), `legal_name`, `trading_name`, `tpin`, `product`, `status` (`pending`, `accepted`, `cancelled`, `expired`), `created_by_user_id`, `created_at`, `expires_at`, `ended_at`, `ended_by_user_id`, `end_reason`, `version` | **Built 27 Dec 2026 (slice R1, migration `20261228000001`; self-review approved by Mwapsam 27 Dec 2026).** The owner's phone a staff member registered the organization for, valid 30 days, with the registered details copied for the owner to check (they can't read the organization before they are a member). At most one `pending` per organization; it ends once (trigger), a cancellation with its reason. The producer writes it in its organization's context; the claimant reads it through `claimant_read` (pending to their own verified phone, or accepted by them). **Slice R2 (built test first 27 Dec 2026, migration `20261228000002`, self-review approved by Mwapsam 27 Dec 2026):** staff holding `register_business` read every organization and claim, only with no organization context (`staff_read`), to cancel a claim with a reason, issue a new one after a cancellation or an expiry (an expired pending claim ends `expired` first), and correct the registered names, product and TPIN (`shared_producer` may update `legal_name`, `trading_name` and `tpin` in the organization's context), which cancels the open claim ("details corrected") and reissues it. A user-context read of claims filters on the caller's own verified phone as well as by policy |
| `branches` | `id`, `organization_id`, `code`, `name`, `status` | **Decided 23 Dec 2026 (U6); built 24 Dec 2026 (slice 1, migration `20261223000002`).** `organization_id` is set at creation and never changes (CR-10: enforced by a trigger that rejects any update of it). UNIQUE (`organization_id`, `code`). Also `is_default` (exactly one an organization, `B01` until renamed; it never changes and the default branch is never closed), `created_by_user_id`, `created_at`, `version`. `status` is `active` or `closed`; nothing closes a branch yet. Every organization has its default branch from the moment it exists (a trigger on `organizations`; existing organizations were backfilled by the migration). The producer may change only `name`, `status` and `version`; no DELETE. Tills hold their branch as `branch_ref` (NOT NULL, no cross-schema foreign key: retail checks it through `branch_v1`); sales and till sessions get theirs in a later slice |
| `users` | `id`, `display_name` (PII), `status` (`active`, `held`, `closed`), `created_at`, `version` | Global, not per organization: a user may belong to several organizations through organization's memberships. No role column |
| `user_identifiers` | `user_id`, `kind` (`phone`), `value_e164` (PII), `verified_at` | UNIQUE (`kind`, `value_e164`) among verified rows. Exposed read-only as `user_identifiers_v1` (CR-4) |
| `user_credentials` | `user_id`, `kind` (`device_key`, `passkey`, `pos_pin`), `public_key` or `secret_hash`, `created_at`, `revoked_at` | Public keys, or Argon2id hashes with per-credential salt. Never a plain secret. `pos_pin` exists only if ADR-018 accepts PINs (§8.0.3) |
| `user_holds` | `id`, `user_id`, `reason_code`, `imposed_by_staff_grant_id`, `approval_ref`, `starts_at`, `lifted_at` | Staff-imposed sign-in hold with dual control (CR-6; R7). Start-dated rows; lifting is a new row, never an edit. Phase 2 or later |
| `user_sessions` | `id`, `user_id`, `device_id`, `organization_id` (nullable), `refresh_token_hash`, `family_id`, `expires_at`, `revoked_at` | 05 §4 credential model: rotating refresh tokens, family revoked on reuse. **Organization bound to the session (R-01, decided 17 Dec 2026):** `organization_id` is null after sign-in and is set only by `select_organization`, which issues a new session; it never changes on an existing session (trigger). A session without an organization can only create an organization, list the user's own memberships and select one |
| `otp_challenges` | `id`, `identifier_hash`, `purpose`, `code_hash`, `attempts`, `expires_at` | Short expiry; attempt cap (05 §4) |
| `devices` | `id`, `organization_id`, `kind` (`pos_terminal`), `name` and `terminal_kind` (`countertop`, `handheld`, `phone`; set together at enrollment since slice 2b, NULL before), `till_ref`, `public_key`, `status` (`pending`, `active`, `revoked`), `enrolled_by_user_id`, `enrolled_at`, `revoked_at`, `version` | One organization for life. `till_ref` names retail's till; checked through retail's contract view at enrollment. Revocation is immediate and ends every session on the device |
| `device_enrollment_codes` | `id`, `organization_id`, `till_ref`, `branch_ref`, `code_hash`, `issued_by_user_id`, `expires_at`, `used_at`, `cancelled_at` | Single use, 10-minute expiry, issued only by an authorised administrator (DEC-31). **Since slice 2b (27 Dec 2026, migration `20261228000010`):** the code is 6 digits for one till and its branch, typed with the branch's connect reference; `code_hash` is HMAC-SHA-256 under a server-held key over the reference and the code, unique among live codes only. Guessing is limited to 30 failures per source address per 15 minutes (`rate_limited`) and 5 per branch per 15 minutes (its open codes cancelled, new ones `enrollment_locked` for 15 minutes; the Owner's change of reference ends it); 300 across ScanPay in 15 minutes is a security signal (Proposed). Was 10 characters and 10 per address per 10 minutes (R-06, decided 17 Dec 2026) |
| `cashier_sessions` | `id`, `organization_id`, `device_id`, `user_id`, `state` (`active`, `ended`, `expired`, `revoked`), `started_at`, `last_seen_at`, `expires_at`, `ended_reason` | At most one `active` per device (partial UNIQUE). Signing in a different cashier on the device ends the previous session in the same transaction, but is refused `till_session_open` while the device's till has an open till session: one cashier per till session (R-10, decided 17 Dec 2026) |
| `step_up_results` | `id` (the challenge's), `user_id`, `session_id`, `organization_id`, `action` (the command kind: `change_member_role`, `invite_member`, `decide_approval`), `request_key` (that command's idempotency key), `completed_at`, `expires_at`, `consumed_at`, `consumed_by_key` | Bound to one user, their session, the session's organization (composite foreign key to `user_sessions`), one command kind and one idempotency key; consumed once by that command, in its own transaction, through `consume_step_up`; a refused command leaves it unconsumed (CR-5). Method: a fresh signature from the session's sign-in device key over a one-time server challenge; the challenge and the result last 2 minutes (TEAM-05, decided by Mwapsam 19 Dec 2026; migration `20261219000008`, self-review approved by Mwapsam 19 Dec 2026). Never updated except to consume; never deleted |
| `staff_grants` | `id`, `user_id`, `scope` (`register_business`, `manage_owners`), `granted_at`, `granted_by_user_id`, `revoked_at`, `revoked_by_user_id` | Platform staff only. **Built 27 Dec 2026 (slice R1, migration `20261228000000`; self-review approved by Mwapsam 27 Dec 2026):** one active grant per user and scope; a grant ends once, by revocation, and is never edited (trigger); revoked grants stay. The first grant of each scope comes from an administrator through `docs/runbooks/staff-grants.md` (`granted_by_user_id` NULL means the runbook). **Since slice R2b (27 Dec 2026, migration `20261228000003`, self-review approved by Mwapsam 27 Dec 2026)** later grants are written only by accepting a staff invitation (`shared_producer` inserts a grant only for the context user, naming the invitation they accepted), and staff revoke grants in a scope they hold (`revoked_by_user_id` the caller). `shared_producer` reads the context user's own grants, and, with no organization context, every grant in a scope the context user holds; policies ask `shared.holds_staff_scope(scope)` (a definer function owned by `shared_auth`), never the table itself. `grant_version` and `staff_grants_v1` (CR-11) wait for their first consumer |
| `staff_invitations` | `id`, `phone_e164` (PII), `scope`, `status` (`pending`, `accepted`, `revoked`, `expired`), `invited_by_user_id`, `created_at`, `expires_at`, `ended_at`, `ended_by_user_id`, `grant_id`, `version` | **Built 27 Dec 2026 (slice R2b, migration `20261228000003`; decided by Mwapsam: staff are invited, never granted directly).** Platform only, no organization. A staff member invites a phone to a scope they hold, valid 7 days; at most one pending per phone and scope; it ends once (trigger); an accepted one names the grant it wrote. Staff of the scope read and revoke it with no organization context; the invitee reads pending ones to their verified phone and may only accept |
| `owner_actions` | `id`, `organization_id`, `kind` (`suspend`, `remove`, `move_number`), `owner_user_id`, `old_phone_e164` and `new_phone_e164` (PII; a move only), `identity_check` (`document_and_call_back`, `document_in_person`), `reason`, `requested_by_user_id`, `status` (`pending`, `approved`, `applied`, `lapsed`, `rejected`, `withdrawn`), `created_at`, `decided_by_user_id`, `decided_at`, `ended_at`, `lapse_reason`, `version` | **Built 2 Jan 2027 (slice S, migration `20270104000008`, approved by Mwapsam 2 Jan 2027).** Staff holding `manage_owners` only. One open a business; the decider is never the requester nor the Owner, and nobody who belongs to the business asks, approves or rejects (`own_business`, checked by the commands). `suspend` and `remove` go `approved`, and organization carries them out on `owner_action.approved`, answering `owner_action.ended` (`applied`, or `lapsed`: `owner_changed`, `not_two_owners`). `move_number` is `applied` with its approval: the old identifier is deleted, the new one is verified, and the account's device keys, sessions, till sessions and PIN end in every business. The approval lives here, not in `workflow`, whose approvals are decided by a business's members (Proposed) |
| `audit_records` | `id`, `organization_id` (NULL only for shared's records of a platform staff action, since `20261228000003`), `producer`, `actor_kind`, `actor_ref`, `session_ref`, `device_ref`, `action`, `target_type`, `target_id`, `reason`, `outcome`, `refusal_code`, `approval_ref`, `correlation_id`, `occurred_at` | Append-only (R9). Written in the command's transaction (CR-8). No personal data beyond references |
| `outbox_events` | the 13-field envelope (§8.0.6) plus `published_at`, `attempts`, `dead_lettered_at` | Written in the producing transaction (CR-1) |
| `processed_events` | `consumer`, `event_id`, `processed_at` | PRIMARY KEY (`consumer`, `event_id`); written in the consumer's own transaction |
| `jobs` | `id`, `organization_id` (null only for platform jobs), `owner_domain`, `kind`, `idempotency_key`, `payload`, `run_at`, `attempts`, `max_attempts`, `lease_until`, `lease_version`, `last_error_code`, `dead_lettered_at` | UNIQUE (`owner_domain`, `idempotency_key`). Execution mechanics are shared; meaning belongs to `owner_domain` (§8.0.7) |
| `command_keys` | as Organization 0.4 §3.8 | shared's own commands only; every domain keeps its own. `create_organization` is keyed to the signed-in user, UNIQUE (`user_id`, `command_kind`, `key`), since no organization exists yet (05 §4, decided 17 Dec 2026). Built in migration `20261217000012` (self-review approved by Mwapsam 17 Dec 2026; merges once CI passes on the pull request): `id`, `organization_id` (null only for `create_organization`), `user_id`, `command_kind`, `key`, `fingerprint_version`, `fingerprint` (SHA-256), `outcome`, `refusal_code`, `result`, `created_at`, `completed_at`; the outcome is set once and required at commit |

#### 8.0.3 Devices and cashier sessions

**Built (18 Dec 2026, migrations `20261218000004` (retail's `till_v1`) and `20261218000005`; self-reviews approved by Mwapsam 18 Dec 2026, merge once CI passes on the pull request):** `devices` (`active` or `revoked`, revoked is final; a public key binds once; a till may have many devices), `device_enrollment_codes` (single use, 10 minutes, `code_hash` = HMAC-SHA-256 under `AUTH_HASH_KEY` with its own prefix; the code is derived from the key and the code's id, so it is never stored and a retried issue shows it again), `device_enrollment_failures` (wrong, used or expired codes per HMAC of the client address; not tenant data), and `shared.enroll_device`, the `shared_auth` function a terminal reaches with only a code. The terminal proves its key by signing `scanpay-device-enroll-v1:<CODE>` (ECDSA P-256). Commands: `issue_device_enrollment_code` (checks the till through `retail.till_v1`), `enroll_device`, `revoke_device` (all decided by Mwapsam 18 Dec 2026; values Proposed). Not built yet: the device's challenge sign-in and cashier sessions (next slice), and ending cashier sessions on revocation (none exist yet). The till is checked when the code is issued; once tills can be retired, enrollment must check it again.

**Built test first (27 Dec 2026, slice 2b):** a code is 6 digits for one till, shown with its branch's connect reference (5 characters, no 0, O, 1 or I, unique across ScanPay, generated by `shared.new_connect_ref`); the terminal checks both first (`POST /v1/device-enrollment-codes/check`, no token: the business and branch names, the code not used) and enrolls with both, a `name` and a `kind` (`countertop`, `handheld`, `phone`), signing `scanpay-device-enroll-v2:<CONNECT_REF>:<CODE>`. Wrong tries count per client address (30 in 15 minutes, `rate_limited`, `Retry-After: 900`) and per branch: the fifth within 15 minutes (since its reference last changed) cancels the branch's open codes, and new codes are refused `enrollment_locked` for 15 minutes from the latest; an unknown reference is `code_invalid` like a wrong code; 300 wrong tries across ScanPay in 15 minutes is a `security` log signal (Proposed), never a block. The Owner changes a branch's reference (`POST /v1/branches/{id}/connect-ref`, `branch.manage`, audited), which cancels its open codes and ends a pause; `GET /v1/branches` shows it, and `GET /v1/devices` shows each device's name and kind. Migration `20261228000010`, whose self-review was approved by Mwapsam 27 Dec 2026, which merges once CI passes on a pull request, which doesn't exist yet. Branches gain `connect_ref` and `connect_ref_changed_at`; `device_enrollment_failures` gains `branch_ref`; `shared_auth` reads branches and organization names (for the check).

**Device enrollment** (Proposed; part of ADR-018, not yet written):
1. An authorised administrator (DEC-31; safe default: Owner only) issues a single-use enrollment code for one till. It expires in minutes.
2. The terminal generates a key pair in its keystore and submits the public key with the code.
3. The server checks the code (unused, unexpired, same organization), checks the till through retail's contract view, and activates the device in one transaction, with an audit record.
4. The device then authenticates by signing a server challenge (05 §4 credential model). Device credentials are revocable; revocation ends every cashier session on that device.

**Cashier sessions built (18 Dec 2026, migration `20261218000007`; self-reviews approved by Mwapsam 18 Dec 2026, merge once CI passes on the pull request):** `cashier_sessions` (one `active` per device; `ended`, `expired` and `revoked` are final; 12 hours from the start or 2 idle hours, Proposed), the `shared_auth` lookup `shared.cashier_by_token`, and `cashier_session_v1` for every domain with POS commands. Decided by Mwapsam 18 Dec 2026, with ADR-018 at its safe default: the cashier signs in with their own access token bound to the organization; the terminal signs a stateless server challenge (`scanpay-cashier-session-v1:<challenge>`, 2 minutes, Proposed), recorded once per session; the session gets its own token, derived from the auth key and stored only as a hash. While the till has a live till session opened by someone else, only a member with `till.manage` may sign in, to count and close it (a takeover, audited as `take_over_till_session`; a Proposed addition to R-10). Revoking a device ends its session in the same transaction. Not built: the `cashier_session.started`/`ended` events (no consumer yet), ending sessions on a membership change (the per-command check refuses them), and an administrator ending a cashier session.

**PIN sign-in built (27 Dec 2026, slice 1, test first; ADR-018 decided by Mwapsam 26 Dec 2026, its details 27 Dec 2026):** migrations `20261228000006` (organization's `member_home_branch_v1`: each active or suspended member's home branch, for shared's producer) and `20261228000007`, whose self-reviews were approved by Mwapsam 27 Dec 2026, which merge once CI passes on a pull request, which doesn't exist yet. `member_pins`: one row per person (`user_id`), an argon2id `pin_hash` keyed with `PIN_PEPPER` (outside the database), `failed_attempts` 0–5 and `locked_at` (set together at five, cleared by setting the PIN again); shared's producer reads and writes only its own row. `pin_failures`: every wrong PIN at a device (`user_id` NULL for someone who can't sell there), read by no runtime role except `shared_auth`. `shared_auth` definer functions, executable only by shared's producer: `terminal_device` (a device's organization, status, key and till), `pin_check` (locks the device and the PIN; `paused` when ten failures within 15 minutes end less than 15 minutes ago, with the seconds to wait; else `not_set`, `locked` or the hash), `pin_record` (a right PIN clears the count; a wrong one counts on the till and the PIN, locking it at five) and `pin_states` (set or locked, never the hash). `cashier_sessions.method` (`session` or `pin`), with `user_session_ref` NULL exactly for a PIN session. A policy lets shared's producer read the names of the context organization's members (`organization_member_names`), for the till's sign-in list. Commands `set_pin` and `start_pin_session` below. Lifetimes are unchanged (12 hours, 2 idle hours).

**Cashier sign-in** (Proposed; ADR-018 decided 26 Dec 2026: PIN, built as above; the rest of this list is the original direction):
- Recommended: a cashier PIN, valid only on an active device enrolled to an organization where the cashier has an active membership. PINs are stored as Argon2id hashes with a per-credential salt, set and reset only by an authorised member, and never logged.
- Attempts are rate-limited per user and per device; repeated failures lock the PIN until an authorised member resets it, with an audit record.
- Cashier sessions expire after inactivity and at a maximum age (values: DEC-37 or ADR-018), and can be revoked by an authorised member.
- Until ADR-018 is accepted, the safe default is: a cashier signs in with their own user credential (05 §4) on the device, and no PIN credential exists.

**Offline:** no command is accepted from a device that is offline-queued until V17 is decided (Phase 3). Phase 1 is online only.

#### 8.0.4 Commands

Every command follows the command-key pattern (Organization 0.4 §3.8) and the transaction sequence in §8.0.8. Permissions are DEC-31's (decided 17 Dec 2026). "Administrator" below means Owner or Manager; "staff with grant" means platform admin, the only Phase 1 staff role.

| Command | Permission (DEC-31) | Refusal codes |
| --- | --- | --- |
| `create_organization` | ScanPay staff holding `register_business` (since 27 Dec 2026; before then any signed-in user) | `not_permitted`, `user_held` (over HTTP a held user's token stops authenticating, so they get `401`; `user_held` is seen only if the hold lands after authentication) |
| `accept_founding_claim` (built 27 Dec 2026) | The user whose verified phone the claim names | `claim_not_found` (also for someone else's, a cancelled, expired or already accepted claim, one answer), `organization_inactive` |
| `cancel_founding_claim` (built 27 Dec 2026, slice R2) | ScanPay staff holding `register_business`; a reason (1–500 characters) kept on the claim | `not_permitted`, `user_held`, `claim_not_found`, `claim_not_pending` |
| `issue_founding_claim` (built 27 Dec 2026, slice R2) | ScanPay staff holding `register_business`; to the owner's phone, with the registered details and the latest claim's product, valid 30 days | `not_permitted`, `user_held`, `organization_not_found`, `organization_inactive`, `claim_pending` (one still open), `already_founded` (a claim was accepted, or the organization was founded before registration existed) |
| `invite_staff` (built 27 Dec 2026, slice R2b) | ScanPay staff holding the scope; a phone and a scope, valid 7 days; runs in no organization (`CommandTx::run_platform`), audited with none | `not_permitted`, `user_held`, `invitation_pending` |
| `accept_staff_invitation` (built 27 Dec 2026, slice R2b) | The user whose verified phone the invitation names; writes their grant | `invitation_not_found` (unknown, someone else's, revoked, expired or accepted: one answer), `already_granted`, `user_held` |
| `revoke_staff_invitation` (built 27 Dec 2026, slice R2b) | ScanPay staff holding its scope | `not_permitted`, `user_held`, `invitation_not_found`, `invitation_not_pending` |
| `revoke_staff_grant` (built 27 Dec 2026, slice R2b) | ScanPay staff holding its scope, their own included; a reason, kept in the audit record; the holder's pending invitations in that scope end with it | `not_permitted`, `user_held`, `grant_not_found`, `grant_not_active` |
| `correct_registration` (built 27 Dec 2026, slice R2) | ScanPay staff holding `register_business`, while an unexpired claim is open; the open claim is cancelled and reissued with the corrected names, product and TPIN | `not_permitted`, `user_held`, `organization_not_found`, `organization_inactive`, `claim_not_pending`, `already_founded` |
| (every member command) | Checked by the transaction crate before the command's own rules: `organization_not_selected`, `membership_inactive`, `organization_inactive`, `not_permitted`, `step_up_required` (05 TX-5; built 18 Dec 2026) | — |
| `select_organization` | A user with an active membership in it | `membership_inactive`, `organization_inactive`, `not_permitted` (also for an unknown organization, so existence isn't revealed). Built 18 Dec 2026 with `POST /v1/sessions/organization`: no command key, no audit record or event (it only issues a session; 05 §2) |
| `suspend_organization`, `close_organization` | Platform staff with grant | `not_permitted`, `invalid_transition` |
| `create_branch`, `rename_branch` (built 24 Dec 2026; permission `branch.manage`) | Owner | `branch_code_taken`, `branch_not_found`, `not_permitted` |
| `issue_device_enrollment_code` | Administrator | `till_not_found`, `not_permitted` |
| `enroll_device` | Holder of a valid code | `code_invalid`, `code_expired`, `code_used`, `device_already_bound`, `rate_limited` (built 18 Dec 2026; `device_key_invalid` at the edge) |
| `revoke_device` | Administrator | `device_not_found`, `already_revoked` |
| `start_cashier_session` | Member with a POS role | `device_not_bound`, `device_revoked`, `membership_inactive`, `credential_locked`, `rate_limited`, `till_session_open` (built 18 Dec 2026 with `challenge_invalid`, `challenge_expired`, `challenge_used`; `credential_locked` and `rate_limited` wait for a PIN, ADR-018) |
| `end_cashier_session` | The cashier, or an administrator | `session_not_active` (the cashier's sign-out built 18 Dec 2026) |
| `revoke_cashier_session` | Administrator (`till.manage`); sensitive | `cashier_session_not_found`, `cashier_session_ended` (built 19 Dec 2026, with the list of active sessions) |
| `end_member_cashier_sessions` | System, on organization's membership events | None: ending no session is a success (built 19 Dec 2026) |
| `set_pin` (built 27 Dec 2026, slice 1; `POST /v1/me/pin`) | The person, within 15 minutes of an SMS sign-in; runs in no organization (`CommandTx::run_platform`); sensitive, audited without the PIN | `pin_too_easy` (before the key), `fresh_sign_in_required`, `user_held` |
| `start_pin_session` (built 27 Dec 2026, slice 1; `POST /v1/cashier-sessions/pin`) | The device's signed challenge, then an active member of the device's organization with `till.operate`, by their PIN (`CommandTx::run_terminal`); sensitive | Before the key: `device_not_bound`, `device_revoked`, `challenge_invalid`, `challenge_expired`, `pin_invalid` (also for someone who can't sell there), `pin_locked`, `pin_not_set`, or a pause (`pin_rate_limited`); stored: `challenge_used`, `till_session_open` |
| `unlock_pin` (built 27 Dec 2026, slice 2 part 3; `POST /v1/devices/{id}/pin-unlock`) | The device's signed challenge, then a Manager or Owner (`till.manage`) by their own PIN at that till, checked and counted as at a PIN sign-in; no cashier session needed; only an Owner unlocks an Owner; sensitive, audited without the PIN; clears the lock through `shared.pin_unlock` (`shared_auth` definer; migration `20261228000009`) | `own_pin`, `not_permitted`, `member_not_found`, `pin_not_locked`, and the PIN sign-in's refusals |
| `impose_user_hold`, `lift_user_hold` | Staff with grant; second person approves (R7) | `approval_required`, `self_approval` |
| `complete_step_up` (`POST /v1/sessions/step-up`; built 19 Dec 2026) | The user, in a session with an organization | `organization_not_selected`, `challenge_invalid`, `challenge_expired`, `unauthenticated` |

#### 8.0.5 Contract views (read-only, owned by `shared_contract`)

| View | For | Rows visible |
| --- | --- | --- |
| `organization_v1` | All domains | The session's organization only |
| `branch_v1` (built 24 Dec 2026) | organization, retail | The session's organization only |
| `user_identifiers_v1` | organization (invitations) | The context user's own verified identifiers only (CR-4; filtered on `app.user_id`, not the organization). Built 19 Dec 2026 |
| `organization.pending_invitation_phones_v1` (organization's view, read by shared) | `shared_auth` only, inside `phone_may_sign_in` | Phone numbers of pending, unexpired invitations, nothing else. Built 27 Dec 2026 (slice 1a) |
| `organization.own_memberships_v1` (organization's view, read by shared) | `shared_contract` only, inside `member_organizations_v1` | The context user's own live memberships (role, status, when joined) with each organization's product, only when no organization is in context. Built 29 Dec 2026 (`20261229000000`, approved by Mwapsam 29 Dec 2026) |
| `organization.active_owners_v1` (organization's view, read by shared) | `shared_auth` only, inside `businesses_owned_by_phone` and `owners_of_businesses` | Which users are active Owners of which businesses, nothing else, only when no organization is in context. Both functions answer only ScanPay staff holding `manage_owners`. Built 2 Jan 2027 (`20270104000009`, read by `20270104000010`; both approved by Mwapsam 2 Jan 2027) |
| `organization.live_members_v1` (organization's view, read by shared) | `shared_auth` only, inside `co_owner_phones` | Which users belong to which businesses now (active or suspended), nothing else, only when no organization is in context. The function gives the other active Owners' numbers, to text after a number's move, only to the staff member who approved that move. Built 2 Jan 2027 (`20270104000011`, read by `20270104000012`; both approved by Mwapsam 2 Jan 2027) |
| `member_organizations_v1` | shared (`GET /v1/me/organizations`) | The organizations the context user belongs to: names, status, product, role and membership status, only when no organization is in context. No TPIN. Built 29 Dec 2026 (`20261229000001`, approved by Mwapsam 29 Dec 2026) |
| `member_names_v1` | organization (`GET /v1/members`) | The id and the name they gave of each live member (active or suspended) of the session's organization. No phone number, no status, nobody outside the organization. Built 30 Dec 2026 (`20261230000000`, approved by Mwapsam 30 Dec 2026) |
| `device_binding_v1` | retail | Devices of the session's organization: status, `till_ref` |
| `cashier_session_v1` | retail and every POS command; workflow (since `20261228000008`, slice 2: an approval decided at a till with a manager's PIN checks the till's cashier session) | Active cashier sessions of the session's organization |
| `staff_grants_v1` | workflow only | All grants, including revoked (CR-11) |

Step-up results are not a view: consuming one is a write, and only `shared` writes its tables. `shared.consume_step_up(session, action, request_key, command_key)` (SECURITY DEFINER, owned by `shared_auth`; EXECUTE for `organization_producer` and `workflow_producer`) consumes the context user's matching result in the context organization, once, while the session and its sign-in key are live, and returns whether it did. Commands call it through `CommandTx::consume_step_up` (CR-5; built 19 Dec 2026)

Each view filters by `app.organization_id` (`user_identifiers_v1`, `own_memberships_v1` and `member_organizations_v1` by `app.user_id` instead; `active_owners_v1` and `live_members_v1` span organizations, for `shared_auth`'s functions only) and is granted SELECT only to the consuming domains' producer roles (CR-7; ADR-017 option B, Organization 0.4 §7.2).

#### 8.0.6 Outbox, consumers and dead letters

- **Envelope (CR-1):** `event_id`, `event_type`, `event_version`, `producer`, `organization_id` (null only for platform events), `aggregate_type`, `aggregate_id`, `aggregate_version`, `occurred_at`, `correlation_id`, `causation_id`, `actor` (kind and reference), `payload` (ids and facts only; no secrets, tokens, PINs or full phone numbers). Thirteen fields, as Baseline 2.0 §10.2.
- **Atomic publication:** a producer inserts its outbox row in the same transaction as its business change; a rollback publishes nothing.
- **Dedup and ordering:** consumers write `processed_events` (consumer, event_id) in the same transaction as their effect, and apply events per aggregate by `aggregate_version` (Baseline 2.0 §10.3).
- **Retry, dead letter and replay (CR-9):** the dispatcher retries with exponential backoff up to a per-event-type attempt limit (Proposed default: 10). After that the row is dead-lettered (`dead_lettered_at` set), an alert fires to the producing domain's owner, and it stays visible until replayed or closed by an operator with a reason (audited). Replay re-publishes the same `event_id`, so consumers deduplicate it. Nothing is deleted.
- **Built (18 Dec 2026; decided by Mwapsam):** the worker's dispatcher (`scanpay_shared::db::outbox`, on `scanpay_tx::DispatchTx`) claims one due event at a time as `shared_dispatcher` (`FOR UPDATE SKIP LOCKED`; oldest first; an event waits while an earlier version of its aggregate is undelivered, dead-lettered included), calls every consumer registered for its type and version in their own transactions, then marks it published. An event with no consumer is published at once. Backoff (Proposed): 1 s doubling, 10 attempts in all, then dead-lettered with an error log (no alerting system yet); a malformed event is dead-lettered at once. `last_error` holds a short code, never a database message. `next_attempt_at` (migration `20261218000001`; self-review approved by Mwapsam 18 Dec 2026, merges once CI passes on the pull request) says when a failed event is due again. **Deduplication, for now:** a consumer that runs a system command deduplicates through that command's key, which is the event's id; `processed_events` comes with the first consumer that has no command. The first consumer is organization's `organization.created` → founding Owner membership.
- **Published by shared:** `organization.created` (CR-3), `organization.status_changed`, `branch.created` (U6; not published yet, nothing consumes it), `device.enrolled`, `device.revoked`, `cashier_session.started`, `cashier_session.ended`, `user_hold.imposed`, `user_hold.lifted`. Working names until N13.

#### 8.0.7 Audit and jobs

**Audit (CR-8).** Each domain writes its own audit records directly, in the same transaction as the command, through the INSERT-only grant below. It doesn't route audit through the outbox, so a committed command always has its audit record and a rolled-back one has none. Refused attempts on sensitive commands are audited too. Retention is N7 (compliance).

**Write grants for audit and outbox (Proposed; ADR-019, not yet written):**

| Operation by a producer role | Rule |
| --- | --- |
| INSERT a row for the session's organization, with its own `producer` value | Allowed: RLS `WITH CHECK` on `organization_id = current_setting('app.organization_id')` and `producer = <that domain>` |
| SELECT | Denied, except where a named need is approved (for example the dispatcher) |
| UPDATE, DELETE | Denied; the producer isn't the owner, so the revocation holds (ADR-017) |
| INSERT for another organization | Denied by authorization and by RLS |

If INSERT-only grants can't express a needed rule, ADR-019 may approve a `SECURITY DEFINER` function, only with a fixed `search_path`, a dedicated minimal owner, input validation, restricted EXECUTE grants, tenant-context validation and tests under the real roles. A definer function is never used to hide an unresolved tenant-authorization problem.

**Jobs.** shared owns the mechanics: scheduling, leasing (`FOR UPDATE SKIP LOCKED` with a lease fencing token), bounded retries, dead letter and alerting. The domain named in `owner_domain` owns the job's meaning and its handler, which runs under that domain's producer role inside a command transaction. Every job carries its organization where it has one, is idempotent on (`owner_domain`, `idempotency_key`), and never disappears silently: an exhausted job is dead-lettered and alerted.

#### 8.0.8 Database security and transaction primitives

Roles, ownership and grants are ADR-017's (accepted 17 Dec 2026, option B; authentication lookups through `shared_auth`, platform workers as `shared_dispatcher` and `shared_job_runner`). shared defines how domains use them, not a second role system.

**`CommandTx` and `ReadTx` are the only way domain code reaches PostgreSQL** (Proposed; the implementation specification goes in 05 §4 and the code in `crates/infra/db`). Domain code never receives a general connection.

Command sequence (the exact placement of locks, the command key and the savepoint is fixed by implementation tests against PostgreSQL). Authorization runs inside the transaction, as in 05 TX-2 (R-11, decided 17 Dec 2026):
1. Authenticate the caller and the device, from server-side records.
2. Begin the transaction.
3. `SET LOCAL ROLE <domain>_producer`.
4. `SET LOCAL transaction_timeout` (Workflow 0.3 §6.0).
5. `SET LOCAL app.organization_id` to the authenticated organization.
6. Authorize: active membership and the command's permission (DEC-31). A refusal is audited in this transaction where required, with no command key (05 TX-8).
7. Insert the command key (scoped to domain and organization), then a savepoint; a replay returns the stored result or refusal.
8. Take the locks the command needs, then capture one evaluation instant with `clock_timestamp()`.
9. Run the domain command.
10. Persist the result, or roll back to the savepoint and persist the refusal.
11. Write audit and outbox records.
12. Commit. Business change, audit and outbox commit or roll back together.

`ReadTx`: a read-only transaction (`SET TRANSACTION READ ONLY`), the domain's role, and a mandatory organization context for tenant reads. It can't be turned into a write.

**Residual risk, stated plainly:** RLS keyed to `app.organization_id` protects against application mistakes, not against compromised backend code, because the application role sets that context itself (ADR-017; 05 §4). The authorization boundary is the server-side check in step 6; RLS is defence in depth. A revocation committed after a command's check doesn't stop that command (05 TX-2, R-04).

#### 8.0.9 Acceptance tests (written first; real PostgreSQL with the real roles; no mocks)

| Test | Expected |
| --- | --- |
| `shr_01_no_tenant_context_reads_nothing` | No tenant rows visible without `app.organization_id` |
| `shr_02_cross_tenant_read_denied` / `shr_03_cross_tenant_write_denied` | Zero rows / RLS violation |
| `shr_04_duplicate_concurrent_command_runs_once` | Exactly one execution |
| `shr_05_replay_returns_original_result` / `shr_06_replay_returns_original_refusal` | Stored result / stored refusal |
| `shr_07_failed_command_leaves_no_audit_or_outbox` | No partial business, audit or outbox rows |
| `shr_08_producer_cannot_write_other_schema` | `42501` |
| `shr_09_producer_cannot_update_or_delete_audit_or_outbox` | `42501` |
| `shr_10_branch_cannot_move_organization` | Trigger rejects (CR-10) |
| `shr_11_second_cashier_ends_first_session` | One active session per device |
| `shr_12_revoked_device_commands_refused` | `device_revoked`; its sessions ended |
| `shr_13_pin_attempts_rate_limited` (if ADR-018) | `rate_limited`, then `credential_locked` |
| `shr_14_step_up_consumed_once` | Second use refused (CR-5) |
| `shr_15_dead_lettered_event_stays_visible_and_replays` | Not deleted; replay deduplicated (CR-9) |
| `shr_16_read_tx_cannot_write` | Refused |
| `shr_17_enrollment_code_guessing_rate_limited` | `rate_limited` after 30 failures from one address in 15 minutes (10 in 10 before slice 2b); the fifth at one branch in 15 minutes cancels its codes; audited (R-06) |
| `shr_18_enrollment_code_expires_and_is_single_use` | `code_expired` after 10 minutes; `code_used` on reuse |
| `shr_19_outbox_event_carries_full_envelope` | All 13 envelope fields present (CR-1) |
| `shr_20_organizations_has_no_verification_status` | The column doesn't exist (CR-2) |
| `shr_21_organization_created_event_names_founder` | `organization.created` carries the founding user (CR-3) |
| `shr_22_user_identifiers_view_shows_verified_only` | Unverified identifiers aren't visible (CR-4) |
| `shr_23_user_hold_needs_two_staff` | Written with `user_holds`, Phase 2 or later (CR-6) |
| `shr_24_contract_view_read_only_for_other_domains` | Another producer can SELECT the view, not the table, and can't write (CR-7) |
| `shr_25_staff_grants_view_keeps_revoked_grants` | Revoked grants stay visible with stable ids (CR-11) |
| `shr_26_cashier_switch_refused_while_till_session_open` | `till_session_open` (R-10) |

#### 8.0.10 CR-1 to CR-11 traceability

| CR | Baseline 2.0 §10.5 need | Met by | Status |
| --- | --- | --- | --- |
| CR-1 | Outbox carries the 13-field envelope | §8.0.6; `shr_19` | Proposed |
| CR-2 | Does `organizations.verification_status` exist, and who maintains it | **Not added.** `organization`'s KYB summary is the only one (Organization 0.4 fallback). KYB is Phase 5; `shr_20` | Proposed |
| CR-3 | Event on organization creation naming the founding user | `organization.created` (§8.0.6); `shr_21` | Proposed |
| CR-4 | Read-only view of a user's verified identifiers | `user_identifiers_v1` (§8.0.5); `shr_22` | Proposed |
| CR-5 | Step-up result bindable to user, organization, purpose and request id | `step_up_results` (§8.0.2), bound to user, session, organization, command kind and idempotency key; `consume_step_up` (§8.0.5); `step_up_tables.rs` | Method decided for TEAM-05 (Mwapsam, 19 Dec 2026); migration self-review approved 19 Dec 2026 |
| CR-6 | User-level sign-in hold, staff-imposed with dual control | `user_holds` (§8.0.2), Phase 2 or later; `shr_23` | Proposed |
| CR-7 | Named cross-schema read-only views allowed under producer roles | §8.0.5; ADR-017 option B; `shr_24` | Proposed |
| CR-8 | How a domain writes audit records, transactionally | Direct INSERT in the command transaction (§8.0.7); ADR-019; `shr_07`, `tx_08` | Proposed; ADR-019 not written |
| CR-9 | Dead-letter, retry limit and replay | §8.0.6 | Proposed |
| CR-10 | A branch never moves between organizations | Trigger on `branches` (§8.0.2); test `shr_10` | Proposed; built 24 Dec 2026 (`shr_10_branch_cannot_move_organization`) |
| CR-11 | Staff grants view with stable ids and full history | `staff_grants_v1` (§8.0.5); `shr_25` | Proposed |

#### 8.0.11 Open decisions this draft depends on

| ID | Decision | Blocks | Safe default until decided |
| --- | --- | --- | --- |
| DEC-31 | Application roles and permissions: **decided 17 Dec 2026** (05 §2) | — | — |
| ADR-017 | Database roles, ownership, grants: **accepted 17 Dec 2026** (option B; R-02 and R-03 resolved by A2 and A3) | — | — |
| ADR-018 (Proposed, not written) | Device enrollment and cashier sign-in method (PIN or user credential), session lifetimes | `devices`, `cashier_sessions`, PINs | Cashier signs in with their own user credential; no PIN |
| ADR-019 (Proposed, not written) | Audit and outbox write grants (INSERT-only, or a definer function) | `audit_records`, `outbox_events` grants | INSERT-only |
| U6 | Branches | `branches` table | `branch_ref` nullable |
| DEC-29/30 | Step-up method and freshness | `step_up_results` use | Decided for TEAM-05 only (Mwapsam, 19 Dec 2026): device signature, 2 minutes, one command. Other step-up uses (USR-06, payouts) stay Open |
| N7 | Audit retention period | Audit archiving | Keep everything |
| V17 | Offline sync | Offline device commands | Online only |

### 8.1 payments (chunk 6): Phase 5, except recorded tenders

> From Phase 2, after V25 is decided, the only payments table in use is `payment_transactions`, with origin `recorded_external`: one row per attempt to record a non-cash allocation, never verified. Everything else below is Phase 5.

Owns payment intents, attempts, evidence, escalations, refunds, provider reversals, receipts, QR codes, and limit reservations. Builds on the §3 tables; the changes and additions are below. State names follow 00 until N13 is decided.

| Table | Key fields | Constraints and rules |
| --- | --- | --- |
| `payment_intents` (extends §3) | adds `organization_id` (replaces business\_id), `origin_kind` (`invoice`, `pos_tender`, `standalone`), `invoice_ref`, `pos_sale_ref`, `tender_ref`, `origin_thread_ref`, `customer_ref`, `purpose`, `payer_msisdn`, `requested_by_membership_ref`, `verified_amount_minor`, `correlation_id`, `aggregate_version`, `gate_a_compliance_version`, `gate_b_compliance_version` | `payer_user_id` becomes nullable: a customer paying a request need not be a Scanpay user. CHECK exactly one origin: `invoice_ref`, or `pos_sale_ref` + `tender_ref`, or `standalone` with `customer_ref` and `purpose` (N10 Open). Partial UNIQUE (`invoice_ref`) WHERE state is open (`created`, `submitting`, `pending_customer`, `uncertain`, `under_review`). Partial UNIQUE (`tender_ref`). Receipts, allocations and postings use `verified_amount_minor` |
| `limit_windows` | `organization_id`, `limit_definition_ref`, `window_start`, `reserved_minor`, `consumed_minor`, `version` | Counter cache; locked FOR UPDATE in a fixed order when an intent is created; nightly recompute from reservations, drift alerts |
| `limit_reservations` | `intent_id`, `window` key, `amount_minor`, `limit_definition_ref`, `status` (`reserved`, `consumed`, `released`), `release_reason` | Source of truth for counters. Held while the intent is open; consumed at the verified amount on success; released on failure or rejection; restoration after refund or provider reversal is N4 Open |
| `refunds` (extends §3) | adds `approval_request_ref` (UNIQUE), `requested_by_membership_ref`, `authorized_at`, `executed_at` | States per 00 §2.6, with `authorized` recorded before any provider call (emits `refund.authorized`, Workflow W2). Refundable remainder checked under a lock on the intent; in-flight refunds count against it |
| `provider_reversals` | `intent_id` (UNIQUE), `provider_report_ref`, `amount_minor`, `reported_at` | Created only from a provider report; full amount; never from a staff action |
| `escalations` | `intent_id` or `refund_id`, `opened_reason`, `state` (`open`, `resolution_proposed`, `closed`), `proposed_outcome`, `evidence_document_ref`, `approval_request_ref` | Operator resolution needs written provider evidence and a second staff member (C2 Open). Closing emits the payment's normal final event |
| `receipts` | `organization_id`, `number`, `intent_id` or `refund_id`, `amount_minor`, `issued_at`, `reversed_by_ref` | Created only on a verified outcome. Numbers gapless per organization, assigned under the organization's payments lock. A reversal adds a linked record; the receipt is never edited |
| `qr_codes` | `organization_id`, `payload_ref` (high-entropy), `status`, `issued_at`, `revoked_at` | Resolving a QR runs the same eligibility gate as any request |
| `command_keys` | As Organization 0.4 §3.8 | Client keys for customer payments, member requests and refunds |

**Gates.** Gate A (intent creation) and gate B (before each provider call) read organization's `collection_policy_v1` and `effective_limits_v1` at the command's evaluation instant and fail closed. A request refused at gate B before any provider call ends `rejected` with reason `collections_blocked` (Baseline calls this `voided`; N13).

**Events:** `payment.verified`, `payment.failed`, `payment.rejected` (or `voided`, N13), `payment.reversed`, `refund.authorized`, `refund.submitted`, `refund.verified`, `refund.failed`, `escalation.opened`, `escalation.closed`. None for in-between states. **Consumes:** `eligibility.recorded`, `restriction.*`, `limit.recorded` (cache invalidation only), `approval.decided`, `approval.expired`. **Contract views:** `payment_status_v1` (for messaging cards and retail tenders: state, verified amount, version), `refundable_amount_v1`.

**Open:** N13, C1, C2, C5, C6, DEC-27, N4, N8, N10, N11, N12; MTN refund API support. **Tests:** Baseline PAY-01–PAY-30, T01–T15 (06 §5).

### 8.2 commerce (chunk 3)

Owns customers and contacts, products and prices, invoices, adjustments and allocations. Replaces 1.1's `contacts` and `invoicing` modules.

| Table | Key fields | Constraints and rules |
| --- | --- | --- |
| `customers` | `organization_id`, `display_name`, `phone_e164`, `user_ref` (nullable), `origin_thread_ref` | UNIQUE (`organization_id`, `phone_e164`) where phone present; phone is PII |
| `personal_contacts` | `owner_user_ref`, `target_kind` (`user`, `organization`), `target_ref`, `nickname` | PK (`owner_user_ref`, `target_kind`, `target_ref`); discovery is opt-in (CON-04) |
| `products`, `prices` | `organization_id`, name, unit, `price_minor`, currency, effective range | Prices are a start-dated series; an invoice line copies the price at issue |
| `invoices` | `organization_id`, `customer_id`, `number` (assigned at issue), `state` (`draft`, `issued`, `partially_paid`, `paid`, `cancelled`), currency, `total_minor`, `due_date`, `origin_thread_ref`, `version` | UNIQUE (`organization_id`, `number`). Lines and totals editable only in `draft`. Overdue is derived (due date passed, balance > 0), not stored. Cancel needs an approved request and zero net allocations |
| `invoice_lines` | `invoice_id`, `line_no`, description, quantity, `unit_price_minor`, `tax_code`, `tax_minor`, `line_total_minor` | Frozen when the invoice is issued (trigger) |
| `invoice_adjustments` | `invoice_id`, `amount_minor` (signed), reason, `approval_request_ref` (UNIQUE), `created_at` | Append-only; the only way an issued invoice's total changes (DEC-25 Open) |
| `allocations` | `invoice_id`, `source_event_type`, `source_ref`, `amount_minor` (signed), `created_at` | Append-only; UNIQUE (`source_event_type`, `source_ref`, `invoice_id`); created only from consumed payment, refund or reversal events. Balance = total + adjustments − allocations |
| `fiscal_submissions` | reserved | Unused until DEC-17 is decided |

**Rules.** A verified payment above the outstanding balance: allocation capped at the balance, excess handling N9 Open. A provider reversal unwinds the allocation as a new negative allocation (C4 proposed `cascade_unwind`); history is never deleted.

**Events:** `invoice.issued`, `invoice.adjusted`, `invoice.cancelled`, `allocation.recorded`. **Consumes:** `payment.verified`, `payment.reversed`, `refund.verified`, `approval.decided`, `approval.expired`. **Contract view:** `invoice_balance_v1` (for payments' one-open-request check and messaging cards).

**Open:** DEC-25, DEC-26, DEC-17, C4, N9. **Tests:** Baseline COM-01–COM-04; to be expanded in the full draft.

### 8.3 finance (chunk 7): Phase 5 (V27)

> Before Phase 5, operational reports come from read models and nothing is posted to a ledger (V27, safe default). The `pos_sale.completed` and `till.closed` posting sources below apply only if V27 decides otherwise, or once Phase 5 starts.

Owns the ledger (§3 tables, renamed to schema `finance`), statement imports, matching and reconciliation. Account names wait for DEC-01 and DEC-18.

| Table | Key fields | Constraints and rules |
| --- | --- | --- |
| `accounts`, `journal_entries`, `postings`, `account_balances` | As §3 | I1–I11 unchanged. `journal_entries` add `source_event_type`, `source_ref`, `posting_kind`; UNIQUE on the three, so a redelivered event never posts twice |
| `statement_imports` | `provider`, `period`, `file_document_ref`, `file_sha256`, `imported_by`, `imported_at` | UNIQUE (`provider`, `file_sha256`); the file itself is a shared document |
| `statement_lines` | `import_id`, `line_no`, `provider_reference`, `amount_minor`, `direction`, `value_date`, `raw` | Append-only; never edited |
| `matches` | `statement_line_id` (UNIQUE), `target_kind` (`payment`, `refund`, `payout`), `target_ref`, `match_rule`, `matched_at` | One match per line; unmatched lines open a case |
| `recon_cases` | `organization_id` (nullable for platform-level), `kind` (`unmatched_line`, `amount_mismatch`, `status_mismatch`, `missing_line`, `duplicate_reference`), `state` (`open`, `decision_proposed`, `approved`, `closed`, `escalated`), refs, `version` | A case never changes a payment's state; a status mismatch is attached as evidence to the payment's escalation (C3 proposed) |
| `recon_decisions` | `case_id`, `proposed_by`, `decision`, `adjusting_journal_ref`, `approval_request_ref` (UNIQUE) | Approver is a Finance member who did not propose it (N3 Open for Owner fallback) |

**Posting sources:** `payment.verified` (collection), `refund.verified` (refund), `payment.reversed` (reversing journal; parks until the original posting exists), `pos_sale.completed` for cash tenders, `till.closed` for cash differences, approved reconciliation decisions (adjusting journal). Approval events are never a posting source (R4).

**Events:** `posting.created`, `recon.case.opened`, `recon.case.decision_approved`, `recon.case.closed`. **Open:** DEC-01, DEC-18, DEC-17, C3, N3. **Tests:** Baseline FIN-01–FIN-06; ledger invariant suites (06 §5).

### 8.4 retail (chunk 5): Phases 1–4, the core of the product

**Version 1.3 (17 Dec 2026).**
- Retail is the POS domain (01 §3.16, POS-01 to POS-26). It owns the Retail product's sale and its allocations, the shared POS infrastructure (tills, cash, tenders, receipts) and, from Phase 4, one module per industry product, each with its own lifecycle (V1 amended 17 Dec 2026; see Phase 4 below). It never depends on a payment provider (V22).
- Everything here is **Proposed**, at design level. Field types, command contracts and acceptance tests come in the full draft, tests first (TDD).
- An Open decision named below is built only as its safe default (OPEN-CODE).

**Dependency boundary (governs):**

```
retail        sales · allocations (tenders) · cash · receipts        ← owns the sale
   │  outbox events / commands through a stable contract
   ▼
payments      payment transactions · verification · provider orchestration   (Phase 2: recorded_external; Phase 5: providers)
   │  adapter boundary
   ▼
infra         provider-sim · mtn-momo · (airtel, zamtel later)
```

**Rules across the boundary:**
- **Ownership.** payments never writes retail tables, and never decides whether a sale may be recorded.
- **No direct links.** There are no cross-schema foreign keys, and each side reads the other only through contract views.
- **No dependency cycle.** The retail crate never depends on `scanpay-payments` or `crates/infra/*`.

**Payment event semantics (05 §2; tested per 06):**
1. **Cash stays in retail.** Cash allocations are recorded and completed entirely inside retail and emit no payment request.
2. **Only non-cash allocations** may emit a payment-processing request (`allocation.requested`, a working name until N13).
3. **Separate keys.** Payment processing has its own idempotency key, separate from the sale's key. Resubmitting a sale never creates a second attempt, and a payment retry never touches the sale.
4. **Duplicates.** Duplicate events or callbacks produce no duplicate verification records; consumers deduplicate by event id (R6).
5. **Late answers.** A late answer never overwrites a newer state. Transitions are checked against the aggregate version and the state machine.
6. **Failed attempts.** A failed or timed-out attempt never changes the sale or the allocation amount. A new attempt or a different tender is an explicit new command.
7. **Undelivered events.** The request event and the allocation are written in one transaction. An event not consumed within a configured age leaves the allocation "verification pending" and raises an alert. Nothing is assumed paid or failed (R1). The runbook goes in `docs/runbooks/`.

**Abstraction:**

| Concept | Meaning | Owner |
| --- | --- | --- |
| `PaymentMethod` | cash, mobile money, card, bank transfer | Reference data |
| `PaymentAllocation` = `tenders` | The amount allocated to a sale through one method. Phase 1 has one cash allocation per sale | retail |
| `PaymentTransaction` | One attempt to process or record a **non-cash** allocation; one allocation may have several attempts. **Cash has none** | payments (§8.1) |
| `PaymentProvider` | The provider adapter trait. **Not introduced before Phase 5** (KISS: it needs two real implementations) | `crates/infra/*` |

**Tables (design level):**

| Table | Key fields | Constraints and rules |
| --- | --- | --- |
| `tills` | `organization_id`, `branch_ref` (NOT NULL since 24 Dec 2026; U6), `code`, name, status, `next_receipt_seq` | UNIQUE (`organization_id`, `code`). The till code appears in receipt numbers. `next_receipt_seq` is the till's receipt counter (see Locks and receipt numbers) |
| `devices` | Owned by **shared** (device registration and credentials); retail reads `device_binding_v1` | A device is bound to one organization and till; it can be revoked |
| `till_sessions` | `till_id`, `device_ref`, `opened_by_membership_ref`, `float_minor`, `state` (`open`, `counting`, `closed`), `expected_cash_minor`, `counted_cash_minor`, `variance_minor`, `variance_approval_ref`, `closed_at` | One open session per till (partial UNIQUE). Expected cash = float + net retained cash − cash refunds paid out. A variance needs approval (DEC-37; safe default: every variance). Built 19 Dec 2026 (migration `20261219000004`, self-review approved by Mwapsam 19 Dec 2026, merges once CI passes on the pull request): a count with a variance publishes `till_session.variance_held`, and a later matching count of a held session publishes `till_session.variance_cleared` (both on the session's `till_session_cash_up` stream, aggregate version the count's place in the session); consuming workflow's `approval.decided`, the system command `close_approved_variance` closes the session with that count's figures and `variance_approval_ref` only while the session is counting and the count is its latest (else stored `approval_stale`); a closed session's variance is zero unless an approval is recorded |

**Till sessions built (18 Dec 2026, migration `20261218000006`; self-reviews approved by Mwapsam 18 Dec 2026, merge once CI passes on the pull request):** `till_sessions` (one live, `open` or `counting`, per till; `closed` is final; a closed session has no variance until variance approval exists), `till_session_counts` (every count, append-only), `cash_movements` (append-only; only `float_in` so far, so expected cash is the float), and `till_session_v1` for shared's R-10 check. Opened by `user`, device and cashier session (no membership ref: the membership is checked per command). Commands `open_till_session` and `close_till_session`, through `CommandTx::run_pos`. Decided by Mwapsam 18 Dec 2026: a count with a variance holds the session in `counting` (DEC-37's safe default) and a later count with none closes it; the opener, or a member with `till.manage`, closes. `open_sales_remain` comes with sales.
| `pos_sales` | `id` (device-generated UUID v7), `organization_id`, `till_session_id`, `receipt_number`, `provisional_ref` (Phase 3), `state` (`open`, `completed`, `voided`), `payable_minor`, `void_reason`, `correlation_id`, `version` | UNIQUE (`organization_id`, `id`). Created `open` with its lines; `payable_minor` is computed by the server and snapshotted at creation. The trigger allows only `open → completed` (allocations sum exactly to `payable_minor`) and `open → voided` (no allocation, reason present) (CR-V20, approved 17 Dec 2026). Never edited after `completed` or `voided` (trigger). `receipt_number` is null until completed; a voided sale never gets one. A till session can't close while it has `open` sales |
| `sale_lines` | `sale_id`, `line_no`, `product_ref`, `product_name`, quantity, `unit_price_minor`, `line_total_minor` | The price and name are snapshotted at sale time. Quantities are integers until V3. No tax columns until V23 |
| `tenders` (`PaymentAllocation`) | `sale_id`, `origin` (`cash`, `recorded_external`, `simulated`, `provider_verified`), `amount_minor` (applied), `cash_received_minor`, `change_minor`, `cash_returned_minor`, `verification_state`, `payment_transaction_ref` (non-cash only) | `cash` and, since V25 (decided 23 Dec 2026; built 23 Dec 2026 behind `POS_RECORDED_TENDERS`), `recorded_external`: several a sale, each its own command, at most 10; `method` (`mobile_money`, `card`, `bank_transfer`, `other`; Proposed) and an optional `reference` (1 to 64 characters) on a recorded tender only, which has no cash figures and writes no cash movement; tenders never add up to more than the payable amount. `simulated` is refused outside test and staging; `provider_verified` waits for Phase 5. CHECK: change ≤ received − applied. `payment_transaction_ref` must be null for cash |
| `receipts` (retail) | `organization_id`, `sale_id`, `number`, `issued_at` | UNIQUE (`organization_id`, `number`). The number is issued by the server, branch–till–sequence (V28) |
| `receipt_reprints` | `receipt_id`, `printed_by_membership_ref`, `till_id`, `printed_at` | Append-only; never a new sale or number |
| `returns`, `return_lines` (Phase 2; built 19 Dec 2026, `20261219000006`) | `sale_id`, `currency`, `amount_minor`, `reason`, `authorized_by_user_id`, `authorized_at`; lines: `line_no`, `quantity`, `amount_minor` | Of a completed sale in its currency. Authorized as recorded (no separate state). Quantities can't exceed those sold minus earlier returns (under a lock on the sale); each line is priced from the sale line and the lines add up to the return (deferred check). Never edited or deleted |
| `cash_refunds` (Phase 2; built 19 Dec 2026) | `return_id`, `currency`, `amount_minor`, `requested_by_user_id`, `device_ref`, `cashier_session_ref`, `approval_ref` (workflow's approval request), `decided_at`, `executed_by_user_id`, `executed_at`, `till_session_id`, `state` (`requested`, `authorized`, `rejected`, `executed`), `version` | Refunds of one return, rejected ones excepted, never exceed it (under the sale's lock). Moves only requested → authorized or rejected (workflow's decision; the requester never decides, R7), then authorized → executed once, into an open till session with exactly one matching `refund_out` movement (deferred check). The payout locks the session `FOR UPDATE` and never exceeds its expected cash (`insufficient_cash`), so expected cash never goes below zero. `abandoned` is not built (YAGNI): an unexecuted refund simply stays authorized. The idempotency key is retail's command key |
| `cash_movements` | `till_session_id`, `kind` (`sale_in`, `change_out`, `returned_out`, `refund_out`, `float_in`, `drop_out`), `amount_minor`, `source_ref` | Append-only. The source for expected cash |

**Locks and receipt numbers (Proposed; retail's TX-6 lock order; tested by P15, P17 and P19–P21):**

- **Lock order:** till session, then sale, then till. Every retail command takes its locks in this order only, so retail commands can't deadlock on each other.
- **Create a sale:** locks its till session `FOR SHARE` and is refused `session_closed` unless the session is `open`.
- **Tender and void:** lock the till session `FOR SHARE`, then the sale `FOR UPDATE`, and only then check its state. The first to commit wins. The other then sees the sale `completed` or `voided`, is refused, and the refusal is stored on its command key.
- **Close a till session:** locks the session `FOR UPDATE`. That waits for every create, tender and void holding the session, then refuses `open_sales_remain` if any sale is still `open`. A create that arrives after a successful close sees `closed` and is refused `session_closed`. Expected cash is computed under the same lock, so no tender's cash movement can land after it. While the session is `open` it also refuses `held_sales_remain` if an offline sale of the session's opener waits for review and could still go on it (slice 2f); an upload shares the same lock until it commits, so neither misses the other.
- **Receipt numbers:** the tender that completes a sale locks its till `FOR UPDATE`, takes `next_receipt_seq` and increments it, in the same transaction. A completion that fails rolls the counter back with it, so it consumes no number. PostgreSQL sequences aren't used, because they leave gaps on rollback. UNIQUE (`organization_id`, `number`) on `receipts` is the backstop. Whether numbers must be gapless is part of V28 (Open); this design leaves no gaps either way.

**Sale completion and cash semantics (V29; Proposed safe defaults):**

| Rule | Detail |
| --- | --- |
| Separate amounts | Payable, cash received, cash applied, change given and cash returned are separate fields. Net retained = received − change − returned |
| Example | Goods K85, cash K100: applied K85, change K15, the till's net cash +K85. Cash-up uses net retained cash only |
| Underpayment | Phase 1: the submission is refused and nothing is recorded. Once split tenders exist (Phase 2), an abandoned partial sale records the cash returned, so its net retained cash is zero |
| Overpayment | Overpayment is change, never applied to the sale |
| Server totals | The server recomputes every total; a client's claim is never accepted |
| Rounding | No rounding; exact ngwee (DEC-37) |

**Sale identity and receipt numbers (V28):**

- **Sale id.** A UUID v7 generated by the device, which is also the sale's idempotency key.
  - **Format.** It is validated as a UUID v7, with a timestamp inside an accepted window (online: minutes; offline: up to the V17 maximum age).
  - **Retries.** Same id with the same body returns the stored result. Same id with a different body is refused (`idempotency_conflict`).
  - **Trust.** The id identifies the sale and grants nothing. On every submission the server checks the device, till, open session and permission. The organization always comes from the authenticated session.
- **Receipt number.** Unique within the organization, issued by the server, branch–till–sequence (for example `B01-T03-000123`).
  - **Offline.** An offline receipt carries a provisional reference unique per device (device code + sequence). The final number is assigned at sync, and both stay linked.
  - **Reprints.** A reprint is a recorded event marked as a reprint, carrying the original receipt reference. It never creates a sale or a new number.
  - **Timing.** V28 must be decided before Phase 3 offline work.

**Voids, returns, refunds and reversals** are distinct operations:

| Operation | Meaning | Phase |
| --- | --- | --- |
| Void | Cancel a sale before any tender; the original record and its audit trail are kept | 1 |
| Return | Goods come back; a new record (R3); never a refund by itself | 2 |
| Refund | Money goes back. Cash: linked to an authorized return (three audited steps: return authorization, refund authorization, cash execution). Provider-backed: Phase 5 (V10) | 2 (cash), 5 (provider) |
| Reversal | Correction of a recorded financial transaction | 5 |

**Phase 3 (V17, decided before work starts).** A sync endpoint accepts late cash sales within the maximum offline age. Conflicts are handled as follows:
- a changed price is accepted at the price paid and flagged
- a deactivated product is accepted and flagged
- a sale that is too old, or comes from a closed session, goes to a review queue; one from a revoked device is refused (`device_revoked`) and holds nothing (a future, owner-authorized recovery is not specified; 26 Dec 2026)
- a duplicate id is idempotent

Nothing is silently dropped.

**The session it was made in (slice 2f; decided 27 Dec 2026 and 1 Jan 2027; migration `20270103000000`, approved by Mwapsam 1 Jan 2027; built 2 Jan 2027).** A waiting sale, Retail's (`held_sales`) or Transit's (`transit_held_ticket_sales`), can name the till session it was made in (`till_session_ref`): one of its own till, never changed. That session's opener made the sale. A sale whose session doesn't check out waits as `made_by_unverified` and names none. Sales held before this name none.

**What a receipt shows of the shop (slice 2d; migrations `20270104000000`–`0001`, approved by Mwapsam 2 Jan 2027).** `shared.branches` has an optional `phone` and `address`. `retail.receipt_shops` keeps, by receipt number, the business name, TPIN, phone and address in force when a Retail, Restaurant or Transit receipt was issued, read through `shared.receipt_shop_v1`. Insert only. A receipt issued before it has no row and shows them empty.

**A till whose device is gone (slice 2c; decided 27 Dec 2026 and 2 Jan 2027; migrations `20270104000004`–`0006`, approved by Mwapsam 2 Jan 2027).** Retail reads which tills still have an active device from `shared.connected_tills_v1`. For one that doesn't, `close_disconnected_till`, `void_disconnected_sale`, `void_disconnected_bill`, `cancel_disconnected_order` and `void_disconnected_ticket_sale` run as an Owner or Manager from elsewhere, by the same rules as at the till; while it has one they are `till_still_connected`. Such a count has no `cashier_session_ref`. Its `till_session.variance_held` says `till_disconnected`, and workflow keeps that as `approval_requests.needs_step_up`.

**Importing products (slice 2e; no migration).** `import_products` adds a whole file's products in one transaction or none. The file isn't kept (D-13).

**Phase 4: industry products (V1 amended 17 Dec 2026; Proposed).** Scanpay runs four products: Retail, Restaurant, Fuel and Transit. Each organization runs exactly one. Phase 4 builds them in order: Restaurant, then Transit, then Fuel (order set by Mwapsam, 30 Dec 2026). This section authorises no implementation and no migration, and changes nothing in Phase 1: `pos_sales` and `crates/domains/retail/src/domain/sale.rs` are the Retail product's lifecycle, not a base the other products inherit.

**Industry module (governs):**

> Each industry is an independently bounded module within the retail domain. It owns its transaction tables, lifecycle, commands, refusal codes and operational metrics. Introducing another industry requires a new module; it must not extend or modify an existing industry's transaction lifecycle. Shared infrastructure is accessed through documented contracts.

- **Owned by each module:** its tables, its state-machine enum and the database triggers that enforce its transitions, its command handlers, validation and refusal codes, and its reporting contract (product-specific metrics; shared read-model infrastructure).
- **No reaching across:** a module never writes another module's tables, and it reads them only through a documented in-domain contract. The one-writer rule applies between modules as it does between domains.
- **Shared retail infrastructure:** tills and till sessions, `cash_movements`, tenders and receipts. Modules reach it only through its documented contract. The triggers that guard these tables stay with the infrastructure, not with any one product.
- **Outside retail:** devices, identity, cashier sessions and audit stay in `shared` (§8.0). A device's identity is separate from the person using it, and both are recorded on every command. Peripherals (printers, scanners, kitchen displays, validators) are client concerns; the API guarantees only device identity and authorization.

**Product boundary:**
- `product` (`retail`, `restaurant`, `fuel`, `transit`) is an organization business setting, written by `organization` and published through a narrow contract view, `organization_product_v1` (organization id and product only). Organization 0.4 needs this added (06 §6).
- Every command is checked on the server, after authentication and permission: a module's command from an organization running another product is refused with `product_not_enabled`. Branches inherit the organization's product.
- The product setting never reinterprets existing transactions. Changing it waits for **V30**: safe default, not supported.

**Shared tender semantics.** The shared tender record standardises the amount, origin (00 §2.10), references and reconciliation. Each module decides when and how a tender may attach to its own transaction: Retail to a sale; Restaurant to a bill, possibly split (V5); Fuel to an attendant-recorded fuel transaction; Transit to a ticket or fare obligation (V2). `recorded_external` is a cashier's record only: it never means Scanpay verified the payment or that settlement occurred. **V25 (decided 23 Dec 2026) governs** the external-terminal tender contract for every product, but it is not built: cash only until it is, the pilot included.

**Fuel module (outline; V3, V31).**
- **Attendant-driven.** No forecourt automation is assumed. An attendant's shift is a till session on the attendant's device.
- **Fuel transaction.** Each transaction records the fuel product, the pump reference, the litres actually dispensed, the unit price snapshot, the amount, the attendant's membership and the session. Its id is device-generated (UUID v7) and is also its idempotency key.
- **States** (Proposed): `recorded` (litres captured, awaiting payment), `completed`, `voided`. A void is allowed only before any tender, with a reason (V20).
- **Fuel prices.** Prices are a start-dated series of immutable rows per organization and fuel product. The price in force is read at the command's evaluation instant (`clock_timestamp()` after locks) and snapshotted on the transaction. A later price change never alters a recorded transaction. If the client's price or amount differs, the command is refused with `price_changed`.
- **Payment paths.** Payment is taken at the vehicle (a tender recorded in the attendant's session) or at the kiosk (a tender recorded by the kiosk cashier against the fuel transaction's reference, in the kiosk session). Both paths are supported (02 §6.9).
- **Session close.** A session can't close while it has `recorded` transactions (`outstanding_transactions`).
- **Corrections after tender** (wrong quantity, wrong transaction or attendant) are never edits (R3); they wait for **V31**.
- **Quantities.** Litres are fractional, which waits for **V3**.
- **Shop and foodservice** sales at the station belong to the Fuel product.
- **Forecourt and tank gauge integration** is deferred; it would arrive as an adapter in `crates/infra`.

**Restaurant (V5, decided 26 Dec 2026: see 06 §6)** and **Transit (V2)** are designed in their own module drafts before their tables. Restaurant's tables are built (26 Dec 2026): `restaurant_tables` (a named place in one branch, migrations `20261226000010`–`0011`); `restaurant_orders` and `restaurant_order_lines` (the work: an order at one till session, at one table or none, lines only ever added to as records, R3; status `open`, `billed`, `closed` or `cancelled`, one open or billed order per table; migrations `20261226000012`–`0013`); and `restaurant_bills`, `restaurant_bill_lines` and `restaurant_bill_tenders` (the money, migration `20261226000013`: one bill per order at a time, freezing the order's live lines, prices and tax rate; status `open`, `paid` or `voided`; a bill's lines must add up to its total and its tenders never exceed it, both checked at commit; it is `paid` exactly when its tenders cover it, with a receipt number from the till's series shared with sales; `voided` only with no tender, with reason, who and when). A paid bill closes its order; voiding one reopens it. A bill's cash enters its till session as one `bill_in` cash movement a cash tender (what the till keeps) and its tracked products leave stock as `bill` stock movements. Split bills are built (26 Dec 2026, migration `20261226000014`): a split's parts are bills sharing a `split_id`, with `split_kind` (`lines` or `equal`), `part_no` and `part_count` (2 to 20); at commit an order holds at most one billing (one whole bill or one split), a split's parts are all live or all voided and add up to the order's live total, an equal part has no lines and every part but the last is the total divided by the parts rounded down, and by lines the parts' lines are exactly the order's live lines once each; a part can't be voided while any part of its split holds a tender; the order closes only when every part is paid, and its tracked products leave stock then, once, for the order's live units, on the last part's `bill` movement. Modifiers are built (26 Dec 2026, migration `20261226000015`): `restaurant_modifiers` (the organization list: a name unique among active ones ignoring case, a price change of 0 to 10,000,000 ngwee, retired is final); `restaurant_order_line_modifiers` (at most 10 on a line record, copied with name and change from an active modifier, only on the open order's latest record and never a removal; a line's modifiers change by a `set_modifiers` record, and a quantity change copies them); `restaurant_order_live_lines` prices a unit as its product's price plus its modifiers' changes, within 100,000,000 ngwee; `restaurant_bill_lines.base_price_minor` and `restaurant_bill_line_modifiers` freeze them, a bill line's unit price being its base price plus their changes, checked at commit. Modifiers are not stock items. Kitchen tickets are built (27 Dec 2026, migration `20261226000016`): `restaurant_kitchen_tickets` (numbered per order; `feed_no` per branch, one more than the branch's highest, written under a per-branch transaction lock so feed numbers commit in order; in its order's branch and session; never for a cancelled order) and `restaurant_kitchen_ticket_lines` (a line's latest record as `new`, `changed` or `removed` against what the kitchen last had, with `previous_quantity`; removed reported once); at commit a ticket has a line and leaves nothing unsent (`restaurant_order_unsent_lines`, comparing quantities and modifier sets); `restaurant_order_lines.reason`, which a record cutting a line below what the kitchen has must carry. Cancel tickets are built (27 Dec 2026, migration `20261227000000`, approved by Mwapsam 27 Dec 2026): `restaurant_kitchen_tickets.kind` (`send`, the default, or `cancel`) and `cancel_reason` (a cancel's, never a send's); a send is never for a cancelled order and a cancel only for one, at most once an order; each cancel line is `removed`, at its line's latest record, against what the kitchen last had, only for a line the kitchen has, and at commit a cancel leaves nothing in the kitchen. Bill reprints are built (27 Dec 2026, migration `20261226000018`, approved by Mwapsam 27 Dec 2026): `restaurant_bill_reprints` (append-only, numbered per bill 1, 2, 3 ..., each continuing the last, only for a paid bill; who, when, which till, device and cashier session). A paid bill has no counter column: it never changes, so its reprint count is its rows. A transit ticket has its own lifecycle (issued, validated, expired, cancelled) and is not a retail sale. V2 decides where transit ticketing lives (recommended: a module inside `retail`).

**The Restaurant menu (V33; migration `20261231000000`, approved by Mwapsam 31 Dec 2026).** A dish stays a product; `products` is unchanged. `restaurant_menu_groups` (name 1 to 40, one active use ignoring case, position; retired is final). `restaurant_menu_items` (one a product: group or none, `station` kitchen or bar, position, version; a product without a row is in no group and made in the kitchen). `restaurant_choices` (a question) with 1 to 20 active `restaurant_choice_options` (a price change of zero or more; name and price never edited), and `restaurant_menu_item_choices` (up to 5 a dish, replaced as a list). `restaurant_menu_absences` (off today: branch, dish and Lusaka day, ended once). `restaurant_order_line_choices` holds a line record's answers as the menu had them: at commit an added line answers each active question of its dish once, a change of quantity or modifiers keeps the answers, and `set_choices` changes them. `restaurant_bill_line_choices` freezes them, and a unit is its dish plus modifiers plus answers, at most K1,000,000. `restaurant_kitchen_ticket_lines.station` is set by the database on each new line and stays with the line; empty on older ones, read as the kitchen. Forced RLS on every table. *Commands built 31 Dec 2026 (`src/db/restaurant_menu.rs`): `create_`, `update_` and `retire_menu_group`, `set_menu_dish`, `take_dish_off_today`, `put_dish_back`, `create_` and `retire_choice`, `add_` and `retire_choice_option`, each `catalogue.manage`, holding the organization's menu lock alone; `add_order_line` and `set_order_line_choices` share that lock after the order's, so a question put on a dish at the same moment is a refusal (`choice_required`), not a failed commit.* *Migration `20261231000001` (approved by Mwapsam 31 Dec 2026): a record that changes a line's quantity or answers may carry a modifier retired since, exactly as the line's record before it had it.* Design: `docs/decisions/2026-12-31-restaurant-menu-guest-ordering-migration-design.md`.

**Guests' ordering (V32, M3; migration `20270104000007`, approved by Mwapsam 2 Jan 2027).** `restaurant_guest_settings` (one a branch: `off`, `menu` or `order` and its till, by version; none is `off`). `restaurant_table_codes` (one working code a table, one a branch for the menu alone; a new one revokes the last). `restaurant_sittings` (the guests at a table, in the guest-order till's session: `waiting` until staff confirm a first order, `open` with the table's order, `closed` for good when that is paid or cancelled, or staff end one never confirmed). `restaurant_guest_phones` (a token's hash and nothing about the person; confirmed once, blocked once). `restaurant_guest_orders` (`waiting` to `accepted`, `refused` or `withdrawn`, final; one waiting a phone; its id is the phone's) and `restaurant_guest_order_lines` (the dish, price and note as the guest saw them). Accepting puts every line on the table's order and one ticket in the kitchen's feed, in one transaction, or nothing. An order line, a ticket and a bill share name either the staff member or the guest who made it. A guest can withdraw their own waiting order; the sitting stays, and one left with nothing waiting is closed with its till session or table. At most ten orders wait in a sitting (approved by Mwapsam 2 Jan 2027; counted under the sitting's lock, not by the schema), and staff can refuse them all in one command. The bill is shown only to a phone confirmed and not blocked. An order at a sitting table is changed and billed at any till of the branch, cancelled and paid at its own (amends V5). Every order's table is in its till's branch.

**Restaurant bill shares (V32, M2; migration `20270101000000`, approved by Mwapsam 1 Jan 2027; commands built test first that day).** One bill, several payments. `restaurant_bill_shares` is what one person pays: `kind` `items`, `equal` (with `equal_of_minor`, what was owed when they agreed to split, and `equal_count`) or `all`; `amount_minor`; `state` `held` → `paid` or `released`, both final; `held_until`; and, once paid, its own receipt number and tax part. `restaurant_bill_share_items` names the unit of the line and how much of it, so a dish can be shared. `restaurant_bill_tenders.share_id` (empty when a payment names no share) pays one held share, once, for exactly its amount. Held plus paid shares never pass the bill's total, nor one unit its price; at most 50 live shares a bill. An equal share is rounded down and the last takes what is left. Tax goes by running total, so the parts add up to the bill's. Part of a bill is paid by card or mobile money only; a share that is the whole bill also takes cash. No share by items once an equal share is paid, and none held once the bill is paid or voided. A bill split the old way takes no shares, and a bill never mixes payments with and without one. Every change locks the bill's row. Forced RLS on both. **Commands:** `make_bill_share` and `release_bill_share` (any cashier at the bill's till) and `pay_bill_share` (only the till session's opener). The server works out every amount. A hold lasts 10 minutes (decided by Mwapsam 1 Jan 2027); one that has run out stays payable until another share, a void or a payment of the whole bill releases it. The 50th share must take all that is left. The bill carries its last share's receipt number (decided by Mwapsam 1 Jan 2027). **Migration `20270101000001` (approved by Mwapsam 1 Jan 2027):** an equal share names its split's first share (`equal_first_share_id`), so a split gives out what was owed when it was made and no more (and, with migration `20270101000002`, approved by Mwapsam 1 Jan 2027, seats no more people than it was made for); and a reprint names its share (`restaurant_bill_reprints.share_id`), each receipt numbered by itself, also before the whole bill is paid. A bill that already has a payment can be finished by card or mobile money when `POS_RECORDED_TENDERS` is off. `void_bill` and `tender_bill` are refused `bill_has_shares` while a share is live, and `tender_bill` refuses part of a bill in cash, `bank_transfer` or `other` (`split_tender_not_allowed`), except on a part split the old way.

**Restaurant bill refunds (V5, POS-14, POS-15; 2 Jan 2027; migrations `20270104000014`–`0015`, approved by Mwapsam 2 Jan 2027).** `restaurant_bill_refunds`: one refund of a paid bill, with `value_minor` (what its dishes cost on the bill), `amount_minor` (the cash to pay back), the reason, who asked, and its state: `requested`, then `authorized` or `rejected`, then `executed`. `restaurant_bill_refund_lines`: its dishes, frozen at the prices billed. Both are append-only but for the state columns; the bill's rows never change (R3).

- **Rules the database keeps:** the bill is paid; a line is a dish of the bill at its price; with the order's row locked, no dish is refunded more often than it was billed and no more cash than the bill kept, counting every refund that wasn't rejected; the lines add up to the value at commit; one decision, one payout.
- **An equal split's parts** have no lines, so they are refunded together (`restaurant_bills_refunded_together`, `restaurant_bill_dishes`): the order's dishes against the cash all the parts kept, once all are paid. A part of a split by lines is a bill of its own.
- **Events:** `bill_refund.requested` v1 opens workflow's `bill_refund` approval; `approval.decided` records the decision; `bill_refund.executed` v1 reaches the report totals. The payout is one `refund_out` cash movement.
- **Reports (approved by Mwapsam 2 Jan 2027):** counted on the day paid out (`report_counted` kind `bill_refund`). The dishes and their tax part count as a return of who approved it, in the bill's branch; the cash as a refund of who paid it out, in the paying till's branch.
- **Stock is unchanged (approved by Mwapsam 2 Jan 2027):** the dish was made.

**Transit (V2, decided 27 Dec 2026: a module inside `retail`; see 06 §6).** Routes are built (27 Dec 2026, migration `20261227000002`): `transit_routes` (organization-wide, a name unique among active routes ignoring case, `stop_count` 2 to 50 fixed at creation, `active` or `retired`, retiring final; UPDATE only on name, status, version and `retired_at`) and `transit_route_stops` (insert-only, a name unique on its route ignoring case, positions 1 to n; deferred constraint triggers keep exactly `stop_count` stops at commit, so no stop is ever added, changed or removed later). Forced RLS on both. `transit.manage` (Owner, Manager; migration `20261227000001`) creates, renames and retires; any member or a till's cashier token reads. Fares, trips and ticket sales are built (27 Dec 2026, migrations `20261227000003`–`0005`, self-reviews approved by Mwapsam 27 Dec 2026): `transit_fares` (a forward stop pair on a route, start-dated, never backdated, a scheduled row cancellable before it starts; the fare in force is the latest started row not cancelled); `transit_trips` (a route's departure with 1 to 200 seats, one per route and time, `scheduled` then `departed` or `cancelled` with a reason, final; a trip holding a live ticket is never cancelled); `transit_ticket_sales` (the device's UUID v7 id, one trip, a till session and till, `open` then `paid` with a receipt number from the till's series or `voided` with a reason before any tender, the tax part at the rate in force), `transit_tickets` (1 to 20 a sale, each a forward stop pair at the route's fare in force, kept with the fare's id; `pending`, then `valid` when its sale is paid, `validated` once at boarding while its trip is scheduled, or `voided` with its sale; a trip's pending, valid and validated tickets never pass its seats, counted under the trip's lock; expired is read, never stored) and `transit_ticket_tenders` (a sale tender's shape and rules). A ticket sale's cash enters the till session as `ticket_in`. Forced RLS on every table. `transit_ticket_refunds` (migration `20261227000006`): one refund a ticket, rejected ones aside, for a valid ticket while its trip is scheduled, at most its fare and, under the sale's lock, within the cash its tenders kept less its other refunds; `requested`, then `authorized` or `rejected` (from workflow's `ticket_refund` approval, migration `20261227000007`), then `executed` with a `refund_out` movement; a ticket is `cancelled` exactly when its refund is executed (deferred triggers), which frees its seat, and can't be validated while a refund is requested or authorized. Reports: a paid ticket sale and a paid-out ticket refund are counted into `daily_member_totals` (as a sale credited to the till session's opener, and as a refund credited to who paid it out) and marked in `report_counted` (kinds `ticket_sale`, `ticket_refund`, migration `20261227000008`); tickets name no product, so `daily_product_totals` has none. Receipt reprints (migration `20261227000009`): `transit_ticket_sale_reprints`, insert-only, numbered per paid sale. Numbered seats (migration `20261227000010`): `transit_trips.numbered_seats` (fixed when scheduled) and `transit_tickets.seat_no`; on a numbered trip every ticket holds one of its seats that no live ticket holds (partial unique index `transit_tickets_one_seat`), an unnumbered trip's tickets none. Offline ticket sales (V17 for Transit, migration `20261227000011`): `transit_offline_ticket_sales` marks a sale made offline (device, provisional reference unique per device, made at, flags; insert-only, recorded while the sale is open before its tickets), and `transit_held_ticket_sales` keeps a sale waiting for review (trip, tickets as JSON with `boarded`, cash figures, reasons; decided once). An offline sale's tickets keep the structural rules but not the trip-scheduled, fare-in-force, capacity or seat-required ones, may have no `fare_id` (not sold at the fare in force when made), and become valid or validated whatever the trip's status; every online ticket keeps every rule. All three migrations were approved by Mwapsam 27 Dec 2026; they merge once CI passes on a pull request.

**Phase 5.** A provider tender is held while pending. No cash may be added while it is unresolved (DEC-37), and it is confirmed only by the provider's verified answer (POS-25).

**Events:**
- **Published:** `pos_sale.completed` (v1, built 21 Dec 2026: sale id, currency, amount), `pos_sale.voided`, `till.closed`, `return.authorized`, `cash_refund.executed`, `allocation.requested` (non-cash only). Event names are working names until N13.
- **Consumed:** `payment_transaction.*` (verification outcome, recorded on the allocation), `approval.decided`.
- **Contract views:** `sale_summary_v1` (for reports and payments).

**Report read models (POS-17; built 21 Dec 2026, migration `20261221000000`; self-review approved by Mwapsam 21 Dec 2026).** The Retail product's reporting contract; another industry module brings its own.
- `daily_member_totals`: per organization, `day` (Africa/Lusaka), `currency` and `user_ref`: count and amount of sales tendered, returns recorded and refunds paid out.
- `daily_product_totals`: per organization, `day`, `currency` and `product_ref`: quantity and amount sold and returned.
- **Filled only by the worker:** `count_in_reports`, a system command keyed by the event id, consumes retail's own `pos_sale.completed`, `return.authorized`, `cash_refund.executed` and (27 Dec 2026, V5, migration `20261226000017`, approved by Mwapsam 27 Dec 2026) `restaurant_bill.completed`, so each is added once. A paid bill counts as a sale of the till session's opener on the day it was paid; each split part is one; a whole bill's products are its lines, a split's are the order's live lines, counted with the part paid last (latest `completed_at`, then `part_no`), once every part is paid. `report_counted` takes the kind `bill`, and paid bills are indexed in the order they were paid (`restaurant_bills_paid`). It writes the member row, then product rows by id. An event naming no such record is retried, then dead-lettered, never skipped. Since 2 Jan 2027 also `bill_refund.executed` (V5).
- They are not financial records: the sales, returns and refunds are, and the totals can be rebuilt from them. No rebuild command exists yet. Records made before the migration aren't counted (staging test data only).

**Stock (POS-13; built 21–23 Dec 2026, migrations `20261221000003`–`0004`; self-reviews approved by Mwapsam 23 Dec 2026).** Retail's (V4b, decided 19 Dec 2026), tracked product by product and off until an opening count.
- **Per branch since 1 Jan 2027** (U6 as amended; migration `20270102000000`, approved by Mwapsam that day): a level and its movements belong to one branch (`branch_ref`). A sale or bill takes from its till session's branch and a return puts back in its sale's, checked by trigger. A level with no branch is a several-branch business's total from before, never tracked again. No transfers (decided).
- `stock_levels`: per organization, product and branch, `tracked`, `on_hand` (may be below zero), `last_seq`. The row is kept when tracking stops; starting again takes a new count.
- `stock_movements`: append-only, numbered per product and branch from 1: `opening_count`, `received`, `adjustment` (always with a reason), `sale` or `return`, with the units changed, the level after, the sale or return it came from and who recorded it. A level never changes without its movement, and each movement continues the one before it (triggers; the last check runs at commit).
- `return_lines.restock`: whether a returned line went back on the shelf. Only the person recording the return knows if the goods can be sold again, so it is asked for and defaults to false. It is stored as what happened: true only if the product is tracked when the return is recorded, and then the returned units are added to the level. When the sale ran doesn't matter: a sale made before tracking began, or before a new opening count, was counted without those goods, so putting them back on the shelf adds to the count. A return recorded while the product isn't tracked puts nothing back and says so. A return recorded before stock existed puts nothing back.
- A sale's movement is written in the transaction that completes it, and a return's in the one that records it, so two tills selling the same products take their level rows in product-id order and never wait on each other in a circle. A product is moved once per sale and once per return.
- Whole units only (V3 Open). No cost, supplier or reorder level. Proposed: at most 1,000,000 units a movement.
- Permission `stock.manage` (Owner, Manager) changes stock, the opening count also from a till (slice 2e: a Manager's PIN sign-in there is enough); the level is on the product for every role, and the history needs `sale.read`.

**Data export (POS-18; built 21 Dec 2026, migration `20261221000002`; self-reviews approved by Mwapsam 21 Dec 2026).** Reads the records themselves, not the totals, and adds no table: indexes in the order records finish (`pos_sales_completed`, `returns_authorized`, `cash_refunds_executed`, `till_sessions_closed`). Each export is a `data_export` audit record (`export_sales`, `export_products`, `export_returns`, `export_cash_refunds`, `export_till_sessions`) whose `reason` holds the period, committed with its command key before the first row. Pages are separate short reads, each authorized afresh; finished records never change, so they agree. `restaurant_bill_refunds_executed` serves the export of paid-out bill refunds (2 Jan 2027).

**Open:** V29, V23, V25, V28, V17, DEC-37, U6, V3, V5, V2, V30, V31 (V4a decided 18 Dec 2026: the catalogue is retail's; V20 decided 17 Dec 2026, CR-V20).

**Built (18 Dec 2026, migration `20261218000003`; self-review approved by Mwapsam 18 Dec 2026, merges once CI passes on the pull request):** `retail.command_keys` (as organization's) and `retail.tills`: `id`, `organization_id`, `branch_ref` (nullable, U6), `code` (1–8 upper-case letters or digits, UNIQUE per organization), `name` (1–80 characters), `status` (`active`, `retired`; only `active` is written), `next_receipt_seq` (starts at 1), `created_by_user_id`, `created_at`, `version`. No UPDATE or DELETE is granted yet. Commands: `create_till` (`till.manage`; refusal `till_code_taken`, stored), and the list, open to every role.

**Tests:** Baseline RET-01–RET-03, plus 06 P01–P14, written first.

**Minimum Phase 1 product contract (owner: retail, V4a decided 18 Dec 2026; fields Proposed):**

| Field | Rule |
| --- | --- |
| `id` | Identifier |
| `organization_id` | The owning organization |
| `name` | Text |
| `active` | Boolean |
| `unit_price_minor` + `currency` | Integer ngwee + `CHAR(3)` |
| `sku` / `barcode` | Optional |
| `category_ref` | **Optional**; null in Phase 1. The category model follows V4a |

- **Later:** variants and price lists.
- **Access:** retail owns the tables and reads them directly. Another domain that needs products (invoicing, later) reads a retail contract view (`product_catalog_v1`), published when it is needed.

**Catalogue built (18 Dec 2026, migration `20261218000008`; self-review approved by Mwapsam 18 Dec 2026, merges once CI passes on the pull request):** `products` (`id`, `organization_id`, `name` 1–120 characters, `active`, `unit_price_minor` 1–100,000,000, `currency` fixed at creation, `sku` and `barcode` optional, `created_by_user_id`, `created_at`, `updated_at`, `version`; UNIQUE (organization, SKU) and (organization, barcode), inactive products included; every update moves the version by one) and `product_price_changes` (append-only: old and new price, who, when). No `category_ref` column yet: it comes with the category model. Commands `create_product` and `update_product` (`catalogue.manage`; refusals `sku_taken`, `barcode_taken`, `product_not_found`, `version_conflict`, all stored), and the paged list (`catalogue.read`; a member or a till terminal). Decided by Mwapsam 18 Dec 2026: products are updated, never deleted (deactivated instead); a price is K0.01 to K1,000,000; SKU and barcode unique per organization, inactive products included; every price change is kept; the terminal reads the catalogue with its cashier token. Since 31 Dec 2026 a Manager or Owner signed in at a till with their PIN may also create and change products with the till's cashier token, a Cashier is refused, and the audit record names the member, the cashier session and the device (decided 27 Dec 2026, slice 2e; built 31 Dec 2026, no migration). Proposed: the name, SKU (upper-cased) and barcode formats, 100 a page by default and at most 500.

**Sales built (18 Dec 2026, migration `20261218000009`; self-review approved by Mwapsam 18 Dec 2026, merges once CI passes on the pull request):** `pos_sales` (keyed by organization and device sale id, a UUID v7; `till_session_id`, creator, device and cashier session, `state`, `currency`, `payable_minor` 1 to 1,000,000,000, completion and void stamps, `version`), `sale_lines` (1 to 200 a sale; quantity 1 to 9,999; name and price snapshotted; at commit they add up to the payable amount, and no line is added later), `tenders` (`cash` and, from V25, `recorded_external`, below; received = applied + change + returned, returned 0) and `receipts` (one a completed sale; number UNIQUE within the organization). The receipt number lives only in `receipts`: `pos_sales` has no `receipt_number` column (Proposed departure from the table above, so the number has one home). `cash_movements` gains `sale_in` (cash received) and `change_out` (change given), so expected cash = float + received − change. Triggers: a tender or receipt only on an open sale and only with its completion; `open → completed` needs tenders equal to the payable amount and a receipt; `open → voided` needs no tender; never again after either; a till's receipt counter never moves back. Commands `create_sale` (`sale.create`; keyed by the sale id), `tender_sale` (`sale.create`; issues `B01-<till code>-<6+ digit sequence>` from the till's counter under its lock), `void_sale` (`sale.void`, or `sale.void_own` for one's own sale; audited, sensitive), and reading a sale (`sale.read`; a terminal also with `sale.read_own` for its own till sessions). `close_till_session` refuses `open_sales_remain`. Decided by Mwapsam 18 Dec 2026: the tender issues the receipt number; a line is a product and a quantity; voids only at a terminal of the sale's till (an Owner or Manager may void there in an R-10 takeover; creating and tendering stay with the till session's opener); a sale id at most 10 minutes old and 2 ahead of the server clock. Proposed: the limits above and the codes `too_many_lines`, `sale_id_invalid`, `reason_too_long`, `reason_invalid`, `product_not_found`, `sale_not_found`. No `pos_sale.completed` event yet: nothing consumes it while V27 means no posting.

**Split and recorded tenders built (23 Dec 2026, migration `20261223000000`; V25 decided 23 Dec 2026; self-review approved by Mwapsam 23 Dec 2026):** a sale takes several tenders, one command each. `tenders` loses its one-a-sale key and gains `method` and `reference`; a `cash` tender is as before (received = applied + change), a `recorded_external` tender is the cashier's claim of a payment made outside Scanpay and has a method, an optional reference and no cash figures. Triggers: a tender never takes the tenders past the payable amount or past ten a sale; a sale whose tenders cover it is never left open at commit (the covering tender completes it with the receipt, in one transaction); `open → voided` is refused if any tender is recorded, and with cash tenders it needs `abandon_out` cash movements of exactly that cash (`abandon_out`, a new kind, subtracts from expected cash). `daily_member_totals.recorded_external_minor` totals the recorded part of each day's completed sales apart from `sales_minor`, which stays in full. `tender_sale` is now `record_tender`: with `POS_RECORDED_TENDERS` off anything but one cash tender for the whole amount is refused `tender_kind_disabled`. `pos_sale.completed` carries `cash_minor` and `recorded_external_minor`; a consumer treats a missing field as all cash. `request_cash_refund` refuses `exceeds_cash_paid` when the sale's cash refunds, counting every return and those not rejected, would pass the cash its tenders kept. Reports, the sales export (`tender_origin` `cash`, `recorded_external` or `split`, then `cash_minor` and `recorded_external_minor`) and the receipt (`tenders`, each recorded one labelled `recorded_by_cashier`) show the recorded part apart. Proposed here: the cap of 10, the four methods, the reference length and the codes `amount_exceeds_remaining`, `tender_amount_invalid`, `too_many_tenders`, `method_invalid`, `reference_invalid`, `sale_has_recorded_tender`, `exceeds_cash_paid`.

**Receipts and reprints built (18 Dec 2026, migration `20261218000010`; self-review approved by Mwapsam 18 Dec 2026, merges once CI passes on the pull request):** `receipts.reprint_count` (the one column of a receipt that ever changes: forward by exactly one, and only with the reprint row carrying that number, checked at commit) and `receipt_reprints` (append-only: receipt, `reprint_no` unique per receipt, the till where it was reprinted, the user, device and cashier session, `printed_at`). The number is taken by an `UPDATE` of the receipt, which holds its row lock, so reprints at once get consecutive numbers; a reprint takes no other lock and needs no open till session. Decided by Mwapsam 18 Dec 2026: reprints only at a till terminal, by whoever may read the receipt (`sale.read`, or `sale.read_own` for their own till sessions) and holds `receipt.reprint`; each reprint numbered per receipt; receipts read as sales are. Departure from the table above: `printed_by_membership_ref` is recorded as the user id with the device and cashier session, like every retail table so far. Two indexes on `pos_sales` serve the sales list (newest first, by created time then id, for the organization or one till session).

### 8.5 messaging (chunk 8)

| Table | Key fields | Constraints and rules |
| --- | --- | --- |
| `threads` | `kind` (`business_customer`, `direct`, `group`), `organization_id` (for business threads), `customer_ref`, `created_at` | One business thread per (organization, customer) unless split is decided later |
| `participants` | `thread_id`, `user_ref`, `membership_ref`, `role`, `joined_at`, `left_at` | Every read checks participation (or business membership with `chat.read`) |
| `assignments` | `thread_id`, `assignee_membership_ref`, `assigned_by`, `assigned_at` | Append-only; the latest row is the current assignee |
| `messages` | `thread_id`, `sender_user_ref`, `sender_membership_ref`, `acting_as` (`self`, `business`; DEC-32 Open), `client_message_id`, `kind` (`text`, `record_card`, `system`, later `voice_note`), body, `created_at`, `deleted_at` | UNIQUE (`sender_user_ref`, `client_message_id`) |
| `record_cards` | `thread_id`, `source_domain`, `source_type`, `source_id`, `display_state`, `amount_minor`, `last_source_version`, `updated_at` | UNIQUE (`thread_id`, `source_type`, `source_id`). Projection: applies an event only if its version is newer; refreshes in-between payment states from `payments.payment_status_v1`; never shows paid before `payment.verified` |
| `status_posts` | `author_kind` (`user`, `organization`), author ref, `posted_by_membership_ref`, body, `media_ref`, `expires_at` (chosen by the author), `state` (`draft`, `live`, `ended`, `removed`, `taken_down`) | Posting for a business needs `status.post`. Expiry options, ranking and boosting DEC-36 Open |
| `status_views`, `status_reports` | `post_id`, viewer or reporter, reason, `created_at` | A report emits `status.reported` for moderation in support |
| `blocks` | `blocker_ref`, `blocked_ref` | As 1.1 |

Calls, conferences and voice notes keep the 1.1 tables (§4) and are designed fully before calls leave deferral (no gate assigned).

**Events:** `message.sent`, `status.posted`, `status.reported`. **Consumes:** `invoice.*`, `payment.*`, `refund.*`, `membership.*`. **Open:** DEC-32, DEC-36. **Tests:** Baseline MSG-01; to be expanded.

### 8.6 notifications and support (chunk 9)

**notifications** keeps 1.1's notifications, deliveries and preferences (§4), plus:

| Table | Key fields | Constraints and rules |
| --- | --- | --- |
| `templates` | `kind`, `channel`, `locale`, `version`, body | Versioned; lock-screen variants carry no amounts or names (NOT-04) |
| `notifications` | adds `source_event_id`, `recipient_ref`, `kind` | UNIQUE (`source_event_id`, `recipient_ref`, `kind`): a replayed event never sends twice. Never says paid without `payment.verified` |
| `send_requests` | `idempotency_key`, `channel`, `recipient`, `requested_by_domain`, `state` | Direct send interface used by organization's invitation delivery job; UNIQUE (`requested_by_domain`, `idempotency_key`) |

**support** owns cases, disputes and moderation:

| Table | Key fields | Constraints and rules |
| --- | --- | --- |
| `cases` | `organization_id` (nullable), `kind` (`support`, `dispute`, `approval_conflict`, `recon_escalation`, `moderation`), `state` (`open`, `in_progress`, `waiting`, `resolved`, `closed`), `assignee_staff_ref`, `opened_from_event_id` | UNIQUE (`opened_from_event_id`) so an event opens one case. A case never changes a payment, refund, membership or policy record; corrections go through the owning domain's commands (Workflow W11) |
| `case_links` | `case_id`, `target_domain`, `target_type`, `target_ref` | Links to payments, refunds, approvals, posts |
| `case_events` | `case_id`, `actor`, `action`, `note`, `at` | Append-only |
| `moderation_items` | `post_ref`, `report_count`, `decision`, `decided_by` | A take-down is a messaging command, not a direct write |

**Events:** `notification.delivery_failed`, `case.opened`, `case.closed`. **Consumes:** most domain events (notifications); `status.reported`, `recon.case.*`, `escalation.*`, conflicted approvals (support). **Open:** DEC-36, SMS vendor.
