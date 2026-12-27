# Decision pack: V24 legal basis for customer data

- **Status: Open.** Drafted by Claude on 27 Dec 2026 for Mwapsam's decision. Nothing here is chosen or accepted. The legal basis itself is a legal question: this pack does not propose one, and the options below are about how Scanpay proceeds while it is unsettled or once it is settled.
- **Owners:** product + security (01 §9); a legal opinion on Zambia's Data Protection Act 2021 (05 §3 lists it as an obligation for legal and compliance to validate).
- **Why now:** G1 criterion 4 (06 §5) says "customers only if V24 decided". V24 is decided in part: owner and shape on 24 Dec 2026. The legal basis is not settled, and 06 lists it as a pilot-entry item.

## What is built today

Verified from the code, tests and 06:

- **Customer records:** commerce `customers`, migration `20261224000006`, which **is in `origin/main`**. They hold a required name, an optional phone (unique per organization), an optional note, and a flag that the customer was told the record is kept. No marketing use. Erase on request blanks the name, phone and note but keeps the row. Owner and Manager write; Cashier and Viewer look up; Finance does neither. Audit records and stored results hold no personal data (`v24_a_stored_result_and_an_audit_record_hold_no_personal_data`).
- **A sale may name a customer:** migrations `20261224000007`–`0008`. These are **on the working branch only**, not yet in `origin/main`.
- **No configuration switch.** 06 records customer records as "built behind no flag". The `/v1/customers` endpoints answer whenever the API runs.

**A tension to raise.** CLAUDE.md's OPEN-CODE rule says an Open decision's behaviour is either not built, or built with its safe default behind configuration and a test proving that default. V24's safe default in 01 §9 is "walk-in sales unless a sale names a customer". Customer records themselves are reachable with no switch, while the legal basis behind collecting them is Open. Whether the 24 Dec decision covered enabling them before the basis is settled isn't recorded. This pack doesn't decide which reading governs: Mwapsam does.

## Options and consequences

### A. Settle the legal basis before G1 or the pilot

- **Effect:** obtain a legal opinion, then record:
  - the basis for each field;
  - Scanpay's role for merchants' customer data (controller or processor);
  - what the merchant must tell customers;
  - retention;
  - whether registration with the data protection authority is needed.
- **Engineering:** none, unless the opinion changes the fields, retention or erase rules. Any such change is a new decision with its own tests and possibly a migration.
- **Consequences:** criterion 4 can be accepted cleanly. Pilot timing depends on the opinion arriving. The cost is external legal advice.

### B. Put customer records behind a configuration switch, off by default, until A is done

- **Effect:** a deployment setting (like `POS_RECORDED_TENDERS`) gates `/v1/customers` and naming a customer on a sale. With it off, those requests are refused with a documented code, and walk-in sales work unchanged.
- **Engineering:** config parsing with an `Env` test, a refusal at the handler or domain edge, tests for both settings on every customer operation, and updates to OpenAPI, the contract walk and the isolation suite. **No migration.** Roughly 1–2 days, test first.
- **Consequences:**
  - It brings the code in line with OPEN-CODE.
  - Criterion 4 is accepted on a configuration record with customers off.
  - Data already entered on staging stays (nothing is deleted or edited).
  - Customers are unavailable to pilot merchants until the basis is settled.

### C. Accept criterion 4 now and carry the legal basis as a pilot-entry item

- **Effect:** G1 is accepted with customer records live. The basis must be settled before any real merchant enters customer data (06 already lists it at pilot entry).
- **Engineering:** none.
- **Consequences:**
  - Fastest.
  - Relies on process, not code: nothing technical stops a pilot merchant from entering personal data before the basis is settled.
  - The OPEN-CODE tension above stays and should be written down as an accepted exception, with its owner and an end date.

### D. Remove customer records from scope for G1 and the pilot

- **Effect:** treat V24 as "not built" for release purposes.
- **Consequences:** removing code or tables already in `main` is a larger change than B. Tables are never dropped silently (migrations are forward-only, V21), so in practice this reduces to B with no plan to turn the switch on.

## What the decision needs to state

- Which option.
- For A: the legal source and who gave it.
- For B or C: who decided and the review date.
- Whether criterion 4 is accepted on that basis.

After the decision, 01 §9, 06 §6 and the commerce README are updated together. B is built test first.
