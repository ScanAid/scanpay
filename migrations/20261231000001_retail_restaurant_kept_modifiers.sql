-- A Restaurant line keeps a modifier retired since (04 §8.4; V5; found 31 Dec
-- 2026, asked for by Mwapsam that day). Retiring a modifier leaves the lines
-- that carry it as they are, but a change of such a line's quantity is a new
-- record, and `restaurant_order_line_modifiers_fit` took a modifier on a new
-- record only while the list had it: the change failed. Now a record that
-- changes the quantity or the answers may also carry a modifier exactly as the
-- line's record before it did: the same one, by the same name, at the same
-- price. An added line, and a line whose modifiers are chosen again, still
-- take only active ones.
--
-- One function is replaced; no table, row or grant changes.
-- Tested by crates/infra/db/tests/restaurant_modifier_tables.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

CREATE OR REPLACE FUNCTION retail.restaurant_order_line_modifiers_fit() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    record   retail.restaurant_order_lines%ROWTYPE;
    latest   integer;
    previous integer;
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
    SELECT max(l.seq) INTO previous FROM retail.restaurant_order_lines l
     WHERE l.organization_id = NEW.organization_id AND l.order_id = NEW.order_id
       AND l.line_no = record.line_no AND l.seq < NEW.seq;
    IF (modifier.status IS DISTINCT FROM 'active' OR modifier.name <> NEW.modifier_name
        OR modifier.price_change_minor <> NEW.price_change_minor)
       AND NOT (record.action IN ('set_quantity', 'set_choices') AND EXISTS (
           SELECT 1 FROM retail.restaurant_order_line_modifiers p
            WHERE p.organization_id = NEW.organization_id AND p.order_id = NEW.order_id
              AND p.seq = previous AND p.modifier_ref = NEW.modifier_ref
              AND p.modifier_name = NEW.modifier_name
              AND p.price_change_minor = NEW.price_change_minor)) THEN
        RAISE EXCEPTION 'a modifier is copied from the list while it is active, or as the line had it'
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
