-- POS-18: indexes the data export reads by. An export takes the records that
-- finished in a period, in the order they finished, a page at a time; each
-- page resumes after the last row of the one before. The existing indexes
-- are by creation (the sales list) or by parent record, so without these
-- every page would read the organization's whole history. Products are
-- exported by id, which `products_by_organization` already covers.
-- Tested by crates/infra/db/tests/report_tables.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

CREATE INDEX pos_sales_completed
    ON retail.pos_sales (organization_id, completed_at, id) WHERE state = 'completed';
CREATE INDEX returns_authorized
    ON retail.returns (organization_id, authorized_at, id);
CREATE INDEX cash_refunds_executed
    ON retail.cash_refunds (organization_id, executed_at, id) WHERE state = 'executed';
CREATE INDEX till_sessions_closed
    ON retail.till_sessions (organization_id, closed_at, id) WHERE state = 'closed';
