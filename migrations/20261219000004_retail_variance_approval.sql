-- retail's till sessions close with a variance once it is approved
-- (DEC-37's safe default: every variance needs approval; decided by Mwapsam
-- 19 Dec 2026 with workflow's approval requests). The session records the
-- approval that allowed it; with no variance, none is needed. retail closes
-- it when it consumes workflow's `approval.decided`, and only while the
-- session is still counting with the approved count as its latest. Tested
-- by crates/infra/db/tests/approval_tables.rs and
-- crates/domains/retail/tests/till_sessions.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

ALTER TABLE retail.till_sessions ADD COLUMN variance_approval_ref uuid;

-- 20261218000006's rule, "no session closes with a variance", by the name
-- PostgreSQL gave it there, becomes "none without its approval".
ALTER TABLE retail.till_sessions DROP CONSTRAINT till_sessions_check5;
ALTER TABLE retail.till_sessions
    ADD CONSTRAINT till_sessions_variance_approved CHECK (
        variance_minor IS NULL
        OR (variance_minor = counted_cash_minor - expected_cash_minor
            AND (variance_minor = 0 OR variance_approval_ref IS NOT NULL))),
    ADD CONSTRAINT till_sessions_approval_when_closed CHECK (
        variance_approval_ref IS NULL OR state = 'closed');

GRANT UPDATE (variance_approval_ref) ON retail.till_sessions TO retail_producer;
