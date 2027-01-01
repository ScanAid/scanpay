-- An equal split of a Restaurant bill seats no more people than it was made
-- for (04 §8.4; V32, M2), found in review after `20270101000001`. That one
-- compares money only: when another share made the split's last person pay
-- less and was then released, what came back matched what the split had left,
-- and one person too many could join. Now the split's held and paid shares are
-- counted too.
-- One function is replaced; the trigger that calls it, every table, row and
-- grant stay as they are.
-- Tested by crates/infra/db/tests/restaurant_bill_share_tables.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

CREATE OR REPLACE FUNCTION retail.restaurant_bill_shares_split_fit() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    owed        bigint;
    given       bigint;
    seated      bigint;
    first_share retail.restaurant_bill_shares%ROWTYPE;
BEGIN
    SELECT b.total_minor - coalesce((SELECT sum(s.amount_minor)
                                       FROM retail.restaurant_bill_shares s
                                      WHERE s.organization_id = b.organization_id
                                        AND s.bill_id = b.id AND s.state <> 'released'), 0)
      INTO owed
      FROM retail.restaurant_bills b
     WHERE b.organization_id = NEW.organization_id AND b.id = NEW.bill_id;
    IF NEW.equal_first_share_id = NEW.id THEN
        IF NEW.equal_of_minor <> owed THEN
            RAISE EXCEPTION 'bill %: a new equal split is of what is owed', NEW.bill_id
                USING ERRCODE = 'check_violation';
        END IF;
        RETURN NEW;
    END IF;
    SELECT * INTO first_share FROM retail.restaurant_bill_shares s
     WHERE s.organization_id = NEW.organization_id AND s.bill_id = NEW.bill_id
       AND s.id = NEW.equal_first_share_id AND s.equal_first_share_id = s.id;
    IF first_share.id IS NULL
       OR first_share.equal_of_minor <> NEW.equal_of_minor
       OR first_share.equal_count <> NEW.equal_count THEN
        RAISE EXCEPTION 'bill %: an equal share names its split''s first share', NEW.bill_id
            USING ERRCODE = 'check_violation';
    END IF;
    SELECT coalesce(sum(s.amount_minor), 0), count(*) INTO given, seated
      FROM retail.restaurant_bill_shares s
     WHERE s.organization_id = NEW.organization_id AND s.bill_id = NEW.bill_id
       AND s.equal_first_share_id = NEW.equal_first_share_id AND s.state <> 'released';
    IF owed > NEW.equal_of_minor - given THEN
        RAISE EXCEPTION 'bill %: more is owed than this equal split has left', NEW.bill_id
            USING ERRCODE = 'check_violation';
    END IF;
    IF seated >= NEW.equal_count THEN
        RAISE EXCEPTION 'bill %: everyone this equal split was made for has a share', NEW.bill_id
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;
