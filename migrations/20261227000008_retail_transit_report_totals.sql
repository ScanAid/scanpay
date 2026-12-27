-- Transit in the report totals and exports (POS-17, POS-18; V2, decided by
-- Mwapsam 27 Dec 2026): a paid ticket sale counts as a sale, on the
-- Africa/Lusaka day it was paid, credited to the till session's opener who
-- took its payment; a paid-out ticket refund counts as a cash refund, on the
-- day paid out, credited to who paid it out. Tickets name no product, so
-- they are not in the products report. The worker counts them from
-- `transit_ticket_sale.completed` and `ticket_refund.executed`, and an
-- Owner's rebuild recounts a day, both marking what they count, as for
-- sales, returns, refunds and bills.
--   * `report_counted` takes two more kinds, `ticket_sale` and
--     `ticket_refund`.
--   * Two partial indexes find a day's paid ticket sales and paid-out ticket
--     refunds in time order, for the rebuild and the tickets export.
-- Tested by crates/infra/db/tests/report_tables.rs and
-- crates/domains/retail/tests/transit_reports.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

ALTER TABLE retail.report_counted
    DROP CONSTRAINT report_counted_kind_check,
    ADD CONSTRAINT report_counted_kind_check
        CHECK (kind IN ('sale', 'return', 'refund', 'bill', 'ticket_sale', 'ticket_refund'));

CREATE INDEX transit_ticket_sales_paid ON retail.transit_ticket_sales
    (organization_id, completed_at, id) WHERE status = 'paid';

CREATE INDEX transit_ticket_refunds_executed ON retail.transit_ticket_refunds
    (organization_id, executed_at, id) WHERE state = 'executed';
