# Migration design: restaurant menu, table QR codes, guest orders and shared bills

- **Status: Accepted. Approved by Mwapsam 31 Dec 2026, with the recommended answer to each of the three questions.** Drafted by Claude the same day. Approving this design allows the migrations to be drafted; each one is then approved on its own, as always (06 §2A condition 8). M1 (`20261231000000`) was approved by Mwapsam 31 Dec 2026. **The section "Six points checked" was added after the approval**, at Mwapsam's request; what it changes in M2 and M3 is marked **New** and is Proposed.
- **Decided by Mwapsam, 31 Dec 2026 (V32, V33):** one QR-order till per branch, chosen by the Owner or a Manager, with an open session; staff confirm a sitting's first order, later ones go straight to the kitchen; a sitting can be closed, and a closed one takes no more orders; guests split by items, equally, or one pays all, with several partial payments and shared dishes; paying online stays off.
- **Governs:** 04 §8.4 once accepted. Requirement IDs: V5, V32, V33, POS-26, R1–R3, R8, R9.

## The plan in short

Three migrations, in this order. Each can be deployed and used without the next.

| # | Working name | What it gives |
| --- | --- | --- |
| M1 | `retail_restaurant_menu` | Menu groups, kitchen or bar, choices the waiter must ask, off today |
| M2 | `retail_restaurant_bill_shares` | One bill, several payments: by items, shared dishes, equally, or all of it |
| M3 | `retail_restaurant_guest_ordering` | The QR-order till, table codes, sittings, guest phones and guest orders |

**Retail is not touched.** Every new table is `retail.restaurant_*`. `retail.products`, `sales`, `tenders`, `tills` and `till_sessions` get no new column, constraint or trigger. All commands check `product = restaurant` first (`product_not_enabled`).

**Common to every new table:** `organization_id` with row-level security forced and the `own_organization` policy; keys inside the organization; writes only by `retail_producer`, with column-level `UPDATE`; money in ngwee as `bigint`; `timestamptz`; a `version` on rows that change; no backfill, as all tables start empty. Forward-only (V21): a fault is fixed by a new migration.

## M1: the menu

| Table | Main columns | Rules |
| --- | --- | --- |
| `restaurant_menu_groups` | `name` (1–40), `position`, `status` | An active name is used once, ignoring case. Retired is final |
| `restaurant_menu_items` | `product_ref` (key), `group_id` (may be empty: "Other"), `station` (`kitchen`, `bar`), `position`, `version` | A dish is still a product, with its name, price and stock there. This row only adds the menu facts. A product without one shows under "Other", made in the kitchen, so today's menu keeps working |
| `restaurant_choices` | `name` ("How cooked?"), `status` | One list for the restaurant, so a question is typed once and used on many dishes |
| `restaurant_choice_options` | `choice_id`, `name` ("Medium"), `price_change_minor` (0 or more), `position`, `status` | 1 to 20 active options |
| `restaurant_menu_item_choices` | `product_ref`, `choice_id`, `position` | Up to 5 questions a dish. Each needs exactly one answer |
| `restaurant_menu_absences` | `branch_ref`, `product_ref`, `day`, who and when, `ended_at` | "Off today": for one branch, until the day ends in Lusaka or someone puts it back. Taking a dish off the menu for good stays the product's own on or off |
| `restaurant_order_line_choices`, `restaurant_bill_line_choices` | line, option, and the names and price as they were | Records only: never changed, like extras |

Changes to what exists:

- `restaurant_kitchen_ticket_lines` gets a nullable `station`, filled by the database on new tickets (a later change to a line goes where it was first sent), so the kitchen and the bar can each read their own. Old tickets stay empty and read as kitchen.
- The check that a bill line's unit price is its base plus its extras is replaced by one that also adds its choices. Rows without choices give the same result.
- A changed answer is owed to the kitchen, as a changed extra is, and a line's answers are changed by a new record (`set_choices`).
- A line for a dish with questions is refused `choice_required` until each is answered. A dish off today is refused `dish_off_today`.

Permission: `catalogue.manage` (Owner, Manager), as for products. "Off today" needs the same (Proposed).

## M2: one bill, several payments

Today a split makes 2 to 20 separate bills, each whole line on one part, fixed before anyone pays. That can't share a dish, or split again after someone has paid. So the split moves from the bill to its payments:

| Table | Main columns | Rules |
| --- | --- | --- |
| `restaurant_bill_shares` | `bill_id`, `kind` (`items`, `equal`, `all`), `amount_minor`, `state` (`held`, `paid`, `released`), `held_until`, `receipt_number`, tax part, who made it (staff or guest) | What one person is paying |
| `restaurant_bill_share_items` | `share_id`, `line_no`, `unit_no`, `amount_minor` | Which dish, and how much of it. "2 × bream" is two units, so each can be paid or shared alone |
| `restaurant_bill_tenders.share_id` (new, nullable) | | A payment pays exactly one share |

How your rules are kept, by the database as well as the code:

1. **Never more than is owed.** Making or paying a share locks the bill. A check at commit refuses if held plus paid shares pass the bill's total, or if the parts of one dish pass its price.
2. **No money lost or made by rounding.** A share is rounded down to the ngwee and the last payer takes what is left. K 100.00 by three is 33.33, 33.33 and 33.34. A shared dish works the same way. The tax parts add up to the bill's tax in the same way.
3. **Several partial payments.** Any number up to 50 shares a bill. "Equally" divides what is still owed at that moment.
4. **The bill stays open until fully paid.** Only then does the order close, the table free and stock move, as today.
5. **Two people can't pay the same thing.** A share is held for 10 minutes (decided by Mwapsam 1 Jan 2027), then released.
6. **Items, then equally, but not back.** Once someone has paid an equal share, nobody can say which dishes are left, so the rest is paid equally or all by one.

Each payment gets its own receipt number, as each part does now. A bill with a payment still can't be voided. Bills already split the old way are finished the old way: `split_id` and its rules stay. The old split call is retired only when no app uses it.

## M3: guests

| Table | Main columns | Rules |
| --- | --- | --- |
| `restaurant_guest_settings` | `branch_ref` (key), `mode` (`off`, `menu`, `order`), `till_id`, `version` | One row a branch, `off` by default. The till must be active and in that branch. Every change is audited |
| `restaurant_table_codes` | `table_id` (empty for a menu-only code), `code`, `status` (`active`, `revoked`), who and when | 128 random bits. One active code a table. Replacing it stops the old one at once |
| `restaurant_sittings` | `table_id`, `till_session_id`, `order_id`, `state` (`waiting`, `open`, `closed`), who confirmed and closed it, `close_reason` | One live sitting a table. Closed is final |
| `restaurant_guest_phones` | `sitting_id`, `token_hash`, `joined_at`, `blocked_at` | A random token on the guest's phone; only its hash is kept. **No name, number or location is asked for or stored** |
| `restaurant_guest_orders` | `sitting_id`, `guest_phone_id`, `state` (`waiting`, `accepted`, `refused`, `withdrawn`), who decided, reason | The phone makes the id, so a retry is the same order |
| `restaurant_guest_order_lines` | dish, quantity, extras, choices, `note` (140), price as shown | Records only |

Changes to what exists: order lines and kitchen tickets must name the staff member who recorded them. A guest order that goes straight to the kitchen has none, so that column becomes nullable and `guest_order_id` is added, with a check that exactly one is set. Existing rows all pass.

**An order's way to the kitchen**

1. The guest scans. If the branch's till isn't open for orders, they see the menu only.
2. The first order opens a sitting as `waiting`. Staff see "Awaiting waiter confirmation"; nothing reaches the kitchen.
3. A waiter confirms. In one transaction the sitting opens, the order is created in the QR-order till's session, the dishes are added and the kitchen ticket is made. Or they refuse, and the sitting closes.
4. Later orders from that sitting do the same without a waiter.
5. Making the bill stops new orders. The sitting closes when the bill is fully paid, or when staff close it. It can't be closed while an order is open or a bill unpaid. After that the guests' tokens are refused `sitting_closed`, and a new scan starts a new sitting, confirmed again.

**The till:** guest orders are taken only while the chosen till's session is `open`; counting the drawer stops them at once. A till with an unfinished order or unpaid bill already can't close; an order waiting for confirmation will hold it too (`guest_orders_waiting`). Choosing another till moves new sittings only.

**Security:** the code gives the organization, the way a till's connect code does; nothing from the guest names one. A guest can reach only their own sitting. A new transaction runner in `crates/tx` sets the guest and organization, with no staff permission. Limits per code, phone and address; at most 20 lines an order and one waiting order a phone (approved by Mwapsam 2 Jan 2027). Codes and tokens are never logged.

**Payment:** no table, state or call here starts a payment. A guest's share only tells staff who is paying what; money is recorded by staff, as a recorded tender, or as cash for a whole bill. A test will prove that no guest call can record a payment. Paying online would be a Phase 5 migration after G5.

## What this changes in earlier decisions

| Earlier decision | Change |
| --- | --- |
| An order is read and changed only at its own till (V5, 26 Dec) | Guest orders sit at the QR-order till, so waiters at any till of the branch may confirm them, add to them, send them and make the bill. Orders taken by staff keep today's rule |
| A split is whole lines or equal parts, 2 to 20, voided together (V5, 26 Dec) | Replaced by shares (M2) |
| Modifiers are one list for every dish (V5, 26 Dec) | Kept for extras. Choices are added beside them |

**Cash for a guest order goes into the QR-order till only**, taken by the person who opened it. That is the existing rule, and it is what keeps the drawer count right. A waiter's own phone can't take that cash.

## Questions answered with the approval (all as recommended)

1. **A second phone at the same table.** Someone with a photo of the code could join a sitting that is already confirmed and send food to the kitchen. **Recommended:** a waiter confirms each new phone's first order, not only the table's first. The other choice is to confirm once a sitting, and accept that risk.
2. **A table a waiter is already serving.** Its order sits at the waiter's till, and a table has one order. **Recommended:** the guest sees the menu and "Your waiter is taking this table's order". The other choice is to add guest dishes to the waiter's order, which breaks "all QR orders go to one till".
3. **When the till opens again.** **Recommended:** if the chosen till closes at night, QR ordering starts again when that same till is next opened, with no need to choose it again.

## Tests written before the code

- Both products: every new call refused for a Retail organization; the whole Retail suite unchanged.
- Shares: two phones paying the last of a bill at once; every split of awkward totals adds up exactly; a dish shared by three; a released hold.
- Guests: another sitting's, table's and organization's data are not found; revoked code; closed sitting; closed and counting till; the same order sent twice; confirm and refuse at the same moment.
- Real PostgreSQL with the real roles for every constraint and trigger above; a migration run over a database with existing orders, tickets and split bills.

## Six points checked

Asked for by Mwapsam on 31 Dec 2026. "Today" is what the deployed schema does. "M1" is written and tested. M2 and M3 are design only.

### 1. Foreign keys and ownership

Every key carries `organization_id`, so a row can't point at another organization's, and row-level security is forced on every table.

| From | To | Held by |
| --- | --- | --- |
| Till session → till; order → till session and table; bill → order, session and till | same organization | Foreign keys, today |
| Till, table, session → branch | the branch exists and is open | **The command only.** Branches belong to `shared`, and no foreign key crosses schemas (04 §8.4). A till's or table's branch can never be changed: no role may update it |
| Order's table and its till are in **one branch** | | **The command only, today.** The database would accept a table from another branch of the same organization. **New:** M3 adds a trigger that refuses it, for staff and guest orders |
| Menu item, absence → product; answer → its own question's option | same organization | Foreign keys, M1 |
| Off today → branch | as above | The command (M1's API) |
| QR setting → till | active, and in that branch | Foreign key and a trigger, M3 |
| Table code, sitting → table; sitting → till session | the session is the branch's QR till's, open, in the table's branch | Foreign keys and a trigger, M3 |
| Guest phone → sitting; guest order → sitting **and** phone | the phone belongs to that same sitting | One foreign key over both columns, M3 |
| Order made from a sitting | same table, same session | Trigger, M3 |

### 2. Guest orders: no duplicates

| What happens | What stops a duplicate |
| --- | --- |
| The guest taps Send twice, or no answer came | The phone makes the order's id once and keeps it. The id is the primary key. The same id with the same dishes returns the first answer; with other dishes it is refused |
| The id belongs to someone else | Refused in the same words as an unknown id, so nothing is learned |
| Two different orders before a waiter has looked | One waiting order a phone: a partial unique index |
| Two waiters confirm at once | The guest order's row is locked. It leaves `waiting` once, and accepted is final. The second waiter gets the first one's result |
| The same dishes added twice to the table's order | A unique index: each guest line becomes at most one order line |
| The kitchen told twice | Unique index: one ticket for each accepted guest order |
| Half of it done | Accepting, adding the dishes and the ticket are one transaction |
| The browser lost its token | It joins as a new phone, so a waiter confirms its first order and can see the repeat |

A guest who really sends the same dish twice, as two orders, gets two. That can't be told apart from wanting more, so the web app shows what was already sent.

### 3. Shared bills and the ngwee

Whole ngwee only. A bill of K 100.01:

| Case | Shares | Sum |
| --- | --- | --- |
| Three equally | 33.33, 33.33, **33.35** | 100.01 |
| One pays 40.00 first, then the rest by two | 40.00, 30.00, **30.01** | 100.01 |
| A K 50.00 dish shared by three, the other K 50.01 by one of them | 16.66, 16.66, **16.68** + 50.01 | 100.01 |

- Each share is rounded down; the last takes what is left, at most one ngwee less than the number of people. The last share is worked out from what is owed when it is made, never from the first split.
- If a hold runs out, what it held is owed again and the next share counts it.
- **New:** tax is shared by running total: each share gets the tax on everything up to and including it, less what earlier shares got. The parts always add up to the bill's tax, and none is negative.
- **Decided by Mwapsam, 31 Dec 2026, after the approval:** a split is paid by card or mobile money only, which can pay any amount exactly. So shares are exact to the ngwee, with no whole-kwacha rounding, and M2 no longer waits for DEC-37 (still Open for cash). Cash pays a whole bill in one payment, never part of one; M2's database check refuses it. Before G5 these are payments made outside ScanPay and recorded by staff (`recorded_external`), so paying a split needs `POS_RECORDED_TENDERS` on. Bills already split the old way are finished the old way, cash included.

### 4. The database refuses overpayment

Today, the bill's row is locked, and a payment that would pass the total is refused by a trigger; a bill becomes paid only when its payments equal the total exactly. Both stay. M2 adds:

- making a share locks the same row, then refuses if held plus paid passes the total;
- **New:** the same check for each unit of each dish, so two phones can't both take the last part of one;
- a payment names a held share of the same bill and equals its amount. It is cash only when that share is the whole bill (cash received may be more; the change is recorded);
- one share is paid at most once: a unique index;
- at commit, a paid bill's paid shares equal its total, and none is still held.

The tests write to the tables directly, as the API's own role, so they prove the database refuses even if the code is wrong. One has two connections paying the last share at once.

### 5. Changing the QR till, and opening it again

The setting names the **till**. Each sitting is tied to that till's **session**.

| What happens | Result |
| --- | --- |
| The till is closed at night and opened the next day | A new session on the same till. QR ordering starts by itself |
| The till is counting, or closed | New guest orders are refused `ordering_closed`; the menu can still be seen. The check and the start of counting lock the same session row, so none slips in between |
| Till A is changed to till B | New sittings go to B, once B is open. Sittings already on A finish on A, with their orders, bill and cash. Nothing moves between drawers |
| Till A closes with guests still eating | It can't: an open order, an unpaid bill or a waiting guest order holds it |
| B is closed when it is chosen | Allowed. The setting is saved, and ordering starts when B opens |
| Two managers change it at once | The `version` refuses the second, who sees the first's choice |
| The chosen till is switched off or its branch closed | Ordering stops until another till is chosen |
| Ordering is switched off | New guest orders stop at once, for open sittings too. Bills are finished as usual |

### 6. Going back, and Retail's data

- **If a migration fails**, it is one transaction, so nothing of it stays, and the API and worker refuse to start on a failed one.
- **After it succeeds there is no down migration** (V21, Open: forward-only). To go back, run the previous API and worker: they accept a newer schema. A real fault in the schema is fixed by a new migration. Take a database backup before each one.
- **How far back the previous API works after M1:** everything, until the first dish has a question. From then it can't add that dish or change a line that has an answer. The database refuses, so nothing wrong is stored. Before going back, take the questions off the dishes.
- **Retail:** no column, constraint, trigger, grant or row of a table a shop uses is changed. A test compares all of that before and after M1, on a database with a till, a session, a product, an order at the kitchen and a bill made afterwards. PostgreSQL keeps its own internal foreign-key check on `products` for the two new tables that point to it, as it does for sales and orders. The same test will cover M2 and M3.
- **Locks:** M1 holds writes to `products` and the Restaurant order tables for the moment it takes. Run it when shops are quiet.
