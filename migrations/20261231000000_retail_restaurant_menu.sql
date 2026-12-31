-- The Restaurant menu (04 §8.4; V33 decided 31 Dec 2026; the design approved by
-- Mwapsam the same day: docs/decisions/2026-12-31-restaurant-menu-guest-
-- ordering-migration-design.md, M1). A dish is still a product, with its name,
-- price and stock there; `retail.products` is not changed. Beside it:
--   * Menu groups (`restaurant_menu_groups`): a name (1 to 40, unique among
--     active ones ignoring case) and a position; retired is final. A retired
--     group's dishes show under "Other", as do dishes in no group.
--   * What the menu adds to a product (`restaurant_menu_items`): its group,
--     who makes it (`kitchen` or `bar`) and its position. A product without a
--     row is in no group and made in the kitchen, so today's menus work as is.
--   * Questions a waiter must ask (`restaurant_choices`), each with 1 to 20
--     active options (`restaurant_choice_options`, a price change of zero or
--     more), typed once and used on many dishes. Up to 5 a dish
--     (`restaurant_menu_item_choices`).
--   * Off today (`restaurant_menu_absences`): one branch, one dish, one day in
--     Lusaka, or until someone puts it back.
--   * The answers on an order line record (`restaurant_order_line_choices`),
--     copied from the menu as it was then. At commit, an added line answers
--     every active question of its dish once; a record that changes only the
--     quantity or the modifiers keeps the answers, even ones the menu no
--     longer offers; `set_choices` changes them. A bill line freezes them
--     (`restaurant_bill_line_choices`), and prices a unit as its dish plus its
--     modifiers plus its answers.
--   * Each new kitchen ticket line says who makes it (`station`), and later
--     changes to a line go where it was first sent. Lines from before this
--     migration have none and read as the kitchen's.
-- Tested by crates/infra/db/tests/restaurant_menu_tables.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

-- ---------------------------------------------------------------------------
-- The menu.
-- ---------------------------------------------------------------------------

CREATE TABLE retail.restaurant_menu_groups (
    id                 uuid NOT NULL,
    organization_id    uuid NOT NULL,
    name               text NOT NULL CHECK (char_length(name) BETWEEN 1 AND 40 AND name = btrim(name)),
    position           integer NOT NULL CHECK (position BETWEEN 1 AND 1000),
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
CREATE UNIQUE INDEX restaurant_menu_groups_active_name
    ON retail.restaurant_menu_groups (organization_id, lower(name))
    WHERE status = 'active';

ALTER TABLE retail.restaurant_menu_groups ENABLE ROW LEVEL SECURITY;
ALTER TABLE retail.restaurant_menu_groups FORCE ROW LEVEL SECURITY;
CREATE POLICY own_organization ON retail.restaurant_menu_groups TO retail_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);

-- Renamed, moved and retired; never deleted.
GRANT SELECT, INSERT ON retail.restaurant_menu_groups TO retail_producer;
GRANT UPDATE (name, position, status, retired_by_user_id, retired_at, version)
    ON retail.restaurant_menu_groups TO retail_producer;

-- Groups, questions and options: retired is final, and every change moves the
-- version by one.
CREATE FUNCTION retail.restaurant_menu_retired_is_final() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
BEGIN
    IF OLD.status = 'retired' THEN
        RAISE EXCEPTION 'retired is final'
            USING ERRCODE = 'integrity_constraint_violation';
    END IF;
    IF NEW.version <> OLD.version + 1 THEN
        RAISE EXCEPTION 'a change moves its version by one'
            USING ERRCODE = 'integrity_constraint_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION retail.restaurant_menu_retired_is_final() FROM PUBLIC;

CREATE TRIGGER retired_is_final BEFORE UPDATE ON retail.restaurant_menu_groups
    FOR EACH ROW EXECUTE FUNCTION retail.restaurant_menu_retired_is_final();

CREATE TABLE retail.restaurant_menu_items (
    organization_id    uuid NOT NULL,
    product_ref        uuid NOT NULL,
    group_id           uuid,
    station            text NOT NULL CHECK (station IN ('kitchen', 'bar')),
    position           integer NOT NULL CHECK (position BETWEEN 1 AND 100000),
    updated_by_user_id uuid NOT NULL,
    updated_at         timestamptz NOT NULL,
    version            integer NOT NULL CHECK (version > 0),
    PRIMARY KEY (organization_id, product_ref),
    FOREIGN KEY (product_ref, organization_id) REFERENCES retail.products (id, organization_id),
    FOREIGN KEY (organization_id, group_id)
        REFERENCES retail.restaurant_menu_groups (organization_id, id)
);
CREATE INDEX restaurant_menu_items_by_group
    ON retail.restaurant_menu_items (organization_id, group_id, position);

ALTER TABLE retail.restaurant_menu_items ENABLE ROW LEVEL SECURITY;
ALTER TABLE retail.restaurant_menu_items FORCE ROW LEVEL SECURITY;
CREATE POLICY own_organization ON retail.restaurant_menu_items TO retail_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);

GRANT SELECT, INSERT ON retail.restaurant_menu_items TO retail_producer;
GRANT UPDATE (group_id, station, position, updated_by_user_id, updated_at, version)
    ON retail.restaurant_menu_items TO retail_producer;

-- A dish joins only an active group, and every change moves its version by one.
CREATE FUNCTION retail.restaurant_menu_items_fit() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
BEGIN
    IF TG_OP = 'UPDATE' AND NEW.version <> OLD.version + 1 THEN
        RAISE EXCEPTION 'a change moves its version by one'
            USING ERRCODE = 'integrity_constraint_violation';
    END IF;
    IF NEW.group_id IS NOT NULL
       AND (TG_OP = 'INSERT' OR NEW.group_id IS DISTINCT FROM OLD.group_id)
       AND NOT EXISTS (SELECT 1 FROM retail.restaurant_menu_groups g
                        WHERE g.organization_id = NEW.organization_id
                          AND g.id = NEW.group_id AND g.status = 'active') THEN
        RAISE EXCEPTION 'a dish joins an active group'
            USING ERRCODE = 'integrity_constraint_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION retail.restaurant_menu_items_fit() FROM PUBLIC;

CREATE TRIGGER item_fits BEFORE INSERT OR UPDATE ON retail.restaurant_menu_items
    FOR EACH ROW EXECUTE FUNCTION retail.restaurant_menu_items_fit();

CREATE TABLE retail.restaurant_choices (
    id                 uuid NOT NULL,
    organization_id    uuid NOT NULL,
    name               text NOT NULL CHECK (char_length(name) BETWEEN 1 AND 60 AND name = btrim(name)),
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
CREATE UNIQUE INDEX restaurant_choices_active_name
    ON retail.restaurant_choices (organization_id, lower(name))
    WHERE status = 'active';

ALTER TABLE retail.restaurant_choices ENABLE ROW LEVEL SECURITY;
ALTER TABLE retail.restaurant_choices FORCE ROW LEVEL SECURITY;
CREATE POLICY own_organization ON retail.restaurant_choices TO retail_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);

-- Added and retired: a question's words never change under its answers.
GRANT SELECT, INSERT ON retail.restaurant_choices TO retail_producer;
GRANT UPDATE (status, retired_by_user_id, retired_at, version)
    ON retail.restaurant_choices TO retail_producer;

CREATE TRIGGER retired_is_final BEFORE UPDATE ON retail.restaurant_choices
    FOR EACH ROW EXECUTE FUNCTION retail.restaurant_menu_retired_is_final();

CREATE TABLE retail.restaurant_choice_options (
    id                 uuid NOT NULL,
    organization_id    uuid NOT NULL,
    choice_id          uuid NOT NULL,
    name               text NOT NULL CHECK (char_length(name) BETWEEN 1 AND 60 AND name = btrim(name)),
    price_change_minor bigint NOT NULL CHECK (price_change_minor BETWEEN 0 AND 10000000),
    currency           char(3) NOT NULL CHECK (currency = 'ZMW'),
    position           integer NOT NULL CHECK (position BETWEEN 1 AND 1000),
    status             text NOT NULL CHECK (status IN ('active', 'retired')),
    created_by_user_id uuid NOT NULL,
    created_at         timestamptz NOT NULL,
    retired_by_user_id uuid,
    retired_at         timestamptz,
    version            integer NOT NULL CHECK (version > 0),
    PRIMARY KEY (organization_id, id),
    UNIQUE (organization_id, choice_id, id),
    FOREIGN KEY (organization_id, choice_id)
        REFERENCES retail.restaurant_choices (organization_id, id),
    CHECK ((status = 'retired') = (retired_at IS NOT NULL AND retired_by_user_id IS NOT NULL)),
    CHECK (status = 'retired' OR (retired_at IS NULL AND retired_by_user_id IS NULL))
);
CREATE UNIQUE INDEX restaurant_choice_options_active_name
    ON retail.restaurant_choice_options (organization_id, choice_id, lower(name))
    WHERE status = 'active';

ALTER TABLE retail.restaurant_choice_options ENABLE ROW LEVEL SECURITY;
ALTER TABLE retail.restaurant_choice_options FORCE ROW LEVEL SECURITY;
CREATE POLICY own_organization ON retail.restaurant_choice_options TO retail_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);

-- Moved and retired: another price or name is another option.
GRANT SELECT, INSERT ON retail.restaurant_choice_options TO retail_producer;
GRANT UPDATE (position, status, retired_by_user_id, retired_at, version)
    ON retail.restaurant_choice_options TO retail_producer;

CREATE TRIGGER retired_is_final BEFORE UPDATE ON retail.restaurant_choice_options
    FOR EACH ROW EXECUTE FUNCTION retail.restaurant_menu_retired_is_final();

-- At commit, an active question has 1 to 20 active options. Its row is locked
-- first, so two people adding the last one are counted one after the other.
CREATE FUNCTION retail.restaurant_choice_can_be_answered() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    question        uuid := (CASE WHEN TG_TABLE_NAME = 'restaurant_choices'
                                 THEN to_jsonb(NEW) ->> 'id'
                                 ELSE to_jsonb(NEW) ->> 'choice_id' END)::uuid;
    question_status text;
BEGIN
    SELECT c.status INTO question_status FROM retail.restaurant_choices c
     WHERE c.organization_id = NEW.organization_id AND c.id = question
       FOR UPDATE;
    IF question_status = 'active'
       AND (SELECT count(*) FROM retail.restaurant_choice_options o
             WHERE o.organization_id = NEW.organization_id AND o.choice_id = question
               AND o.status = 'active') NOT BETWEEN 1 AND 20 THEN
        RAISE EXCEPTION 'question %: an active question has 1 to 20 active options', question
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NULL;
END
$function$;
REVOKE ALL ON FUNCTION retail.restaurant_choice_can_be_answered() FROM PUBLIC;

CREATE CONSTRAINT TRIGGER can_be_answered AFTER INSERT ON retail.restaurant_choices
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW EXECUTE FUNCTION retail.restaurant_choice_can_be_answered();
CREATE CONSTRAINT TRIGGER can_be_answered
    AFTER INSERT OR UPDATE OF status ON retail.restaurant_choice_options
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW EXECUTE FUNCTION retail.restaurant_choice_can_be_answered();

-- The questions a dish asks now, 1 to 5 in order.
CREATE TABLE retail.restaurant_menu_item_choices (
    organization_id uuid NOT NULL,
    product_ref     uuid NOT NULL,
    choice_id       uuid NOT NULL,
    position        smallint NOT NULL CHECK (position BETWEEN 1 AND 5),
    PRIMARY KEY (organization_id, product_ref, choice_id),
    UNIQUE (organization_id, product_ref, position),
    FOREIGN KEY (organization_id, product_ref)
        REFERENCES retail.restaurant_menu_items (organization_id, product_ref),
    FOREIGN KEY (organization_id, choice_id)
        REFERENCES retail.restaurant_choices (organization_id, id)
);
CREATE INDEX restaurant_menu_item_choices_by_choice
    ON retail.restaurant_menu_item_choices (organization_id, choice_id);

ALTER TABLE retail.restaurant_menu_item_choices ENABLE ROW LEVEL SECURITY;
ALTER TABLE retail.restaurant_menu_item_choices FORCE ROW LEVEL SECURITY;
CREATE POLICY own_organization ON retail.restaurant_menu_item_choices TO retail_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);

-- A setting, not a record: a dish's list is replaced, and the change is
-- audited with the dish. What was ordered keeps its own copy of the answers.
GRANT SELECT, INSERT, DELETE ON retail.restaurant_menu_item_choices TO retail_producer;

CREATE FUNCTION retail.restaurant_menu_item_choices_fit() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM retail.restaurant_choices c
                    WHERE c.organization_id = NEW.organization_id
                      AND c.id = NEW.choice_id AND c.status = 'active') THEN
        RAISE EXCEPTION 'a dish asks an active question'
            USING ERRCODE = 'integrity_constraint_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION retail.restaurant_menu_item_choices_fit() FROM PUBLIC;

CREATE TRIGGER choice_fits BEFORE INSERT ON retail.restaurant_menu_item_choices
    FOR EACH ROW EXECUTE FUNCTION retail.restaurant_menu_item_choices_fit();

CREATE TABLE retail.restaurant_menu_absences (
    id                   uuid NOT NULL,
    organization_id      uuid NOT NULL,
    branch_ref           uuid NOT NULL,
    product_ref          uuid NOT NULL,
    day                  date NOT NULL,
    taken_off_by_user_id uuid NOT NULL,
    taken_off_at         timestamptz NOT NULL,
    ended_by_user_id     uuid,
    ended_at             timestamptz,
    PRIMARY KEY (organization_id, id),
    FOREIGN KEY (product_ref, organization_id) REFERENCES retail.products (id, organization_id),
    CHECK (day = (taken_off_at AT TIME ZONE 'Africa/Lusaka')::date),
    CHECK ((ended_at IS NULL) = (ended_by_user_id IS NULL)),
    CHECK (ended_at IS NULL OR ended_at >= taken_off_at)
);
CREATE UNIQUE INDEX restaurant_menu_absences_one_running
    ON retail.restaurant_menu_absences (organization_id, branch_ref, day, product_ref)
    WHERE ended_at IS NULL;

ALTER TABLE retail.restaurant_menu_absences ENABLE ROW LEVEL SECURITY;
ALTER TABLE retail.restaurant_menu_absences FORCE ROW LEVEL SECURITY;
CREATE POLICY own_organization ON retail.restaurant_menu_absences TO retail_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);

GRANT SELECT, INSERT ON retail.restaurant_menu_absences TO retail_producer;
GRANT UPDATE (ended_by_user_id, ended_at) ON retail.restaurant_menu_absences TO retail_producer;

CREATE FUNCTION retail.restaurant_menu_absences_end_once() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
BEGIN
    IF OLD.ended_at IS NOT NULL THEN
        RAISE EXCEPTION 'this dish is already back on the menu'
            USING ERRCODE = 'integrity_constraint_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION retail.restaurant_menu_absences_end_once() FROM PUBLIC;

CREATE TRIGGER end_once BEFORE UPDATE ON retail.restaurant_menu_absences
    FOR EACH ROW EXECUTE FUNCTION retail.restaurant_menu_absences_end_once();

-- ---------------------------------------------------------------------------
-- Answers on an order line.
-- ---------------------------------------------------------------------------

-- A line's answers are changed by a new record of the line, as its quantity
-- and modifiers are (R3): action `set_choices`, carrying the line's quantity.
ALTER TABLE retail.restaurant_order_lines
    DROP CONSTRAINT restaurant_order_lines_action_check,
    ADD CONSTRAINT restaurant_order_lines_action_check
        CHECK (action IN ('add', 'set_quantity', 'set_modifiers', 'set_choices', 'remove'));

CREATE TABLE retail.restaurant_order_line_choices (
    organization_id    uuid NOT NULL,
    order_id           uuid NOT NULL,
    seq                integer NOT NULL,
    position           smallint NOT NULL CHECK (position BETWEEN 1 AND 5),
    choice_ref         uuid NOT NULL,
    option_ref         uuid NOT NULL,
    choice_name        text NOT NULL CHECK (char_length(choice_name) BETWEEN 1 AND 60),
    option_name        text NOT NULL CHECK (char_length(option_name) BETWEEN 1 AND 60),
    price_change_minor bigint NOT NULL CHECK (price_change_minor BETWEEN 0 AND 10000000),
    PRIMARY KEY (organization_id, order_id, seq, position),
    UNIQUE (organization_id, order_id, seq, choice_ref),
    FOREIGN KEY (organization_id, order_id, seq)
        REFERENCES retail.restaurant_order_lines (organization_id, order_id, seq),
    FOREIGN KEY (organization_id, choice_ref, option_ref)
        REFERENCES retail.restaurant_choice_options (organization_id, choice_id, id)
);

ALTER TABLE retail.restaurant_order_line_choices ENABLE ROW LEVEL SECURITY;
ALTER TABLE retail.restaurant_order_line_choices FORCE ROW LEVEL SECURITY;
CREATE POLICY own_organization ON retail.restaurant_order_line_choices TO retail_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);

-- Records are only ever added.
GRANT SELECT, INSERT ON retail.restaurant_order_line_choices TO retail_producer;

-- A record's answers as a set, to compare one record with another.
CREATE FUNCTION retail.restaurant_order_record_choices(organization uuid, order_ref uuid, record integer)
    RETURNS uuid[]
    LANGUAGE sql STABLE
    SET search_path = pg_catalog
AS $function$
    SELECT coalesce(array_agg(c.option_ref ORDER BY c.option_ref), '{}')
      FROM retail.restaurant_order_line_choices c
     WHERE c.organization_id = organization AND c.order_id = order_ref AND c.seq = record
$function$;
REVOKE ALL ON FUNCTION retail.restaurant_order_record_choices(uuid, uuid, integer) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION retail.restaurant_order_record_choices(uuid, uuid, integer) TO retail_producer;

-- An answer goes on the open order's latest record, not a removal. It is an
-- active option of an active question the dish asks, with the menu's words and
-- price, or exactly the answer the line's previous record had. The unit stays
-- within K1,000,000.
CREATE FUNCTION retail.restaurant_order_line_choices_fit() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    record       retail.restaurant_order_lines%ROWTYPE;
    latest       integer;
    previous     integer;
    order_status text;
    changes      numeric;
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
        RAISE EXCEPTION 'an answer goes on the open order''s latest live record'
            USING ERRCODE = 'integrity_constraint_violation';
    END IF;
    SELECT max(l.seq) INTO previous FROM retail.restaurant_order_lines l
     WHERE l.organization_id = NEW.organization_id AND l.order_id = NEW.order_id
       AND l.line_no = record.line_no AND l.seq < NEW.seq;
    IF NOT EXISTS (
           SELECT 1 FROM retail.restaurant_menu_item_choices i
             JOIN retail.restaurant_choices c
               ON c.organization_id = i.organization_id AND c.id = i.choice_id
             JOIN retail.restaurant_choice_options o
               ON o.organization_id = c.organization_id AND o.choice_id = c.id
            WHERE i.organization_id = NEW.organization_id
              AND i.product_ref = record.product_ref AND c.id = NEW.choice_ref
              AND o.id = NEW.option_ref AND c.status = 'active' AND o.status = 'active'
              AND c.name = NEW.choice_name AND o.name = NEW.option_name
              AND o.price_change_minor = NEW.price_change_minor)
       AND NOT EXISTS (
           SELECT 1 FROM retail.restaurant_order_line_choices p
            WHERE p.organization_id = NEW.organization_id AND p.order_id = NEW.order_id
              AND p.seq = previous AND p.choice_ref = NEW.choice_ref
              AND p.option_ref = NEW.option_ref AND p.choice_name = NEW.choice_name
              AND p.option_name = NEW.option_name
              AND p.price_change_minor = NEW.price_change_minor) THEN
        RAISE EXCEPTION 'an answer is copied as the menu has it, or as the line had it'
            USING ERRCODE = 'integrity_constraint_violation';
    END IF;
    SELECT coalesce(sum(x.change), 0) INTO changes
      FROM (SELECT c.price_change_minor AS change FROM retail.restaurant_order_line_choices c
             WHERE c.organization_id = NEW.organization_id AND c.order_id = NEW.order_id
               AND c.seq = NEW.seq
            UNION ALL
            SELECT m.price_change_minor FROM retail.restaurant_order_line_modifiers m
             WHERE m.organization_id = NEW.organization_id AND m.order_id = NEW.order_id
               AND m.seq = NEW.seq) x;
    IF record.unit_price_minor + changes + NEW.price_change_minor > 100000000 THEN
        RAISE EXCEPTION 'a unit with its modifiers and answers stays within K1,000,000'
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION retail.restaurant_order_line_choices_fit() FROM PUBLIC;

CREATE TRIGGER choice_fits BEFORE INSERT ON retail.restaurant_order_line_choices
    FOR EACH ROW EXECUTE FUNCTION retail.restaurant_order_line_choices_fit();

-- At commit, a line that was added or whose answers were changed answers every
-- active question its dish asks, and any other live record keeps the answers
-- the line had.
CREATE FUNCTION retail.restaurant_order_line_is_answered() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    previous integer;
BEGIN
    IF NEW.action = 'remove' THEN
        RETURN NULL;
    END IF;
    IF NEW.action IN ('add', 'set_choices') THEN
        IF EXISTS (
            SELECT 1 FROM retail.restaurant_menu_item_choices i
              JOIN retail.restaurant_choices c
                ON c.organization_id = i.organization_id AND c.id = i.choice_id
             WHERE i.organization_id = NEW.organization_id AND i.product_ref = NEW.product_ref
               AND c.status = 'active'
               AND NOT EXISTS (SELECT 1 FROM retail.restaurant_order_line_choices a
                                WHERE a.organization_id = NEW.organization_id
                                  AND a.order_id = NEW.order_id AND a.seq = NEW.seq
                                  AND a.choice_ref = c.id)) THEN
            RAISE EXCEPTION 'order %, record %: a line answers every question of its dish',
                NEW.order_id, NEW.seq USING ERRCODE = 'check_violation';
        END IF;
        RETURN NULL;
    END IF;
    SELECT max(l.seq) INTO previous FROM retail.restaurant_order_lines l
     WHERE l.organization_id = NEW.organization_id AND l.order_id = NEW.order_id
       AND l.line_no = NEW.line_no AND l.seq < NEW.seq;
    IF retail.restaurant_order_record_choices(NEW.organization_id, NEW.order_id, NEW.seq)
       <> retail.restaurant_order_record_choices(NEW.organization_id, NEW.order_id, previous) THEN
        RAISE EXCEPTION 'order %, record %: a line keeps its answers until they are changed',
            NEW.order_id, NEW.seq USING ERRCODE = 'check_violation';
    END IF;
    RETURN NULL;
END
$function$;
REVOKE ALL ON FUNCTION retail.restaurant_order_line_is_answered() FROM PUBLIC;

CREATE CONSTRAINT TRIGGER line_is_answered AFTER INSERT ON retail.restaurant_order_lines
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW EXECUTE FUNCTION retail.restaurant_order_line_is_answered();

-- As before, and counting the record's answers in the unit's K1,000,000.
CREATE OR REPLACE FUNCTION retail.restaurant_order_line_modifiers_fit() RETURNS trigger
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
    SELECT changes + coalesce(sum(c.price_change_minor), 0) INTO changes
      FROM retail.restaurant_order_line_choices c
     WHERE c.organization_id = NEW.organization_id AND c.order_id = NEW.order_id
       AND c.seq = NEW.seq;
    IF record.unit_price_minor + changes + NEW.price_change_minor > 100000000 THEN
        RAISE EXCEPTION 'a unit with its modifiers stays within K1,000,000'
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;

-- As before, each unit also priced with its record's answers.
CREATE OR REPLACE FUNCTION retail.restaurant_order_live_lines(organization uuid, order_ref uuid)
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
                                             AND m.seq = x.seq), 0)::bigint
                              + coalesce((SELECT sum(c.price_change_minor)
                                            FROM retail.restaurant_order_line_choices c
                                           WHERE c.organization_id = organization
                                             AND c.order_id = order_ref
                                             AND c.seq = x.seq), 0)::bigint,
           x.quantity, x.seq, x.unit_price_minor
      FROM (SELECT DISTINCT ON (l.line_no) l.line_no, l.product_ref, l.product_name,
                   l.unit_price_minor, l.quantity, l.action, l.seq
              FROM retail.restaurant_order_lines l
             WHERE l.organization_id = organization AND l.order_id = order_ref
             ORDER BY l.line_no, l.seq DESC) x
     WHERE x.action <> 'remove'
$function$;

-- ---------------------------------------------------------------------------
-- Answers on a bill line.
-- ---------------------------------------------------------------------------

CREATE TABLE retail.restaurant_bill_line_choices (
    organization_id    uuid NOT NULL,
    bill_id            uuid NOT NULL,
    line_no            smallint NOT NULL,
    position           smallint NOT NULL CHECK (position BETWEEN 1 AND 5),
    choice_ref         uuid NOT NULL,
    option_ref         uuid NOT NULL,
    choice_name        text NOT NULL CHECK (char_length(choice_name) BETWEEN 1 AND 60),
    option_name        text NOT NULL CHECK (char_length(option_name) BETWEEN 1 AND 60),
    price_change_minor bigint NOT NULL CHECK (price_change_minor BETWEEN 0 AND 10000000),
    PRIMARY KEY (organization_id, bill_id, line_no, position),
    UNIQUE (organization_id, bill_id, line_no, choice_ref),
    FOREIGN KEY (organization_id, bill_id, line_no)
        REFERENCES retail.restaurant_bill_lines (organization_id, bill_id, line_no),
    FOREIGN KEY (organization_id, choice_ref, option_ref)
        REFERENCES retail.restaurant_choice_options (organization_id, choice_id, id)
);

ALTER TABLE retail.restaurant_bill_line_choices ENABLE ROW LEVEL SECURITY;
ALTER TABLE retail.restaurant_bill_line_choices FORCE ROW LEVEL SECURITY;
CREATE POLICY own_organization ON retail.restaurant_bill_line_choices TO retail_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);

-- Frozen with the bill: only ever added.
GRANT SELECT, INSERT ON retail.restaurant_bill_line_choices TO retail_producer;

-- As before, and counting the line's frozen answers.
CREATE OR REPLACE FUNCTION retail.restaurant_bill_line_priced_with_modifiers() RETURNS trigger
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
    SELECT changes + coalesce(sum(c.price_change_minor), 0) INTO changes
      FROM retail.restaurant_bill_line_choices c
     WHERE c.organization_id = NEW.organization_id AND c.bill_id = NEW.bill_id
       AND c.line_no = NEW.line_no;
    IF line.unit_price_minor <> line.base_price_minor + changes THEN
        RAISE EXCEPTION 'bill %, line %: the unit price is the base price plus its modifiers and answers',
            NEW.bill_id, NEW.line_no USING ERRCODE = 'check_violation';
    END IF;
    RETURN NULL;
END
$function$;

CREATE CONSTRAINT TRIGGER priced_with_modifiers
    AFTER INSERT ON retail.restaurant_bill_line_choices
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW EXECUTE FUNCTION retail.restaurant_bill_line_priced_with_modifiers();

-- ---------------------------------------------------------------------------
-- The kitchen and the bar.
-- ---------------------------------------------------------------------------

-- Set by the trigger below on every new line, whoever writes it.
ALTER TABLE retail.restaurant_kitchen_ticket_lines
    ADD COLUMN station text CHECK (station IN ('kitchen', 'bar'));

-- As before, and saying who makes the line.
CREATE OR REPLACE FUNCTION retail.restaurant_kitchen_ticket_lines_fit() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    record      retail.restaurant_order_lines%ROWTYPE;
    latest      integer;
    last        retail.restaurant_kitchen_ticket_lines%ROWTYPE;
    ticket_kind text;
BEGIN
    SELECT t.kind INTO ticket_kind FROM retail.restaurant_kitchen_tickets t
     WHERE t.organization_id = NEW.organization_id AND t.id = NEW.ticket_id;
    SELECT * INTO record FROM retail.restaurant_order_lines l
     WHERE l.organization_id = NEW.organization_id AND l.order_id = NEW.order_id
       AND l.seq = NEW.seq;
    SELECT max(l.seq) INTO latest FROM retail.restaurant_order_lines l
     WHERE l.organization_id = NEW.organization_id AND l.order_id = NEW.order_id
       AND l.line_no = NEW.line_no;
    IF record.seq IS NULL OR record.line_no <> NEW.line_no OR record.seq <> latest THEN
        RAISE EXCEPTION 'a ticket line reports its line''s latest record'
            USING ERRCODE = 'integrity_constraint_violation';
    END IF;
    SELECT * INTO last FROM retail.restaurant_kitchen_ticket_lines k
     WHERE k.organization_id = NEW.organization_id AND k.order_id = NEW.order_id
       AND k.line_no = NEW.line_no AND k.ticket_id <> NEW.ticket_id
     ORDER BY k.seq DESC LIMIT 1;
    -- Who makes the dish now, and for a line already sent, who has been.
    NEW.station := CASE
        WHEN last.seq IS NOT NULL THEN coalesce(last.station, 'kitchen')
        ELSE coalesce((SELECT i.station FROM retail.restaurant_menu_items i
                        WHERE i.organization_id = NEW.organization_id
                          AND i.product_ref = record.product_ref), 'kitchen')
    END;
    IF ticket_kind = 'cancel' THEN
        IF last.seq IS NULL OR last.change = 'removed' THEN
            RAISE EXCEPTION 'a cancel ticket removes only what the kitchen has'
                USING ERRCODE = 'integrity_constraint_violation';
        END IF;
        IF NEW.change <> 'removed' OR NEW.quantity IS NOT NULL
           OR NEW.previous_quantity IS DISTINCT FROM last.quantity OR NEW.seq < last.seq THEN
            RAISE EXCEPTION 'a cancel ticket reports a line removed, against what the kitchen had'
                USING ERRCODE = 'integrity_constraint_violation';
        END IF;
        RETURN NEW;
    END IF;
    IF NEW.quantity IS DISTINCT FROM record.quantity THEN
        RAISE EXCEPTION 'a ticket line has its record''s quantity'
            USING ERRCODE = 'integrity_constraint_violation';
    END IF;
    IF last.seq IS NULL THEN
        IF NEW.change <> 'new' OR record.action = 'remove' THEN
            RAISE EXCEPTION 'a line never sent is reported new, and only while live'
                USING ERRCODE = 'integrity_constraint_violation';
        END IF;
    ELSE
        IF last.change = 'removed' OR NEW.seq <= last.seq THEN
            RAISE EXCEPTION 'a ticket line reports something the kitchen doesn''t have'
                USING ERRCODE = 'integrity_constraint_violation';
        END IF;
        IF NEW.change <> (CASE WHEN record.action = 'remove' THEN 'removed' ELSE 'changed' END)
           OR NEW.previous_quantity IS DISTINCT FROM last.quantity THEN
            RAISE EXCEPTION 'a sent line is reported changed or removed, against what the kitchen had'
                USING ERRCODE = 'integrity_constraint_violation';
        END IF;
    END IF;
    RETURN NEW;
END
$function$;

-- As before, and a line whose answers changed is owed to the kitchen too.
CREATE OR REPLACE FUNCTION retail.restaurant_order_unsent_lines(organization uuid, order_ref uuid)
    RETURNS TABLE (line_no smallint)
    LANGUAGE sql STABLE
    SET search_path = pg_catalog
AS $function$
    WITH now AS (
        SELECT DISTINCT ON (l.line_no) l.line_no, l.seq, l.action, l.quantity
          FROM retail.restaurant_order_lines l
         WHERE l.organization_id = organization AND l.order_id = order_ref
         ORDER BY l.line_no, l.seq DESC
    ), sent AS (
        SELECT DISTINCT ON (k.line_no) k.line_no, k.seq, k.change, k.quantity
          FROM retail.restaurant_kitchen_ticket_lines k
         WHERE k.organization_id = organization AND k.order_id = order_ref
         ORDER BY k.line_no, k.seq DESC
    )
    SELECT n.line_no
      FROM now n LEFT JOIN sent s ON s.line_no = n.line_no
     WHERE CASE
             WHEN s.line_no IS NULL THEN n.action <> 'remove'
             WHEN s.change = 'removed' THEN false
             WHEN n.action = 'remove' THEN true
             ELSE n.quantity <> s.quantity
                  OR retail.restaurant_order_record_modifiers(organization, order_ref, n.seq)
                     <> retail.restaurant_order_record_modifiers(organization, order_ref, s.seq)
                  OR retail.restaurant_order_record_choices(organization, order_ref, n.seq)
                     <> retail.restaurant_order_record_choices(organization, order_ref, s.seq)
           END
$function$;
