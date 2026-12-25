//! Database access for `commerce`. Reads and writes only the `commerce` schema,
//! always through a `scanpay-tx` handle.

mod customer;

pub use customer::{
    Customer, CustomerPage, create_customer, erase_customer, list_customers, read_customer,
    update_customer,
};
