//! `organization` domain (chunk 2). Specification: Organization Draft 0.4 (Claude Docs).
//!
//! No tables, commands or events yet; see this crate's README for the Open
//! decisions that block parts of it (rule OPEN-CODE, 06 §2A). Other domains
//! are reached only through their commands, events and contract views,
//! never their tables.

pub mod consumers;
pub mod db;
pub mod domain;
