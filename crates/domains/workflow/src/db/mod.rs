//! Database access for `workflow`. Reads and writes only the `workflow` schema.

pub mod approval;

pub use approval::{
    Approval, Verdict, decide_approval, list_approvals, request_variance_approval,
    supersede_variance_approval,
};
