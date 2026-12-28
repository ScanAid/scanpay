-- PIN sign-in at a till (slice 1; ADR-018 decided by Mwapsam 26 Dec 2026;
-- details decided 27 Dec 2026: one PIN per person, the till proves itself
-- with a signed challenge, 10 wrong PINs on one till in 15 minutes pause it
-- for 15 minutes, the sign-in list shows every member who can operate tills).
--
-- 1. shared.member_pins: one argon2id hash a person, keyed with a pepper the
--    database never sees (PIN_PEPPER), written only by that person (setting
--    a PIN resets its count and lock), with a count of wrong tries in a row:
--    the fifth locks the PIN, and only the PIN.
-- 2. shared.pin_failures: every wrong PIN, by till, for the per-till pause.
--    Written and read only through the definer functions below.
-- 3. shared.terminal_device, shared.pin_check, shared.pin_record and
--    shared.pin_states (whether a PIN is set or locked, never its hash):
--    what a till's PIN sign-in runs, with no context, before its command (which
--    then runs in the device's organization). Definer functions owned by
--    shared_auth; only shared_producer executes them.
-- 4. shared.cashier_sessions.method: 'session' (the member's own sign-in,
--    which names its user session, as before) or 'pin' (no user session).
-- 5. Names: shared's producer reads the users who are members of the
--    context organization, for the till's sign-in list.
-- 6. set_pin is keyed with no organization (a person's PIN belongs to no
--    organization), so it joins the platform command kinds.
--
-- Tested by crates/infra/db/tests/pin_tables.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

-- 1 ---------------------------------------------------------------------------

CREATE TABLE shared.member_pins (
    user_id         uuid PRIMARY KEY REFERENCES shared.users (id),
    pin_hash        text NOT NULL CHECK (pin_hash LIKE '$argon2id$%'),
    set_at          timestamptz NOT NULL,
    failed_attempts integer NOT NULL CHECK (failed_attempts BETWEEN 0 AND 5),
    locked_at       timestamptz,
    version         integer NOT NULL CHECK (version > 0),
    CHECK ((failed_attempts = 5) = (locked_at IS NOT NULL))
);

ALTER TABLE shared.member_pins ENABLE ROW LEVEL SECURITY;
ALTER TABLE shared.member_pins FORCE ROW LEVEL SECURITY;

GRANT SELECT, INSERT ON shared.member_pins TO shared_producer;
GRANT UPDATE (pin_hash, set_at, failed_attempts, locked_at, version)
    ON shared.member_pins TO shared_producer;
CREATE POLICY own_pin ON shared.member_pins TO shared_producer
    USING (user_id = nullif(current_setting('app.user_id', true), '')::uuid)
    WITH CHECK (user_id = nullif(current_setting('app.user_id', true), '')::uuid);

-- 2 ---------------------------------------------------------------------------

CREATE TABLE shared.pin_failures (
    id        bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    device_id uuid NOT NULL,
    user_id   uuid,
    failed_at timestamptz NOT NULL
);
CREATE INDEX pin_failures_by_device ON shared.pin_failures (device_id, failed_at);

ALTER TABLE shared.pin_failures ENABLE ROW LEVEL SECURITY;
ALTER TABLE shared.pin_failures FORCE ROW LEVEL SECURITY;

-- 3 ---------------------------------------------------------------------------

GRANT SELECT, UPDATE (failed_attempts, locked_at, version) ON shared.member_pins TO shared_auth;
CREATE POLICY auth_pin ON shared.member_pins TO shared_auth USING (true) WITH CHECK (true);
GRANT SELECT, INSERT ON shared.pin_failures TO shared_auth;
CREATE POLICY auth_failures ON shared.pin_failures TO shared_auth USING (true) WITH CHECK (true);
GRANT SELECT ON shared.devices TO shared_auth;
CREATE POLICY auth_terminal ON shared.devices FOR SELECT TO shared_auth USING (true);

-- The functions belong to shared_auth (ADR-017 A2), which scanpay_owner
-- holds with SET only (bootstrap.sql).
SET ROLE shared_auth;

-- A device by id, whatever its organization: the till's PIN sign-in finds
-- its organization here, then checks its signed challenge.
CREATE FUNCTION shared.terminal_device(p_device uuid)
    RETURNS TABLE (organization_id uuid, status text, public_key bytea, till_ref uuid)
    LANGUAGE sql
    STABLE
    SECURITY DEFINER
    SET search_path = pg_catalog
AS $function$
    SELECT d.organization_id, d.status, d.public_key, d.till_ref
    FROM shared.devices d
    WHERE d.id = p_device;
$function$;

-- Before a PIN is compared: 'paused' (with the seconds left) when the till
-- has had 10 wrong PINs in the 15 minutes up to its latest, which was less
-- than 15 minutes ago; else 'not_set', 'locked', or 'check' with the hash to
-- compare. Locks the person's PIN row until the transaction ends, so two
-- tries can't both count from the same number.
CREATE FUNCTION shared.pin_check(p_device uuid, p_user uuid)
    RETURNS TABLE (outcome text, pin_hash text, retry_after integer)
    LANGUAGE plpgsql
    SECURITY DEFINER
    SET search_path = pg_catalog
AS $function$
DECLARE
    t_eval timestamptz;
    latest timestamptz;
    recent integer;
    pin shared.member_pins%ROWTYPE;
BEGIN
    PERFORM pg_catalog.pg_advisory_xact_lock(
        pg_catalog.hashtextextended('pin-device:' || p_device::text, 0));
    t_eval := pg_catalog.clock_timestamp();
    SELECT max(f.failed_at) INTO latest FROM shared.pin_failures f WHERE f.device_id = p_device;
    IF latest > t_eval - interval '15 minutes' THEN
        SELECT count(*) INTO recent FROM shared.pin_failures f
            WHERE f.device_id = p_device AND f.failed_at > latest - interval '15 minutes';
        IF recent >= 10 THEN
            RETURN QUERY SELECT 'paused'::text, NULL::text,
                pg_catalog.ceil(extract(epoch FROM latest + interval '15 minutes' - t_eval))::integer;
            RETURN;
        END IF;
    END IF;
    SELECT * INTO pin FROM shared.member_pins m WHERE m.user_id = p_user FOR UPDATE;
    IF NOT FOUND THEN
        RETURN QUERY SELECT 'not_set'::text, NULL::text, NULL::integer;
    ELSIF pin.locked_at IS NOT NULL THEN
        RETURN QUERY SELECT 'locked'::text, NULL::text, NULL::integer;
    ELSE
        RETURN QUERY SELECT 'check'::text, pin.pin_hash, NULL::integer;
    END IF;
END
$function$;

-- After a PIN is compared (or refused before comparing, with p_ok false and
-- p_user NULL when there is no one to count against): a right PIN clears
-- the count ('ok'); a wrong one counts on the till and on the person's PIN,
-- whose fifth in a row locks it ('wrong', or 'locked').
CREATE FUNCTION shared.pin_record(p_device uuid, p_user uuid, p_ok boolean)
    RETURNS text
    LANGUAGE plpgsql
    SECURITY DEFINER
    SET search_path = pg_catalog
AS $function$
DECLARE
    t_eval timestamptz;
    attempts integer;
BEGIN
    t_eval := pg_catalog.clock_timestamp();
    IF p_ok THEN
        UPDATE shared.member_pins
            SET failed_attempts = 0, version = version + 1
            WHERE user_id = p_user AND locked_at IS NULL AND failed_attempts > 0;
        RETURN 'ok';
    END IF;
    INSERT INTO shared.pin_failures (device_id, user_id, failed_at)
        VALUES (p_device, p_user, t_eval);
    UPDATE shared.member_pins
        SET failed_attempts = failed_attempts + 1,
            locked_at = CASE WHEN failed_attempts + 1 >= 5 THEN t_eval END,
            version = version + 1
        WHERE user_id = p_user AND locked_at IS NULL
        RETURNING failed_attempts INTO attempts;
    RETURN CASE WHEN attempts >= 5 THEN 'locked' ELSE 'wrong' END;
END
$function$;

-- Which of these people have a PIN, and whether each is locked: for the
-- till's sign-in list. Never the hash.
CREATE FUNCTION shared.pin_states(p_users uuid[])
    RETURNS TABLE (user_id uuid, locked boolean)
    LANGUAGE sql
    STABLE
    SECURITY DEFINER
    SET search_path = pg_catalog
AS $function$
    SELECT m.user_id, m.locked_at IS NOT NULL
    FROM shared.member_pins m
    WHERE m.user_id = ANY (p_users);
$function$;

REVOKE ALL ON FUNCTION shared.terminal_device(uuid) FROM PUBLIC;
REVOKE ALL ON FUNCTION shared.pin_states(uuid[]) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION shared.pin_states(uuid[]) TO shared_producer;
REVOKE ALL ON FUNCTION shared.pin_check(uuid, uuid) FROM PUBLIC;
REVOKE ALL ON FUNCTION shared.pin_record(uuid, uuid, boolean) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION shared.terminal_device(uuid) TO shared_producer;
GRANT EXECUTE ON FUNCTION shared.pin_check(uuid, uuid) TO shared_producer;
GRANT EXECUTE ON FUNCTION shared.pin_record(uuid, uuid, boolean) TO shared_producer;

SET ROLE scanpay_owner;

-- 4 ---------------------------------------------------------------------------

ALTER TABLE shared.cashier_sessions ALTER COLUMN user_session_ref DROP NOT NULL;
-- The default keeps an API from before this migration signing cashiers in
-- (it names no method) while the new one is deployed; a PIN session names
-- its method, and the check below refuses one that doesn't.
ALTER TABLE shared.cashier_sessions
    ADD COLUMN method text NOT NULL DEFAULT 'session' CHECK (method IN ('session', 'pin'));
ALTER TABLE shared.cashier_sessions
    ADD CONSTRAINT cashier_sessions_method_session
    CHECK ((method = 'session') = (user_session_ref IS NOT NULL));

-- 5 ---------------------------------------------------------------------------

CREATE POLICY organization_member_names ON shared.users FOR SELECT TO shared_producer
    USING (id IN (SELECT p.user_id FROM organization.member_permissions_v1 p));

-- 6 ---------------------------------------------------------------------------

ALTER TABLE shared.command_keys DROP CONSTRAINT command_keys_platform_kinds,
    ADD CONSTRAINT command_keys_platform_kinds CHECK (
        organization_id IS NOT NULL
        OR command_kind IN ('create_organization', 'invite_staff', 'revoke_staff_invitation',
                            'accept_staff_invitation', 'revoke_staff_grant', 'set_pin'));
