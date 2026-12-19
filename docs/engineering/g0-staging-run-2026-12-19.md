# G0 end-to-end staging run, 19 Dec 2026

**Status: passed, accepted by Mwapsam (owner) on 19 Dec 2026.** This record covers one G0 item only: Phase 1 proven end to end on staging (06 §3; 01 G0). It is not independently reviewed, and it does not pass G0. The other G0 criteria (06 §4) still need their evidence and their owners' acceptance, and nothing here is Verified (`docs/engineering/verification.md`).

## Environment

- Staging at `https://scanpayzambia.com`, behind Cloudflare. Docker Compose `--profile staging` (API, worker, migrate, PostgreSQL), built from `main`.
- The API connects as `scanpay_app` and the worker as `scanpay_worker` (ADR-017). Sign-in codes go by SMS through the Africa's Talking sandbox.
- Requests sent with `curl` from a developer machine, following `docs/api/README.md` steps 1–14. Test organizations: "Kabwe Mart (E2E test)" and "E2E Other Shop" (stay on staging).

## Runs

| Run | Build | Result |
| --- | --- | --- |
| 1 (about 110 requests) | `main` at `ed1846f` | Every step passed except one defect (below) |
| 2 (steps 8 and 12 again, about 30 requests) | The build with the fix (commit `781313f`) | Passed |

**Run 1 covered:** sign-in, refresh and replayed codes; creating an organization (founder made Owner by the worker); tills; device enrollment; cashier sessions and challenges; products; sales with tender, void and every refusal in step 9; receipts and reprints; sales lists; variance approval; the team (invite, accept, role change, `approval_required`, suspend, reinstate, remove, `own_membership`, cashier `403`s, a suspended member's POS token refused at once and their session ended by the worker); cashier-session revoke; cross-organization `404`s on sale, receipt, product, device, till, approval and member; idempotent retries and `idempotency_conflict` throughout.

**Defect found by run 1:** a variance approval request stayed pending after a matching recount closed the session, and approving it later answered `200 approved` while closing nothing. Fixed test first: retail publishes `till_session.variance_cleared` and workflow ends the request `superseded` (retail and workflow READMEs). Run 1 also showed that staging's API wasn't receiving the Africa's Talking settings; `compose.yaml` was fixed.

**Run 2 showed:**
- Step 8: a K5-short count put up one pending request; a matching recount closed the session, the request left the list within 4 s, and approving it got `409 approval_not_pending`.
- Step 12: approving a K5-short count got `200 approved`, a same-key replay the same answer, a new key `409 approval_not_pending`; the worker closed the session (`404` for the terminal's live session); a cashier token on the approvals list got `401`.
- Two short counts in a row: the second request replaced the first; approving the first got `409`, approving the second closed the session; nothing was left pending.

## Not covered

- Branches: U6 is Open, so Phase 1 runs without them (receipts use `B01`).
- G0 checklist items not exercised by these runs: staging backups and point-in-time recovery, the trace collector, the confirmed host (ADR-008), rate limiting under load, baseline performance (05 §6), and the secret-scanning and rotation record.
- No automated staging suite: the runs were scripted by hand and are not repeatable in CI yet.
