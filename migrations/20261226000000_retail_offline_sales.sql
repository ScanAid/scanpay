-- retail's offline sales (Phase 3; POS-21, POS-23; V17 and V28, decided by
-- Mwapsam 25 Dec 2026): what links a sale a device made without a
-- connection to the device's own provisional receipt reference.
--
-- A device that sells offline gives each sale an id (a UUID v7 it makes when
-- it makes the sale) and a provisional reference `P-<till code>-<device
-- counter>` it prints on the provisional receipt. When it syncs, the server
-- creates the sale and its receipt as for any sale (the final number is
-- the normal organization-unique `B01-<till>-<seq>`, V28) and records here,
-- once, which sale the provisional reference belongs to, which device made
-- it, when the device says it was made and when it was synced, so the two
-- numbers stay linked and either finds the sale.
--
-- One reference names one sale: a device's reference is unique in the
-- organization (UNIQUE below), and a sale has at most one record (its
-- primary key). Rows are never updated or deleted: retail_producer holds
-- SELECT and INSERT only. Row-level security is forced, as for every
-- retail table.
--
-- Slice 1 stores only sales accepted whole. Held and rejected sales (the
-- review queue, POS-22) follow in a later migration, so no status column
-- exists yet. Tested by the retail crate's tests/offline_sales.rs and
-- crates/infra/db/tests/retail_tables.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

CREATE TABLE retail.offline_sales (
    organization_id  uuid NOT NULL,
    sale_id          uuid NOT NULL,
    device_ref       uuid NOT NULL,
    till_id          uuid NOT NULL,
    provisional_ref  text NOT NULL CHECK (provisional_ref ~ '^P-[A-Z0-9]{1,8}-[0-9]{1,9}$'),
    made_at          timestamptz NOT NULL,
    synced_at        timestamptz NOT NULL,
    PRIMARY KEY (organization_id, sale_id),
    UNIQUE (organization_id, device_ref, provisional_ref),
    CHECK (synced_at >= made_at - interval '2 minutes'),
    FOREIGN KEY (sale_id, organization_id) REFERENCES retail.pos_sales (id, organization_id),
    FOREIGN KEY (till_id, organization_id) REFERENCES retail.tills (id, organization_id)
);

ALTER TABLE retail.offline_sales ENABLE ROW LEVEL SECURITY;
ALTER TABLE retail.offline_sales FORCE ROW LEVEL SECURITY;

GRANT SELECT, INSERT ON retail.offline_sales TO retail_producer;

CREATE POLICY own_organization ON retail.offline_sales TO retail_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);
