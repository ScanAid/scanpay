-- organization.member_permissions_v1 for organization's own producer
-- (decided 18 Dec 2026, Mwapsam). Member commands authorize inside their
-- transaction through this view (05 TX-5; CommandTx::run_member), whatever
-- their domain. 20261218000000 granted it to the seven other readers but not
-- to organization_producer, which owns no view and so couldn't read it.
--
-- SELECT only: the view shows the session organization's live members and
-- their permissions, which organization_producer can already read from its
-- own tables. No new data is reachable. Tested by
-- crates/infra/db/tests/organization_tables.rs and
-- crates/tx/tests/member_command.rs. Runs as scanpay_migrator, whose sessions
-- act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

-- The view belongs to organization_contract, so only that role can grant on
-- it; scanpay_owner holds it with SET only (bootstrap.sql), as in
-- 20261217000013.
SET ROLE organization_contract;
GRANT SELECT ON organization.member_permissions_v1 TO organization_producer;
SET ROLE scanpay_owner;
