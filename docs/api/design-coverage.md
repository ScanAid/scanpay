# Design coverage: Android POS screens and the API

The ScanPay Android POS design (claude.ai artifact `B9zq7SVMVqsU3ocNVTFeyC`) marks each screen **NOW** (first build), **LATER** or **HIDDEN**. This register maps each NOW group to the endpoints it uses and the slice that closes any gap. Decisions: `docs/decisions/2026-12-27-android-design-alignment.md`.

**Rule:** every slice that adds or changes an endpoint a screen uses updates this file in the same change. A row is **Ready** only when every endpoint it needs is built and passes the contract check in `apps/api/src/contract.rs`.

Canvas as of 27 Dec 2026: 288 screens (207 NOW, 30 LATER, 51 HIDDEN), each NOW group drawn for countertop, handheld and phone.

## NOW

| Screen group | Endpoints | Status | Gap, and the slice that closes it |
| --- | --- | --- | --- |
| Sign in on one's own phone (code by SMS, name for a new person) | `POST /v1/auth/otp`, `/v1/auth/otp/verify`, `/v1/sessions/refresh`, `/v1/sessions/organization` | Built (1a, 27 Dec 2026) | Same answer for every number; SMS only to known, invited or claimed numbers, sent after the answer; `display_name_required` keeps the code. Show one message after the request for every number |
| Owner's first sign-in (accept the registration, choose a PIN) | `GET /v1/me/founding-claims`, `POST /v1/founding-claims/{id}/accept` (built 27 Dec 2026, slice R1), `POST /v1/me/pin` (built 27 Dec 2026, slice 1) | Ready | Accepting needs a code sent to that phone, which slice 1a keeps working for a founding claim; the PIN is set within 15 minutes of that sign-in |
| Choose a business (after signing in on one's own phone) | `GET /v1/me/organizations`, `POST /v1/sessions/organization` | Ready | Built test first 29 Dec 2026. A founder appears moments after accepting |
| Someone with no open business | `GET /v1/me/organizations`, `GET /v1/me/invitations`, `GET /v1/me/founding-claims` | As above | All three lists empty means "no open business" |
| Lost your number? | none (help text and the ScanPay contact) | Gap | S (staff move the number) |
| Connect a till (connect reference and code, check, name and kind, equipment test, ready) | `POST /v1/device-enrollment-codes`, `POST /v1/device-enrollment-codes/check`, `POST /v1/devices` (built 27 Dec 2026, slice 2b) | Ready | The equipment test is the client's. `enrollment_locked` and `rate_limited` carry `Retry-After: 900` |
| Wrong code, too many tries, paused | as above | Ready | Built with slice 2b, 27 Dec 2026 |
| Who is selling? and PIN sign-in, wrong PIN, PIN locked | `POST /v1/devices/{id}/challenges` (no token), `POST /v1/devices/{id}/sign-in-list`, `POST /v1/cashier-sessions/pin` (built 27 Dec 2026, slice 1) | Ready | A paused till answers `429 pin_rate_limited` with `Retry-After`; a locked PIN is set again on the person's phone (a manager's unlock is slice 2 part 3) |
| Manager PIN (approve, unlock a PIN) | `approver: {user_id, pin}` with the till's cashier token on `POST /v1/approvals/{id}/approve`, `/reject` and `POST /v1/returns`; `GET /v1/approvals?subject_id=` at a till (built 27 Dec 2026, slice 2), `POST /v1/approvals/{id}/view` for the amount (1 Jan 2027); `POST /v1/devices/{id}/pin-unlock` (no token: the till's signed challenge and the approver's PIN; built 27 Dec 2026, slice 2 part 3) | Ready | Unlock works with nobody signed in. A Manager unlocking an Owner, or anyone their own PIN, is refused: the screen points a sole Owner to their own phone (`POST /v1/me/pin`) |
| Cashier dashboard: my sales this shift, recent transactions | `GET /v1/sales?mine=true` | Ready | Built 1 Jan 2027 (2c): a cashier reads the sales they made on any drawer; `till_session_id` narrows it to a shift |
| Catalogue and cart, sold out ("Sell anyway") | `GET /v1/products` (`?barcode=`, `?q=`, `?changed_since=`), `POST /v1/sales` | Partly ready | the till copy is in the app (31 Dec 2026); 4 (count flag, categories; show "All" only until then) |
| Products at the till (add, change, stop selling, opening stock) | `POST /v1/products`, `PATCH /v1/products/{id}`, `/stock/tracking`, `/stock/movements` | Ready | Add, change, stop selling and opening stock take the till's cashier token when a Manager or Owner is signed in (built 31 Dec 2026). Receiving goods and adjusting stock stay with a member's own token |
| Stock levels with their own update time | `GET /v1/stock` (built 1 Jan 2027, per branch) | Ready | Match on product and branch. `stock_on_hand` leaves products once the app uses this |
| Home: refunded this shift | `GET /v1/till-sessions/current` (`cash_refunds_paid_minor`) | Ready | Built 2 Jan 2027: what this drawer paid out, whatever day the sale was made |
| Import products | `POST /v1/products/import` | Ready | Built 2 Jan 2027 (slice 2e): an Owner's or Manager's CSV, all or nothing; no screen is drawn |
| Cash payment and change | `POST /v1/sales/{id}/tenders` | Ready | None |
| Receipt, reprint, receipt not printed | `GET /v1/receipts/{number}`, `POST /v1/receipts/{number}/reprints` (Restaurant's and Transit's too) | Ready | Carries the business name, TPIN and the branch's phone and address as at issue (built 2 Jan 2027, slice 2d); receipts issued before show them empty. Fiscal number and QR wait for ZRA (V26) |
| Offline receipt and upload | `POST /v1/sync/sales` | Ready | The app sends `till_session_id`, saved with the sale when it is made (built 2 Jan 2027; replaces `made_by_user_id`) |
| Sales history and sale detail | `GET /v1/sales` (says what was refunded, `refunded_minor`), `GET /v1/sales/{id}` | Ready | No tax-invoice status until ZRA is decided |
| Refund at the till | `POST /v1/returns` (a manager's PIN with the till's token), `POST /v1/cash-refunds`, `GET /v1/approvals?subject_id=<refund>`, `/approve` with the manager's PIN, `/execute` | Ready | None |
| Cash-up, and cash-up blocked by sales to check | `POST /v1/till-sessions/{id}/close` (names the session's rejected sales), `GET /v1/approvals?subject_id=<till session>`, `/view` then `/approve` with the manager's PIN, `GET /v1/reports/rejected-sales` | Ready | The expected cash and the difference are `null` for a cashier until the till closes (1 Jan 2027); a manager sees them signed in at the till, with their own token, or the difference with their PIN at the cashier's till (`/view`). `held_sales_remain` texts each Owner and Manager once a session (built 2 Jan 2027) |
| Cash approvals, self-approved cash list | `GET /v1/approvals`, `/approve`, `/reject`; `GET /v1/approvals/self-approved`, `GET /v1/reports/self-reviewed-sales` | Ready | The two lists of what a business's only active member decided alone were built 2 Jan 2027: refunds and till differences (Owner, Manager), and held offline sales (as the other reports). Who may read them is Proposed |
| Sales to check (held offline sales, every reason, reject) | `GET /v1/sync/held` (a till's own with its cashier token), `/accept`, `/reject`, `/resolve` with the manager's PIN, or a step-up on their own phone | Ready | Built 2 Jan 2027 (slice 2f) |
| Tills: list, new code, change connect reference, drawer open or closed | `GET /v1/tills`, `GET /v1/devices`, `GET /v1/till-sessions/current`, `POST /v1/branches/{id}/connect-ref` (built 27 Dec 2026, slice 2b) | Ready | Devices show their name and kind; branches their connect reference. "Last seen" waits for slice 6 |
| Disconnect a till; close a disconnected till | `DELETE /v1/devices/{id}`, `GET /v1/till-sessions/disconnected`, `POST /v1/till-sessions/{id}/close`; to clear it first: `POST /v1/sales/{id}/void`, `/v1/restaurant/bills/{id}/void`, `/v1/restaurant/orders/{id}/cancel`, `/v1/transit/ticket-sales/{id}/void` | Ready | Built 2 Jan 2027 (slice 2c): from another till with `approver`, or on one's own phone with a step-up. A part-paid bill or ticket sale, or a sale holding a recorded payment, can't be voided: connect a new device to that till and finish it there |
| Team and invites | `POST`/`GET /v1/invitations`, `/revoke`, `/v1/me/invitations`, `/accept`, `/v1/members`, `/home-branch` | Ready | An invite takes `phone` and `role_code` only and returns no link; the branch is set after joining. Members are listed with their names from migration `20261230000000` (approved by Mwapsam 30 Dec 2026) |
| Switch a person off; an Owner's needs another Owner; cancel a request | `POST /v1/members/{id}/suspend`, `/remove`, `/reinstate`, `GET /v1/role-change-requests`, `/withdraw` | Ready | A request stays open for seven days (`expires_at`). With exactly two Owners: contact ScanPay, whose staff can act (slice S, built 2 Jan 2027; not an app screen; staff find the business with `POST /v1/business-lookups`) |
| Shop details (branch phone and address; name and TPIN read-only) | `GET`/`PATCH /v1/branches/{id}` | Ready | Built 2 Jan 2027 (slice 2d) |
| More, cashier (printer, scanner, offline sales, change my PIN) | `POST /v1/me/pin` (built 27 Dec 2026, slice 1) | Ready | Changing the PIN is done on the person's own phone, within 15 minutes of an SMS sign-in, never at the till. Device status stays in the app |

## RESTAURANT (phone, first version; screens drawn and approved 31 Dec 2026; the app has tables, orders, extras, the kitchen, billing and menu set-up)

| Screen group | Endpoints | Status | Gap |
| --- | --- | --- | --- |
| Which product's screens to show | `GET /v1/tills/current` (built 31 Dec 2026) | Ready | None |
| Tables, takeaways | `GET /v1/restaurant/tables` (a till's cashier token since 31 Dec 2026: its own branch's), `GET /v1/restaurant/orders`, `GET /v1/restaurant/bills` (built 31 Dec 2026: billed, unpaid) | Ready | None |
| Order, extras, send to the kitchen | `POST /v1/restaurant/orders`, `/lines`, `/tickets`, `GET /v1/restaurant/modifiers`, `GET /v1/restaurant/menu`, `GET /v1/products` | Ready | Extras are one list for every dish; a dish's questions are answered with `option_ids` |
| Bill, split, cash, receipt | `/bill`, `/v1/restaurant/bills/{id}/shares` (`/release`, `/tenders`; built 1 Jan 2027), `/v1/restaurant/bills/{id}/tenders`, `/void`, `/v1/restaurant/receipts/{number}`; `/split-bill` (the old split) stays until no app uses it | Ready | Only the cashier who opened the till session takes payments. A split is paid by card or mobile money, and needs `POS_RECORDED_TENDERS` on. |
| Set up tables and extras | `/v1/restaurant/tables`, `/v1/restaurant/modifiers` | Ready | A member's own token only |
| Menu: groups, made in kitchen or bar, choices the waiter must ask, off today | `GET /v1/restaurant/menu`, `/v1/restaurant/menu/groups`, `/v1/restaurant/menu/dishes/{id}` (`/off-today`, `/back-on`), `/v1/restaurant/choices`, `/v1/products` (name, price, on or off sale, stock) | Ready | Built 31 Dec 2026 (V33). A member's own token, or a Manager or Owner signed in at the till |
| Guests: switch ordering on, its till, the codes to print | `GET` and `PUT /v1/restaurant/guest-settings`, `GET` and `POST /v1/restaurant/guest-codes` (built 2 Jan 2027, V32 M3) | Ready | A member's own token (Owner or Manager). Migration `20270104000007` approved by Mwapsam 2 Jan 2027 |
| Guests: confirm, refuse (one, or all at a table) or end | `GET /v1/restaurant/guest-orders`, `/{id}/confirm`, `/{id}/refuse`, `POST /v1/restaurant/sittings/{id}/close`, `/refuse-orders` (built 2 Jan 2027) | Ready | Any till of the branch. Poll the list; nothing is pushed. A till with one waiting can't close (`guest_orders_waiting`) |
| Guests' web app: menu, order, take it back, what was sent, hold a share | `GET /v1/guest/menu`, `POST /v1/guest/orders`, `/{id}/withdraw`, `GET /v1/guest/sitting`, `POST /v1/guest/bill-shares` (built 2 Jan 2027) | Ready | A client repo of its own; its framework is Open (ADR-016), and a browser on another address needs the edge to allow it |
| Guests' web app: pay | None | Gap | Waits for G5 |

## LATER (endpoint work planned, not in the first build)

Cash in and out of the drawer (slice 5) · hourly and my-shift reports, last seen (6) · categories, sizes, price set at the till, low stock (4) · business profile and settings recorded by ScanPay staff (7) · manager catalogue, stock, reports and branches screens on the countertop (3–6). The restaurant screens left this list on 31 Dec 2026: they are the next work, whatever the pilot is.

## HIDDEN (not planned)

Fuel (V3) · bus (V2) · mobile money and card (Phase 5) · supplier purchasing (V27) · several modules per branch (V30) · business setup in the app (ScanPay registers businesses; the hidden "ScanPay staff only" page shows what staff record).

The hidden "ScanPay staff only" page is not part of the shop app. Its API, for a staff tool: `POST /v1/organizations`, `PATCH /v1/organizations/{id}/registration`, `POST /v1/founding-claims/{id}/cancel` and `POST /v1/organizations/{id}/founding-claims` are built (slices R1 and R2, 27 Dec 2026); the staff invitation (`/v1/staff-invitations`, accepted by the person) and `/v1/staff-grants` are built too (slice R2b), and so are the staff reads `GET /v1/organizations` (search and pages) and `GET /v1/organizations/{id}` (every claim) (slice R3, 28 Dec 2026).
