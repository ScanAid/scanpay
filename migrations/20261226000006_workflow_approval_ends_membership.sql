-- workflow: an approval request says when it is to end its subject's
-- membership (TEAM-05, decided by Mwapsam 25 Dec 2026 and tightened on a code
-- review 26 Dec 2026).
--
-- A `member_role_change` request about suspending or removing an Owner is
-- decided by another Owner, and the member it is about never decides it.
-- The one exception, with exactly two Owners, lets the member being changed
-- approve a *demotion* of themselves; it must not reach a suspension or a
-- removal. workflow cannot read organization's request (a domain reads
-- another only through a contract view), so organization's
-- `role_change.requested` event names the kind and workflow keeps one fact on
-- the approval: `ends_membership`.
--
-- The column is set when the request opens and never changes (the existing
-- transition trigger lists what never changes, and gains it). No backfill:
-- every existing request defaults to false, which is what it was before, and
-- none can be a suspension or removal because those kinds first exist in
-- migration 20261226000003. Tested by the workflow crate's
-- tests/role_change_approval.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

ALTER TABLE workflow.approval_requests
    ADD COLUMN ends_membership boolean NOT NULL DEFAULT false;
ALTER TABLE workflow.approval_requests
    ADD CONSTRAINT approval_requests_ends_membership_by_kind
    CHECK (NOT ends_membership OR kind = 'member_role_change');

-- As 20261219000010's, with `ends_membership` among what never changes.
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
        NEW.amount_minor, NEW.subject_user_id, NEW.ends_membership, NEW.requested_by_user_id,
        NEW.created_at)
       IS DISTINCT FROM
       (OLD.id, OLD.organization_id, OLD.kind, OLD.subject_id, OLD.subject_ref, OLD.currency,
        OLD.amount_minor, OLD.subject_user_id, OLD.ends_membership, OLD.requested_by_user_id,
        OLD.created_at)
    THEN
        RAISE EXCEPTION 'only an approval request''s decision changes'
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;
