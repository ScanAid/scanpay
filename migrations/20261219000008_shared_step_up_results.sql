-- Step-up results (TEAM-05 and CR-5; decided by Mwapsam 19 Dec 2026): a
-- fresh signature from the session's sign-in device key over a one-time
-- server challenge, bound to one command and consumed by it once.
--
-- The challenge is stateless (sealed by the server, as cashier challenges
-- are) and names its session, the session's organization, the command kind
-- and that command's idempotency key. Signing it writes one row here, whose
-- id is the challenge's, so a challenge is used once. The row lasts at most
-- 2 minutes. A command consumes it through shared.consume_step_up inside its
-- own transaction: once, and only for the same user, session, organization,
-- command kind and idempotency key, while the session and its sign-in key
-- are live. A refused command rolls back to its savepoint, so the step-up
-- stays unconsumed and expires unused. Rows are never deleted.
--
-- Sign-in's AuthTx writes rows as shared_producer with app.user_id set; the
-- composite foreign key stops a user naming someone else's session or an
-- organization the session didn't select. Only shared writes this table:
-- organization and workflow reach it through the function alone. Tested by
-- crates/infra/db/tests/step_up_tables.rs. Runs as scanpay_migrator, whose
-- sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

-- The target of the composite foreign key. id is already unique; a session's
-- organization never changes (select_organization makes a new session).
ALTER TABLE shared.user_sessions
    ADD CONSTRAINT user_sessions_id_user_organization_unique UNIQUE (id, user_id, organization_id);

CREATE TABLE shared.step_up_results (
    id              uuid PRIMARY KEY,
    user_id         uuid NOT NULL,
    session_id      uuid NOT NULL,
    organization_id uuid NOT NULL,
    action          text NOT NULL
        CHECK (action IN ('change_member_role', 'invite_member', 'decide_approval')),
    request_key     uuid NOT NULL,
    completed_at    timestamptz NOT NULL,
    expires_at      timestamptz NOT NULL,
    consumed_at     timestamptz,
    consumed_by_key uuid,
    FOREIGN KEY (session_id, user_id, organization_id)
        REFERENCES shared.user_sessions (id, user_id, organization_id),
    CHECK (expires_at > completed_at AND expires_at <= completed_at + interval '2 minutes'),
    CHECK ((consumed_at IS NULL) = (consumed_by_key IS NULL)),
    CHECK (consumed_at IS NULL OR (consumed_at >= completed_at AND consumed_at < expires_at))
);

CREATE INDEX step_up_results_request ON shared.step_up_results (session_id, request_key);

CREATE TRIGGER consumption_is_final BEFORE UPDATE ON shared.step_up_results
    FOR EACH ROW EXECUTE FUNCTION shared.set_once('consumed_at', 'consumed_by_key');

ALTER TABLE shared.step_up_results ENABLE ROW LEVEL SECURITY;
ALTER TABLE shared.step_up_results FORCE ROW LEVEL SECURITY;

-- Sign-in writes a user's own step-ups, unconsumed; never changes them.
GRANT SELECT, INSERT ON shared.step_up_results TO shared_producer;
CREATE POLICY own_user ON shared.step_up_results TO shared_producer
    USING (user_id = nullif(current_setting('app.user_id', true), '')::uuid)
    WITH CHECK (user_id = nullif(current_setting('app.user_id', true), '')::uuid
                AND consumed_at IS NULL);

-- consume_step_up runs as shared_auth: it sees and consumes only the context
-- user's step-ups in the context organization.
GRANT SELECT ON shared.step_up_results TO shared_auth;
GRANT UPDATE (consumed_at, consumed_by_key) ON shared.step_up_results TO shared_auth;
CREATE POLICY auth_consume ON shared.step_up_results TO shared_auth
    USING (user_id = nullif(current_setting('app.user_id', true), '')::uuid
           AND organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (user_id = nullif(current_setting('app.user_id', true), '')::uuid
                AND organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);

-- Whether the sign-in key is still live: the context user's own keys only.
GRANT SELECT ON shared.user_credentials TO shared_auth;
CREATE POLICY auth_lookup ON shared.user_credentials FOR SELECT TO shared_auth
    USING (user_id = nullif(current_setting('app.user_id', true), '')::uuid);

-- ---------------------------------------------------------------------------
-- shared.consume_step_up: consumes the context user's unconsumed, unexpired
-- step-up for this session, in the context organization, for this command
-- kind and idempotency key, while the session and its sign-in key are live.
-- Records the consuming command's key id. True if one was consumed. Called
-- by CommandTx inside the command's transaction, after its savepoint.
-- ---------------------------------------------------------------------------

CREATE FUNCTION shared.consume_step_up(
    p_session_id uuid, p_action text, p_request_key uuid, p_command_key uuid)
    RETURNS boolean
    LANGUAGE plpgsql
    SECURITY DEFINER
    SET search_path = pg_catalog
AS $function$
DECLARE
    t_eval timestamptz;
    found_id uuid;
BEGIN
    t_eval := pg_catalog.clock_timestamp();
    SELECT r.id INTO found_id
        FROM shared.step_up_results r
        JOIN shared.user_sessions s ON s.id = r.session_id
        JOIN shared.user_credentials c ON c.id = s.device_credential_id
        WHERE r.user_id = nullif(pg_catalog.current_setting('app.user_id', true), '')::uuid
          AND r.organization_id = nullif(pg_catalog.current_setting('app.organization_id', true), '')::uuid
          AND r.session_id = p_session_id
          AND r.action = p_action
          AND r.request_key = p_request_key
          AND r.consumed_at IS NULL
          AND r.expires_at > t_eval
          AND s.rotated_at IS NULL AND s.revoked_at IS NULL AND s.expires_at > t_eval
          AND c.revoked_at IS NULL
        ORDER BY r.completed_at
        LIMIT 1
        FOR UPDATE OF r;
    IF found_id IS NULL THEN
        RETURN false;
    END IF;
    UPDATE shared.step_up_results r
        SET consumed_at = t_eval, consumed_by_key = p_command_key
        WHERE r.id = found_id;
    RETURN true;
END
$function$;

REVOKE ALL ON FUNCTION shared.consume_step_up(uuid, text, uuid, uuid) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION shared.consume_step_up(uuid, text, uuid, uuid)
    TO organization_producer, workflow_producer;
ALTER FUNCTION shared.consume_step_up(uuid, text, uuid, uuid) OWNER TO shared_auth;
