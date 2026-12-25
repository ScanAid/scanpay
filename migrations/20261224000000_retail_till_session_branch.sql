-- U6 slice 2 (decided by Mwapsam 23 Dec 2026): a till session records the
-- branch of its till as it opens, so a till moved later never moves history.
-- Sales take their branch through their till session; no column on pos_sales.
-- `branch_ref` is set by a BEFORE INSERT trigger from the till, never by the
-- caller, and UPDATE of it is not granted (column grants, as for tills).
-- Existing sessions are backfilled from their till's branch.
-- Tested by crates/infra/db/tests/branch_tables.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

ALTER TABLE retail.till_sessions ADD COLUMN branch_ref uuid;

-- The owner passes RLS only without FORCE: lifted for the backfill, restored
-- straight after, in this one transaction. The `transition` trigger would
-- refuse this update (it rejects any change to a closed session and any that
-- does not move the state), and the backfill changes no state, so it is off
-- for this one statement and back on straight after.
ALTER TABLE retail.till_sessions NO FORCE ROW LEVEL SECURITY;
ALTER TABLE retail.tills NO FORCE ROW LEVEL SECURITY;
ALTER TABLE retail.till_sessions DISABLE TRIGGER transition;
UPDATE retail.till_sessions s
SET branch_ref = t.branch_ref
FROM retail.tills t
WHERE t.id = s.till_id AND t.organization_id = s.organization_id AND s.branch_ref IS NULL;
ALTER TABLE retail.till_sessions ENABLE TRIGGER transition;
ALTER TABLE retail.tills FORCE ROW LEVEL SECURITY;
ALTER TABLE retail.till_sessions FORCE ROW LEVEL SECURITY;

ALTER TABLE retail.till_sessions ALTER COLUMN branch_ref SET NOT NULL;

CREATE FUNCTION retail.till_sessions_take_branch() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
BEGIN
    SELECT t.branch_ref INTO NEW.branch_ref
    FROM retail.tills t
    WHERE t.id = NEW.till_id AND t.organization_id = NEW.organization_id;
    RETURN NEW;
END
$function$;

CREATE TRIGGER till_sessions_take_branch
    BEFORE INSERT ON retail.till_sessions
    FOR EACH ROW EXECUTE FUNCTION retail.till_sessions_take_branch();
