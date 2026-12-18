-- retail's product catalogue (04 §8.4; POS-10): products and their price
-- changes. Tested by crates/infra/db/tests/catalogue_tables.rs.
--
-- Decided 18 Dec 2026 (Mwapsam): V4a, the catalogue is retail's; products
-- can be created, listed and updated (name, price, SKU, barcode, active),
-- never deleted (deactivate instead, so sale lines keep a real product); a
-- price is 1 to 100,000,000 ngwee (K0.01 to K1,000,000); a SKU and a barcode
-- are each unique within the organization, deactivated products included;
-- every price change is kept with who made it, the old and the new price.
--
-- Proposed here (05 §2, recorded there): a name is 1 to 120 characters; a SKU
-- is 1 to 64 upper-case letters, digits, '.', '_' or '-'; a barcode is 1 to
-- 64 letters or digits (no checksum until barcode scanning, Phase 2). The
-- currency is fixed when the product is created (ZMW is the only supported
-- currency). No category column: the category model isn't designed, and the
-- column comes with it.
--
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

-- ---------------------------------------------------------------------------
-- products (04 §8.4 minimum product contract). A sale line snapshots the
-- name and price when the sale is created, so an update never changes a
-- recorded sale.
-- ---------------------------------------------------------------------------

CREATE TABLE retail.products (
    id                 uuid PRIMARY KEY,
    organization_id    uuid NOT NULL,
    name               text NOT NULL CHECK (char_length(name) BETWEEN 1 AND 120 AND name = btrim(name)),
    active             boolean NOT NULL,
    unit_price_minor   bigint NOT NULL CHECK (unit_price_minor BETWEEN 1 AND 100000000),
    currency           char(3) NOT NULL CHECK (currency ~ '^[A-Z]{3}$'),
    sku                text CHECK (sku ~ '^[A-Z0-9._-]{1,64}$'),
    barcode            text CHECK (barcode ~ '^[A-Za-z0-9]{1,64}$'),
    created_by_user_id uuid NOT NULL,
    created_at         timestamptz NOT NULL,
    updated_at         timestamptz NOT NULL,
    version            integer NOT NULL CHECK (version > 0),
    UNIQUE (organization_id, sku),
    UNIQUE (organization_id, barcode),
    UNIQUE (id, organization_id)
);

-- The list pages through an organization's products by id.
CREATE INDEX products_by_organization ON retail.products (organization_id, id);

CREATE FUNCTION retail.products_versioned() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
BEGIN
    IF NEW.version <> OLD.version + 1 THEN
        RAISE EXCEPTION 'a product change moves its version by one'
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION retail.products_versioned() FROM PUBLIC;

CREATE TRIGGER versioned BEFORE UPDATE ON retail.products
    FOR EACH ROW EXECUTE FUNCTION retail.products_versioned();

-- ---------------------------------------------------------------------------
-- product_price_changes: every price change, kept (append-only). The price
-- a product was created with is the first change's old price, or its
-- current price if it never changed.
-- ---------------------------------------------------------------------------

CREATE TABLE retail.product_price_changes (
    id                 uuid PRIMARY KEY,
    organization_id    uuid NOT NULL,
    product_id         uuid NOT NULL,
    old_price_minor    bigint NOT NULL CHECK (old_price_minor BETWEEN 1 AND 100000000),
    new_price_minor    bigint NOT NULL CHECK (new_price_minor BETWEEN 1 AND 100000000),
    currency           char(3) NOT NULL CHECK (currency ~ '^[A-Z]{3}$'),
    changed_by_user_id uuid NOT NULL,
    changed_at         timestamptz NOT NULL,
    CHECK (new_price_minor <> old_price_minor),
    FOREIGN KEY (product_id, organization_id) REFERENCES retail.products (id, organization_id)
);

CREATE INDEX product_price_changes_by_product
    ON retail.product_price_changes (organization_id, product_id);

ALTER TABLE retail.products ENABLE ROW LEVEL SECURITY;
ALTER TABLE retail.products FORCE ROW LEVEL SECURITY;
ALTER TABLE retail.product_price_changes ENABLE ROW LEVEL SECURITY;
ALTER TABLE retail.product_price_changes FORCE ROW LEVEL SECURITY;

GRANT SELECT, INSERT ON retail.products TO retail_producer;
GRANT UPDATE (name, active, unit_price_minor, sku, barcode, updated_at, version)
    ON retail.products TO retail_producer;
GRANT SELECT, INSERT ON retail.product_price_changes TO retail_producer;

CREATE POLICY own_organization ON retail.products TO retail_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);
CREATE POLICY own_organization ON retail.product_price_changes TO retail_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);
