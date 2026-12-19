-- workflow's first tables (06 §2A chunk 4, brought forward to Phase 1 by
-- Mwapsam 19 Dec 2026 for cash-up variances only): approval requests and
-- workflow's command keys. Tested by crates/infra/db/tests/approval_tables.rs
-- and crates/domains/workflow/tests/variance_approval.rs.
--
-- An approval authorizes one exact thing once and never moves money (R4):
-- a `till_variance` request names the till session (subject_id) and the one
-- count it approves (subject_ref). workflow opens it when retail publishes
-- `till_session.variance_held`; an Owner or Manager approves or rejects it
-- with a reason (cash.approve; never their own count, R7, except while the
-- organization has a single member, DEC-31); retail closes the session when
-- it consumes `approval.decided`, after rechecking that the count is still
-- the session's latest. A newer count supersedes a pending request. DEC-37
-- stays at its safe default: every variance needs approval.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

CREATE TABLE workflow.approval_requests (
    id                   uuid PRIMARY KEY,
    organization_id      uuid NOT NULL,
    kind                 text NOT NULL CHECK (kind IN ('till_variance')),
    subject_id           uuid NOT NULL,
    subject_ref          uuid NOT NULL,
    currency             char(3) NOT NULL CHECK (currency ~ '^[A-Z]{3}$'),
    amount_minor         bigint NOT NULL CHECK (amount_minor <> 0),
    requested_by_user_id uuid NOT NULL,
    status               text NOT NULL CHECK (status IN ('pending', 'approved', 'rejected', 'superseded')),
    created_at           timestamptz NOT NULL,
    decided_by_user_id   uuid,
    decided_at           timestamptz,
    reason               text CHECK (char_length(reason) BETWEEN 1 AND 500),
    version              integer NOT NULL CHECK (version > 0),
    UNIQUE (id, organization_id),
    UNIQUE (organization_id, kind, subject_ref),
    CHECK ((status = 'pending') = (decided_at IS NULL)),
    CHECK ((status IN ('approved', 'rejected')) = (decided_by_user_id IS NOT NULL)),
    CHECK ((status IN ('approved', 'rejected')) = (reason IS NOT NULL))
);

CREATE UNIQUE INDEX approval_requests_one_pending_per_subject
    ON workflow.approval_requests (organization_id, kind, subject_id) WHERE status = 'pending';
CREATE INDEX approval_requests_pending
    ON workflow.approval_requests (organization_id, created_at DESC) WHERE status = 'pending';

-- A pending request is decided once; nothing but its decision changes.
CREATE FUNCTION workflow.approval_requests_transition() RETURNS trigger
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
        NEW.amount_minor, NEW.requested_by_user_id, NEW.created_at)
       IS DISTINCT FROM
       (OLD.id, OLD.organization_id, OLD.kind, OLD.subject_id, OLD.subject_ref, OLD.currency,
        OLD.amount_minor, OLD.requested_by_user_id, OLD.created_at)
    THEN
        RAISE EXCEPTION 'only an approval request''s decision changes'
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION workflow.approval_requests_transition() FROM PUBLIC;

CREATE TRIGGER transition BEFORE UPDATE ON workflow.approval_requests
    FOR EACH ROW EXECUTE FUNCTION workflow.approval_requests_transition();

-- workflow's command keys, as organization's (Organization 0.4 §3.8).
CREATE TABLE workflow.command_keys (
    id                  uuid PRIMARY KEY,
    organization_id     uuid NOT NULL,
    actor_user_id       uuid,
    command_kind        text NOT NULL CHECK (command_kind ~ '^[a-z][a-z_]{0,62}$'),
    key                 uuid NOT NULL,
    fingerprint_version smallint NOT NULL CHECK (fingerprint_version > 0),
    fingerprint         bytea NOT NULL CHECK (length(fingerprint) = 32),
    outcome             text CHECK (outcome IN ('succeeded', 'refused')),
    refusal_code        text CHECK (refusal_code ~ '^[a-z][a-z_]{0,62}$'),
    result              jsonb,
    created_at          timestamptz NOT NULL,
    completed_at        timestamptz,
    UNIQUE (organization_id, command_kind, key),
    CHECK ((outcome IS NULL) = (completed_at IS NULL)),
    CHECK (outcome IS NULL OR (outcome = 'refused') = (refusal_code IS NOT NULL)),
    CHECK (outcome IS NULL OR (outcome = 'succeeded') = (result IS NOT NULL))
);

CREATE FUNCTION workflow.command_key_outcome_is_final() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
BEGIN
    IF OLD.outcome IS NOT NULL THEN
        RAISE EXCEPTION 'command key % already has its outcome', OLD.id
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION workflow.command_key_outcome_is_final() FROM PUBLIC;

CREATE TRIGGER outcome_is_final BEFORE UPDATE ON workflow.command_keys
    FOR EACH ROW EXECUTE FUNCTION workflow.command_key_outcome_is_final();

CREATE FUNCTION workflow.command_key_has_outcome() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
BEGIN
    IF EXISTS (SELECT 1 FROM workflow.command_keys WHERE id = NEW.id AND outcome IS NULL) THEN
        RAISE EXCEPTION 'command key % committed without an outcome', NEW.id
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NULL;
END
$function$;
REVOKE ALL ON FUNCTION workflow.command_key_has_outcome() FROM PUBLIC;

CREATE CONSTRAINT TRIGGER has_outcome_at_commit AFTER INSERT ON workflow.command_keys
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW EXECUTE FUNCTION workflow.command_key_has_outcome();

ALTER TABLE workflow.approval_requests ENABLE ROW LEVEL SECURITY;
ALTER TABLE workflow.approval_requests FORCE ROW LEVEL SECURITY;
ALTER TABLE workflow.command_keys ENABLE ROW LEVEL SECURITY;
ALTER TABLE workflow.command_keys FORCE ROW LEVEL SECURITY;

GRANT SELECT, INSERT ON workflow.approval_requests TO workflow_producer;
GRANT UPDATE (status, decided_by_user_id, decided_at, reason, version)
    ON workflow.approval_requests TO workflow_producer;
GRANT SELECT, INSERT ON workflow.command_keys TO workflow_producer;
GRANT UPDATE (outcome, refusal_code, result, completed_at)
    ON workflow.command_keys TO workflow_producer;

CREATE POLICY own_organization ON workflow.approval_requests TO workflow_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);
CREATE POLICY own_organization ON workflow.command_keys TO workflow_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);
