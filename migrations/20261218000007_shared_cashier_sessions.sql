-- shared's cashier sessions (04 §8.0.2–8.0.4; POS-01): who is at an enrolled
-- terminal. Also shared.cashier_by_token, the shared_auth function that
-- resolves a cashier token on every POS request, and
-- shared.cashier_session_v1, through which retail checks the device and the
-- cashier inside each POS command (05 TX-5). Tested by
-- crates/infra/db/tests/pos_session_tables.rs and
-- crates/domains/shared/tests/cashier_sessions.rs.
--
-- Decided 18 Dec 2026 (Mwapsam): the cashier signs in with their own
-- credential (ADR-018 stays Open: no PIN); the terminal signs a server
-- challenge, and the session gets its own token, bound to one device, user
-- and organization and stored only as a hash. A session ends 12 hours after
-- it starts or after 2 hours with no POS request (Proposed values).
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

-- ---------------------------------------------------------------------------
-- cashier_sessions: one active per device. Everything but the state, its
-- ending and last_seen_at is fixed for life; an ended session stays ended.
-- `active` past its 12 hours or idle for 2 is not live (the view and the
-- lookup check the time); the lookup or the next sign-in on the device marks
-- it expired.
-- ---------------------------------------------------------------------------

CREATE TABLE shared.cashier_sessions (
    id               uuid PRIMARY KEY,
    organization_id  uuid NOT NULL,
    device_id        uuid NOT NULL,
    till_ref         uuid NOT NULL,
    user_id          uuid NOT NULL,
    user_session_ref uuid NOT NULL,
    challenge_id     uuid NOT NULL UNIQUE,
    token_hash       bytea NOT NULL UNIQUE CHECK (length(token_hash) = 32),
    state            text NOT NULL CHECK (state IN ('active', 'ended', 'expired', 'revoked')),
    started_at       timestamptz NOT NULL,
    last_seen_at     timestamptz NOT NULL,
    expires_at       timestamptz NOT NULL,
    ended_at         timestamptz,
    ended_reason     text CHECK (ended_reason IN (
        'signed_out', 'replaced', 'idle', 'max_age', 'device_revoked')),
    version          integer NOT NULL CHECK (version > 0),
    CHECK (expires_at > started_at),
    CHECK (last_seen_at >= started_at),
    CHECK ((state = 'active') = (ended_at IS NULL)),
    CHECK ((ended_at IS NULL) = (ended_reason IS NULL)),
    CHECK (state <> 'ended' OR ended_reason IN ('signed_out', 'replaced')),
    CHECK (state <> 'expired' OR ended_reason IN ('idle', 'max_age')),
    CHECK (state <> 'revoked' OR ended_reason = 'device_revoked')
);
CREATE UNIQUE INDEX cashier_sessions_one_active_per_device
    ON shared.cashier_sessions (device_id) WHERE state = 'active';

CREATE FUNCTION shared.cashier_sessions_transition() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
BEGIN
    IF OLD.state <> 'active' THEN
        RAISE EXCEPTION 'cashier session % has ended', OLD.id USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.last_seen_at < OLD.last_seen_at THEN
        RAISE EXCEPTION 'last_seen_at never moves back' USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.state <> OLD.state AND NEW.version <> OLD.version + 1 THEN
        RAISE EXCEPTION 'ending a cashier session moves its version by one'
            USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.state = OLD.state AND NEW.version <> OLD.version THEN
        RAISE EXCEPTION 'only an ending moves a cashier session''s version'
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION shared.cashier_sessions_transition() FROM PUBLIC;

CREATE TRIGGER transition BEFORE UPDATE ON shared.cashier_sessions
    FOR EACH ROW EXECUTE FUNCTION shared.cashier_sessions_transition();

ALTER TABLE shared.cashier_sessions ENABLE ROW LEVEL SECURITY;
ALTER TABLE shared.cashier_sessions FORCE ROW LEVEL SECURITY;

-- The producer: starts and ends sessions, in its session's organization.
GRANT SELECT, INSERT ON shared.cashier_sessions TO shared_producer;
GRANT UPDATE (state, ended_at, ended_reason, version) ON shared.cashier_sessions
    TO shared_producer;
CREATE POLICY own_organization ON shared.cashier_sessions TO shared_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);

-- shared_auth, for its lookup function only (ADR-017 A2): a POS request holds
-- only its token until the lookup has found its session.
GRANT SELECT ON shared.cashier_sessions TO shared_auth;
GRANT UPDATE (last_seen_at, state, ended_at, ended_reason, version) ON shared.cashier_sessions
    TO shared_auth;
CREATE POLICY auth_cashier ON shared.cashier_sessions TO shared_auth
    USING (true) WITH CHECK (true);

-- ---------------------------------------------------------------------------
-- shared.cashier_by_token: the live session for a token hash, on an active
-- device, for an active user; nothing otherwise. Marks a session past its 12
-- hours or idle for 2 as expired (the caller commits), and moves
-- last_seen_at forward at most once a minute.
-- ---------------------------------------------------------------------------

SET ROLE shared_auth;

CREATE FUNCTION shared.cashier_by_token(p_hash bytea)
    RETURNS TABLE (cashier_session_id uuid, organization_id uuid, device_id uuid,
                   till_ref uuid, user_id uuid)
    LANGUAGE plpgsql
    SECURITY DEFINER
    SET search_path = pg_catalog
AS $function$
DECLARE
    t_eval timestamptz;
    s shared.cashier_sessions%ROWTYPE;
    reason text;
BEGIN
    SELECT * INTO s FROM shared.cashier_sessions c
        WHERE c.token_hash = p_hash AND c.state = 'active' FOR UPDATE;
    IF NOT FOUND THEN
        RETURN;
    END IF;
    t_eval := pg_catalog.clock_timestamp();
    IF s.expires_at <= t_eval THEN
        reason := 'max_age';
    ELSIF s.last_seen_at + interval '2 hours' <= t_eval THEN
        reason := 'idle';
    END IF;
    IF reason IS NOT NULL THEN
        UPDATE shared.cashier_sessions c
            SET state = 'expired', ended_at = t_eval, ended_reason = reason,
                version = c.version + 1
            WHERE c.id = s.id;
        RETURN;
    END IF;
    IF NOT EXISTS (SELECT 1 FROM shared.devices d WHERE d.id = s.device_id AND d.status = 'active')
       OR NOT EXISTS (SELECT 1 FROM shared.users u WHERE u.id = s.user_id AND u.status = 'active')
    THEN
        RETURN;
    END IF;
    IF s.last_seen_at <= t_eval - interval '1 minute' THEN
        UPDATE shared.cashier_sessions c SET last_seen_at = t_eval WHERE c.id = s.id;
    END IF;
    RETURN QUERY SELECT s.id, s.organization_id, s.device_id, s.till_ref, s.user_id;
END
$function$;

REVOKE ALL ON FUNCTION shared.cashier_by_token(bytea) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION shared.cashier_by_token(bytea) TO shared_producer;

SET ROLE scanpay_owner;

-- ---------------------------------------------------------------------------
-- cashier_session_v1: the session organization's active cashier sessions,
-- whether each is live, and its device's status, for every domain with POS
-- commands (retail; shared itself for signing out), which checks them inside
-- each POS command (05 TX-5).
-- ---------------------------------------------------------------------------

GRANT SELECT ON shared.cashier_sessions TO shared_contract;
CREATE POLICY contract_read ON shared.cashier_sessions FOR SELECT TO shared_contract
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);
GRANT SELECT ON shared.devices TO shared_contract;
CREATE POLICY contract_read ON shared.devices FOR SELECT TO shared_contract
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);

CREATE VIEW shared.cashier_session_v1 WITH (security_barrier) AS
    SELECT c.id, c.organization_id, c.device_id, c.till_ref AS till_id, c.user_id,
           (pg_catalog.clock_timestamp() < c.expires_at
            AND pg_catalog.clock_timestamp() < c.last_seen_at + interval '2 hours') AS live,
           d.status AS device_status
    FROM shared.cashier_sessions c JOIN shared.devices d ON d.id = c.device_id
    WHERE c.organization_id = nullif(current_setting('app.organization_id', true), '')::uuid
      AND d.organization_id = nullif(current_setting('app.organization_id', true), '')::uuid
      AND c.state = 'active';

GRANT SELECT ON shared.cashier_session_v1 TO retail_producer, shared_producer;

ALTER VIEW shared.cashier_session_v1 OWNER TO shared_contract;
