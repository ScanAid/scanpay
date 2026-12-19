//! `shared` domain (chunk 1). Specification: Shared draft 0.7 (Claude Docs).
//!
//! Built so far: `create_organization` (`db`, with its request rules in
//! `domain`). See this crate's README for the Open
//! decisions that block parts of it (rule OPEN-CODE, 06 §2A). Other domains
//! are reached only through their commands, events and contract views,
//! never their tables.

pub mod consumers;
pub mod db;
pub mod domain;
