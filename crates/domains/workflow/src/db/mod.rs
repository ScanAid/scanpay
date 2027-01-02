//! Database access for `workflow`. Reads and writes only the `workflow` schema.

pub mod approval;

pub use approval::{
    Approval, RequestedRefund, RequestedRoleChange, SelfApproval, Verdict, decide_approval,
    decide_approval_at_till, list_approvals, list_approvals_at_till, list_self_approved,
    request_bill_refund_approval, request_refund_approval, request_role_change_approval,
    request_ticket_refund_approval, request_variance_approval, supersede_role_change_approval,
    supersede_variance_approval, view_approval_at_till,
};
