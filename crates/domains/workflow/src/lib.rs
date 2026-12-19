//! `workflow` domain (chunk 4). Specification: Workflow Draft 0.3 (Claude Docs).
//!
//! Phase 1 holds only cash-up variance approval (decided by Mwapsam 19 Dec
//! 2026): `workflow.approval_requests`, opened when retail publishes
//! `till_session.variance_held` and decided by an Owner or Manager, never on
//! their own count (R7). See this crate's README for the Open decisions
//! (rule OPEN-CODE, 06 §2A). Other domains are reached only through their
//! commands, events and contract views, never their tables.

pub mod consumers;
pub mod db;
pub mod domain;
