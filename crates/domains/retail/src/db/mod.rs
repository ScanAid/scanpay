//! Database access for `retail`. Reads and writes only the `retail` schema,
//! always through a `scanpay-tx` handle.

mod till;

pub use till::{Till, create_till, list_tills};
