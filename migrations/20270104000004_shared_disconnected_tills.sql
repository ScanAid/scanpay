-- Closing a till whose device is lost or broken (slice 2c; POS-10; Mwapsam,
-- 2 Jan 2027).
--
-- `shared.connected_tills_v1` tells retail which tills of the context
-- organization still have an active device; a till it doesn't list may be
-- closed by an Owner or Manager from elsewhere. It names no device.
-- Closing one on the manager's own phone, and voiding what it left open, take
-- an action-bound step-up: those commands join the ones a step-up can be for.
-- Tested by crates/domains/retail/tests/disconnected_tills.rs and
-- crates/infra/db/tests/step_up_tables.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

CREATE VIEW shared.connected_tills_v1 WITH (security_barrier) AS
    SELECT DISTINCT d.organization_id, d.till_ref AS till_id
    FROM shared.devices d
    WHERE d.status = 'active'
      AND d.organization_id = nullif(current_setting('app.organization_id', true), '')::uuid;

GRANT SELECT ON shared.connected_tills_v1 TO retail_producer;

ALTER VIEW shared.connected_tills_v1 OWNER TO shared_contract;

ALTER TABLE shared.step_up_results DROP CONSTRAINT step_up_results_action_check;
ALTER TABLE shared.step_up_results
    ADD CONSTRAINT step_up_results_action_check
        CHECK (action IN ('change_member_role', 'invite_member', 'decide_approval',
                          'change_member_status', 'accept_held_sale', 'reject_held_sale',
                          'resolve_held_sale', 'accept_held_ticket_sale',
                          'reject_held_ticket_sale', 'close_disconnected_till',
                          'void_disconnected_sale', 'void_disconnected_bill',
                          'void_disconnected_ticket_sale'));
