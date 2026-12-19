# Payment settlement design notes: Phase 5 input (15 Dec 2026)

**Status: Proposed input for Phase 5. Not a requirement for Phases 1–4.**

On 15 Dec 2026 the product owner decided that Scanpay is built as a provider-agnostic POS first (V1, V22). The settlement design below was worked out before that decision, while payments were still in the MVP. It is kept here, out of 01–06, so that it can't shape the Phase 1–4 POS. 04 and 05 each have a Phase 5 section that points here.

None of this is Accepted or Verified. Provider statements below come from documents summarised in `docs/providers/`. None of those documents is a written confirmation from MTN Zambia, Airtel or Zamtel.

## 1. Intended architecture (owner decision, 15 Dec 2026)

**Flow:** customer → MTN Collection → Scanpay's Collections Account → Scanpay's bank account → disbursement wallet → merchant's MoMo wallet.

- **Roles.** MTN provides the collection and sending infrastructure; Scanpay orchestrates the transactions.
- **Status.** This is the **intended** architecture (DEC-18: Scanpay would hold funds in transit). It is not operational until V6 and V7 are both answered in writing.

**Governing principle:**

> A sale is collected when the provider verifies collection. Where Scanpay holds the funds, a merchant is paid only when the provider verifies disbursement. Where the provider settles to the merchant, Scanpay keeps no payable and never shows the merchant as paid beyond what the provider reports.

**Regulatory position.**
- MTN's contract template states that MTN Mobile Money Limited holds a payment systems licence under the National Payment Systems Act. That is what the template states, not an independently verified conclusion, and it says nothing about Scanpay's own status.
- Under this design Scanpay would receive and hold funds in transit.
- That MTN offers collection and disbursement services is not evidence that MTN has approved this multi-merchant use.
- Two separate confirmations are needed, and neither substitutes for the other:
  - written legal confirmation that the arrangement is permissible, and under what conditions (V6)
  - MTN's written approval of the arrangement (V7)

## 2. Settlement models per provider (SM)

Each provider's model is declared in the capability matrix (00 §4), and **only** from that provider's written evidence.

| Model | Who holds the money | Scanpay records |
| --- | --- | --- |
| `scanpay_held` | Scanpay, in transit | Collection, merchant payable entries, settlement, top-ups, disbursements, fees, and reconciliation of all three accounts |
| `provider_settled` | The provider settles to the merchant | The verified collection, the provider's commission and Scanpay's revenue share. No payable and no disbursement |

| Provider | Model | Status |
| --- | --- | --- |
| MTN | `scanpay_held` | Intended; blocked on V6 and V7 |
| Zamtel | `provider_settled` | Proposed. The agreement does not establish where, when or how merchant proceeds settle, or what evidence Scanpay receives. V12 is a hard entry condition |
| Airtel | Not set | No document received (V18) |

**Rules:**
- **PROV (Proposed).** Provider approvals are independent of each other and of legal confirmation. One provider's approval never counts for another.
- **No automatic fallback.** If MTN refuses V7, moving MTN to `provider_settled` needs its own MTN confirmation and its own legal review.

## 3. Lifecycles and payout rules

The lifecycles are independent; none implies another.

| Lifecycle | States |
| --- | --- |
| Collection | pending → succeeded / failed. Uncertain until queried |
| Payable entry | created → allocated → settled. A failed allocation returns the entry to created. There is no "partially settled" state |
| Disbursement | pending → succeeded / failed. Uncertain until queried; escalated when stuck. One transfer, one amount, one destination version |
| Reconciliation | matched / unmatched / exception, per statement line and per account |

**PAY-30..39 (Proposed):**
- **PAY-30** A payable entry is created only from a verified collection.
- **PAY-31** A payout destination is verified before its first use: an active check (Open API §4.4), a name match if MTN Zambia enables it (§4.7), and owner confirmation.
- **PAY-32** Changing a payout destination needs step-up authentication, independent approval (R7) and an audit record (R9).
- **PAY-33** A failed disbursement releases its allocations. The amount owed is unchanged.
- **PAY-34** A disbursement timeout triggers a status query. A retry inquires and never resubmits (R1, R2).
- **PAY-35** Only one disbursement may be open (pending, uncertain or escalated) per merchant payout destination. Allocations record which entries it covers. Only a verified disbursement settles them.
- **PAY-36** Commissions, channel fees and disbursement fees are separate ledger lines.
- **PAY-37** No payout unless the available float covers the transfer plus its fee.
- **PAY-38** The merchant sees payout status separately from the sale's collection status.
- **PAY-39** A disbursement pays the destination version captured when it started. An approved change never redirects a disbursement that has already been submitted.

## 4. Financial model (illustrative; the chart of accounts is DEC-01)

**Accounts:** MTN Collections Account · Collections clearing · MTN commission payable · Settlement in transit · Bank · Top-up in transit · Disbursement wallet · Merchant payable (per merchant) · Merchant receivable · fee expenses · Scanpay revenue · tax accounts.

### Posting sequences (K100 example, commission K2.50)

**Option A: commission debited in real time.**

| Step | Event | Journal |
| --- | --- | --- |
| A1 | Collection verified | Dr Collections Account 100, Cr Collections clearing 100 |
| A2 | Commission debited | Dr Commission expense or Collections clearing 2.50, Cr Collections Account 2.50 |
| A3 | Split | Dr Collections clearing; Cr Merchant payable and Cr Scanpay revenue (shares per V8) |
| A4 | Net sweep | Dr Settlement in transit 97.50, Cr Collections Account 97.50 |
| A5 | Bank receipt | Dr Bank 97.50, Cr Settlement in transit 97.50 |

**Option B: commission netted at settlement.** Steps B1–B3 are the same as A1–A3, except that the commission is accrued to MTN commission payable.

| Step | Event | Journal |
| --- | --- | --- |
| B4 | Gross sweep | Dr Settlement in transit 97.50 and Dr MTN commission payable 2.50, Cr Collections Account 100 |
| B5 | Bank receipt | As A5 |

Which option applies is V11.

**Disbursement side:**

| Step | Event | Journal |
| --- | --- | --- |
| D1 | Top-up sent | Dr Top-up in transit, Cr Bank |
| D2 | Top-up confirmed | Dr Disbursement wallet, Cr Top-up in transit |
| D3 | Disbursement verified | Dr Merchant payable, Cr Disbursement wallet |
| D4 | Disbursement fee | Charged per V8 |
| D5 | Reversal after payout | Reversing journal; the uncovered amount goes to Merchant receivable |

**Posting rules:**
- Pending, uncertain or failed disbursements post nothing.
- Sweep and bank-receipt journals are created only from a reconciliation match.
- A statement line never decides an outcome (C3).

**Property tests:**
- Every journal balances.
- Collections clearing nets to zero for each collection.
- Each account balance equals its statement plus or minus the in-transit items.
- Daily held-funds control (V14): Collections + Settlement in transit + Bank + Top-up in transit + Disbursement wallet ≥ total merchant payables + accrued fees.

**Float:**
- Available float = usable provider balance − reserved transfers − reserved fees − safety margin.
- The usable balance is the lower of a fresh provider balance read and the ledger balance.
- If the reading is stale or unreadable, no payout runs (V9).

**Stuck disbursements:**
- A disbursement still open after a configured age is escalated to payment operations.
- It is resolved by two people, using MTN's written evidence.
- A FAILED disbursement is never reopened.
- A double success creates a merchant receivable (V16).

**Five refund and reversal workflows:**
1. Customer refund (V10).
2. Unauthorised-transaction reversal (MTN template cl. 6.1.5; V16).
3. MTN recovers funds.
4. The merchant was already paid when 2 or 3 happens.
5. Recovery from the merchant.

## 5. Phase 5 decisions (Open)

| ID | Decision |
| --- | --- |
| V6 | Legal confirmation |
| V7 | MTN written approval, the signed contract and the Transaction Manual |
| V8 | Payout timing and who bears each fee |
| V9 | Float and top-ups |
| V10 | Customer refunds |
| V11 | Commission timing |
| V12 | Zamtel settlement flow |
| V13 | Zamtel commercial terms |
| V14 | Safeguarding of held funds |
| V15 | Rounding |
| V16 | Fraud procedure and recovery |
| V18 | Airtel |
| V19 | Destination versioning (Proposed) |

DEC-18 and SM are decided as **intended design**. R-7y (keep transaction records for 7 years, MTN template cl. 6.1.5) is Proposed.
