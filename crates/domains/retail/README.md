# retail (chunk 5)

**Status:** Phase 1 core (tills, sessions, sales, cash allocations, voids, receipts, reprints); returns, cash refunds and cash-up in Phase 2. Owns the product catalogue (V4a, decided by Mwapsam 18 Dec 2026).

**Built (17 Dec 2026, Phase 1 by owner override):** `src/domain/sale.rs`, pure logic with no I/O: payable amount from server-priced lines, the tender of an open sale against its stored payable amount (applied, change, net retained, the check of the client's figures), and the void rule. It implements the V29 safe defaults and the open-sale lifecycle of V20 (decided 17 Dec 2026, CR-V20), and the refusal codes listed in 05 §2. Tests: 21 unit tests in the same file (POS-03, POS-04, POS-06; P03 to P05 and P16 at domain level; the race, retries and till close (P15, P17, P19–P21) need the database and are written with the tables; the API-level tests come with the endpoint).

**Built (18 Dec 2026, Phase 1 slice 1, test first):** migration `20261218000003` (retail's `command_keys` and `tills`; self-review approved by Mwapsam 18 Dec 2026, merges once CI passes on the pull request), `src/domain/till.rs` (the `create_till` request rules), `src/db/` with `create_till` (`till.manage`, `till_code_taken` stored) and `list_tills` (every active member). Tests: `crates/infra/db/tests/retail_tables.rs`, `tests/tills.rs`, and the API's `tills` module. Contract view `till_v1` (migration `20261218000004`, self-review approved by Mwapsam 18 Dec 2026, merges once CI passes on the pull request): the session organization's tills, read by shared to check a till before issuing a device enrollment code.

**Till sessions built (18 Dec 2026, Phase 1 slice 3, test first):** migration `20261218000006` (self-review approved by Mwapsam 18 Dec 2026, merges once CI passes on the pull request): `till_sessions`, `till_session_counts`, `cash_movements` and the contract view `till_session_v1`; `src/domain/till_session.rs` (cash amounts, what a count does) and `src/db/` with `open_till_session`, `close_till_session` and `current_till_session`, POS commands through `CommandTx::run_pos`. Tests: `crates/infra/db/tests/pos_session_tables.rs`, `tests/till_sessions.rs`, the API's `pos` module.

**Catalogue built (18 Dec 2026, Phase 1 slice 4, test first):** migration `20261218000008` (`products` and the append-only `product_price_changes`; self-review approved by Mwapsam 18 Dec 2026, merges once CI passes on the pull request); `src/domain/product.rs` (the `create_product` and `update_product` request rules) and `src/db/` with `create_product`, `update_product` (both `catalogue.manage`; `sku_taken`, `barcode_taken`, `product_not_found`, `version_conflict`, stored) and `list_products` (`catalogue.read`, for a member or a till terminal, paged by id). Decided by Mwapsam 18 Dec 2026: update, never delete; price 1–100,000,000 ngwee; SKU and barcode unique per organization, inactive products included; every price change kept. No category column until the category model exists. Tests: `crates/infra/db/tests/catalogue_tables.rs`, `tests/products.rs`, the API's `products` module.

**Specification:** 04 §8.4

**Owns:** Tills, till sessions, the product catalogue, sales, tenders, returns.

**Industry modules (Phase 4; V1 amended 17 Dec 2026; Proposed, nothing built):** each organization runs one product: Retail, Restaurant, Fuel or Transit. Each industry is an independently bounded module within this domain. It owns its transaction tables, lifecycle, commands, refusal codes and operational metrics. A new industry is a new module and never extends another's lifecycle. Tills, cash movements, tenders and receipts are shared infrastructure reached through documented contracts. `src/domain/sale.rs` is the Retail lifecycle only; Restaurant, Fuel and Transit don't inherit it. Order: Restaurant, then Fuel, then Transit. Details: 04 §8.4.

**Open decisions and what they block (OPEN-CODE; safe default in brackets):** V4a decided 18 Dec 2026 (the catalogue is retail's; built in slice 4); V20 decided 17 Dec 2026 (CR-V20: open-sale lifecycle); V29 sale completion [04 §8.4 defaults]; V23 tax lines [no tax breakdown]; V25 recorded non-cash tenders [cash only]; V28 receipt numbering, before Phase 3 [server-issued, organization-unique]; V17 offline sync, Phase 3 [online only]; DEC-37 cash-up and refunds [no rounding, supervisor approval]; U6 branch reference [nullable]; V5 Restaurant module [not built]; V3 fuel litres [integer quantities]; V31 fuel corrections after tender [not supported]; V2 Transit placement [not built]; V30 changing an organization's product [not supported]; the product check (`product_not_enabled`) waits for `organization_product_v1` (Organization 0.4).

**Never depends on** `scanpay-payments` or `crates/infra/*` (04 §8.4 dependency boundary).

## Rules

- `src/domain/` holds pure logic (types, state machines, policy); no I/O.
- `src/db/` reads and writes only the `retail` schema, as this domain's producer role.
- Other domains are used only through their commands, outbox events and read-only contract views. No cross-schema foreign keys.
