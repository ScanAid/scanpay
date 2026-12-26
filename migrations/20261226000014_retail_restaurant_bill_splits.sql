-- Restaurant split bills (04 §8.4; V5, decided by Mwapsam 26 Dec 2026; the
-- split rules chosen the same day): a split makes one bill per part, at
-- billing, each its own bill with its own receipt, tenders and tax.
--   * The parts share a `split_id`, with `split_kind` (`lines` or `equal`),
--     `part_no` and `part_count` (2 to 20). A whole bill has none of them.
--   * By lines: each live order line goes whole to exactly one part, so the
--     parts' lines are the order's live lines, once each.
--   * Into equal parts: the parts have no lines of their own; every part but
--     the last is the order's total divided by the parts, rounded down, and
--     the last takes the remainder.
--   * A split's parts add up to the order, and an order never holds a whole
--     bill and a split (or two splits) at once.
--   * The parts are voided together, and only while no part holds a tender;
--     the order is then open again. No re-split once any part has a tender.
--   * The order closes when every part is paid. Its tracked products leave
--     stock then, once, for the order's live units (an equal part has no
--     lines), on the `bill` movement of the part paid last.
-- Whole bills are unchanged. Tested by
-- crates/infra/db/tests/restaurant_bill_split_tables.rs and
-- crates/domains/retail/tests/restaurant_bill_splits.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

ALTER TABLE retail.restaurant_bills
    ADD COLUMN split_id   uuid,
    ADD COLUMN split_kind text CHECK (split_kind IN ('lines', 'equal')),
    ADD COLUMN part_no    smallint,
    ADD COLUMN part_count smallint CHECK (part_count BETWEEN 2 AND 20),
    ADD CONSTRAINT restaurant_bills_split_shape CHECK (
        (split_id IS NULL AND split_kind IS NULL AND part_no IS NULL AND part_count IS NULL)
        OR (split_id IS NOT NULL AND split_kind IS NOT NULL AND part_count IS NOT NULL
            AND part_no BETWEEN 1 AND part_count));

-- One live whole bill an order, and one live part of each number; the check
-- at commit below keeps a whole bill and a split apart.
DROP INDEX retail.restaurant_bills_one_live_per_order;
CREATE UNIQUE INDEX restaurant_bills_one_live_whole_per_order
    ON retail.restaurant_bills (organization_id, order_id)
    WHERE status <> 'voided' AND split_id IS NULL;
CREATE UNIQUE INDEX restaurant_bills_one_live_part_per_number
    ON retail.restaurant_bills (organization_id, order_id, part_no)
    WHERE status <> 'voided' AND split_id IS NOT NULL;

-- The order's live lines: the latest record of each line, not removed.
CREATE FUNCTION retail.restaurant_order_live_lines(organization uuid, order_ref uuid)
    RETURNS TABLE (line_no smallint, product_ref uuid, product_name text,
                   unit_price_minor bigint, quantity integer)
    LANGUAGE sql STABLE
    SET search_path = pg_catalog
AS $function$
    SELECT x.line_no, x.product_ref, x.product_name, x.unit_price_minor, x.quantity
      FROM (SELECT DISTINCT ON (l.line_no) l.line_no, l.product_ref, l.product_name,
                   l.unit_price_minor, l.quantity, l.action
              FROM retail.restaurant_order_lines l
             WHERE l.organization_id = organization AND l.order_id = order_ref
             ORDER BY l.line_no, l.seq DESC) x
     WHERE x.action <> 'remove'
$function$;
REVOKE ALL ON FUNCTION retail.restaurant_order_live_lines(uuid, uuid) FROM PUBLIC;
-- The checks below run as the writer, so retail's producer may call it.
GRANT EXECUTE ON FUNCTION retail.restaurant_order_live_lines(uuid, uuid) TO retail_producer;

-- An equal part has no lines; every other bill's lines add up to its total.
CREATE OR REPLACE FUNCTION retail.restaurant_bill_lines_match_total() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    bill  uuid;
    total bigint;
    kind  text;
    lines numeric;
BEGIN
    -- Only the branch taken reads its field, so each table names its own.
    IF TG_TABLE_NAME = 'restaurant_bills' THEN
        bill := NEW.id;
    ELSE
        bill := NEW.bill_id;
    END IF;
    SELECT b.total_minor, b.split_kind INTO total, kind FROM retail.restaurant_bills b
     WHERE b.organization_id = NEW.organization_id AND b.id = bill;
    SELECT sum(l.line_total_minor) INTO lines FROM retail.restaurant_bill_lines l
     WHERE l.organization_id = NEW.organization_id AND l.bill_id = bill;
    IF kind = 'equal' THEN
        IF lines IS NOT NULL THEN
            RAISE EXCEPTION 'bill %: an equal part has no lines of its own', bill
                USING ERRCODE = 'check_violation';
        END IF;
    ELSIF lines IS DISTINCT FROM total THEN
        RAISE EXCEPTION 'bill %: its lines add up to its total', bill
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NULL;
END
$function$;

-- At commit, an order's live bills are one whole bill or the parts of one
-- split, and a split is all its parts, adding up to the order, shaped by its
-- kind; a split's parts are all live or all voided.
CREATE FUNCTION retail.restaurant_bills_split_is_whole() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    billings    bigint;
    live        bigint;
    voided      bigint;
    counts      bigint;
    kinds       bigint;
    numbers     bigint;
    parts_total numeric;
    order_total numeric;
    order_lines bigint;
    placed      bigint;
    matched     bigint;
    base        bigint;
    misfit      bigint;
BEGIN
    SELECT count(DISTINCT coalesce(b.split_id, b.id)) INTO billings
      FROM retail.restaurant_bills b
     WHERE b.organization_id = NEW.organization_id AND b.order_id = NEW.order_id
       AND b.status <> 'voided';
    IF billings > 1 THEN
        RAISE EXCEPTION 'order %: one whole bill or one split at a time', NEW.order_id
            USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.split_id IS NULL THEN
        RETURN NULL;
    END IF;

    SELECT count(*) FILTER (WHERE b.status <> 'voided'),
           count(*) FILTER (WHERE b.status = 'voided'),
           count(DISTINCT b.part_count), count(DISTINCT b.split_kind),
           count(DISTINCT b.part_no),
           sum(b.total_minor)
      INTO live, voided, counts, kinds, numbers, parts_total
      FROM retail.restaurant_bills b
     WHERE b.organization_id = NEW.organization_id AND b.split_id = NEW.split_id
       AND b.order_id = NEW.order_id;
    IF live > 0 AND voided > 0 THEN
        RAISE EXCEPTION 'split %: its parts are voided together', NEW.split_id
            USING ERRCODE = 'check_violation';
    END IF;
    IF live = 0 THEN
        RETURN NULL;
    END IF;
    IF counts <> 1 OR kinds <> 1 OR live <> NEW.part_count OR numbers <> NEW.part_count
       OR EXISTS (SELECT 1 FROM retail.restaurant_bills b
                   WHERE b.organization_id = NEW.organization_id
                     AND b.split_id = NEW.split_id AND b.order_id <> NEW.order_id) THEN
        RAISE EXCEPTION 'split %: it has all its parts, numbered once each', NEW.split_id
            USING ERRCODE = 'check_violation';
    END IF;

    SELECT sum(l.unit_price_minor * l.quantity), count(*) INTO order_total, order_lines
      FROM retail.restaurant_order_live_lines(NEW.organization_id, NEW.order_id) l;
    IF parts_total IS DISTINCT FROM order_total THEN
        RAISE EXCEPTION 'split %: its parts add up to the order', NEW.split_id
            USING ERRCODE = 'check_violation';
    END IF;

    IF NEW.split_kind = 'equal' THEN
        base := order_total::bigint / NEW.part_count;
        SELECT count(*) INTO misfit FROM retail.restaurant_bills b
         WHERE b.organization_id = NEW.organization_id AND b.split_id = NEW.split_id
           AND b.part_no < b.part_count AND b.total_minor <> base;
        IF misfit > 0 THEN
            RAISE EXCEPTION 'split %: every part but the last is the total divided by the parts, rounded down',
                NEW.split_id USING ERRCODE = 'check_violation';
        END IF;
    ELSE
        SELECT count(*) INTO placed FROM retail.restaurant_bill_lines bl
          JOIN retail.restaurant_bills b ON b.organization_id = bl.organization_id
                                        AND b.id = bl.bill_id
         WHERE b.organization_id = NEW.organization_id AND b.split_id = NEW.split_id;
        SELECT count(*) INTO matched FROM retail.restaurant_bill_lines bl
          JOIN retail.restaurant_bills b ON b.organization_id = bl.organization_id
                                        AND b.id = bl.bill_id
          JOIN retail.restaurant_order_live_lines(NEW.organization_id, NEW.order_id) o
            ON o.line_no = bl.line_no AND o.product_ref = bl.product_ref
           AND o.unit_price_minor = bl.unit_price_minor AND o.quantity = bl.quantity
         WHERE b.organization_id = NEW.organization_id AND b.split_id = NEW.split_id;
        IF placed <> order_lines OR matched <> order_lines THEN
            RAISE EXCEPTION 'split %: each live line of the order is whole in one part',
                NEW.split_id USING ERRCODE = 'check_violation';
        END IF;
    END IF;
    RETURN NULL;
END
$function$;
REVOKE ALL ON FUNCTION retail.restaurant_bills_split_is_whole() FROM PUBLIC;

CREATE CONSTRAINT TRIGGER split_is_whole AFTER INSERT OR UPDATE ON retail.restaurant_bills
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW EXECUTE FUNCTION retail.restaurant_bills_split_is_whole();
-- Voiding a part needs no tender on any part of its split; otherwise as
-- before.
CREATE OR REPLACE FUNCTION retail.restaurant_bills_transition() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    applied numeric;
    held    bigint;
BEGIN
    IF OLD.status <> 'open' THEN
        RAISE EXCEPTION 'bill % is %', OLD.id, OLD.status USING ERRCODE = 'check_violation';
    END IF;
    SELECT coalesce(sum(t.amount_minor), 0), count(*) INTO applied, held
      FROM retail.restaurant_bill_tenders t
     WHERE t.organization_id = OLD.organization_id AND t.bill_id = OLD.id;
    IF NEW.status = 'paid' THEN
        IF applied <> OLD.total_minor THEN
            RAISE EXCEPTION 'bill %: its tenders must cover it exactly', OLD.id
                USING ERRCODE = 'check_violation';
        END IF;
    ELSIF NEW.status = 'voided' THEN
        IF OLD.split_id IS NOT NULL THEN
            SELECT count(*) INTO held
              FROM retail.restaurant_bill_tenders t
              JOIN retail.restaurant_bills b ON b.organization_id = t.organization_id
                                            AND b.id = t.bill_id
             WHERE b.organization_id = OLD.organization_id AND b.split_id = OLD.split_id;
        END IF;
        IF held <> 0 THEN
            RAISE EXCEPTION 'bill %: a bill with a tender, or a part of a split with one, can''t be voided',
                OLD.id USING ERRCODE = 'check_violation';
        END IF;
    ELSE
        RAISE EXCEPTION 'a bill cannot move from % to %', OLD.status, NEW.status
            USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.version <> OLD.version + 1 THEN
        RAISE EXCEPTION 'a bill change moves its version by one' USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;

-- An order is billed with its open bill or parts, reopens with none live,
-- and closes when every live bill or part is paid.
CREATE OR REPLACE FUNCTION retail.restaurant_orders_transition() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    live      bigint;
    open_ones bigint;
    paid_ones bigint;
BEGIN
    SELECT count(*), count(*) FILTER (WHERE b.status = 'open'),
           count(*) FILTER (WHERE b.status = 'paid')
      INTO live, open_ones, paid_ones
      FROM retail.restaurant_bills b
     WHERE b.organization_id = OLD.organization_id AND b.order_id = OLD.id
       AND b.status <> 'voided';
    IF OLD.status = NEW.status THEN
        RAISE EXCEPTION 'order %: a change moves its status', OLD.id
            USING ERRCODE = 'check_violation';
    ELSIF OLD.status = 'open' AND NEW.status = 'billed' THEN
        IF live = 0 OR open_ones <> live THEN
            RAISE EXCEPTION 'order %: billed needs its open bill', OLD.id
                USING ERRCODE = 'check_violation';
        END IF;
    ELSIF OLD.status = 'billed' AND NEW.status = 'open' THEN
        IF live <> 0 THEN
            RAISE EXCEPTION 'order %: it reopens only when its bill is voided', OLD.id
                USING ERRCODE = 'check_violation';
        END IF;
    ELSIF OLD.status = 'billed' AND NEW.status = 'closed' THEN
        IF live = 0 OR paid_ones <> live THEN
            RAISE EXCEPTION 'order %: it closes only when its bill, or every part, is paid', OLD.id
                USING ERRCODE = 'check_violation';
        END IF;
    ELSIF NOT (OLD.status = 'open' AND NEW.status = 'cancelled') THEN
        RAISE EXCEPTION 'an order cannot move from % to %', OLD.status, NEW.status
            USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.version <> OLD.version + 1 THEN
        RAISE EXCEPTION 'an order change moves its version by one'
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;

-- As before, and a split's `bill` movement, on a part, is the order's live
-- units once every part is paid.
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
    SELECT * INTO level FROM retail.stock_levels l
     WHERE l.organization_id = NEW.organization_id AND l.product_id = NEW.product_id;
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
           AND m.seq = NEW.seq - 1;
    END IF;
    IF prior IS NULL OR prior + NEW.quantity <> NEW.on_hand_after THEN
        RAISE EXCEPTION 'product %: a movement continues the one before it', NEW.product_id
            USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.kind = 'sale' THEN
        SELECT -sum(l.quantity) INTO units
          FROM retail.pos_sales s
          JOIN retail.sale_lines l ON l.organization_id = s.organization_id AND l.sale_id = s.id
         WHERE s.organization_id = NEW.organization_id AND s.id = NEW.sale_id
           AND s.state = 'completed' AND l.product_ref = NEW.product_id;
    ELSIF NEW.kind = 'return' THEN
        SELECT sum(r.quantity) INTO units
          FROM retail.return_lines r
          JOIN retail.sale_lines l ON l.organization_id = r.organization_id
                                  AND l.sale_id = r.sale_id AND l.line_no = r.line_no
         WHERE r.organization_id = NEW.organization_id AND r.return_id = NEW.return_id
           AND r.restock AND l.product_ref = NEW.product_id;
    ELSIF NEW.kind = 'bill' THEN
        SELECT * INTO part FROM retail.restaurant_bills b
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
        RAISE EXCEPTION 'product %: a % moves exactly its own units', NEW.product_id, NEW.kind
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;
