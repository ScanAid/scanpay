-- Stock per branch (04 §8.4; POS-13; U6 as amended 27 Dec 2026; decided by
-- Mwapsam 1 Jan 2027: each branch must be accountable on its own).
--   * A level and its movements belong to one branch. Each branch counts a
--     product by itself, from its own opening count, numbered from 1.
--   * A sale or a bill takes stock only from the branch of its till session,
--     and a return puts it back only in the branch of its sale, whatever the
--     code does.
--   * A business that has only ever had one branch keeps its stock: its levels
--     and their history become that branch's.
--   * A business that has had several counts again, branch by branch: one total
--     can't say what is where, and nothing is moved to a branch silently. Its
--     old levels are kept with no branch, no longer tracked, and their history
--     is untouched.
-- Products, sales, bills, returns and stock skips don't change. An API from
-- before this can't sell a tracked product on it: stop it first
-- (docs/runbooks/deploy-order.md).
-- Tested by crates/infra/db/tests/stock_tables.rs and the bill table tests.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

ALTER TABLE retail.stock_levels ADD COLUMN branch_ref uuid;
ALTER TABLE retail.stock_movements ADD COLUMN branch_ref uuid;

-- ---------------------------------------------------------------------------
-- What exists. The owner passes RLS only without FORCE: lifted for the
-- backfill, restored straight after, in this one transaction.
-- ---------------------------------------------------------------------------

ALTER TABLE retail.stock_levels NO FORCE ROW LEVEL SECURITY;
ALTER TABLE retail.stock_movements NO FORCE ROW LEVEL SECURITY;
ALTER TABLE shared.branches NO FORCE ROW LEVEL SECURITY;

-- Closed branches count too: a sale in one may have taken from this stock.
UPDATE retail.stock_movements m SET branch_ref = only_one.branch_ref
  FROM (SELECT b.organization_id, (array_agg(b.id))[1] AS branch_ref
          FROM shared.branches b GROUP BY b.organization_id HAVING count(*) = 1) only_one
 WHERE only_one.organization_id = m.organization_id;
UPDATE retail.stock_levels l SET branch_ref = only_one.branch_ref
  FROM (SELECT b.organization_id, (array_agg(b.id))[1] AS branch_ref
          FROM shared.branches b GROUP BY b.organization_id HAVING count(*) = 1) only_one
 WHERE only_one.organization_id = l.organization_id;
UPDATE retail.stock_levels l SET tracked = false, updated_at = clock_timestamp()
 WHERE l.branch_ref IS NULL AND l.tracked;
-- The levels' commit-time check runs here, while the owner can still read.
SET CONSTRAINTS ALL IMMEDIATE;

ALTER TABLE shared.branches FORCE ROW LEVEL SECURITY;
ALTER TABLE retail.stock_movements FORCE ROW LEVEL SECURITY;
ALTER TABLE retail.stock_levels FORCE ROW LEVEL SECURITY;

-- ---------------------------------------------------------------------------
-- One level a product a branch, and one an old total with no branch.
-- ---------------------------------------------------------------------------

ALTER TABLE retail.stock_movements
    DROP CONSTRAINT stock_movements_organization_id_product_id_fkey,
    DROP CONSTRAINT stock_movements_organization_id_product_id_seq_key;
ALTER TABLE retail.stock_levels
    DROP CONSTRAINT stock_levels_pkey,
    ADD CONSTRAINT stock_levels_one_per_branch
        UNIQUE NULLS NOT DISTINCT (organization_id, product_id, branch_ref),
    ADD CONSTRAINT stock_levels_tracked_in_a_branch CHECK (branch_ref IS NOT NULL OR NOT tracked);
ALTER TABLE retail.stock_movements
    ADD CONSTRAINT stock_movements_numbered_per_branch
        UNIQUE NULLS NOT DISTINCT (organization_id, product_id, branch_ref, seq),
    ADD CONSTRAINT stock_movements_level_fkey
        FOREIGN KEY (organization_id, product_id, branch_ref)
        REFERENCES retail.stock_levels (organization_id, product_id, branch_ref);

-- What changed since a time, for `GET /v1/stock?changed_since=`.
CREATE INDEX stock_levels_by_change
    ON retail.stock_levels (organization_id, updated_at);

-- ---------------------------------------------------------------------------
-- The checks, as before and within a branch.
-- ---------------------------------------------------------------------------

-- A movement is in a branch, continues that branch's last one, and for a sale,
-- return or bill is exactly its units, in the branch it was made in.
CREATE OR REPLACE FUNCTION retail.stock_movements_continue() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    level retail.stock_levels%ROWTYPE;
    prior bigint;
    units bigint;
    part  retail.restaurant_bills%ROWTYPE;
BEGIN
    IF NEW.branch_ref IS NULL THEN
        RAISE EXCEPTION 'product %: stock moves in a branch', NEW.product_id
            USING ERRCODE = 'check_violation';
    END IF;
    SELECT * INTO level FROM retail.stock_levels l
     WHERE l.organization_id = NEW.organization_id AND l.product_id = NEW.product_id
       AND l.branch_ref = NEW.branch_ref;
    IF NOT FOUND THEN
        RETURN NEW; -- the foreign key refuses it
    END IF;
    IF NOT level.tracked OR level.last_seq <> NEW.seq OR level.on_hand <> NEW.on_hand_after THEN
        RAISE EXCEPTION 'product %: a movement matches its tracked level', NEW.product_id
            USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.seq = 1 THEN
        prior := 0;
        IF NEW.kind <> 'opening_count' THEN
            RAISE EXCEPTION 'product %: stock starts with an opening count', NEW.product_id
                USING ERRCODE = 'check_violation';
        END IF;
    ELSE
        SELECT m.on_hand_after INTO prior FROM retail.stock_movements m
         WHERE m.organization_id = NEW.organization_id AND m.product_id = NEW.product_id
           AND m.branch_ref = NEW.branch_ref AND m.seq = NEW.seq - 1;
    END IF;
    IF prior IS NULL OR prior + NEW.quantity <> NEW.on_hand_after THEN
        RAISE EXCEPTION 'product %: a movement continues the one before it', NEW.product_id
            USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.kind = 'sale' THEN
        SELECT -sum(l.quantity) INTO units
          FROM retail.pos_sales s
          JOIN retail.till_sessions t ON t.organization_id = s.organization_id
                                     AND t.id = s.till_session_id
                                     AND t.branch_ref = NEW.branch_ref
          JOIN retail.sale_lines l ON l.organization_id = s.organization_id AND l.sale_id = s.id
         WHERE s.organization_id = NEW.organization_id AND s.id = NEW.sale_id
           AND s.state = 'completed' AND l.product_ref = NEW.product_id;
    ELSIF NEW.kind = 'return' THEN
        SELECT sum(r.quantity) INTO units
          FROM retail.return_lines r
          JOIN retail.sale_lines l ON l.organization_id = r.organization_id
                                  AND l.sale_id = r.sale_id AND l.line_no = r.line_no
          JOIN retail.pos_sales s ON s.organization_id = r.organization_id AND s.id = r.sale_id
          JOIN retail.till_sessions t ON t.organization_id = s.organization_id
                                     AND t.id = s.till_session_id
                                     AND t.branch_ref = NEW.branch_ref
         WHERE r.organization_id = NEW.organization_id AND r.return_id = NEW.return_id
           AND r.restock AND l.product_ref = NEW.product_id;
    ELSIF NEW.kind = 'bill' THEN
        SELECT b.* INTO part FROM retail.restaurant_bills b
          JOIN retail.till_sessions t ON t.organization_id = b.organization_id
                                     AND t.id = b.till_session_id
                                     AND t.branch_ref = NEW.branch_ref
         WHERE b.organization_id = NEW.organization_id AND b.id = NEW.bill_id;
        IF part.split_id IS NULL THEN
            SELECT -sum(l.quantity) INTO units
              FROM retail.restaurant_bill_lines l
             WHERE l.organization_id = NEW.organization_id AND l.bill_id = NEW.bill_id
               AND part.status = 'paid' AND l.product_ref = NEW.product_id;
        ELSIF part.status = 'paid'
              AND NOT EXISTS (SELECT 1 FROM retail.restaurant_bills b
                               WHERE b.organization_id = NEW.organization_id
                                 AND b.split_id = part.split_id AND b.status <> 'paid')
              AND NOT EXISTS (SELECT 1 FROM retail.stock_movements m
                                JOIN retail.restaurant_bills b
                                  ON b.organization_id = m.organization_id AND b.id = m.bill_id
                               WHERE m.organization_id = NEW.organization_id
                                 AND m.product_id = NEW.product_id
                                 AND b.split_id = part.split_id) THEN
            SELECT -sum(l.quantity) INTO units
              FROM retail.restaurant_order_live_lines(NEW.organization_id, part.order_id) l
             WHERE l.product_ref = NEW.product_id;
        END IF;
    ELSE
        units := NEW.quantity;
    END IF;
    -- A movement without its sale, return or bill falls to the table's checks.
    IF units IS DISTINCT FROM NEW.quantity THEN
        RAISE EXCEPTION 'product %: a % moves exactly its own units, in its own branch', NEW.product_id, NEW.kind
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;

-- At commit, every step a branch's level took has its movement.
CREATE OR REPLACE FUNCTION retail.stock_level_has_movement() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    moved text;
BEGIN
    SELECT m.kind INTO moved FROM retail.stock_movements m
     WHERE m.organization_id = NEW.organization_id AND m.product_id = NEW.product_id
       AND m.branch_ref IS NOT DISTINCT FROM NEW.branch_ref
       AND m.seq = NEW.last_seq AND m.on_hand_after = NEW.on_hand;
    IF moved IS NULL THEN
        RAISE EXCEPTION 'product %: stock changes only with a movement', NEW.product_id
            USING ERRCODE = 'check_violation';
    END IF;
    IF TG_OP = 'UPDATE' AND NEW.tracked AND NOT OLD.tracked AND moved <> 'opening_count' THEN
        RAISE EXCEPTION 'product %: stock starts again with an opening count', NEW.product_id
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NULL;
END
$function$;
