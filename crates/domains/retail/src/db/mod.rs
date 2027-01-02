//! Database access for `retail`. Reads and writes only the `retail` schema,
//! always through a `scanpay-tx` handle.

mod decider;
mod export;
mod offline;
mod organization_product;
mod product;
mod receipt;
mod receipt_shop;
mod refund;
mod report;
mod restaurant_bill;
mod restaurant_bill_receipt;
mod restaurant_bill_refund;
mod restaurant_bill_share;
mod restaurant_guest;
mod restaurant_guest_staff;
mod restaurant_kitchen;
mod restaurant_menu;
mod restaurant_modifier;
mod restaurant_order;
mod restaurant_table;
mod sale;
mod stock;
mod tax;
mod till;
mod till_session;
mod transit_fare;
mod transit_offline;
mod transit_route;
mod transit_ticket;
mod transit_ticket_receipt;
mod transit_ticket_refund;
mod transit_trip;

pub use decider::Decider;
pub use export::RunningExport;
pub use offline::{
    HeldPage, OfflineLine, OfflineSale, Resolution, Resolve, StockDecision, accept_held_sale,
    list_held_sales, reject_held_sale, resolve_held_sale, sync_sale, sync_sale_at,
};
pub use organization_product::require_product;
pub use product::{
    Imported, Product, ProductEditor, ProductPage, ProductReader, create_product, import_products,
    list_products, update_product,
};
pub use receipt::{read_receipt, reprint_receipt};
pub use refund::{
    DecidedRefund, execute_cash_refund, read_cash_refund, read_return, record_refund_decision,
    record_return, record_return_at_till, request_cash_refund,
};
pub use report::{
    Counted, ReportPage, cashiers_report, count_in_reports, products_report, rebuild_report_totals,
    rejected_sales_report, sales_report, self_reviewed_sales_report,
};
pub use restaurant_bill::{
    get_bill, list_unpaid_bills, produce_bill, produce_split_bill, tender_bill, void_bill,
    void_disconnected_bill,
};
pub use restaurant_bill_receipt::{read_bill_receipt, reprint_bill_receipt};
pub use restaurant_bill_refund::{
    execute_bill_refund, read_bill_refund, read_refundable_bill, record_bill_refund_decision,
    request_bill_refund,
};
pub use restaurant_bill_share::{make_bill_share, pay_bill_share, release_bill_share};
pub use restaurant_guest::{
    hold_guest_share, read_guest_menu, read_guest_sitting, send_guest_order, withdraw_guest_order,
};
pub use restaurant_guest_staff::{
    CodeFor, close_sitting, confirm_guest_order, list_guest_settings, list_table_codes,
    list_waiting_guest_orders, refuse_disconnected_guest_order, refuse_guest_order,
    refuse_guest_order_as_member, refuse_waiting_orders, replace_table_code, set_guest_settings,
};
pub use restaurant_kitchen::{kitchen_feed, list_order_tickets, send_order};
pub use restaurant_menu::{
    add_choice_option, create_choice, create_menu_group, put_dish_back, read_menu, retire_choice,
    retire_choice_option, retire_menu_group, set_menu_dish, take_dish_off_today, update_menu_group,
};
pub use restaurant_modifier::{create_modifier, list_modifiers, retire_modifier};
pub use restaurant_order::{
    OrderPage, add_order_line, add_order_line_with_choices, add_order_line_with_modifiers,
    cancel_disconnected_order, cancel_order, cancel_order_as_member, get_order, list_open_orders,
    open_order, remove_order_line, remove_order_line_with_reason, set_order_line_choices,
    set_order_line_modifiers, set_order_line_quantity, set_order_line_quantity_with_reason,
};
pub use restaurant_table::{
    close_restaurant_table, create_restaurant_table, list_restaurant_tables,
    rename_restaurant_table,
};
pub use sale::{
    SaleLineRequest, SalePage, SaleQuery, SaleReader, create_sale, create_sale_with_customer,
    list_sales, read_sale, record_tender, tender_sale, void_disconnected_sale, void_sale,
};
pub use stock::{
    LevelCursor, StockFilter, StockLevel, StockLevelPage, StockMovementPage, StockOf,
    list_stock_levels, list_stock_movements, record_stock_movement, start_stock_tracking,
    stop_stock_tracking,
};
pub use tax::{TaxRatePage, create_tax_rate, list_tax_rates};
pub use till::{CurrentTill, Till, create_till, current_till, list_tills, move_till};
pub use till_session::{
    ApprovedVariance, DisconnectedReader, DisconnectedTill, TillSession, close_approved_variance,
    close_disconnected_till, close_till_session, current_till_session, disconnected_till_sessions,
    first_held_sales_refusal, open_till_session,
};
pub use transit_fare::{cancel_transit_fare, list_transit_fares, set_transit_fare};
pub use transit_offline::{
    OfflineTicket, OfflineTicketSale, accept_held_ticket_sale, list_held_ticket_sales,
    reject_held_ticket_sale, sync_ticket_sale,
};
pub use transit_route::{
    create_transit_route, list_transit_routes, rename_transit_route, retire_transit_route,
};
pub use transit_ticket::{
    create_ticket_sale, get_ticket_sale, read_ticket, tender_ticket_sale, validate_ticket,
    void_disconnected_ticket_sale, void_ticket_sale,
};
pub use transit_ticket_receipt::{read_ticket_receipt, reprint_ticket_receipt};
pub use transit_ticket_refund::{
    execute_ticket_refund, read_ticket_refund, record_ticket_refund_decision, request_ticket_refund,
};
pub use transit_trip::{
    TripActor, TripPage, cancel_transit_trip, depart_transit_trip, list_transit_trips,
    read_transit_trip, schedule_transit_trip,
};
