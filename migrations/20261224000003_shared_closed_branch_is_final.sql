-- U6 (decided by Mwapsam 23 Dec 2026; closing a branch, 24 Dec 2026): a branch
-- that is closed stays closed. The status column already allows 'closed', and
-- the producer may update status and name; this makes the rule the database's:
-- a closed branch is not reopened and not renamed. The default branch can
-- never be closed (it must stay active; the table's CHECK). Closing itself is
-- a plain update of an active branch.
-- Tested by crates/infra/db/tests/branch_tables.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

CREATE FUNCTION shared.branches_closed_is_final() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $fn$
BEGIN
    IF OLD.status = 'closed' THEN
        RAISE EXCEPTION 'branch % is closed and cannot change', OLD.id USING ERRCODE = '23514';
    END IF;
    RETURN NEW;
END
$fn$;
REVOKE ALL ON FUNCTION shared.branches_closed_is_final() FROM PUBLIC;

CREATE TRIGGER branches_closed_is_final BEFORE UPDATE ON shared.branches
    FOR EACH ROW EXECUTE FUNCTION shared.branches_closed_is_final();
