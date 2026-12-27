-- Restaurant modifiers (04 §8.4; V5, decided by Mwapsam 26 Dec 2026; the
-- modifier rules chosen the same day): a modifier is named, carries a price
-- change kept on the line as it was then, and is not a stock item.
--   * An organization keeps a list of modifiers (`restaurant_modifiers`): a
--     name (1 to 60 characters, unique among active ones ignoring case) and a
--     price change of zero or more, at most K100,000 a unit. Neither ever
--     changes; retiring one is final and frees its name.
--   * A line's modifiers are changed by a new record (`set_modifiers`), as
--     its quantity is. A line record carries the modifiers chosen for it
--     (`restaurant_order_line_modifiers`, at most 10, each once), each with
--     its name and price change copied from the list as it was then, and only
--     on the order's latest record, while the order is open, never on a
--     removal and never a retired modifier. A unit with its modifiers stays
--     within K1,000,000.
--   * An order's live lines price each unit as its product's price plus its
--     modifiers' changes (`restaurant_order_live_lines`, which now also gives
--     the record and that base price).
--   * A bill line keeps its product's price (`base_price_minor`) and freezes
--     its modifiers (`restaurant_bill_line_modifiers`); its unit price is the
--     base price plus their changes, checked at commit, so no modifier joins
--     a bill line later.
-- Tested by crates/infra/db/tests/restaurant_modifier_tables.rs and
-- crates/domains/retail/tests/restaurant_modifiers.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

CREATE TABLE retail.restaurant_modifiers (
    id                 uuid NOT NULL,
    organization_id    uuid NOT NULL,
    name               text NOT NULL CHECK (char_length(name) BETWEEN 1 AND 60 AND name = btrim(name)),
    price_change_minor bigint NOT NULL CHECK (price_change_minor BETWEEN 0 AND 10000000),
    currency           char(3) NOT NULL CHECK (currency = 'ZMW'),
    status             text NOT NULL CHECK (status IN ('active', 'retired')),
    created_by_user_id uuid NOT NULL,
    created_at         timestamptz NOT NULL,
    retired_by_user_id uuid,
    retired_at         timestamptz,
    version            integer NOT NULL CHECK (version > 0),
    PRIMARY KEY (organization_id, id),
    CHECK ((status = 'retired') = (retired_at IS NOT NULL AND retired_by_user_id IS NOT NULL)),
    CHECK (status = 'retired' OR (retired_at IS NULL AND retired_by_user_id IS NULL))
);

-- An active modifier's name is used once, ignoring case.
CREATE UNIQUE INDEX restaurant_modifiers_active_name
    ON retail.restaurant_modifiers (organization_id, lower(name))
    WHERE status = 'active';
CREATE INDEX restaurant_modifiers_by_name
    ON retail.restaurant_modifiers (organization_id, lower(name), id);

ALTER TABLE retail.restaurant_modifiers ENABLE ROW LEVEL SECURITY;
ALTER TABLE retail.restaurant_modifiers FORCE ROW LEVEL SECURITY;

-- A modifier is added and retired: never deleted, its name and price
-- change never edited.
GRANT SELECT, INSERT ON retail.restaurant_modifiers TO retail_producer;
GRANT UPDATE (status, retired_by_user_id, retired_at, version)
    ON retail.restaurant_modifiers TO retail_producer;

CREATE POLICY own_organization ON retail.restaurant_modifiers TO retail_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);

-- Retiring is final, and every change moves the version by one.
CREATE FUNCTION retail.restaurant_modifiers_retired_is_final() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
BEGIN
    IF OLD.status = 'retired' THEN
        RAISE EXCEPTION 'a retired modifier never changes'
            USING ERRCODE = 'integrity_constraint_violation';
    END IF;
    IF NEW.version <> OLD.version + 1 THEN
        RAISE EXCEPTION 'a modifier change moves its version by one'
            USING ERRCODE = 'integrity_constraint_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION retail.restaurant_modifiers_retired_is_final() FROM PUBLIC;

CREATE TRIGGER retired_is_final BEFORE UPDATE ON retail.restaurant_modifiers
    FOR EACH ROW EXECUTE FUNCTION retail.restaurant_modifiers_retired_is_final();

CREATE TABLE retail.restaurant_order_line_modifiers (
    organization_id    uuid NOT NULL,
    order_id           uuid NOT NULL,
    seq                integer NOT NULL,
    position           smallint NOT NULL CHECK (position BETWEEN 1 AND 10),
    modifier_ref       uuid NOT NULL,
    modifier_name      text NOT NULL CHECK (char_length(modifier_name) BETWEEN 1 AND 60),
    price_change_minor bigint NOT NULL CHECK (price_change_minor BETWEEN 0 AND 10000000),
    PRIMARY KEY (organization_id, order_id, seq, position),
    UNIQUE (organization_id, order_id, seq, modifier_ref),
    FOREIGN KEY (organization_id, order_id, seq)
        REFERENCES retail.restaurant_order_lines (organization_id, order_id, seq),
    FOREIGN KEY (organization_id, modifier_ref)
        REFERENCES retail.restaurant_modifiers (organization_id, id)
);

ALTER TABLE retail.restaurant_order_line_modifiers ENABLE ROW LEVEL SECURITY;
ALTER TABLE retail.restaurant_order_line_modifiers FORCE ROW LEVEL SECURITY;

-- Records are only ever added.
GRANT SELECT, INSERT ON retail.restaurant_order_line_modifiers TO retail_producer;

CREATE POLICY own_organization ON retail.restaurant_order_line_modifiers TO retail_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);

-- A modifier goes on the open order's latest record, not a removal, as the
-- list has it and only while it is active, and the unit stays within
-- K1,000,000.
CREATE FUNCTION retail.restaurant_order_line_modifiers_fit() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    record   retail.restaurant_order_lines%ROWTYPE;
    latest   integer;
    modifier retail.restaurant_modifiers%ROWTYPE;
    order_status text;
    changes  numeric;
BEGIN
    SELECT o.status INTO order_status FROM retail.restaurant_orders o
     WHERE o.organization_id = NEW.organization_id AND o.id = NEW.order_id;
    SELECT * INTO record FROM retail.restaurant_order_lines l
     WHERE l.organization_id = NEW.organization_id AND l.order_id = NEW.order_id
       AND l.seq = NEW.seq;
    SELECT max(l.seq) INTO latest FROM retail.restaurant_order_lines l
     WHERE l.organization_id = NEW.organization_id AND l.order_id = NEW.order_id;
    IF order_status IS DISTINCT FROM 'open' OR record.seq IS NULL
       OR record.seq <> latest OR record.action = 'remove' THEN
        RAISE EXCEPTION 'a modifier goes on the open order''s latest live record'
            USING ERRCODE = 'integrity_constraint_violation';
    END IF;
    SELECT * INTO modifier FROM retail.restaurant_modifiers m
     WHERE m.organization_id = NEW.organization_id AND m.id = NEW.modifier_ref;
    IF modifier.status IS DISTINCT FROM 'active' OR modifier.name <> NEW.modifier_name
       OR modifier.price_change_minor <> NEW.price_change_minor THEN
        RAISE EXCEPTION 'a modifier is copied from the list while it is active'
            USING ERRCODE = 'integrity_constraint_violation';
    END IF;
    SELECT coalesce(sum(m.price_change_minor), 0) INTO changes
      FROM retail.restaurant_order_line_modifiers m
     WHERE m.organization_id = NEW.organization_id AND m.order_id = NEW.order_id
       AND m.seq = NEW.seq;
    IF record.unit_price_minor + changes + NEW.price_change_minor > 100000000 THEN
        RAISE EXCEPTION 'a unit with its modifiers stays within K1,000,000'
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION retail.restaurant_order_line_modifiers_fit() FROM PUBLIC;

CREATE TRIGGER modifier_fits BEFORE INSERT ON retail.restaurant_order_line_modifiers
    FOR EACH ROW EXECUTE FUNCTION retail.restaurant_order_line_modifiers_fit();

-- A line's modifiers are changed by a new record of the line, as its
-- quantity is (R3): action `set_modifiers`, carrying the line's quantity.
ALTER TABLE retail.restaurant_order_lines
    DROP CONSTRAINT restaurant_order_lines_action_check,
    ADD CONSTRAINT restaurant_order_lines_action_check
        CHECK (action IN ('add', 'set_quantity', 'set_modifiers', 'remove'));

-- An order's live lines, each unit priced with its record's modifiers. The
-- columns change, so the function is dropped and created again; the checks
-- that call it name their columns.
DROP FUNCTION retail.restaurant_order_live_lines(uuid, uuid);
CREATE FUNCTION retail.restaurant_order_live_lines(organization uuid, order_ref uuid)
    RETURNS TABLE (line_no smallint, product_ref uuid, product_name text,
                   unit_price_minor bigint, quantity integer, seq integer,
                   base_price_minor bigint)
    LANGUAGE sql STABLE
    SET search_path = pg_catalog
AS $function$
    SELECT x.line_no, x.product_ref, x.product_name,
           x.unit_price_minor + coalesce((SELECT sum(m.price_change_minor)
                                            FROM retail.restaurant_order_line_modifiers m
                                           WHERE m.organization_id = organization
                                             AND m.order_id = order_ref
                                             AND m.seq = x.seq), 0)::bigint,
           x.quantity, x.seq, x.unit_price_minor
      FROM (SELECT DISTINCT ON (l.line_no) l.line_no, l.product_ref, l.product_name,
                   l.unit_price_minor, l.quantity, l.action, l.seq
              FROM retail.restaurant_order_lines l
             WHERE l.organization_id = organization AND l.order_id = order_ref
             ORDER BY l.line_no, l.seq DESC) x
     WHERE x.action <> 'remove'
$function$;
REVOKE ALL ON FUNCTION retail.restaurant_order_live_lines(uuid, uuid) FROM PUBLIC;
-- The checks run as the writer, so retail's producer may call it.
GRANT EXECUTE ON FUNCTION retail.restaurant_order_live_lines(uuid, uuid) TO retail_producer;

-- A bill line keeps its product's price. Every bill line so far has no
-- modifier, so its base price is its unit price.
ALTER TABLE retail.restaurant_bill_lines ADD COLUMN base_price_minor bigint;
UPDATE retail.restaurant_bill_lines SET base_price_minor = unit_price_minor;
ALTER TABLE retail.restaurant_bill_lines
    ALTER COLUMN base_price_minor SET NOT NULL,
    ADD CONSTRAINT restaurant_bill_lines_base_price
        CHECK (base_price_minor BETWEEN 1 AND unit_price_minor);

CREATE TABLE retail.restaurant_bill_line_modifiers (
    organization_id    uuid NOT NULL,
    bill_id            uuid NOT NULL,
    line_no            smallint NOT NULL,
    position           smallint NOT NULL CHECK (position BETWEEN 1 AND 10),
    modifier_ref       uuid NOT NULL,
    modifier_name      text NOT NULL CHECK (char_length(modifier_name) BETWEEN 1 AND 60),
    price_change_minor bigint NOT NULL CHECK (price_change_minor BETWEEN 0 AND 10000000),
    PRIMARY KEY (organization_id, bill_id, line_no, position),
    UNIQUE (organization_id, bill_id, line_no, modifier_ref),
    FOREIGN KEY (organization_id, bill_id, line_no)
        REFERENCES retail.restaurant_bill_lines (organization_id, bill_id, line_no),
    FOREIGN KEY (organization_id, modifier_ref)
        REFERENCES retail.restaurant_modifiers (organization_id, id)
);

ALTER TABLE retail.restaurant_bill_line_modifiers ENABLE ROW LEVEL SECURITY;
ALTER TABLE retail.restaurant_bill_line_modifiers FORCE ROW LEVEL SECURITY;

-- Frozen with the bill: only ever added.
GRANT SELECT, INSERT ON retail.restaurant_bill_line_modifiers TO retail_producer;

CREATE POLICY own_organization ON retail.restaurant_bill_line_modifiers TO retail_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);

-- At commit, a bill line's unit price is its base price plus its modifiers'
-- changes.
CREATE FUNCTION retail.restaurant_bill_line_priced_with_modifiers() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    line    retail.restaurant_bill_lines%ROWTYPE;
    changes numeric;
BEGIN
    SELECT * INTO line FROM retail.restaurant_bill_lines l
     WHERE l.organization_id = NEW.organization_id AND l.bill_id = NEW.bill_id
       AND l.line_no = NEW.line_no;
    IF line.line_no IS NULL THEN
        RETURN NULL; -- the foreign key refuses it
    END IF;
    SELECT coalesce(sum(m.price_change_minor), 0) INTO changes
      FROM retail.restaurant_bill_line_modifiers m
     WHERE m.organization_id = NEW.organization_id AND m.bill_id = NEW.bill_id
       AND m.line_no = NEW.line_no;
    IF line.unit_price_minor <> line.base_price_minor + changes THEN
        RAISE EXCEPTION 'bill %, line %: the unit price is the base price plus its modifiers',
            NEW.bill_id, NEW.line_no USING ERRCODE = 'check_violation';
    END IF;
    RETURN NULL;
END
$function$;
REVOKE ALL ON FUNCTION retail.restaurant_bill_line_priced_with_modifiers() FROM PUBLIC;

CREATE CONSTRAINT TRIGGER priced_with_modifiers
    AFTER INSERT ON retail.restaurant_bill_lines
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW EXECUTE FUNCTION retail.restaurant_bill_line_priced_with_modifiers();
CREATE CONSTRAINT TRIGGER priced_with_modifiers
    AFTER INSERT ON retail.restaurant_bill_line_modifiers
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW EXECUTE FUNCTION retail.restaurant_bill_line_priced_with_modifiers();
