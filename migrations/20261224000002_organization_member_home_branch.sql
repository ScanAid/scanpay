-- U6 slice 4 (decided by Mwapsam 23 Dec 2026): a member's optional home
-- branch, informational only. Roles stay organization-wide (DEC-31); the
-- home branch attributes and filters, and never limits what a member may do
-- or see. One row a membership in a table of its own: a membership changes
-- only its status or its role (0.4 §3.3), so this is not a column on it.
-- No cross-schema key (04 §8.4): the command checks the branch through
-- shared.branch_v1. Clearing a home branch deletes the row; the audit record
-- of the command is the history.

CREATE TABLE organization.member_home_branches (
    membership_id   uuid PRIMARY KEY,
    organization_id uuid NOT NULL,
    branch_ref      uuid NOT NULL,
    set_by_user_id  uuid NOT NULL,
    set_at          timestamptz NOT NULL,
    FOREIGN KEY (membership_id, organization_id)
        REFERENCES organization.memberships (id, organization_id)
);

CREATE INDEX member_home_branches_by_branch
    ON organization.member_home_branches (organization_id, branch_ref);

ALTER TABLE organization.member_home_branches ENABLE ROW LEVEL SECURITY;
ALTER TABLE organization.member_home_branches FORCE ROW LEVEL SECURITY;

-- The producer sets, changes and clears the branch; the membership and the
-- organization never change.
GRANT SELECT, INSERT, DELETE ON organization.member_home_branches TO organization_producer;
GRANT UPDATE (branch_ref, set_by_user_id, set_at)
    ON organization.member_home_branches TO organization_producer;

CREATE POLICY own_organization ON organization.member_home_branches TO organization_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);
