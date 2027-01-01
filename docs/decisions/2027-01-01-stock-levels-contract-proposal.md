# `GET /v1/stock`: stock levels, branch by branch

- **Status: Accepted and built, 1 Jan 2027** (decided by Mwapsam; test first; not deployed). The contract is now in `openapi.yaml`, which governs.
- **Why per branch:** each branch must be accountable for its own stock (Mwapsam). This is the reason behind U6 as amended on 27 Dec 2026.

| Question | Decided |
| --- | --- |
| Do cashiers see stock numbers? | Yes, as on a product today; at a till, its own branch's |
| Does `GET /v1/products` keep `stock_on_hand`? | Until stock is per branch, then it is dropped: one number has no clear meaning with several branches |
| Build it now or with stock per branch? | With stock per branch. Until then a product's `stock_on_hand` is all there is |

## Why it is needed

A till keeps a copy of the catalogue and asks `GET /v1/products?changed_since=` for changes. A stock movement is deliberately not a product change (decided 27 Dec 2026), or every sale would make every till read products again. So the copy's `stock_on_hand` goes out of date, and nothing tells a till which levels moved. This endpoint does that, and only that.

## The contract

`GET /v1/stock?changed_since=…&branch_id=…&cursor=…&limit=…`

| Parameter | Meaning |
| --- | --- |
| `changed_since` | An `as_of` this endpoint returned. Only levels that changed since, including products whose tracking stopped. Left out: every tracked product |
| `branch_id` | One branch's levels, for a member's token. Left out: every branch's. A till always gets its own branch's and may not ask for another's |
| `cursor`, `limit` | As for products: 1 to 500 a page, 100 by default |

```json
{
  "levels": [
    {
      "product_id": "0193f6a0-0000-7000-8000-000000000001",
      "branch_id": "0193f6a0-0000-7000-8000-000000000002",
      "tracked": true,
      "on_hand": 24,
      "updated_at": "2027-01-01T09:30:00Z"
    }
  ],
  "as_of": "2027-01-01T09:31:50Z.all",
  "next_cursor": null
}
```

- **`branch_id`** is always present, and a product has one level a branch. An app matches levels on both ids.
- **`on_hand`** is whole units and may be below zero; it is `null` when `tracked` is `false`.
- **`as_of`** says when the levels were read, 10 seconds early as for products, and for which branch. Send it back unchanged. One read for another branch is refused `full_read_needed` (`409`): a till moved to another branch has none of that branch's levels, so it reads them all. Otherwise a level may come twice, never be missed.
- **Order:** by product, then branch. Pages don't shift when a sale moves a level.
- It says how many there are, never why: the reasons are in `GET /v1/products/{id}/stock/movements`.

**Who:** `catalogue.read`, every role, with a member's token or a till's cashier token. That is who sees `stock_on_hand` on a product today.

**Refusals:** `invalid_request` and `changed_since_invalid` (`400`), `branch_not_found` (`404`: closed, another organization's, or at a till any branch but its own), and the usual sign-in, membership and rate-limit answers.

## What the Android app needs to know

- `stock_on_hand` leaves `GET /v1/products` when this arrives. Deploy this endpoint first, move the app to it, then drop the field, so no till goes without a number.
- Stock will be counted again in each branch. Nothing is moved to a branch silently (27 Dec 2026).

## Changing stock

Counting, receiving, adjusting, stopping and the history take a `branch_id` too. A till uses its own branch. A member may leave it out only while the business has one active branch; with more the answer is `branch_required`, so stock never lands in a branch nobody chose.

## Also decided, 1 Jan 2027 (Mwapsam)

- **Returned goods go back to the branch that sold them.** Customers take goods back to the store they got them from.
- **No transfers between branches.** Most businesses are single shops without complicated logistics. If goods do move, a manager takes them out of one branch and adds them to the other, each with a reason.

## Left as it is

- Closing a branch doesn't touch its stock: the levels stay on record, and can't be changed while it is closed. Move goods out first.
- A several-branch business's total from before this migration is kept in the database, but no endpoint shows it.
