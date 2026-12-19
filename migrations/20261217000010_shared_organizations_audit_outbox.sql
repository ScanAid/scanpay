-- The first shared-domain tables (04 §8.0.2, §8.0.5–8.0.7; Draft 0.1, owner
-- review 17 Dec 2026): the tenant entity, audit records, the outbox, and the
-- organization_v1 contract view. Tested by crates/infra/db/tests/shared_tables.rs.
--
-- Not here, by design (owner, 17 Dec 2026): users, credentials and sessions
-- come with authentication; command keys with CommandTx; processed_events and
-- jobs with the worker; branches wait for U6; devices and cashier sessions
-- for ADR-018.
--
-- Write grants for audit and outbox are ADR-019's safe default: INSERT only,
-- for the session's organization and the producer's own name (04 §8.0.7).
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

-- Every producer inserts its audit records and outbox events here and reads
-- shared's contract views (04 §8.0.5–8.0.7). Table grants below limit what
-- each may do; USAGE alone grants nothing.
GRANT USAGE ON SCHEMA shared TO
    organization_producer, workflow_producer, messaging_producer, commerce_producer,
    payments_producer, retail_producer, finance_producer, notifications_producer,
    support_producer;

-- ---------------------------------------------------------------------------
-- organizations: the tenant entity (04 §8.0.2). CR-2: no verification_status.
-- ---------------------------------------------------------------------------

CREATE TABLE shared.organizations (
    id                 uuid PRIMARY KEY,
    legal_name         text NOT NULL CHECK (length(legal_name) BETWEEN 1 AND 200),
    trading_name       text CHECK (length(trading_name) BETWEEN 1 AND 200),
    status             text NOT NULL CHECK (status IN ('active', 'suspended', 'closed')),
    created_by_user_id uuid NOT NULL,
    created_at         timestamptz NOT NULL,
    version            bigint NOT NULL CHECK (version > 0)
);

ALTER TABLE shared.organizations ENABLE ROW LEVEL SECURITY;
ALTER TABLE shared.organizations FORCE ROW LEVEL SECURITY;

-- The id and founder never change: shared_producer may update only these.
GRANT SELECT, INSERT ON shared.organizations TO shared_producer;
GRANT UPDATE (status, version) ON shared.organizations TO shared_producer;

CREATE POLICY shared_producer_own ON shared.organizations TO shared_producer
    USING (id = current_setting('app.organization_id', true)::uuid)
    WITH CHECK (id = current_setting('app.organization_id', true)::uuid);

-- Status moves only forward: active → suspended → closed, or active → closed.
-- No reinstatement until it has its own command and approval (owner,
-- 17 Dec 2026).
CREATE FUNCTION shared.organizations_status_forward_only() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
BEGIN
    IF NEW.status IS DISTINCT FROM OLD.status
       AND (OLD.status, NEW.status) NOT IN (
           ('active', 'suspended'), ('active', 'closed'), ('suspended', 'closed'))
    THEN
        RAISE EXCEPTION 'organization status cannot move from % to %', OLD.status, NEW.status
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;

REVOKE ALL ON FUNCTION shared.organizations_status_forward_only() FROM PUBLIC;

CREATE TRIGGER status_forward_only
    BEFORE UPDATE OF status ON shared.organizations
    FOR EACH ROW EXECUTE FUNCTION shared.organizations_status_forward_only();

-- ---------------------------------------------------------------------------
-- audit_records (R9; 04 §8.0.7): append-only, written in the command's own
-- transaction by the domain that ran it.
-- ---------------------------------------------------------------------------

CREATE TABLE shared.audit_records (
    id              uuid PRIMARY KEY,
    organization_id uuid NOT NULL,
    producer        text NOT NULL CHECK (producer IN (
        'shared', 'organization', 'workflow', 'messaging', 'commerce',
        'payments', 'retail', 'finance', 'notifications', 'support')),
    actor_kind      text NOT NULL,
    actor_ref       uuid,
    session_ref     uuid,
    device_ref      uuid,
    action          text NOT NULL,
    target_type     text,
    target_id       uuid,
    reason          text,
    outcome         text NOT NULL CHECK (outcome IN ('succeeded', 'refused')),
    refusal_code    text,
    approval_ref    uuid,
    correlation_id  text NOT NULL,
    occurred_at     timestamptz NOT NULL,
    CHECK ((outcome = 'refused') = (refusal_code IS NOT NULL))
);

ALTER TABLE shared.audit_records ENABLE ROW LEVEL SECURITY;
ALTER TABLE shared.audit_records FORCE ROW LEVEL SECURITY;

-- ---------------------------------------------------------------------------
-- outbox_events (04 §8.0.6): the 13-field envelope (actor as kind and ref),
-- then the delivery columns only the dispatcher may change (ADR-017 A3).
-- ---------------------------------------------------------------------------

CREATE TABLE shared.outbox_events (
    event_id          uuid PRIMARY KEY,
    event_type        text NOT NULL,
    event_version     integer NOT NULL CHECK (event_version > 0),
    producer          text NOT NULL CHECK (producer IN (
        'shared', 'organization', 'workflow', 'messaging', 'commerce',
        'payments', 'retail', 'finance', 'notifications', 'support')),
    organization_id   uuid,
    aggregate_type    text NOT NULL,
    aggregate_id      uuid NOT NULL,
    aggregate_version bigint NOT NULL CHECK (aggregate_version > 0),
    occurred_at       timestamptz NOT NULL,
    correlation_id    text NOT NULL,
    causation_id      uuid,
    actor_kind        text NOT NULL,
    actor_ref         uuid,
    payload           jsonb NOT NULL,
    published_at      timestamptz,
    attempts          integer NOT NULL DEFAULT 0 CHECK (attempts >= 0),
    last_error        text,
    dead_lettered_at  timestamptz
);

CREATE INDEX outbox_events_pending ON shared.outbox_events (occurred_at)
    WHERE published_at IS NULL AND dead_lettered_at IS NULL;

ALTER TABLE shared.outbox_events ENABLE ROW LEVEL SECURITY;
ALTER TABLE shared.outbox_events FORCE ROW LEVEL SECURITY;

-- The dispatcher reads every organization's events and changes delivery
-- columns only; the envelope and payload stay as written.
GRANT SELECT ON shared.outbox_events TO shared_dispatcher;
GRANT UPDATE (published_at, attempts, last_error, dead_lettered_at)
    ON shared.outbox_events TO shared_dispatcher;
CREATE POLICY dispatcher_read ON shared.outbox_events FOR SELECT TO shared_dispatcher
    USING (true);
CREATE POLICY dispatcher_deliver ON shared.outbox_events FOR UPDATE TO shared_dispatcher
    USING (true) WITH CHECK (true);

-- Each producer: INSERT only, for the session's organization and its own
-- name. No SELECT, UPDATE or DELETE (04 §8.0.7; ADR-019 safe default).
DO $producers$
DECLARE
    domain text;
BEGIN
    FOREACH domain IN ARRAY ARRAY[
        'shared', 'organization', 'workflow', 'messaging', 'commerce',
        'payments', 'retail', 'finance', 'notifications', 'support'
    ] LOOP
        EXECUTE format('GRANT INSERT ON shared.audit_records TO %I', domain || '_producer');
        EXECUTE format(
            'CREATE POLICY %I ON shared.audit_records FOR INSERT TO %I '
            'WITH CHECK (organization_id = current_setting(''app.organization_id'', true)::uuid '
            'AND producer = %L)',
            domain || '_insert', domain || '_producer', domain);

        EXECUTE format(
            'GRANT INSERT (event_id, event_type, event_version, producer, organization_id, '
            'aggregate_type, aggregate_id, aggregate_version, occurred_at, correlation_id, '
            'causation_id, actor_kind, actor_ref, payload) ON shared.outbox_events TO %I',
            domain || '_producer');
        EXECUTE format(
            'CREATE POLICY %I ON shared.outbox_events FOR INSERT TO %I '
            'WITH CHECK (organization_id = current_setting(''app.organization_id'', true)::uuid '
            'AND producer = %L)',
            domain || '_insert', domain || '_producer', domain);
    END LOOP;
END
$producers$;

-- ---------------------------------------------------------------------------
-- organization_v1 (04 §8.0.5): the session's organization only, for every
-- domain. Owned by shared_contract, which reads the table under its own
-- policy (ADR-017 option B; Organization 0.4 §7.2).
-- ---------------------------------------------------------------------------

GRANT CREATE ON SCHEMA shared TO shared_contract;
GRANT SELECT ON shared.organizations TO shared_contract;
CREATE POLICY contract_read ON shared.organizations FOR SELECT TO shared_contract
    USING (id = current_setting('app.organization_id', true)::uuid);

CREATE VIEW shared.organization_v1 WITH (security_barrier) AS
    SELECT id, legal_name, trading_name, status
    FROM shared.organizations
    WHERE id = current_setting('app.organization_id', true)::uuid;

GRANT SELECT ON shared.organization_v1 TO
    shared_producer, organization_producer, workflow_producer, messaging_producer,
    commerce_producer, payments_producer, retail_producer, finance_producer,
    notifications_producer, support_producer;

ALTER VIEW shared.organization_v1 OWNER TO shared_contract;
