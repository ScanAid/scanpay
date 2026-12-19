-- retail's till sessions (04 §8.4; POS-01; R-10, decided 17 Dec 2026):
-- whose cash is in the drawer, from the float to the count. Also the counts
-- taken at close, the cash movements that expected cash is computed from,
-- and retail.till_session_v1, through which shared checks R-10 before it
-- starts a cashier session. Tested by
-- crates/infra/db/tests/pos_session_tables.rs and
-- crates/domains/retail/tests/till_sessions.rs.
--
-- Decided 18 Dec 2026 (Mwapsam): a count with a variance holds the session in
-- `counting` until variance approval exists (DEC-37's safe default: every
-- variance needs approval; approvals are Phase 2), so the table refuses a
-- closed session with a variance.
--
-- Proposed: the states open, counting and closed; the only cash movement so
-- far is the float (sales add theirs). Runs as scanpay_migrator, whose
-- sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

-- ---------------------------------------------------------------------------
-- till_sessions: one live (open or counting) per till. Who opened it, on
-- which device and cashier session, and the float are fixed for life; only
-- the state and, at close, the figures move.
-- ---------------------------------------------------------------------------

CREATE TABLE retail.till_sessions (
    id                  uuid PRIMARY KEY,
    organization_id     uuid NOT NULL,
    till_id             uuid NOT NULL,
    device_ref          uuid NOT NULL,
    cashier_session_ref uuid NOT NULL,
    opened_by_user_id   uuid NOT NULL,
    currency            char(3) NOT NULL CHECK (currency ~ '^[A-Z]{3}$'),
    float_minor         bigint NOT NULL CHECK (float_minor >= 0),
    state               text NOT NULL CHECK (state IN ('open', 'counting', 'closed')),
    opened_at           timestamptz NOT NULL,
    expected_cash_minor bigint,
    counted_cash_minor  bigint CHECK (counted_cash_minor >= 0),
    variance_minor      bigint,
    closed_at           timestamptz,
    closed_by_user_id   uuid,
    version             integer NOT NULL CHECK (version > 0),
    UNIQUE (id, organization_id),
    FOREIGN KEY (till_id, organization_id) REFERENCES retail.tills (id, organization_id),
    CHECK ((state = 'closed') = (closed_at IS NOT NULL)),
    CHECK ((closed_at IS NULL) = (closed_by_user_id IS NULL)),
    CHECK ((closed_at IS NULL) = (expected_cash_minor IS NULL)),
    CHECK ((closed_at IS NULL) = (counted_cash_minor IS NULL)),
    CHECK ((closed_at IS NULL) = (variance_minor IS NULL)),
    -- DEC-37's safe default: no session closes with an unapproved variance.
    CHECK (variance_minor IS NULL
           OR (variance_minor = 0 AND counted_cash_minor = expected_cash_minor))
);
CREATE UNIQUE INDEX till_sessions_one_live_per_till
    ON retail.till_sessions (organization_id, till_id) WHERE state IN ('open', 'counting');

CREATE FUNCTION retail.till_sessions_transition() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
BEGIN
    IF OLD.state = 'closed' THEN
        RAISE EXCEPTION 'till session % is closed', OLD.id USING ERRCODE = 'check_violation';
    END IF;
    IF NOT ((OLD.state = 'open' AND NEW.state IN ('counting', 'closed'))
            OR (OLD.state = 'counting' AND NEW.state = 'closed')) THEN
        RAISE EXCEPTION 'a till session cannot move from % to %', OLD.state, NEW.state
            USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.version <> OLD.version + 1 THEN
        RAISE EXCEPTION 'a till session change moves its version by one'
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION retail.till_sessions_transition() FROM PUBLIC;

CREATE TRIGGER transition BEFORE UPDATE ON retail.till_sessions
    FOR EACH ROW EXECUTE FUNCTION retail.till_sessions_transition();

-- ---------------------------------------------------------------------------
-- till_session_counts: every count, kept (R3). A count with a variance holds
-- its session in counting; a later count with none closes it.
-- ---------------------------------------------------------------------------

CREATE TABLE retail.till_session_counts (
    id                  uuid PRIMARY KEY,
    organization_id     uuid NOT NULL,
    till_session_id     uuid NOT NULL,
    counted_by_user_id  uuid NOT NULL,
    cashier_session_ref uuid NOT NULL,
    expected_cash_minor bigint NOT NULL,
    counted_cash_minor  bigint NOT NULL CHECK (counted_cash_minor >= 0),
    variance_minor      bigint NOT NULL,
    counted_at          timestamptz NOT NULL,
    FOREIGN KEY (till_session_id, organization_id)
        REFERENCES retail.till_sessions (id, organization_id),
    CHECK (variance_minor = counted_cash_minor - expected_cash_minor)
);
CREATE INDEX till_session_counts_by_session
    ON retail.till_session_counts (till_session_id, counted_at);

-- ---------------------------------------------------------------------------
-- cash_movements: append-only; the source for expected cash (04 §8.4).
-- ---------------------------------------------------------------------------

CREATE TABLE retail.cash_movements (
    id              uuid PRIMARY KEY,
    organization_id uuid NOT NULL,
    till_session_id uuid NOT NULL,
    kind            text NOT NULL CHECK (kind IN ('float_in')),
    amount_minor    bigint NOT NULL CHECK (amount_minor > 0),
    source_ref      uuid,
    occurred_at     timestamptz NOT NULL,
    FOREIGN KEY (till_session_id, organization_id)
        REFERENCES retail.till_sessions (id, organization_id)
);
CREATE INDEX cash_movements_by_session ON retail.cash_movements (till_session_id);

ALTER TABLE retail.till_sessions ENABLE ROW LEVEL SECURITY;
ALTER TABLE retail.till_sessions FORCE ROW LEVEL SECURITY;
ALTER TABLE retail.till_session_counts ENABLE ROW LEVEL SECURITY;
ALTER TABLE retail.till_session_counts FORCE ROW LEVEL SECURITY;
ALTER TABLE retail.cash_movements ENABLE ROW LEVEL SECURITY;
ALTER TABLE retail.cash_movements FORCE ROW LEVEL SECURITY;

GRANT SELECT, INSERT ON retail.till_sessions TO retail_producer;
GRANT UPDATE (state, expected_cash_minor, counted_cash_minor, variance_minor, closed_at,
              closed_by_user_id, version) ON retail.till_sessions TO retail_producer;
GRANT SELECT, INSERT ON retail.till_session_counts TO retail_producer;
GRANT SELECT, INSERT ON retail.cash_movements TO retail_producer;

CREATE POLICY own_organization ON retail.till_sessions TO retail_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);
CREATE POLICY own_organization ON retail.till_session_counts TO retail_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);
CREATE POLICY own_organization ON retail.cash_movements TO retail_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);

-- ---------------------------------------------------------------------------
-- till_session_v1: the session organization's live till sessions, for
-- shared, which refuses a different cashier while one is open (R-10).
-- ---------------------------------------------------------------------------

GRANT SELECT ON retail.till_sessions TO retail_contract;
CREATE POLICY contract_read ON retail.till_sessions FOR SELECT TO retail_contract
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);

CREATE VIEW retail.till_session_v1 WITH (security_barrier) AS
    SELECT id, organization_id, till_id, opened_by_user_id, state
    FROM retail.till_sessions
    WHERE organization_id = nullif(current_setting('app.organization_id', true), '')::uuid
      AND state IN ('open', 'counting');

GRANT SELECT ON retail.till_session_v1 TO shared_producer;

ALTER VIEW retail.till_session_v1 OWNER TO retail_contract;
