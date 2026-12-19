//! `retail` domain (chunk 5). Specification: 04 §8.4.
//!
//! Phase 1's POS core: tills, till sessions and their counts, the product
//! catalogue (V4a), cash sales, receipts and reprints, and closing a till
//! session once workflow approves its variance. See this crate's README for
//! the Open decisions that block parts of it (rule OPEN-CODE, 06 §2A). Other
//! domains are reached only through their commands, events and contract
//! views, never their tables.

pub mod consumers;
pub mod db;
pub mod domain;
