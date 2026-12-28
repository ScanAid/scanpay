-- Numbered seats (04 §8.4; V2, decided by Mwapsam 27 Dec 2026). When an
-- Owner or Manager schedules a trip they choose whether its seats are
-- numbered; the choice never changes.
--   * On a numbered trip every ticket takes a seat from 1 to the trip's
--     seats, and no two live tickets (pending, valid, validated) hold the
--     same one. A voided or cancelled ticket frees its seat.
--   * An unnumbered trip's tickets have no seat; such trips work as before.
--   * A ticket's seat never changes: no UPDATE grant on it, nor on the
--     trip's numbering.
-- Existing trips are unnumbered (the default) and their tickets have no
-- seat, so nothing is backfilled.
-- Tested by crates/infra/db/tests/transit_seat_tables.rs and
-- crates/domains/retail/tests/transit_seats.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

ALTER TABLE retail.transit_trips
    ADD COLUMN numbered_seats boolean NOT NULL DEFAULT false;

ALTER TABLE retail.transit_tickets
    ADD COLUMN seat_no smallint CHECK (seat_no BETWEEN 1 AND 200);

-- One live ticket a seat on a trip; the trigger below gives the reason
-- first, this is the backstop.
CREATE UNIQUE INDEX transit_tickets_one_seat
    ON retail.transit_tickets (organization_id, trip_id, seat_no)
    WHERE seat_no IS NOT NULL AND status IN ('pending', 'valid', 'validated');

-- A ticket's seat fits its trip: one of its seats when they are numbered,
-- none when they aren't. It runs after `fit` (triggers fire by name), which
-- has already locked the trip, so seats are taken one at a time.
CREATE FUNCTION retail.transit_tickets_seat_fits() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    numbered   boolean;
    trip_seats smallint;
BEGIN
    SELECT t.numbered_seats, t.seats INTO numbered, trip_seats
      FROM retail.transit_trips t
     WHERE t.organization_id = NEW.organization_id AND t.id = NEW.trip_id;
    IF NOT FOUND THEN
        RETURN NEW;
    END IF;
    IF NOT numbered THEN
        IF NEW.seat_no IS NOT NULL THEN
            RAISE EXCEPTION 'trip %: its seats aren''t numbered', NEW.trip_id
                USING ERRCODE = 'check_violation';
        END IF;
        RETURN NEW;
    END IF;
    IF NEW.seat_no IS NULL OR NEW.seat_no > trip_seats THEN
        RAISE EXCEPTION 'trip %: a ticket takes one of its % seats', NEW.trip_id, trip_seats
            USING ERRCODE = 'check_violation';
    END IF;
    IF EXISTS (SELECT 1 FROM retail.transit_tickets k
                WHERE k.organization_id = NEW.organization_id AND k.trip_id = NEW.trip_id
                  AND k.seat_no = NEW.seat_no
                  AND k.status IN ('pending', 'valid', 'validated')) THEN
        RAISE EXCEPTION 'trip %: seat % is taken', NEW.trip_id, NEW.seat_no
            USING ERRCODE = 'unique_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION retail.transit_tickets_seat_fits() FROM PUBLIC;

CREATE TRIGGER seat_fits BEFORE INSERT ON retail.transit_tickets
    FOR EACH ROW EXECUTE FUNCTION retail.transit_tickets_seat_fits();
