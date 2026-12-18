//! Database access for `retail`. Reads and writes only the `retail` schema,
//! always through a `scanpay-tx` handle.

mod till;
mod till_session;

pub use till::{Till, create_till, list_tills};
pub use till_session::{TillSession, close_till_session, current_till_session, open_till_session};
