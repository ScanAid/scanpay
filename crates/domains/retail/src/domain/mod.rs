//! Pure domain logic for `retail`: types, state machines, policy rules. No I/O.

pub mod export;
pub mod offline;
pub mod product;
pub mod product_import;
pub mod refund;
pub mod report;
pub mod restaurant;
pub mod restaurant_bill;
pub mod restaurant_bill_refund;
pub mod restaurant_bill_share;
pub mod restaurant_guest;
pub mod restaurant_kitchen;
pub mod restaurant_menu;
pub mod restaurant_modifier;
pub mod restaurant_order;
pub mod sale;
pub mod stock;
pub mod tax;
pub mod till;
pub mod till_session;
pub mod transit;
pub mod transit_offline;
pub mod transit_ticket;
