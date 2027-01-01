# Testing the API by hand

The API contract is [openapi.yaml](openapi.yaml): every endpoint built so far, with its request, responses and refusal codes. A test fails if a mounted route is missing from it (`every_route_is_documented_in_the_openapi_document` in `apps/api/src/main.rs`). Update it in the same change as any endpoint.

This page walks through the endpoints on your own machine, from sign-in to choosing an organization.

## Endpoints built so far

| Endpoint | What it does | Needs a token? |
| --- | --- | --- |
| `GET /health` | Says the API is up | No |
| `POST /v1/auth/otp` | Sends a one-time code to a phone | No |
| `POST /v1/auth/otp/verify` | Checks the code, registers the device's key, starts a session | No |
| `POST /v1/sessions/refresh` | Swaps a refresh token for new tokens | No (takes the refresh token) |
| `POST /v1/organizations` | ScanPay staff register a business with its owner's phone and TPIN; the owner accepts it | Yes (staff holding `register_business`), plus `Idempotency-Key` |
| `GET /v1/me/founding-claims` · `POST /v1/founding-claims/{id}/accept` | The owner's registrations; accepting makes them the Owner (through the worker) | Yes; accept needs `Idempotency-Key` |
| `GET /v1/me/organizations` | The organizations you belong to, with your role, to choose one for the session | Yes |
| `POST /v1/sessions/organization` | Chooses the organization the session works in | Yes |
| `POST /v1/tills` | Creates a till (Owner, Manager) | Yes, bound to an organization, plus `Idempotency-Key` |
| `GET /v1/tills` | Lists the organization's tills (every role) | Yes, bound to an organization |
| `GET /v1/tills/current` | The terminal's own till and the product its business runs | The cashier token |
| `POST /v1/device-enrollment-codes` | Issues a 10-minute, single-use code for one till (Owner, Manager) | Yes, bound to an organization, plus `Idempotency-Key` |
| `POST /v1/devices` | A terminal enrolls with the code and its key | No (the code is the credential) |
| `GET /v1/devices` · `DELETE /v1/devices/{id}` | Lists or revokes devices (Owner, Manager) | Yes, bound to an organization; revoke also needs `Idempotency-Key` |
| `POST /v1/devices/{id}/challenges` | A challenge for the terminal to sign (2 minutes) | Yes, or none for a shared till (slice 1) |
| `POST /v1/me/pin` | Sets or changes your 4-digit PIN, within 15 minutes of signing in with a code | Yes, plus `Idempotency-Key` |
| `POST /v1/devices/{id}/sign-in-list` | Who may sign in at this till | No (the till's signed challenge) |
| `POST /v1/cashier-sessions/pin` | Starts a cashier session with a PIN; answers a `cashier_token` | No (the till's signed challenge and the PIN), plus `Idempotency-Key` |
| `POST /v1/cashier-sessions` | Starts a cashier session on the terminal; answers a `cashier_token` (Owner, Manager, Cashier) | Yes, bound to an organization, plus `Idempotency-Key` |
| `DELETE /v1/cashier-sessions/current` | Signs the cashier out | The cashier token, plus `Idempotency-Key` |
| `POST /v1/tills/{id}/sessions` · `POST /v1/till-sessions/{id}/close` | Opens a till session with a float; counts and closes it | The cashier token, plus `Idempotency-Key` |
| `GET /v1/till-sessions/current` | The live session of the terminal's till | The cashier token |
| `POST /v1/products` · `PATCH /v1/products/{id}` | Creates a product; changes its name, price, SKU, barcode or active flag (Owner, Manager) | Yes, bound to an organization, plus `Idempotency-Key` |
| `GET /v1/products` | Lists the catalogue, 100 a page (`?cursor=`, `?limit=` up to 500, `?active=true`) | Yes, bound to an organization, or the cashier token |
| `POST /v1/sales` | Creates an open sale with its lines; answers the payable amount (the till session's opener) | The cashier token; the sale id is the key, so no `Idempotency-Key` |
| `POST /v1/sales/{id}/tenders` · `POST /v1/sales/{id}/void` | Tenders a sale in cash (completes it, issues its receipt number); voids an open sale with a reason | The cashier token, plus `Idempotency-Key` |
| `GET /v1/sales/{id}` | A sale with its lines, tender and receipt number | Yes, bound to an organization (`sale.read`), or the cashier token |
| `GET /v1/sales` | Sale summaries with the cash refunded on each, newest first, 50 a page (`?cursor=`, `?limit=` up to 200, `?till_session_id=`, `?state=`) | Yes, bound to an organization (`sale.read`), or the cashier token |
| `GET /v1/receipts/{number}` | A receipt's data, to show or print, with what was returned and refunded | Yes, bound to an organization (`sale.read`), or the cashier token |
| `POST /v1/receipts/{number}/reprints` | Records a reprint, numbered per receipt ("REPRINT 2") | The cashier token, plus `Idempotency-Key` |
| `GET /v1/cashier-sessions` · `POST /v1/cashier-sessions/{id}/revoke` | Lists the active cashier sessions; ends one, for example for a lost terminal (Owner, Manager) | Yes, bound to an organization; revoke also needs `Idempotency-Key` |
| `GET /v1/approvals` · `POST /v1/approvals/{id}/approve` · `/reject` | Pending cash-up variances; approve or reject one with a reason, never your own count (Owner, Manager) | Yes, bound to an organization; deciding also needs `Idempotency-Key` |
| `POST /v1/invitations` · `GET /v1/invitations` · `POST /v1/invitations/{id}/revoke` | Invites a phone with a role; lists or withdraws pending invitations (Owner; Manager for Cashier and Viewer) | Yes, bound to an organization; writes need `Idempotency-Key` |
| `GET /v1/me/invitations` · `POST /v1/invitations/{id}/accept` | The invitee's own invitations; accepting makes them a member | Yes (no organization needed); accept needs `Idempotency-Key` |
| `GET /v1/members` · `POST /v1/members/{id}/role` · `/suspend` · `/reinstate` · `/remove` | Lists members, with their names; changes a role; suspends, reinstates or removes one | Yes, bound to an organization; writes need `Idempotency-Key` |

Every error is `{ "code", "message", "request_id" }`. Branch on `code`; messages may change.

## Browse the docs

With `SCANPAY_ENV=local` (or `dev`), the running API serves this contract as a Swagger UI page at **http://127.0.0.1:3000/docs**, with "Try it out" against the same API (the spec itself is at `/docs/openapi.yaml`). Click **Authorize** and paste an `access_token` for the endpoints that need one. The page loads Swagger UI from the jsDelivr CDN, so it needs internet access. Staging and production answer 404.

## Use an API client instead

Postman, Insomnia and Bruno can import `docs/api/openapi.yaml` and build a request for every endpoint. Set the base URL to `http://127.0.0.1:3000`. For the endpoints that need a token, paste the `access_token` as a Bearer token. The verify step still needs a device key and proof: make them with steps 1 and 3 below.

## One-time setup

Add these to your `.env` (never commit it):

```sh
SCANPAY_ENV=local
# Choose ONE way to get sign-in codes (config refuses both together):
# a) every code is this one, and nothing is sent. Refused outside local.
AUTH_LOCAL_OTP_CODE=123456
# b) or, instead of (a), random codes by SMS through Africa's Talking's sandbox:
# AFRICAS_TALKING_API_KEY=<your sandbox API key>
# AFRICAS_TALKING_USERNAME=sandbox
# The worker's login, for running the worker (it makes founders Owner).
WORKER_DATABASE_URL=postgres://scanpay_worker:<SCANPAY_DB_WORKER_PASSWORD>@127.0.0.1:5432/scanpay
```

`AUTH_HASH_KEY` and `PIN_PEPPER` must already be set, each its own `openssl rand -base64 32`; the API refuses to start without either.

**Going live** needs no code change: set `AFRICAS_TALKING_USERNAME` to your live app's username, `AFRICAS_TALKING_API_KEY` to that app's key, and optionally `AFRICAS_TALKING_SENDER_ID` to a registered sender ID. The API logs which one it uses at startup. Live messages are real and billed. Config refuses `sandbox` when `SCANPAY_ENV=production`.

With option (b), the code arrives as an SMS in Africa's Talking's sandbox simulator (in your Africa's Talking account, sandbox app), not on a real phone: open the simulator with the phone number you send to `POST /v1/auth/otp`, read the code there, and use it in step 4 instead of `123456`. The text reads "123456 is your Scanpay sign-in code. It expires in 5 minutes. Never share it." If sending fails, the API answers `503 otp_not_sent` and its log says why: an HTTP status (401 is a wrong key or a key from another app), a recipient `statusCode` (403 is an invalid number, 405 is insufficient balance on a live account), or `unreachable`. Nothing reads `WORKER_DATABASE_URL` itself; the commands below pass it in as `DATABASE_URL`, as for `MIGRATOR_DATABASE_URL`.

## Start everything

On Linux, macOS or Git Bash, follow [the README](../../README.md#start-it). In PowerShell, from the repo folder:

1. The database: `docker compose up -d`
2. Migrations, as the migrator (see [the database-roles runbook](../runbooks/database-roles.md)):
   ```powershell
   $env:DATABASE_URL = ((Select-String -Path .env -Pattern '^MIGRATOR_DATABASE_URL=').Line -split '=', 2)[1]; cargo run -p migrate; Remove-Item Env:DATABASE_URL
   ```
3. The API, in its own terminal: `cargo run -p api`. It listens on `API_BIND_ADDR` (default `127.0.0.1:3000`).
4. The worker, in another terminal:
   ```powershell
   $env:DATABASE_URL = ((Select-String -Path .env -Pattern '^WORKER_DATABASE_URL=').Line -split '=', 2)[1]; cargo run -p worker; Remove-Item Env:DATABASE_URL
   ```

The API and the worker refuse to start until every migration is applied ("schema not current"): run step 2 again after pulling new migrations.

## Walk-through

Use a Linux shell, or Git Bash on Windows: it needs `curl` and `openssl`. On macOS, write `base64` for `base64 -w0`. Run the steps in one Git Bash window, because later steps reuse variables from earlier ones.

```sh
API=http://127.0.0.1:3000
PHONE=+260971234567
# Pulls one string field out of a JSON response: field <name> <json>
field() { printf '%s' "$2" | sed -n "s/.*\"$1\":\"\([^\"]*\)\".*/\1/p"; }
# A new lower-case UUID, for each command's Idempotency-Key
newkey() {
  cat /proc/sys/kernel/random/uuid 2>/dev/null \
    || uuidgen 2>/dev/null | tr 'A-Z' 'a-z' | grep . \
    || powershell -NoProfile -Command "[guid]::NewGuid().ToString()" | tr -d '\r'
}
```

**0. Check the API is up.**

```sh
curl -s $API/health          # ok
```

**1. Make a device key** (once; it stands in for the phone's secure keystore):

```sh
openssl ecparam -name prime256v1 -genkey -noout -out device.pem
PUBLIC_KEY=$(openssl ec -in device.pem -pubout -outform DER 2>/dev/null | base64 -w0)
```

Keep `device.pem` out of the repo.

**2. Ask for a code.**

```sh
R=$(curl -s -X POST $API/v1/auth/otp -H 'content-type: application/json' \
  -d "{\"phone\":\"$PHONE\"}"); echo "$R"
CHALLENGE=$(field challenge_id "$R")
```

Expect `202` with `{"challenge_id":"…","expires_in":300}` for **any** number. A second request within 60 seconds gets `429 otp_cooldown`. Sign-up is closed (slice 1a): a code is sent, and a user created at step 3, only for a number that is already a user or holds a pending invitation, staff invitation or founding claim. For a fresh local database, make the phone a staff user first (`docs/runbooks/staff-grants.md`, "Create the first staff user"); with `AUTH_LOCAL_OTP_CODE` nothing is sent either way, but step 3 refuses a number nobody knows with `401 otp_invalid`.

**3. Sign the challenge and verify the code.** The proof is the device's signature of `scanpay-enroll-v1:<challenge_id>`:

```sh
PROOF=$(printf 'scanpay-enroll-v1:%s' "$CHALLENGE" | openssl dgst -sha256 -sign device.pem | base64 -w0)
R=$(curl -s -X POST $API/v1/auth/otp/verify -H 'content-type: application/json' -d "{
  \"challenge_id\":\"$CHALLENGE\", \"phone\":\"$PHONE\", \"code\":\"123456\",
  \"device\":{\"public_key\":\"$PUBLIC_KEY\",\"proof\":\"$PROOF\"},
  \"display_name\":\"Test Owner\"}"); echo "$R"
TOKEN=$(field access_token "$R"); REFRESH=$(field refresh_token "$R")
```

Expect `200` with tokens, and `"new_user":true` if this signed up an invited number (a new user must send `display_name`: without it, `400 display_name_required`, and the same code works again with one). A code works once: verifying it again gets `401 otp_invalid`, so start again from step 2.

**4. Register a business and accept it.** ScanPay registers businesses (slice R1): give your user the `register_business` grant first (`docs/runbooks/staff-grants.md`, "Give a grant"). On a developer's machine you can register your own phone as the owner, then accept the registration yourself. Each new command needs a new lower-case UUID as its key:

```sh
KEY=$(newkey)
R=$(curl -s -X POST $API/v1/organizations -H 'content-type: application/json' \
  -H "authorization: Bearer $TOKEN" -H "idempotency-key: $KEY" \
  -d "{\"legal_name\":\"Kabwe Traders Ltd\",\"trading_name\":\"Kabwe Mart\",\"owner_phone\":\"$PHONE\",\"tpin\":\"1000000001\"}"); echo "$R"
ORG=$(field organization_id "$R")
CLAIM=$(field founding_claim_id "$R")
curl -s $API/v1/me/founding-claims -H "authorization: Bearer $TOKEN"; echo
curl -s -X POST $API/v1/founding-claims/$CLAIM/accept -H "authorization: Bearer $TOKEN" \
  -H "idempotency-key: $(newkey)"; echo
```

Expect `201` with `organization_id` and `founding_claim_id`, the claim listed, then the acceptance. Without the grant, `403 not_permitted`. The business runs Retail; for another product add `"product":"restaurant"` (or `transit`) to the body, because it can't be changed later. Sending the same key and body again returns the same result; the same key with a different body gets `409 idempotency_conflict`.

**5. Choose the organization.** The worker makes you its Owner a moment after you accept, so it must be running:

```sh
R=$(curl -s -X POST $API/v1/sessions/organization -H 'content-type: application/json' \
  -H "authorization: Bearer $TOKEN" -d "{\"organization_id\":\"$ORG\"}"); echo "$R"
ORG_TOKEN=$(field access_token "$R"); ORG_REFRESH=$(field refresh_token "$R")
```

Expect `200` with tokens and `organization_id`. Use `ORG_TOKEN` for commands in that organization. `403 not_permitted` straight after accepting means the worker hasn't run yet: check it's running and try again.

**6. Create and list tills.** Needs the migration `20261218000003` applied.

```sh
TILL_KEY=$(newkey)
curl -s -X POST $API/v1/tills -H 'content-type: application/json' \
  -H "authorization: Bearer $ORG_TOKEN" -H "idempotency-key: $TILL_KEY" \
  -d '{"code":"T01","name":"Front counter"}'; echo
curl -s $API/v1/tills -H "authorization: Bearer $ORG_TOKEN"; echo
```

Expect `201` with `till_id`, then `200` with `{"tills":[…]}`. The same code again gets `409 till_code_taken`. With `TOKEN` (no organization chosen) both answer `403 organization_not_selected`.

**7. Enroll a terminal.** Needs migrations `20261218000004` and `20261218000005`. Issue a code for the till from step 6, then play the terminal with a second key pair (keep `terminal.pem`):

```sh
TILL=$(curl -s $API/v1/tills -H "authorization: Bearer $ORG_TOKEN" | sed 's/.*"till_id":"\([^"]*\)".*/\1/')
CODE_KEY=$(newkey)
R=$(curl -s -X POST $API/v1/device-enrollment-codes -H 'content-type: application/json' \
  -H "authorization: Bearer $ORG_TOKEN" -H "idempotency-key: $CODE_KEY" \
  -d "{\"till_id\":\"$TILL\"}"); echo "$R"
CODE=$(field code "$R"); REF=$(field connect_ref "$R")
curl -s -X POST $API/v1/device-enrollment-codes/check -H 'content-type: application/json' \
  -d "{\"connect_ref\":\"$REF\",\"code\":\"$CODE\"}"; echo

openssl ecparam -name prime256v1 -genkey -noout -out terminal.pem
TPUB=$(openssl ec -in terminal.pem -pubout -outform DER 2>/dev/null | base64 -w0)
TPROOF=$(printf 'scanpay-device-enroll-v2:%s:%s' "$REF" "$CODE" | openssl dgst -sha256 -sign terminal.pem | base64 -w0)
curl -s -X POST $API/v1/devices -H 'content-type: application/json' \
  -d "{\"connect_ref\":\"$REF\",\"code\":\"$CODE\",\"public_key\":\"$TPUB\",\"proof\":\"$TPROOF\",\"name\":\"Counter 1\",\"kind\":\"countertop\"}"; echo
curl -s $API/v1/devices -H "authorization: Bearer $ORG_TOKEN"; echo
```

Expect `201` with `code` (6 digits), `connect_ref` and `expires_at`, then `200` naming your business and branch, then `201` with `device_id`, then the device listed `active` with its name and kind. Needs migration `20261228000010` too. The code works once, for 10 minutes; a different key with the same code gets `401 code_used`. Five wrong codes at the branch within 15 minutes cancel its codes and a new code gets `409 enrollment_locked` (change the reference with `POST /v1/branches/<id>/connect-ref` to end it); 30 wrong from your machine within 15 minutes get `429 rate_limited` until they age out. Revoke with `curl -s -X DELETE $API/v1/devices/<device_id> -H "authorization: Bearer $ORG_TOKEN" -H "idempotency-key: <new uuid>"`.

**8. Sign in at the till and run a till session.** Needs migrations `20261218000006` and `20261218000007`, the terminal from step 7 (`terminal.pem`) and a fresh `ORG_TOKEN` (step 12 refreshes it). The terminal signs a challenge, you start a cashier session with your own token, and POS requests then carry the cashier token:

```sh
DEVICE=$(field device_id "$(curl -s $API/v1/devices -H "authorization: Bearer $ORG_TOKEN")")
C=$(curl -s -X POST $API/v1/devices/$DEVICE/challenges -H "authorization: Bearer $ORG_TOKEN"); echo "$C"
CHALLENGE=$(field challenge "$C")
SIG=$(printf 'scanpay-cashier-session-v1:%s' "$CHALLENGE" | openssl dgst -sha256 -sign terminal.pem | base64 -w0)
S=$(curl -s -X POST $API/v1/cashier-sessions -H 'content-type: application/json' \
  -H "authorization: Bearer $ORG_TOKEN" -H "idempotency-key: $(newkey)" \
  -d "{\"device_id\":\"$DEVICE\",\"challenge\":\"$CHALLENGE\",\"signature\":\"$SIG\"}"); echo "$S"
CASHIER=$(field cashier_token "$S")

O=$(curl -s -X POST $API/v1/tills/$TILL/sessions -H 'content-type: application/json' \
  -H "authorization: Bearer $CASHIER" -H "idempotency-key: $(newkey)" \
  -d '{"currency":"ZMW","float_minor":50000}'); echo "$O"
SESSION=$(field till_session_id "$O")
curl -s $API/v1/till-sessions/current -H "authorization: Bearer $CASHIER"; echo
curl -s -X POST $API/v1/till-sessions/$SESSION/close -H 'content-type: application/json' \
  -H "authorization: Bearer $CASHIER" -H "idempotency-key: $(newkey)" \
  -d '{"currency":"ZMW","counted_cash_minor":49500}'; echo
curl -s -X POST $API/v1/till-sessions/$SESSION/close -H 'content-type: application/json' \
  -H "authorization: Bearer $CASHIER" -H "idempotency-key: $(newkey)" \
  -d '{"currency":"ZMW","counted_cash_minor":50000}'; echo
curl -s -X DELETE $API/v1/cashier-sessions/current -H "authorization: Bearer $CASHIER" \
  -H "idempotency-key: $(newkey)"; echo
```

Expect `201` with a `challenge`, then `201` with a `cashier_token` (keep it out of logs), then the session `open` (the expected cash is `null` for a cashier, 50000 for an Owner or Manager). The first count is 500 ngwee short: `409 variance_needs_approval`, with the figures for an Owner or Manager only, and the session is held in `counting`. The recount matches and closes it. After signing out, the cashier token gets `401`. A challenge works once, for 2 minutes; your user token is not a cashier token, and a cashier token is not a user token.

**8b. Sign in at the till with a PIN** (slice 1). Needs migrations `20261228000006` and `20261228000007`, `PIN_PEPPER` set, the terminal from step 7, and a sign-in with a code less than 15 minutes old (`TOKEN` from step 3, or sign in again). Set your PIN on "your phone", then let the till ask for a challenge with no token, list who may sign in, and start a session with your PIN:

```sh
curl -s -X POST $API/v1/me/pin -H 'content-type: application/json' \
  -H "authorization: Bearer $TOKEN" -H "idempotency-key: $(newkey)" -d '{"pin":"2580"}'; echo
C=$(curl -s -X POST $API/v1/devices/$DEVICE/challenges); CHALLENGE=$(field challenge "$C")
SIG=$(printf 'scanpay-cashier-session-v1:%s' "$CHALLENGE" | openssl dgst -sha256 -sign terminal.pem | base64 -w0)
curl -s -X POST $API/v1/devices/$DEVICE/sign-in-list -H 'content-type: application/json' \
  -d "{\"challenge\":\"$CHALLENGE\",\"signature\":\"$SIG\"}"; echo
ME=$(field user_id "$(curl -s -X POST $API/v1/devices/$DEVICE/sign-in-list -H 'content-type: application/json' -d "{\"challenge\":\"$CHALLENGE\",\"signature\":\"$SIG\"}")")
S=$(curl -s -X POST $API/v1/cashier-sessions/pin -H 'content-type: application/json' \
  -H "idempotency-key: $(newkey)" \
  -d "{\"device_id\":\"$DEVICE\",\"challenge\":\"$CHALLENGE\",\"signature\":\"$SIG\",\"user_id\":\"$ME\",\"pin\":\"2580\"}"); echo "$S"
CASHIER=$(field cashier_token "$S")
```

Expect `200` with `pin_set_at`, a challenge, `200` with `members` (you among them, `"pin_set":true`), then `201` with a `cashier_token`. `1234` or `0000` gets `400 pin_too_easy`; a sign-in older than 15 minutes, `403 fresh_sign_in_required`. A wrong PIN gets `401 pin_invalid`; the fifth wrong in a row, `403 pin_locked` (set the PIN again to unlock it); ten wrong at one till within 15 minutes, `429 pin_rate_limited` with `Retry-After`.

**9. Add products and read the catalogue.** Needs the migration `20261218000008` and a fresh `ORG_TOKEN`. Prices are in ngwee (1500 is K15.00):

```sh
P=$(curl -s -X POST $API/v1/products -H 'content-type: application/json' \
  -H "authorization: Bearer $ORG_TOKEN" -H "idempotency-key: $(newkey)" \
  -d '{"name":"Soda 500ml","unit_price_minor":1500,"currency":"ZMW","sku":"soda-500","barcode":"6001234567890"}'); echo "$P"
PRODUCT=$(field product_id "$P")
curl -s -X PATCH $API/v1/products/$PRODUCT -H 'content-type: application/json' \
  -H "authorization: Bearer $ORG_TOKEN" -H "idempotency-key: $(newkey)" \
  -d '{"version":1,"unit_price_minor":1200}'; echo
curl -s "$API/v1/products?limit=100" -H "authorization: Bearer $ORG_TOKEN"; echo
```

Expect `201` with `product_id`, the SKU upper-cased and `version` 1; then `200` with the new price and `version` 2; then `{"products":[…],"next_cursor":null}`. Another product with the same SKU or barcode gets `409 sku_taken` or `409 barcode_taken`. Sending `"version":1` again gets `409 version_conflict`: read the product again and send its current version. `"sku":null` clears a SKU, and `"active":false` takes a product off sale (products are never deleted). A terminal reads what it can sell with its cashier token (sign in again as in step 8): `curl -s "$API/v1/products?active=true" -H "authorization: Bearer $CASHIER"`. A Cashier's own token can read but not write (`403 not_permitted`).

**10. Sell: create a sale, tender it, void another.** Needs the migration `20261218000009`, the product from step 9 (now K12.00) and a cashier signed in at the till as in step 8 (a new challenge gives a new `CASHIER`). The device makes each sale id, a UUID v7 used within 10 minutes; `newsale` makes one from the clock:

```sh
newsale() { ms=$(($(date +%s%N)/1000000)); r=$(newkey | tr -d '-'); h=$(printf '%012x' $ms)
  printf '%s-%s-7%s-8%s-%s\n' ${h:0:8} ${h:8:4} ${r:13:3} ${r:17:3} ${r:20:12}; }
O=$(curl -s -X POST $API/v1/tills/$TILL/sessions -H 'content-type: application/json' \
  -H "authorization: Bearer $CASHIER" -H "idempotency-key: $(newkey)" \
  -d '{"currency":"ZMW","float_minor":10000}'); SESSION=$(field till_session_id "$O")
SALE=$(newsale)
curl -s -X POST $API/v1/sales -H 'content-type: application/json' -H "authorization: Bearer $CASHIER" \
  -d "{\"sale_id\":\"$SALE\",\"lines\":[{\"product_id\":\"$PRODUCT\",\"quantity\":2}]}"; echo
curl -s -X POST $API/v1/sales/$SALE/tenders -H 'content-type: application/json' \
  -H "authorization: Bearer $CASHIER" -H "idempotency-key: $(newkey)" \
  -d '{"currency":"ZMW","payable_minor":2400,"cash_received_minor":5000,"change_minor":2600}'; echo
OTHER=$(newsale)
curl -s -X POST $API/v1/sales -H 'content-type: application/json' -H "authorization: Bearer $CASHIER" \
  -d "{\"sale_id\":\"$OTHER\",\"lines\":[{\"product_id\":\"$PRODUCT\",\"quantity\":1}]}"; echo
curl -s -X POST $API/v1/sales/$OTHER/void -H 'content-type: application/json' \
  -H "authorization: Bearer $CASHIER" -H "idempotency-key: $(newkey)" -d '{"reason":"customer left"}'; echo
curl -s $API/v1/sales/$SALE -H "authorization: Bearer $ORG_TOKEN"; echo
curl -s -X POST $API/v1/till-sessions/$SESSION/close -H 'content-type: application/json' \
  -H "authorization: Bearer $CASHIER" -H "idempotency-key: $(newkey)" \
  -d '{"currency":"ZMW","counted_cash_minor":12400}'; echo
```

Expect `201` with the sale `open` and `payable_minor` 2400 (2 × K12, priced by the server); then `200` with it `completed`, the tender and a `receipt_number` such as `B01-T01-000001`; then the second sale `open` and `200` with it `voided` (no receipt number, ever); then the sale read back with your own token; then the session `closed`, since the expected cash is the float plus K50 received less K26 change. Closing while a sale is still open gets `409 open_sales_remain`. Sending the same sale id with other lines, or the same key with another body, gets `409 idempotency_conflict`; the same id or key and body returns the stored answer. Wrong figures get `409 total_mismatch` or `409 change_mismatch`, too little cash `422 underpaid`, and nothing is recorded. A tendered sale can't be voided (`409 sale_has_tender`).

**11. Receipts, reprints and the sales list.** Needs the migration `20261218000010` and the completed sale from step 10. A reprint is recorded at the till with the cashier token, and the till needs no open session:

```sh
NUMBER=$(field receipt_number "$(curl -s $API/v1/sales/$SALE -H "authorization: Bearer $ORG_TOKEN")")
curl -s $API/v1/receipts/$NUMBER -H "authorization: Bearer $ORG_TOKEN"; echo
curl -s -X POST $API/v1/receipts/$NUMBER/reprints -H "authorization: Bearer $CASHIER" \
  -H "idempotency-key: $(newkey)"; echo
curl -s -X POST $API/v1/receipts/$NUMBER/reprints -H "authorization: Bearer $CASHIER" \
  -H "idempotency-key: $(newkey)"; echo
curl -s "$API/v1/sales?limit=50" -H "authorization: Bearer $ORG_TOKEN"; echo
curl -s "$API/v1/sales?till_session_id=$SESSION&state=completed" -H "authorization: Bearer $ORG_TOKEN"; echo
```

Expect `200` with the receipt (number, issue time, your organization's name, the till, lines, the cash tender, `reprint_count` 0 and `reprint` null); then `201` twice, with `reprint.reprint_no` 1 and then 2 and the same receipt number: no new sale and no new number. Sending the same key again returns the same reprint; the same key for another receipt gets `409 idempotency_conflict`. Then `{"sales":[…],"next_cursor":null}` with the voided and the completed sale, newest first, and then only the completed one. A Cashier reprints and reads only receipts from till sessions they opened (`403 not_permitted` on a reprint); an unknown number is `404 receipt_not_found`.

**12. Approve a cash-up variance.** Needs the migrations `20261219000003` and `20261219000004`, the worker running, and a till session as in step 10. Count short, then approve as an Owner or Manager. As the organization's only member you may approve your own count; with a second member, someone else must:

```sh
O=$(curl -s -X POST $API/v1/tills/$TILL/sessions -H 'content-type: application/json' \
  -H "authorization: Bearer $CASHIER" -H "idempotency-key: $(newkey)" \
  -d '{"currency":"ZMW","float_minor":10000}'); SESSION=$(field till_session_id "$O")
curl -s -X POST $API/v1/till-sessions/$SESSION/close -H 'content-type: application/json' \
  -H "authorization: Bearer $CASHIER" -H "idempotency-key: $(newkey)" \
  -d '{"currency":"ZMW","counted_cash_minor":9500}'; echo
sleep 2; A=$(curl -s $API/v1/approvals -H "authorization: Bearer $ORG_TOKEN"); echo "$A"
APPROVAL=$(field approval_id "$A")
curl -s -X POST $API/v1/approvals/$APPROVAL/approve -H 'content-type: application/json' \
  -H "authorization: Bearer $ORG_TOKEN" -H "idempotency-key: $(newkey)" \
  -d '{"reason":"counted twice; K5 short"}'; echo
sleep 2; curl -s $API/v1/till-sessions/current -H "authorization: Bearer $CASHIER"; echo
```

Expect `409 variance_needs_approval` with `variance_minor` -500; then one pending approval with `amount_minor` -500; then `200` with `status` `approved`; then no live session (`404`), because the worker closed it. Counting again before the approval replaces the request, and a matching recount closes the session and ends the request (`superseded`), so it no longer appears and approving it gets `409 approval_not_pending`. A Cashier gets `403 not_permitted`, and approving your own count with a second member present gets `403 self_approval`.

**13. Invite a member.** Needs the migrations `20261219000000`–`20261219000002` and a second phone that can receive a code. As the Owner, invite it as a Cashier; then sign in with that phone (steps 2–3, giving `INVITEE`), accept, and select the organization:

```sh
I=$(curl -s -X POST $API/v1/invitations -H 'content-type: application/json' \
  -H "authorization: Bearer $ORG_TOKEN" -H "idempotency-key: $(newkey)" \
  -d '{"phone":"+260970000002","role_code":"cashier"}'); INVITATION=$(field invitation_id "$I")
curl -s $API/v1/me/invitations -H "authorization: Bearer $INVITEE"; echo
curl -s -X POST $API/v1/invitations/$INVITATION/accept -H "authorization: Bearer $INVITEE" \
  -H "idempotency-key: $(newkey)"; echo
curl -s $API/v1/members -H "authorization: Bearer $ORG_TOKEN"; echo
```

Expect `201` with `invitation_id`; the invitee sees it; `201` with their `membership_id`; then two members. Suspend one with `POST /v1/members/{membership_id}/suspend` and their POS requests are refused at once; the worker then ends their cashier sessions. `GET /v1/cashier-sessions` lists live sessions, and `POST /v1/cashier-sessions/{id}/revoke` ends one.

**14. Refresh.**

```sh
curl -s -X POST $API/v1/sessions/refresh -H 'content-type: application/json' \
  -d "{\"refresh_token\":\"$ORG_REFRESH\"}"
```

Expect `200` with new tokens and the same `organization_id`. Each refresh token works once. Sending a used one again ends the whole sign-in (every session from step 3), and you must sign in again from step 2.

## Seeing status codes and request ids

Add `-i` to any `curl` command to see the status line and headers, including `x-request-id`. Send your own with `-H 'x-request-id: my-test-1'` to find the request in the API's logs.

## Behind a proxy (staging)

Sign-in, verification and refresh are limited per client address, and device-enrollment failures are counted per client address. Behind proxies, the API learns the client's address from `X-Forwarded-For`, but only from proxies listed in `API_TRUSTED_PROXIES` (IP addresses or CIDR ranges, comma-separated). With none listed, every request on staging seems to come from the Docker network's gateway, so everyone shares one count.

In the server's `.env`, next to `compose.yaml`:

1. **Always list the Docker network's gateway**, or its subnet. Find the network with `docker network ls`, then run `docker network inspect <network> --format '{{(index .IPAM.Config 0).Subnet}}'`.
2. **If a proxy on the host (nginx, Caddy) forwards Cloudflare's traffic to port 3000**, also list Cloudflare's published ranges (https://www.cloudflare.com/ips/), because that proxy adds the Cloudflare edge's address. nginx needs `proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;`. If `cloudflared` connects to port 3000 itself, the gateway alone is enough.
3. Recreate the API: `docker compose --profile staging up -d api`.

For example: `API_TRUSTED_PROXIES=172.18.0.0/16, 173.245.48.0/20, 103.21.244.0/22` (and the rest of Cloudflare's list). Addresses are never logged.

## Recorded and split tenders (V25)

`POST /v1/sales/{id}/tenders` takes one cash tender for the whole amount, as it always has. Several tenders a sale, a tender for part of the amount, and tenders the cashier records as paid outside Scanpay (`origin: recorded_external`) are accepted only when the deployment sets `POS_RECORDED_TENDERS=true`; until then they are refused `tender_kind_disabled` (422) and nothing is recorded. The setting is read at startup, so restart the API after changing it (`docker compose --profile staging up -d api` on staging). A recorded tender is the cashier's claim: Scanpay never verifies it, it is never till cash, and receipts, reports and exports label and total it apart. Turn it on only with G1's configuration record.

## Smoke-test a deployment

After each staging deploy, run the smoke suite: from GitHub, Actions → **Staging smoke** → Run workflow, or from Git Bash:

```bash
bash ops/smoke/smoke.sh https://scanpayzambia.com
```

It makes 20 checks: `/health`, the request-id rules, no docs outside local and dev, every list refusing a caller without a token, and input refused at the edge. It changes nothing, sends no SMS and never signs in, so the signed-in journeys above still need a run by hand. CI runs the same suite against the container stack on every pull request.

## When something fails

| You see | Why | Fix |
| --- | --- | --- |
| `503 otp_unavailable` | Neither `AUTH_LOCAL_OTP_CODE` nor `AFRICAS_TALKING_API_KEY` is set | Set one of them in `.env`, then restart the API. On staging (Docker Compose) only the variables listed under the service in `compose.yaml` reach the container: `docker compose --profile staging up -d api` after changing `.env` |
| No SMS arrives | The number isn't a user and holds no pending invitation or founding claim (every number gets the same `202`), or Africa's Talking refused or didn't answer (no longer reported to the caller since slice 1a) | Check the number is registered or invited. Then check the API log: `rejected with HTTP 401` means the key doesn't belong to the app named by `AFRICAS_TALKING_USERNAME`; `not delivered, recipient statusCode 403` an invalid number, `405` no balance (live); `unreachable` no network. Wait 60 s (the cooldown) before asking again |
| `429 rate_limited` on any request with a token | This user, terminal or organization passed its quota for the minute (120 per user, 120 per terminal, 1,200 per organization) | Wait the `Retry-After` seconds, then send it again with the same `Idempotency-Key`. Nothing was done. A restarted API starts the counts again |
| `429 rate_limited` on sign-in or refresh | Too many requests from this client address in ten minutes (30 code requests, 60 verifications, 120 refreshes) | Wait the `Retry-After` seconds. If it happens to everyone at once behind a proxy, the API is counting every client as the proxy's address: set `API_TRUSTED_PROXIES` (below) |
| API exits: "API_TRUSTED_PROXY is replaced by API_TRUSTED_PROXIES…" | The old single-address setting is still in `.env` | Rename it to `API_TRUSTED_PROXIES`; it now takes several addresses or CIDR ranges |
| API exits: "AFRICAS_TALKING_USERNAME is required…" | The key is set without a username | Add `AFRICAS_TALKING_USERNAME=sandbox` (or your live username) |
| API exits: "set only one of AUTH_LOCAL_OTP_CODE and AFRICAS_TALKING_API_KEY" | Both are set | Comment one out |
| `401 otp_invalid` | Wrong, used or expired code (5 minutes), or a new number nobody has registered or invited | Ask for a new code (step 2); for a new number, invite or register it first |
| `400 device_key_invalid` | The proof wasn't made for this `challenge_id` | Redo step 3 with the current `CHALLENGE` |
| `401 unauthenticated` | The access token expired (15 minutes), or the session was revoked | Refresh (step 12), or sign in again |
| `403 not_permitted` on step 5 | The worker hasn't made you Owner yet, or you aren't a member | Start the worker; check the organization id |
| API or worker exits with "schema not current" | A migration isn't applied | Run the migrate command again |
| `permission denied for schema public` from migrate | It ran as `scanpay_app` | Use the migrate command above, which runs as `scanpay_migrator` |
