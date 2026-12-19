# CR-V20: Open-sale lifecycle in Phase 1

**Status:** **Approved by Mwapsam, 17 Dec 2026**; edits in §4 applied the same day. Drafted by Claude at the owner's request. The direction was decided by Mwapsam on 17 Dec 2026: an open-sale lifecycle in Phase 1, so a sale can be voided before tender (06 decision log). V20 stays Open, and no open-sale or void code is written, until Mwapsam approves this change request. Approval applies the edits in §4 to 01, 02, 04, 05, 06 and `CLAUDE.md` together.

## 1. Problem

Phase 1 submits a cash sale complete, in one request (POS-02, 02 §6.2, 05 §2 `POST /v1/sales`). A sale is therefore never `open`, so `POST /v1/sales/{id}/void` can never succeed. The void endpoint, POS-06 and the failure-matrix row P05 describe behaviour that the rest of the design makes unreachable.

## 2. Proposed lifecycle

```
POST /v1/sales                  POST /v1/sales/{id}/tenders
  (lines) ───────► open ───────────────────────────────► completed
                     │
                     │ POST /v1/sales/{id}/void (reason)
                     ▼
                   voided
```

| Step | Request | What the server does | Refusals |
| --- | --- | --- | --- |
| Create | `POST /v1/sales`: device-generated sale id (UUID v7, the idempotency key) and the lines | Checks device, till session, permission and product state. Recomputes and snapshots each line's name and unit price and the payable amount. Stores the sale as `open`. Returns the sale with the server's payable amount. No receipt number yet | `empty_sale`, `quantity_invalid`, `price_invalid`, `currency_mismatch`, `amount_out_of_range`, `product_inactive`, `session_closed`, `idempotency_conflict` |
| Tender (completes) | `POST /v1/sales/{id}/tenders`: idempotency key, the payable amount the client shows, cash received, applied and change | Locks the sale. Requires `open`. Recomputes applied and change against the stored payable amount. In Phase 1 the single cash tender must cover the payable amount exactly, so a tender always completes the sale. Issues the receipt number (branch–till–sequence) | `underpaid` (nothing recorded; the sale stays open), `total_mismatch`, `change_mismatch`, `sale_not_open` (completed or voided), `idempotency_conflict` |
| Void | `POST /v1/sales/{id}/void`: idempotency key and reason | Locks the sale. Requires `open` with no tender. Stores the reason; audited | `sale_has_tender` (completed), `sale_not_open` (already voided), `reason_required`, `permission_denied` |

**Guarantees, each with a test written first:**

1. **One winner.** Tender and void both lock the sale row (`SELECT … FOR UPDATE`) and check its state after the lock. If they race, exactly one succeeds; the other gets `sale_not_open` or `sale_has_tender`, stored on its command key.
2. **A voided sale takes no tender,** and a completed sale cannot be voided.
3. **Idempotent retries.** Creating with the same sale id and body returns the stored sale; a tender or void retried with the same key returns the stored outcome. Neither duplicates a sale, a tender or a cash movement.
4. **Prices are fixed at creation.** The tender is checked against the payable amount stored on the open sale, not against current prices.
5. **Lines are fixed once the sale is created.** Phase 1 has no line editing: to change a basket, void the open sale and create a new one. Line editing is a later decision.
6. **No receipt number for a voided sale.** Numbers are issued only at completion, so voids leave no gaps in issued numbers.
7. **Open sales at till close.** Closing a till session is refused while it has open sales (`open_sales_remain`); the cashier tenders or voids each one. Nothing is voided automatically.
8. **Permissions (DEC-31, unchanged).** Create and tender: Owner, Manager, Cashier. Void: Owner and Manager, and a Cashier only their own sales.

**Phase 3 offline (unchanged in intent):** an offline sale is already complete when it syncs. The sync endpoint (V17) takes each sale with its lines and tender together; voids are online only.

## 3. Costs and conflicts to accept

- **Two requests per sale instead of one.** This changes the rule "a sale (lines and allocations) is one request and one transaction" in 05 (API rules), `CLAUDE.md` (API rules) and POS-02. Each request is still one transaction.
- **Open sales can be abandoned** if a device fails between create and tender. They stay `open`, block till close (guarantee 7), and are voided by an authorised person. No money is involved, because no tender was recorded.
- **Pure logic already built** (`crates/domains/retail/src/domain/sale.rs`): `void` already models `open`; `complete_cash_sale` splits into creating the sale (payable from lines) and tendering it (settle against the stored payable). Its tests change with it, test first.

## 4. Edits applied on approval

| Document | Change |
| --- | --- |
| 01 | POS-02: "A sale is created open with its lines in one request, and completed by its tender in a second; each is one transaction." POS-06: unchanged in meaning, now reachable. New POS requirement for guarantees 1, 4, 5 and 7 |
| 02 §6.2–6.3 | Cash sale becomes create, then tender, with the refusals above; void journey states it applies to open sales; add `open_sales_remain` to till close (§6.1 / close) |
| 04 §8.4 | `pos_sales`: `receipt_number` null until completed; payable snapshotted at creation; trigger allows `open → completed` (with exactly covering allocations) and `open → voided` (no allocation, reason) only |
| 05 §2 | `POST /v1/sales` creates an open sale; new `POST /v1/sales/{id}/tenders`; the void row unchanged; `open_sales_remain` on till-session close; API rules sentence on one request per sale updated |
| 06 | Failure matrix: add the tender-versus-void race, tender on a voided sale, void after completion (P05), retry of create, tender and void; G0 checklist line on voids |
| `CLAUDE.md` | API rules sentence; V20 entry marked decided |
| Register (01 §9, 06 §6) | V20: decided, with the rules above |

## 5. Decision

| Item | Decision | By | Date |
| --- | --- | --- | --- |
| Approve the lifecycle in §2 and the edits in §4 | Approved | Mwapsam | 17 Dec 2026 |
