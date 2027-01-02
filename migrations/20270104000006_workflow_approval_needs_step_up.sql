-- workflow: approving the difference of a disconnected till on one's own phone
-- takes a step-up, as its count did (slice 2c; Mwapsam, 2 Jan 2027). retail's
-- `till_session.variance_held` says the till is disconnected, and workflow
-- keeps that one fact on the request. Set when the request opens; it never
-- changes. Existing requests default to false: none is about such a till.
-- Tested by crates/domains/workflow/tests/variance_approval.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

ALTER TABLE workflow.approval_requests
    ADD COLUMN needs_step_up boolean NOT NULL DEFAULT false;
ALTER TABLE workflow.approval_requests
    ADD CONSTRAINT approval_requests_needs_step_up_by_kind
    CHECK (NOT needs_step_up OR kind = 'till_variance');

-- As 20261226000006's, with `needs_step_up` among what never changes.
CREATE OR REPLACE FUNCTION workflow.approval_requests_transition() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
BEGIN
    IF OLD.status <> 'pending' THEN
        RAISE EXCEPTION 'approval request % is decided', OLD.id USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.status = 'pending' OR NEW.version <> OLD.version + 1 THEN
        RAISE EXCEPTION 'an approval request is decided once, moving its version by one'
            USING ERRCODE = 'check_violation';
    END IF;
    IF (NEW.id, NEW.organization_id, NEW.kind, NEW.subject_id, NEW.subject_ref, NEW.currency,
        NEW.amount_minor, NEW.subject_user_id, NEW.ends_membership, NEW.needs_step_up,
        NEW.requested_by_user_id, NEW.created_at)
       IS DISTINCT FROM
       (OLD.id, OLD.organization_id, OLD.kind, OLD.subject_id, OLD.subject_ref, OLD.currency,
        OLD.amount_minor, OLD.subject_user_id, OLD.ends_membership, OLD.needs_step_up,
        OLD.requested_by_user_id, OLD.created_at)
    THEN
        RAISE EXCEPTION 'only an approval request''s decision changes'
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;
