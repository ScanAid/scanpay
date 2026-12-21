# TEAM-05 staging run, 20 Dec 2026

- **What:** the TEAM-05 approval flow (01 TEAM-05; migrations `20261219000008`–`0010`) end to end on staging, https://scanpayzambia.com, commit 7180db7.
- **Asked for by:** Mwapsam, 20 Dec 2026 ("yes" to running it with the two test phones, including temporarily making the test Cashier an Owner).
- **Run by:** Claude, with curl and test device keys (P-256, made for this run and kept outside the repo). Sign-in codes were read from the Africa's Talking sandbox outbox, with Mwapsam's approval. No codes, tokens or keys are recorded here.
- **Status:** a run record, not acceptance. Not independently reviewed.

## Setup

- The test organization `01a28f4d-1149-7459-80d1-4c3e3b61a3ea`: its Owner (+260963447432) and its Cashier (+260971903744), both signed in afresh and bound to it.
- The smoke suite before the run: 20 passed, 0 failed.

## Results

| # | Step | Expected | Got |
| --- | --- | --- | --- |
| 1a | Sole Owner makes the Cashier an Owner, no step-up | 403 `step_up_required` | 403 `step_up_required` |
| 1b | The same, with a step-up for another action (`invite_member`) | 403 `step_up_required` | 403 `step_up_required` |
| 1c | The same, with a step-up for `change_member_role` and this key | 200, applied | 200 `applied`, role `owner` |
| 1d | Replay of 1c with the same key | the same answer | 200, the same body |
| 2a | With two Owners, invite a test phone (+260970009999) as Finance, with step-up | 202 `pending_approval` | 202, with a `request_id` |
| 2b | The same phone again, with step-up | 409 `role_change_pending` | 409 `role_change_pending` |
| 2c | The requester lists `/v1/role-change-requests`; the other Owner lists `/v1/approvals` | the request; a `member_role_change` approval with no amount | both seen; currency and amount null |
| 2d | The requester approves their own request | 403 `self_approval` | 403 `self_approval` |
| 2e | The other Owner approves without step-up | 403 `step_up_required` | 403 `step_up_required` |
| 2f | The other Owner approves with a `decide_approval` step-up | 200 `approved` | 200 `approved` |
| 2g | The worker applies it | a Finance invitation, invited by the requester; the request no longer pending | as expected |
| 3a | The first Owner asks to demote the other Owner to Cashier, with step-up | 202 | 202 `pending_approval` |
| 3b | The member it changes approves it, with step-up | 403 `self_approval` | 403 `self_approval` |
| 3c | The other Owner withdraws it | 403 `not_permitted` | 403 `not_permitted` |
| 3d | The requester withdraws it | 200 `withdrawn` | 200 `withdrawn` |
| 3e | Withdraw again | 409 `request_not_pending` | 409 `request_not_pending` |
| 3f | Its approval leaves the inbox (superseded by the worker) | gone | gone |
| 3g | Deciding the superseded approval | 409 `approval_not_pending` | 409 `approval_not_pending` |
| — | Clean-up: the test Finance invitation revoked | 200 | 200 |

## Found

- **With exactly two Owners, demoting the other Owner can never be approved.** The requester can't approve their own request, and the member it changes is refused as well (`self_approval`, 3b), so no one is left to approve it. 01 TEAM-05 says only that "the requester never approves their own change"; refusing the member it changes was a build choice. For Mwapsam to decide.
- **The test Cashier is still an Owner**, because of the finding above: returning them to Cashier needs an approval that no one can give. The test organization is left with two Owners until that is decided.
- **No user sign-out endpoint**, so the run's user sessions couldn't be revoked through the API. They end when they expire.

## Audit records

Mwapsam ran the check on the server (`shared.audit_records` for the organization since 08:00 UTC): 20 rows, one for every command in the run, in order.

- **Refusals:** every refusal is audited with its code: `step_up_required` (1a, 1b, 2e), `role_change_pending` (2b), `self_approval` (2d, 3b), `not_permitted` (3c), `request_not_pending` (3e), `approval_not_pending` (3g).
- **Successes:**
  - the sole Owner's change is audited as `change_member_role`;
  - each guarded request as `request_role_change` (target `role_change_request`);
  - the approval as `approve_request`, then `apply_role_change` by the system;
  - the withdrawal as `withdraw_role_change`, then `supersede_approval` by the system;
  - the clean-up as `revoke_invitation`.
- **System commands:** `request_approval` (workflow opening each approval), `apply_role_change` and `supersede_approval` are audited with actor `system`.
- **`end_member_cashier_sessions`** ran after the promotion to Owner. It ends a member's cashier sessions only when the new role can't operate tills, so here it ended none.
- **Refused invitation:** the refused invitation (2b) has no target, because an invitation names only a phone, which is never written to the audit trail.
