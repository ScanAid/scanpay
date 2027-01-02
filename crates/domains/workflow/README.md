# workflow (chunk 4)

**Status:** cash-up variance approval brought into Phase 1 (decided by Mwapsam 19 Dec 2026); cash-refund approvals built in Phase 2 (19 Dec 2026: migration `20261219000007`, self-review approved by Mwapsam 19 Dec 2026; `request_refund_approval`, run by `consumers::cash_refund_requested` for retail's `cash_refund.requested` v1; `self_approval` for a refund has no single-member exception); the rest of Workflow Draft 0.3 later.

**Built (19 Dec 2026, test first):** migration `20261219000003` (`approval_requests` and `command_keys`, self-review approved by Mwapsam 19 Dec 2026, merges once CI passes on the pull request); `domain::Reason` and `db::approval` with `request_variance_approval` (a system command run by `consumers::till_session_variance_held` for retail's `till_session.variance_held` v1, superseding the session's pending request) and `supersede_variance_approval` (run by `consumers::till_session_variance_cleared` for retail's `till_session.variance_cleared` v1: a matching recount ends the pending request `superseded`, audited `supersede_approval`, so it can't be approved for nothing; stored `no_pending_request` when there is none), `list_approvals` and `decide_approval` (`cash.approve`, sensitive, with a reason; `self_approval` unless the organization has a single member; publishes `approval.decided`). Tests: `crates/infra/db/tests/approval_tables.rs` (4), `tests/variance_approval.rs` (5), the API's `approvals` module (2). Not built: expiry, thresholds (DEC-23, DEC-37), other kinds.

**TEAM-05 role-change approvals built (20 Dec 2026):** migration `20261219000010` (kind `member_role_change`, no amount, `subject_user_id`; self-review approved by Mwapsam 20 Dec 2026); `request_role_change_approval` (`consumers::role_change_requested`) and `supersede_role_change_approval` (`consumers::role_change_withdrawn`); `decide_approval` requires `team.approve` for this kind, refuses `self_approval` to the requester and the member it changes, and consumes the approver's step-up to approve (`step_up_required`); `list_approvals` shows the kind only to `team.approve` holders. Seven days after it was made the kind is not listed, and deciding it is refused `approval_expired` (2 Jan 2027); the days count from the event's `requested_at`. `role_change.expired` supersedes the approval, as a withdrawal does. Tests: `tests/role_change_approval.rs` (3; written first but not seen to fail before the code, because a build stalled).

**Approvals at a till (slice 2, built test first 27 Dec 2026; ADR-018):** `decide_approval_at_till` decides a request as the member whose PIN shared checked at a till, with every rule of `decide_approval` (one shared `decide`), while the till's cashier session is live; a role change still needs the member's own device step-up (`step_up_required`). `list_approvals_at_till` gives the till the pending `till_variance` or `cash_refund` request for a subject it names (`till.operate`), without a cash difference's amount unless the signed-in member holds `cash.approve`; `view_approval_at_till` shows it to the member whose PIN was checked (`cash.approve`, 1 Jan 2027). Migration `20261228000008` (SELECT on `shared.cashier_session_v1`), whose self-review was approved by Mwapsam 27 Dec 2026. Tests: `tests/till_approval.rs`.

**Specification:** Workflow Draft 0.3 (Claude Docs)

**Owns:** Approval requests, decisions and their execution contract.

**Open decisions and what they block (OPEN-CODE):** DEC-37 (approvers are Owner and Manager, never one's own request, per DEC-31, decided 17 Dec 2026; approval thresholds; safe default: approval for every refund and variance); DEC-23, 29/30; N1, N3.

## Rules

- `src/domain/` holds pure logic (types, state machines, policy); no I/O.
- `src/db/` reads and writes only the `workflow` schema, as this domain's producer role.
- Other domains are used only through their commands, outbox events and read-only contract views. No cross-schema foreign keys.
