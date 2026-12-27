//! Database access for `workflow`. Reads and writes only the `workflow` schema.

pub mod approval;

pub use approval::{
    Approval, RequestedRefund, RequestedRoleChange, Verdict, decide_approval, list_approvals,
    request_refund_approval, request_role_change_approval, request_ticket_refund_approval,
    request_variance_approval, supersede_role_change_approval, supersede_variance_approval,
};
