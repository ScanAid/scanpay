# Staff grants: who at ScanPay may register businesses

**Status: a requirement, not a rehearsed procedure.** Decided by Mwapsam on 27 Dec 2026: ScanPay registers businesses, and nobody signs up alone. Rehearsing this on staging is owed before G1.

A staff grant (`shared.staff_grants`) lets one ScanPay person do one kind of thing outside any organization:

| Scope | What it allows | Built |
| --- | --- | --- |
| `register_business` | `POST /v1/organizations`: create a business for its owner's phone, with its TPIN. The owner then accepts the founding claim and becomes Owner | Yes (slice R) |
| `manage_owners` | Staff actions on Owners (switch off one of exactly two Owners, move a lost number), each approved by a second staff member; nobody who belongs to the business may ask, approve or reject, so a business with ScanPay staff among its members needs two others (`GET /v1/organizations/{id}/owners`, `/v1/owner-actions`). They find the business by its exact TPIN or an active Owner's number (`POST /v1/business-lookups`, audited; 2 Jan 2027, its migrations `20270104000009` and `20270104000010` approved by Mwapsam 2 Jan 2027). Searching by name needs `register_business` | Yes (slice S, 2 Jan 2027; migration `20270104000008` approved by Mwapsam 2 Jan 2027) |

One scope never implies another. A grant ends once, by revocation, and is never edited.

## Before the first grant

- A user exists for the person's own phone. Sign-up is closed (slice 1a, 27 Dec 2026): a number nobody has registered or invited gets no code and can't become a user. For the **first** staff member only, an administrator creates the user below, after checking the person and the phone in person; everyone after that is invited through the API (`POST /v1/staff-invitations`), which lets their number sign in.
- The deploy record names who asked for the grant, who approved it, and why.
- No grant is given to a shared or team phone. A grant belongs to one person.

## Create the first staff user (administrator only, once)

Only when no staff member exists yet to send an invitation. In the same transaction as the grant below:

```sql
-- The person's own phone, checked in person. The name is what they're called.
INSERT INTO shared.users (id, display_name, status, created_at, version)
VALUES ('<new uuid>', '<name>', 'active', clock_timestamp(), 1);
INSERT INTO shared.user_identifiers (user_id, kind, value_e164, verified_at, created_at)
VALUES ('<new uuid>', 'phone', '<+260…>', clock_timestamp(), clock_timestamp());
```

They then sign in with that phone as anyone does: the code goes to it because the number is known.

## Give a grant (administrator only)

Only the first grant of each scope is written here. After that, a staff member holding the scope invites people through the API (`POST /v1/staff-invitations`; they accept), and revokes grants with `POST /v1/staff-grants/{id}/revoke` (slice R2b, 27 Dec 2026). Before the pilot, write one `manage_owners` grant here and have its holder invite the second. A claim sent to the wrong number no longer needs the database: staff cancel and reissue it through the API (slice R2). An administrator connects to the database as the schema owner, never as `scanpay_app`, and runs one transaction:

```sql
BEGIN;
-- The user, found by the phone they signed in with.
SELECT u.id, u.status
FROM shared.users u
JOIN shared.user_identifiers i ON i.user_id = u.id AND i.verified_at IS NOT NULL
WHERE i.value_e164 = '<+260…>';

INSERT INTO shared.staff_grants (id, user_id, scope, granted_at)
VALUES (gen_random_uuid(), '<user id>', 'register_business', clock_timestamp());
COMMIT;
```

`granted_by_user_id` stays NULL: a NULL means the runbook wrote the grant. The deploy record is the audit for it, because no command ran.

## Revoke a grant

```sql
UPDATE shared.staff_grants
SET revoked_at = clock_timestamp()
WHERE user_id = '<user id>' AND scope = '<scope>' AND revoked_at IS NULL;
```

The revocation takes effect at once: the next `POST /v1/organizations` is refused `not_permitted`, and one already running refuses at its recheck. A revoked grant can't be restored; give a new one.

## Rules

- Revoke when the person leaves ScanPay or changes role, the same day.
- Before the pilot, at least two people hold `manage_owners` so one never acts alone on an Owner.
- Never put the user id, phone or grant in a chat or ticket title. Phones are personal data.
