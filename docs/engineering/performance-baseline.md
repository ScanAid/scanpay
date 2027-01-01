# API latency baseline (05 §6)

Status: **staging baseline passed, accepted by Mwapsam (engineering lead) on 19 Dec 2026**, with provisional latency targets (below). Nothing here is independently reviewed. The baseline shows that the tested workload runs correctly under the tested conditions; it does not show Scanpay's maximum capacity.

## Provisional latency targets (decided 19 Dec 2026)

Set by Mwapsam as engineering lead from Run 2's end-to-end figures, with room for network variation. They are **end-to-end operational targets** measured at the client, network included, not claims about server processing time. Review them once measurements from real POS devices on representative networks exist.

| Operation | p95 target | p99 target |
| --- | ---: | ---: |
| Create a sale (`POST /v1/sales`) | ≤ 750 ms | ≤ 1,200 ms |
| Tender (`POST /v1/sales/{id}/tenders`) | ≤ 750 ms | ≤ 1,200 ms |
| Read a receipt (`GET /v1/receipts/{number}`) | ≤ 750 ms | ≤ 1,200 ms |
| Owner's sales list (`GET /v1/sales`) | ≤ 900 ms | ≤ 1,500 ms |

Run 2 is inside every target. Nothing checks these targets automatically yet: no alert or CI gate uses them.

## Workstreams

| Workstream | Decision (Mwapsam, 19 Dec 2026) |
| --- | --- |
| Staging baseline | Passed |
| Latency targets | Set provisionally |
| Owner sales-list investigation | Open, ready to close: Run 4, with the API compressing its answers, brought the list's p50 from 517 ms to 353 ms, in line with the other reads (see the investigation) |
| Capacity across several organizations | Deferred: a separate performance milestone, not blocking G0 |
| Long-duration endurance test | Deferred |
| POS network-condition testing (real devices, mobile networks) | Deferred |

## What is measured

The latency of each POS operation, from sending the request to receiving the whole response, at a realistic pace: several terminals, each ringing up a cash sale every few seconds, and an owner reading the sales list. 05 §6's endpoint classes were written for payments (create, status, history, resolve); until it is revised for the POS, these are the classes measured:

| Operation | Request | Each cycle at each terminal |
| --- | --- | --- |
| `sale.create` | `POST /v1/sales` (one or two lines) | Every cycle |
| `sale.tender` | `POST /v1/sales/{id}/tenders` (cash, with change) | Every cycle |
| `receipt.read` | `GET /v1/receipts/{number}` | Every cycle |
| `receipt.reprint` | `POST /v1/receipts/{number}/reprints` | Every tenth cycle |
| `products.list` | `GET /v1/products?limit=100&active=true` (as the till) | Every tenth cycle |
| `sales.list` | `GET /v1/sales?limit=50` (as the owner) | Every 5 seconds, not per terminal |
| `setup.*` | Sign-in, tills, enrollment, cashier and till sessions, cash-up, revoking | Once per terminal, reported separately |

With `LOADGEN_FLOW=restaurant` (added 1 Jan 2027) each cycle is a takeaway order instead: `order.open`, `order.line` twice, `order.send` (the kitchen ticket), `bill.make`, `bill.tender` (cash) and `bill_receipt.read`; every tenth cycle also `bill_receipt.reprint`, `menu.read` and `bills.list` (unpaid bills). A kitchen screen on the first terminal reads `kitchen.feed` every 5 seconds instead of the owner's sales list.

Throughput capacity is **not** measured. The accepted request limits (120 a minute per terminal, 1,200 per organization) cap what one organization can send, and turning them off for a test would need a setting that turns them off in production too. The tool refuses a pace above 100 a minute per terminal or 1,000 per organization, so a run measures latency, not the limiter. Capacity across many organizations is a later measurement, with several test owners.

Each run also checks the money: at the end, every till session's expected cash on the server must equal its float plus exactly the cash the run's sales took, or the run fails.

## The tool

`apps/loadgen` (a tool, not a deployed binary; the Docker image builds only `api`, `worker` and `migrate`). Its settings, its percentile calculation and its report have unit tests; the HTTP flow is exercised by running it, and every failed request is counted in the report.

Settings (`LOADGEN_*`):

| Variable | Meaning | Default |
| --- | --- | --- |
| `LOADGEN_FLOW` | `retail` or `restaurant`; the organization must run that product | `retail` |
| `LOADGEN_BASE_URL` | The API, `http://` or `https://` | Required |
| `LOADGEN_PHONE`, `LOADGEN_OTP_CODE` | Sign in with a fixed code (a local API with `AUTH_LOCAL_OTP_CODE`). Since sign-up closed (slice 1a, 27 Dec 2026) the phone must already be a user, or hold an invitation or founding claim | — |
| `LOADGEN_REFRESH_TOKEN_FILE` | Or sign in by refreshing a session; the rotated token is written back to the file | — |
| `LOADGEN_ORGANIZATION_ID` | An organization the person owns; unset accepts the business ScanPay staff registered for their phone (since 27 Dec 2026; needs the worker) | Unset |
| `LOADGEN_TERMINALS` | Simulated tills, 1–20 | 4 |
| `LOADGEN_CYCLES` | Sales per terminal, 1–10,000 | 25 |
| `LOADGEN_INTERVAL_MS` | Time per cycle at a terminal, 500–600,000 | 2,000; 5,000 for `restaurant` |
| `LOADGEN_OUT` | The report | `target/perf/baseline.md` |

It creates tills `LG01`… and three products named "Load test item 1–3" if they don't exist, and reuses them on later runs. Each terminal is enrolled, gets a cashier session and a till session (float K100), and at the end its till session is closed at the expected cash, its cashier session ended and its device revoked. Tills and products stay, because the API has no way to remove them.

Run locally against a release build (API on port 3100 with `AUTH_LOCAL_OTP_CODE`, and the worker):

```sh
cargo build --release -p api -p worker -p loadgen
LOADGEN_BASE_URL=http://127.0.0.1:3100 LOADGEN_PHONE=+260970099001 LOADGEN_OTP_CODE=123456 \
  ./target/release/loadgen
```

## Results

Until 1 Jan 2027 the report's "measured phase" count included the set-up requests, so the totals in Runs 1 to 4 are a little high. The latencies are not affected.

Recorded runs follow. Each names its environment, because a laptop's figures say nothing about staging's.

### Run 5: local laptop, 1 Jan 2027, the Restaurant flow (reference only)

- **What is new:** the first measurement of Restaurant: a takeaway order of two dishes, sent to the kitchen, billed, paid in cash and its receipt read, while a kitchen screen reads the feed every 5 seconds.
- **Machine:** a laptop (Intel Core i7-4870HQ, 16 GB), Linux. Release builds of the API and worker; PostgreSQL **18.7**, not the 17 the servers use, on the same machine and writing to disk before it answers (`fsync` on).
- **Not representative of staging or production:** no network between client, API and database, one organization, and a nearly empty database with three dishes, no modifiers and no questions.
- **Load:** 10 terminals, 20 orders each, one every 5 s (888 requests a minute planned, under the 1,000 the tool allows).
- **Outcome:** 1,480 measured requests over 104.6 s, none failed. Every till session's expected cash matched its float plus the cash taken, and every one closed at its count.

| Operation | Requests | Failed | p50 ms | p95 ms | p99 ms | Max ms |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| bill.make | 200 | 0 | 30.2 | 37.4 | 60.7 | 63.6 |
| bill.tender | 200 | 0 | 32.2 | 39.1 | 56.7 | 65.1 |
| bill_receipt.read | 200 | 0 | 19.1 | 27.2 | 32.1 | 63.9 |
| bill_receipt.reprint | 20 | 0 | 28.3 | 33.0 | 34.3 | 34.3 |
| bills.list | 20 | 0 | 19.5 | 24.1 | 24.9 | 24.9 |
| kitchen.feed | 20 | 0 | 26.0 | 37.7 | 97.8 | 97.8 |
| menu.read | 20 | 0 | 18.8 | 22.6 | 24.3 | 24.3 |
| order.line | 400 | 0 | 25.8 | 32.3 | 40.1 | 50.7 |
| order.open | 200 | 0 | 24.2 | 30.1 | 45.8 | 50.8 |
| order.send | 200 | 0 | 29.0 | 40.7 | 59.6 | 68.2 |

**What it shows:** on this laptop every Restaurant step answered within 41 ms for 95 requests in 100, and the seven steps of one order take about 0.2 s of waiting in all. The slowest single request was the kitchen feed, once, at 98 ms.

**What it doesn't show:** speed over a mobile network, on staging, with a full menu or a long history, or how many restaurants the system can serve at once. Split bills were not measured.

**Retail on the same laptop, straight after** (8 terminals, 24 sales each, one every 2.5 s; 620 measured requests, none failed), to compare the two products under like conditions. Run 1 was another machine, so don't compare with it:

| Operation | Requests | Failed | p50 ms | p95 ms | p99 ms | Max ms |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| products.list | 16 | 0 | 14.9 | 20.2 | 20.2 | 20.2 |
| receipt.read | 192 | 0 | 16.5 | 23.9 | 28.8 | 30.9 |
| receipt.reprint | 16 | 0 | 25.7 | 38.4 | 38.4 | 38.4 |
| sale.create | 192 | 0 | 27.1 | 33.3 | 46.8 | 53.0 |
| sale.tender | 192 | 0 | 31.9 | 43.1 | 56.7 | 62.8 |
| sales.list | 12 | 0 | 14.0 | 19.5 | 19.5 | 19.5 |

### Run 4: staging, 19 Dec 2026, API compressing its answers

- **Target and client:** as Run 3, with the API's gzip compression deployed (Mwapsam, 19 Dec 2026). Loadgen asks for gzip.
- **Sign-in:** a fresh SMS code for the "Kabwe Mart (E2E test)" Owner, read from the Africa's Talking sandbox outbox; loadgen then used the refresh token. The tills `LG01`–`LG04` and the products from Run 2 were reused.
- **Load:** as Run 2: 4 terminals, 60 cash sales each, one cycle every 2.5 s.
- **Outcome:** 837 measured requests in 152.4 s, none failed and none refused by a limit. Every till session's expected cash matched and every session closed at its count. Every operation is inside its provisional target.

| Operation | Requests | Failed | p50 ms | p95 ms | p99 ms | Max ms |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| products.list | 24 | 0 | 323.4 | 415.5 | 415.6 | 415.6 |
| receipt.read | 240 | 0 | 320.9 | 446.5 | 516.8 | 792.6 |
| receipt.reprint | 24 | 0 | 327.5 | 414.7 | 612.4 | 612.4 |
| sale.create | 240 | 0 | 348.9 | 474.6 | 591.5 | 627.5 |
| sale.tender | 240 | 0 | 323.4 | 446.6 | 611.9 | 613.1 |
| sales.list | 30 | 0 | 353.1 | 476.9 | 526.2 | 526.2 |
| setup.cashier_challenge | 4 | 0 | 306.2 | 367.2 | 367.2 | 367.2 |
| setup.cashier_session_end | 4 | 0 | 306.0 | 408.9 | 408.9 | 408.9 |
| setup.cashier_session_start | 4 | 0 | 285.1 | 306.8 | 306.8 | 306.8 |
| setup.device_enroll | 4 | 0 | 302.1 | 409.7 | 409.7 | 409.7 |
| setup.device_revoke | 4 | 0 | 307.3 | 315.5 | 315.5 | 315.5 |
| setup.enrollment_code | 4 | 0 | 297.3 | 306.7 | 306.7 | 306.7 |
| setup.products_list | 1 | 0 | 370.9 | 370.9 | 370.9 | 370.9 |
| setup.refresh | 1 | 0 | 935.7 | 935.7 | 935.7 | 935.7 |
| setup.till_session_close | 4 | 0 | 312.0 | 1002.3 | 1002.3 | 1002.3 |
| setup.till_session_current | 4 | 0 | 307.5 | 400.0 | 400.0 | 400.0 |
| setup.till_session_open | 4 | 0 | 306.6 | 406.1 | 406.1 | 406.1 |
| setup.tills_list | 1 | 0 | 305.6 | 305.6 | 305.6 | 305.6 |

**Reading it:** `sales.list` fell to a p50 of 353 ms and a p95 of 477 ms, from 517 ms and 585 ms in Run 3, and is now within about 30 ms of the other reads, as it is locally. The other operations are within run-to-run variation of Run 3. One `setup.till_session_close` took 1,002 ms; setup steps aren't covered by the targets, and it was a single request.

### Run 3: staging, 19 Dec 2026, loadgen asking for gzip

- **Target and client:** as Run 2, with loadgen rebuilt so it asks for gzip (commit b9c6150). Cloudflare answered from Johannesburg.
- **Sign-in:** a fresh SMS code for the "Kabwe Mart (E2E test)" Owner, read from the Africa's Talking sandbox outbox; loadgen then used the refresh token. The tills `LG01`–`LG04` and the products from Run 2 were reused.
- **Load:** as Run 2: 4 terminals, 60 cash sales each, one cycle every 2.5 s.
- **Outcome:** 837 measured requests in 152.5 s, none failed and none refused by a limit. Every till session's expected cash matched and every session closed at its count. Every operation is inside its provisional target.

| Operation | Requests | Failed | p50 ms | p95 ms | p99 ms | Max ms |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| products.list | 24 | 0 | 318.3 | 633.9 | 781.7 | 781.7 |
| receipt.read | 240 | 0 | 321.7 | 418.4 | 631.1 | 1164.4 |
| receipt.reprint | 24 | 0 | 318.6 | 528.9 | 969.5 | 969.5 |
| sale.create | 240 | 0 | 341.5 | 439.0 | 622.7 | 784.6 |
| sale.tender | 240 | 0 | 319.0 | 416.3 | 847.8 | 1007.8 |
| sales.list | 30 | 0 | 516.8 | 585.4 | 672.2 | 672.2 |
| setup.cashier_challenge | 4 | 0 | 318.0 | 419.2 | 419.2 | 419.2 |
| setup.cashier_session_end | 4 | 0 | 328.4 | 408.3 | 408.3 | 408.3 |
| setup.cashier_session_start | 4 | 0 | 316.0 | 408.9 | 408.9 | 408.9 |
| setup.device_enroll | 4 | 0 | 288.8 | 416.1 | 416.1 | 416.1 |
| setup.device_revoke | 4 | 0 | 312.2 | 416.9 | 416.9 | 416.9 |
| setup.enrollment_code | 4 | 0 | 306.8 | 390.7 | 390.7 | 390.7 |
| setup.products_list | 1 | 0 | 413.3 | 413.3 | 413.3 | 413.3 |
| setup.refresh | 1 | 0 | 1031.1 | 1031.1 | 1031.1 | 1031.1 |
| setup.till_session_close | 4 | 0 | 342.1 | 398.1 | 398.1 | 398.1 |
| setup.till_session_current | 4 | 0 | 348.5 | 439.0 | 439.0 | 439.0 |
| setup.till_session_open | 4 | 0 | 303.7 | 367.5 | 367.5 | 367.5 |
| setup.tills_list | 1 | 0 | 318.9 | 318.9 | 318.9 | 318.9 |

**Reading it:** the other operations are within about 10–25 ms of Run 2 at p50, which is within run-to-run variation. `sales.list` didn't improve with gzip (p50 517 ms, against 475 ms in Run 2), so the explanation recorded after Run 2 was wrong; see the corrected investigation below. The p99 and max of sales, tenders and receipt reads are higher than in Run 2, from a handful of slow requests; they're still inside the p99 target of 1,200 ms.

### Run 2: staging, 19 Dec 2026

- **Target:** https://scanpayzambia.com, the staging API (Docker Compose `--profile staging`) behind Cloudflare, after the deploy with the request limits.
- **Client:** loadgen's release build on the developer's laptop, over the internet. Cloudflare answered from its Johannesburg edge (`cf-ray` ending `JNB`).
- **Sign-in:** the "Kabwe Mart (E2E test)" Owner's refresh token, so no SMS codes were sent. The run added tills `LG01`–`LG04` and three "Load test item" products to that organization; they can't be removed.
- **Load:** 4 terminals, 60 cash sales each, one cycle every 2.5 s (319 requests a minute planned for the organization, 77 per terminal).
- **Outcome:** 844 measured requests in 152.5 s, none failed and none refused by a limit. Every till session's expected cash matched its float plus the cash taken, and every till session closed at its count.

| Operation | Requests | Failed | p50 ms | p95 ms | p99 ms | Max ms |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| products.list | 24 | 0 | 309.2 | 506.9 | 715.3 | 715.3 |
| receipt.read | 240 | 0 | 306.1 | 411.4 | 491.6 | 832.4 |
| receipt.reprint | 24 | 0 | 308.9 | 397.8 | 399.2 | 399.2 |
| sale.create | 240 | 0 | 318.3 | 439.6 | 567.5 | 654.0 |
| sale.tender | 240 | 0 | 307.7 | 406.2 | 414.2 | 508.1 |
| sales.list | 30 | 0 | 474.7 | 595.3 | 604.7 | 604.7 |
| setup.cashier_challenge | 4 | 0 | 279.6 | 293.0 | 293.0 | 293.0 |
| setup.cashier_session_end | 4 | 0 | 307.7 | 322.0 | 322.0 | 322.0 |
| setup.cashier_session_start | 4 | 0 | 279.7 | 305.6 | 305.6 | 305.6 |
| setup.device_enroll | 4 | 0 | 281.9 | 301.5 | 301.5 | 301.5 |
| setup.device_revoke | 4 | 0 | 314.8 | 425.5 | 425.5 | 425.5 |
| setup.enrollment_code | 4 | 0 | 277.3 | 294.0 | 294.0 | 294.0 |
| setup.product_create | 3 | 0 | 304.9 | 324.0 | 324.0 | 324.0 |
| setup.products_list | 1 | 0 | 302.3 | 302.3 | 302.3 | 302.3 |
| setup.refresh | 1 | 0 | 929.0 | 929.0 | 929.0 | 929.0 |
| setup.till_create | 4 | 0 | 291.4 | 309.4 | 309.4 | 309.4 |
| setup.till_session_close | 4 | 0 | 306.0 | 409.3 | 409.3 | 409.3 |
| setup.till_session_current | 4 | 0 | 303.2 | 409.5 | 409.5 | 409.5 |
| setup.till_session_open | 4 | 0 | 286.8 | 405.9 | 405.9 | 405.9 |
| setup.tills_list | 1 | 0 | 278.3 | 278.3 | 278.3 | 278.3 |

**Reading it:**

- **The network is most of every figure.** Right after the run, `GET /health`, which does no database work, took 268–361 ms on a reused connection in 8 of 9 requests (median 293 ms; one took 672 ms). So roughly 290 ms of each figure is the round trip through Cloudflare to the server, and the rest, the server's share plus jitter, is 13–25 ms at p50 for sales, tenders, receipts and the product list. The floor is not split further: where the server is hosted (ADR-008) and the path from Cloudflare to it aren't recorded here.
- **A new connection costs more:** about 0.2 s to connect and 0.2 s more for TLS, so a terminal that reconnects for each request would see roughly 0.4 s more. loadgen reuses connections, as a client should.
- **`sales.list` stands out:** about 180 ms above the floor at p50, against 13–25 ms for the other requests; locally its p50 was 27 ms. The explanation first recorded here (loadgen not asking for compression) was disproved by Run 3; see "Owner sales-list investigation" below.
- **`setup.refresh` (929 ms)** is one request, and it includes opening the connection.

### Run 1: local laptop, 19 Dec 2026 (reference only)

- **Machine:** a laptop (Intel Core i5-1335U, 8 GB), Windows 11. The API and worker are release builds; PostgreSQL 17.11 runs in Docker on the same machine. The API logs JSON at `info`.
- **Not representative of staging or production:** there is no network between client, API and database, and the laptop was also running an editor and other programs.
- **Load:** 8 terminals, 60 cash sales each, one cycle every 2.5 s, in one organization (626 requests a minute planned, under the 1,000 the tool allows).
- **Outcome:** 1,646 measured requests, none failed. Every till session's expected cash matched its float plus the cash taken, and every till session closed at its count.

| Operation | Requests | Failed | p50 ms | p95 ms | p99 ms | Max ms |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| products.list | 48 | 0 | 23.0 | 55.4 | 83.1 | 83.1 |
| receipt.read | 480 | 0 | 25.3 | 59.3 | 82.7 | 97.0 |
| receipt.reprint | 48 | 0 | 32.7 | 69.4 | 100.6 | 100.6 |
| sale.create | 480 | 0 | 45.2 | 81.7 | 112.1 | 137.8 |
| sale.tender | 480 | 0 | 37.7 | 85.7 | 107.9 | 134.6 |
| sales.list | 30 | 0 | 27.1 | 67.5 | 87.5 | 87.5 |
| setup.cashier_challenge | 8 | 0 | 10.3 | 20.1 | 20.1 | 20.1 |
| setup.cashier_session_end | 8 | 0 | 22.0 | 36.2 | 36.2 | 36.2 |
| setup.cashier_session_start | 8 | 0 | 33.2 | 82.9 | 82.9 | 82.9 |
| setup.device_enroll | 8 | 0 | 11.6 | 19.2 | 19.2 | 19.2 |
| setup.device_revoke | 8 | 0 | 20.7 | 40.8 | 40.8 | 40.8 |
| setup.enrollment_code | 8 | 0 | 33.8 | 56.6 | 56.6 | 56.6 |
| setup.otp_request | 1 | 0 | 57.5 | 57.5 | 57.5 | 57.5 |
| setup.otp_verify | 1 | 0 | 50.3 | 50.3 | 50.3 | 50.3 |
| setup.products_list | 1 | 0 | 31.5 | 31.5 | 31.5 | 31.5 |
| setup.till_create | 4 | 0 | 75.2 | 125.0 | 125.0 | 125.0 |
| setup.till_session_close | 8 | 0 | 23.2 | 30.9 | 30.9 | 30.9 |
| setup.till_session_current | 8 | 0 | 15.4 | 35.0 | 35.0 | 35.0 |
| setup.till_session_open | 8 | 0 | 32.9 | 53.8 | 53.8 | 53.8 |
| setup.tills_list | 1 | 0 | 31.0 | 31.0 | 31.0 | 31.0 |

An earlier run the same day (4 terminals, 25 sales each) found two faults in the tool, both fixed: it read the opening float from the wrong field, and it counted the expected "no session yet" answer as a failure. Its figures were similar.

### Owner sales-list investigation (19 Dec 2026)

Asked for by Mwapsam: find where the extra time comes from before optimising anything. Findings, all against staging with the Owner's token:

1. **Idle, the list is as fast as any other read.** On a reused connection, with gzip asked for, `GET /v1/sales` took about 300–345 ms at every page size (1, 10, 50 and 200 sales), in line with `/health` and the receipt read. So the query and the page size do not make the server slow.
2. **Under load, the server still answers it fast.** During a second, shorter load run (4 terminals, 24 sales each; 355 requests, none failed), a separate client sent the owner's list and a receipt read every 1.3 s. Their median time to first byte was 310 ms and 308 ms. In the same run, loadgen's own `sales.list` p50 was 506 ms again.
3. **Uncompressed size seemed to explain loadgen's figure (disproved by Run 3, finding 4).** Cloudflare compresses a response only when the client asks (`Accept-Encoding`), and loadgen's HTTP client (`reqwest` without its `gzip` feature) didn't ask during Runs 1 and 2. Medians on a reused connection, idle:

   | Page | gzip: bytes | gzip: total | uncompressed: bytes | uncompressed: total |
   | --- | ---: | ---: | ---: | ---: |
   | 1 sale | 235 | 395 ms | 356 | 363 ms |
   | 50 sales (the default page) | 1,604 | 373 ms | 14,664 | 495 ms |
   | 200 sales | 5,647 | 322 ms | 58,464 | 686 ms |

   A 15 KB uncompressed page needs more round trips to arrive than a 1.6 KB one; the other reads' answers are under 400 bytes either way.

4. **Run 3 disproved finding 3.** With loadgen asking for gzip, its `sales.list` p50 was 517 ms, no better than Run 2. Measured again right after Run 3 with curl, idle, on a reused HTTP/1.1 connection and asking for gzip (12 requests each, two rounds), time to first byte was in line with the other reads: about 300–410 ms for the 50-sale page, the 1-sale page and the filtered pages alike. The extra time comes **after** the first byte: the 50-sale page (1.5 KB compressed, 14.7 KB from the server) took about 510 ms to finish against 310–360 ms to first byte, while pages with small answers (1 sale; `state=voided`, which was empty) finished at their first byte. The 200-sale page varied from 335 ms to 716 ms between rounds. In the first, noisier round, the unfiltered 50-sale page also had a later first byte (528 ms) than the same page filtered by `state=completed` (277 ms); the second round didn't repeat that, so it isn't treated as a finding.

**Leading explanation, not proven:** the API doesn't compress its answers (there's no compression layer in `apps/api`). Cloudflare compresses at its edge, so the leg from the server to Cloudflare still carries the full 14.7 KB. If that leg is long, or its connection has gone quiet and TCP has to ramp up again, a bigger answer needs extra round trips on it, which shows up as time after the first byte. That fits the pattern above, but it hasn't been measured on the server's side, because there's no access to the staging host from here.

**Ruled out so far:** the query plan (the keyset uses `pos_sales_newest (organization_id, created_at DESC, id DESC)`; the receipt-number subquery uses the unique `(organization_id, sale_id)` index), extra queries for owner permissions (the same member path serves the fast idle and under-load reads), and serialization (the server's time to first byte doesn't grow with page size). `EXPLAIN` wasn't run on staging's database: there is no access to it from here.

**What follows:** still Open, and no server change has been made. To confirm or rule out the leading explanation, two measurements on the staging host are needed: time the 50-sale page against the API directly (`http://127.0.0.1:3000`, skipping Cloudflare), and record where the server is hosted relative to Cloudflare's Johannesburg edge (ADR-008). If the direct time is close to the local 27 ms, the explanation holds. **The API compresses its answers from 19 Dec 2026** (gzip, for a caller that asks; tests in `apps/api/src/main.rs` and `the_list_is_gzipped_for_a_caller_that_asks`). Answers marked `no-store`, which carry tokens, are never compressed, because of BREACH. **Run 4, with that deployed, closed the gap:** the owner's list p50 fell from 517 ms to 353 ms, within about 30 ms of the other reads. That supports the leading explanation (the full answer crossing the leg from the server to Cloudflare), though the server-side timing above was still not taken. Closing the investigation is Mwapsam's decision as engineering lead. Clients must still ask for compression (05 §4), and loadgen does from 19 Dec 2026 (test `the_client_asks_for_gzip_and_decodes_it`).

### Still to measure (deferred, 19 Dec 2026)

- **Staging from a phone network:** Run 2 came from a laptop's connection; a till on a mobile network will see a different floor.
- **Capacity:** several organizations at once, to find where latency starts to climb. It needs several test owners, because one organization is capped by its limits.
- **A cold start and a long run** (an hour or more), to see whether latency drifts as tables grow.
