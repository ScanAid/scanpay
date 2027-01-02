-- workflow's approval requests take a fifth kind, `bill_refund` (V5, POS-15;
-- task 47 of the project manager's list, 2 Jan 2027: a refund of a paid
-- Restaurant bill is approved as a Retail refund is). retail publishes
-- `bill_refund.requested`; workflow opens a request naming the refund
-- (subject_id and subject_ref are both the refund's id, so it is approved
-- once), carrying the cash to be paid back; an Owner or Manager who isn't
-- the requester decides it (`cash.approve`, R7; an organization with one
-- active member decides its own, audited as self-approved, as for cash
-- refunds); retail records the decision when it consumes
-- `approval.decided`. Tested by crates/infra/db/tests/approval_tables.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

ALTER TABLE workflow.approval_requests DROP CONSTRAINT approval_requests_kind_check;
ALTER TABLE workflow.approval_requests
    ADD CONSTRAINT approval_requests_kind_check
    CHECK (kind IN ('till_variance', 'cash_refund', 'member_role_change', 'ticket_refund',
                    'bill_refund'));
