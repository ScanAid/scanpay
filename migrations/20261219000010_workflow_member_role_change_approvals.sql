-- workflow's approval requests take a third kind, `member_role_change`
-- (TEAM-05; decided by Mwapsam 19 Dec 2026): while an organization has two
-- or more active Owners, changing another Owner's role and any change to or
-- from Finance, inviting included, needs an independent Owner's approval.
-- organization publishes `role_change.requested`; workflow opens a request
-- naming organization's request (subject_id and subject_ref are both its
-- id, so it is approved once) and the member it is about (subject_user_id;
-- none for an invitation); an Owner who is neither the requester nor that
-- member approves or rejects it (`team.approve`, with step-up to approve);
-- organization rechecks and applies it when it consumes `approval.decided`.
--
-- A role change moves no money, so it carries no currency or amount; the
-- money kinds still must. The subject user, like the other columns but the
-- decision, never changes. Tested by
-- crates/infra/db/tests/approval_tables.rs.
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
    CHECK (kind IN ('till_variance', 'cash_refund', 'member_role_change'));

ALTER TABLE workflow.approval_requests ALTER COLUMN currency DROP NOT NULL;
ALTER TABLE workflow.approval_requests ALTER COLUMN amount_minor DROP NOT NULL;
ALTER TABLE workflow.approval_requests ADD COLUMN subject_user_id uuid;

ALTER TABLE workflow.approval_requests
    ADD CONSTRAINT approval_requests_money_by_kind
    CHECK ((kind = 'member_role_change') = (currency IS NULL AND amount_minor IS NULL)
           AND (currency IS NULL) = (amount_minor IS NULL));
ALTER TABLE workflow.approval_requests
    ADD CONSTRAINT approval_requests_subject_user_by_kind
    CHECK (kind = 'member_role_change' OR subject_user_id IS NULL);

-- As 20261219000003's, with the subject user among what never changes.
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
        NEW.amount_minor, NEW.subject_user_id, NEW.requested_by_user_id, NEW.created_at)
       IS DISTINCT FROM
       (OLD.id, OLD.organization_id, OLD.kind, OLD.subject_id, OLD.subject_ref, OLD.currency,
        OLD.amount_minor, OLD.subject_user_id, OLD.requested_by_user_id, OLD.created_at)
    THEN
        RAISE EXCEPTION 'only an approval request''s decision changes'
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;
