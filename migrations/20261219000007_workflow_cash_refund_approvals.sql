-- workflow's approval requests take a second kind, `cash_refund` (POS-15;
-- decided by Mwapsam 19 Dec 2026): retail publishes `cash_refund.requested`,
-- workflow opens a request naming the refund (subject_id and subject_ref
-- are both the refund's id, so it is approved once), an Owner or Manager
-- who isn't the requester approves or rejects it (`cash.approve`, R7; N1's
-- safe default: no exception for a sole Owner), and retail records the
-- decision when it consumes `approval.decided`. DEC-37 stays at "every
-- refund is approved". Tested by crates/infra/db/tests/approval_tables.rs.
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
    ADD CONSTRAINT approval_requests_kind_check CHECK (kind IN ('till_variance', 'cash_refund'));
