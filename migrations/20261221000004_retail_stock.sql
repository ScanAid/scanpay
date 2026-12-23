-- retail's stock (04 §8.4; POS-13; V4b; decided by Mwapsam 21 Dec 2026).
--
-- Stock is tracked product by product, off until an opening count. Every
-- change is a permanent movement: opening count, received, adjustment, sale
-- or return. `stock_levels` holds the running total, and the triggers below
-- keep it exactly what the movements add up to: each movement continues the
-- one before it, and a level never changes without one.
--
-- A level may go below zero: a wrong count never stops a sale. Whole units
-- only (V3 is Open), one level an organization until branches (U6), and no
-- cost, supplier or reorder level. A sale's movement is written in the
-- transaction that completes it; a return's, only for the lines its
-- recorder says go back on the shelf (`return_lines.restock`).
--
-- Proposed here: at most 1,000,000 units a movement.
--
-- Tested by crates/infra/db/tests/stock_tables.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

-- Returns recorded before stock existed put nothing back.
ALTER TABLE retail.return_lines ADD COLUMN restock boolean NOT NULL DEFAULT false;

-- ---------------------------------------------------------------------------
-- stock_levels: one row a product once it has been tracked. Turning tracking
-- off keeps the row and its movements; turning it on again takes a new
-- opening count.
-- ---------------------------------------------------------------------------

CREATE TABLE retail.stock_levels (
    organization_id uuid NOT NULL,
    product_id      uuid NOT NULL,
    tracked         boolean NOT NULL,
    on_hand         bigint NOT NULL,
    last_seq        bigint NOT NULL CHECK (last_seq > 0),
    updated_at      timestamptz NOT NULL,
    PRIMARY KEY (organization_id, product_id),
    FOREIGN KEY (product_id, organization_id) REFERENCES retail.products (id, organization_id)
);

-- ---------------------------------------------------------------------------
-- stock_movements: append-only, numbered per product from 1. `quantity` is
-- what the movement changed (an opening count's is the count less what was
-- on hand); `on_hand_after` is the level once it applied.
-- ---------------------------------------------------------------------------

CREATE TABLE retail.stock_movements (
    id                  uuid PRIMARY KEY,
    organization_id     uuid NOT NULL,
    product_id          uuid NOT NULL,
    seq                 bigint NOT NULL,
    kind                text NOT NULL
                        CHECK (kind IN ('opening_count', 'received', 'adjustment', 'sale', 'return')),
    quantity            bigint NOT NULL,
    on_hand_after       bigint NOT NULL,
    sale_id             uuid,
    return_id           uuid,
    reason              text CHECK (char_length(reason) BETWEEN 1 AND 200 AND reason = btrim(reason)),
    recorded_by_user_id uuid NOT NULL,
    recorded_at         timestamptz NOT NULL,
    UNIQUE (organization_id, product_id, seq),
    FOREIGN KEY (organization_id, product_id)
        REFERENCES retail.stock_levels (organization_id, product_id),
    FOREIGN KEY (organization_id, sale_id) REFERENCES retail.pos_sales (organization_id, id),
    FOREIGN KEY (return_id, organization_id) REFERENCES retail.returns (id, organization_id),
    CHECK ((kind = 'sale') = (sale_id IS NOT NULL)),
    CHECK ((kind = 'return') = (return_id IS NOT NULL)),
    CHECK (kind <> 'adjustment' OR reason IS NOT NULL),
    CHECK (reason IS NULL OR kind IN ('adjustment', 'received')),
    CHECK (CASE kind
               WHEN 'opening_count' THEN on_hand_after BETWEEN 0 AND 1000000
               WHEN 'received'      THEN quantity BETWEEN 1 AND 1000000
               WHEN 'adjustment'    THEN quantity <> 0 AND quantity BETWEEN -1000000 AND 1000000
               WHEN 'sale'          THEN quantity < 0
               ELSE quantity > 0
           END)
);

-- A sale or return moves a product once.
CREATE UNIQUE INDEX stock_movements_once_per_sale
    ON retail.stock_movements (organization_id, sale_id, product_id) WHERE sale_id IS NOT NULL;
CREATE UNIQUE INDEX stock_movements_once_per_return
    ON retail.stock_movements (organization_id, return_id, product_id) WHERE return_id IS NOT NULL;

-- A level takes one movement at a time. Its row is locked by the update, so
-- movements of one product run one after the other.
CREATE FUNCTION retail.stock_levels_step() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
BEGIN
    IF NEW.last_seq = OLD.last_seq THEN
        IF NEW.on_hand <> OLD.on_hand OR (NEW.tracked AND NOT OLD.tracked) THEN
            RAISE EXCEPTION 'product %: stock changes only with a movement', NEW.product_id
                USING ERRCODE = 'check_violation';
        END IF;
    ELSIF NEW.last_seq <> OLD.last_seq + 1 THEN
        RAISE EXCEPTION 'product %: stock moves one step at a time', NEW.product_id
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION retail.stock_levels_step() FROM PUBLIC;

CREATE TRIGGER step BEFORE UPDATE ON retail.stock_levels
    FOR EACH ROW EXECUTE FUNCTION retail.stock_levels_step();

-- A movement is written after its level: it matches the level as it now is,
-- continues the movement before it, and, for a sale or return, is exactly
-- what was sold or put back on the shelf.
CREATE FUNCTION retail.stock_movements_continue() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    level retail.stock_levels%ROWTYPE;
    prior bigint;
    units bigint;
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
    ELSE
        units := NEW.quantity;
    END IF;
    -- A movement without its sale or return falls to the table's checks.
    IF units IS DISTINCT FROM NEW.quantity THEN
        RAISE EXCEPTION 'product %: a % moves exactly its own units', NEW.product_id, NEW.kind
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION retail.stock_movements_continue() FROM PUBLIC;

CREATE TRIGGER continues BEFORE INSERT ON retail.stock_movements
    FOR EACH ROW EXECUTE FUNCTION retail.stock_movements_continue();

-- At commit, every step a level took has its movement, and tracking that
-- was switched on has its count.
CREATE FUNCTION retail.stock_level_has_movement() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    moved text;
BEGIN
    SELECT m.kind INTO moved FROM retail.stock_movements m
     WHERE m.organization_id = NEW.organization_id AND m.product_id = NEW.product_id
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
REVOKE ALL ON FUNCTION retail.stock_level_has_movement() FROM PUBLIC;

CREATE CONSTRAINT TRIGGER has_movement AFTER INSERT OR UPDATE ON retail.stock_levels
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW EXECUTE FUNCTION retail.stock_level_has_movement();

-- ---------------------------------------------------------------------------
-- Isolation and grants.
-- ---------------------------------------------------------------------------

ALTER TABLE retail.stock_levels ENABLE ROW LEVEL SECURITY;
ALTER TABLE retail.stock_levels FORCE ROW LEVEL SECURITY;
ALTER TABLE retail.stock_movements ENABLE ROW LEVEL SECURITY;
ALTER TABLE retail.stock_movements FORCE ROW LEVEL SECURITY;

GRANT SELECT, INSERT ON retail.stock_levels TO retail_producer;
GRANT UPDATE (tracked, on_hand, last_seq, updated_at) ON retail.stock_levels TO retail_producer;
GRANT SELECT, INSERT ON retail.stock_movements TO retail_producer;

CREATE POLICY own_organization ON retail.stock_levels TO retail_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);
CREATE POLICY own_organization ON retail.stock_movements TO retail_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);
