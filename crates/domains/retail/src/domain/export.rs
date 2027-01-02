//! Data export (Phase 2; POS-18): pure rules. What each export holds, its
//! file name, and how a record becomes a line of CSV (RFC 4180, UTF-8).

use super::report::ReportPeriod;

/// One export. Products are the whole catalogue as it stands; the others are
/// the records that finished in the period, each on the day the reports
/// count it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Export {
    /// Completed sales, one row a line, on the day of completion. The tax part
    /// of a sale (V23) is on its first line only, so a column adds up.
    Sales(ReportPeriod),
    Products,
    /// Recorded returns, one row a line, on the day recorded. A return's tax
    /// part (V23) is on its first line only.
    Returns(ReportPeriod),
    /// Paid-out cash refunds, on the day paid out.
    CashRefunds(ReportPeriod),
    /// Closed till sessions with their cash-up, on the day closed.
    TillSessions(ReportPeriod),
    /// Paid Restaurant bills, one row a bill (a split part is a bill), on the
    /// day paid (V5; Mwapsam, 27 Dec 2026).
    RestaurantBills(ReportPeriod),
    /// Paid-out refunds of Restaurant bills, one row a dish, on the day paid
    /// out (V5). A refund's own money and tax are on its first dish only, so
    /// a column adds up.
    RestaurantBillRefunds(ReportPeriod),
    /// The tickets of paid Transit ticket sales, one row a ticket, on the day
    /// its sale was paid (V2; Mwapsam, 27 Dec 2026). A sale's money and tax
    /// are on its first ticket only, so a column adds up.
    TransitTickets(ReportPeriod),
}

impl Export {
    pub fn period(&self) -> Option<ReportPeriod> {
        match self {
            Self::Products => None,
            Self::Sales(period)
            | Self::Returns(period)
            | Self::CashRefunds(period)
            | Self::TillSessions(period)
            | Self::RestaurantBills(period)
            | Self::RestaurantBillRefunds(period)
            | Self::TransitTickets(period) => Some(*period),
        }
    }

    /// The header row, in the order a record's values are read.
    pub fn columns(&self) -> &'static [&'static str] {
        match self {
            Self::Sales(_) => &[
                "sale_id",
                "receipt_number",
                "completed_at",
                "completed_by_user_id",
                "till_code",
                "till_session_id",
                "line_no",
                "product_id",
                "product_name",
                "quantity",
                "unit_price_minor",
                "line_total_minor",
                "currency",
                "tender_origin",
                "cash_minor",
                "recorded_external_minor",
                "tax_rate_percent",
                "tax_minor",
                "branch_id",
            ],
            Self::Products => &[
                "product_id",
                "name",
                "sku",
                "barcode",
                "active",
                "unit_price_minor",
                "currency",
                "created_at",
                "updated_at",
            ],
            Self::Returns(_) => &[
                "return_id",
                "sale_id",
                "receipt_number",
                "authorized_at",
                "authorized_by_user_id",
                "line_no",
                "product_id",
                "product_name",
                "quantity",
                "amount_minor",
                "currency",
                "reason",
                "tax_rate_percent",
                "tax_minor",
                "branch_id",
            ],
            Self::CashRefunds(_) => &[
                "refund_id",
                "return_id",
                "sale_id",
                "receipt_number",
                "requested_at",
                "requested_by_user_id",
                "approval_id",
                "paid_at",
                "paid_by_user_id",
                "till_code",
                "till_session_id",
                "amount_minor",
                "currency",
                "branch_id",
            ],
            Self::TillSessions(_) => &[
                "till_session_id",
                "till_code",
                "opened_at",
                "opened_by_user_id",
                "closed_at",
                "closed_by_user_id",
                "float_minor",
                "expected_cash_minor",
                "counted_cash_minor",
                "variance_minor",
                "variance_approval_id",
                "currency",
                "branch_id",
            ],
            Self::RestaurantBills(_) => &[
                "bill_id",
                "receipt_number",
                "paid_at",
                "paid_by_user_id",
                "produced_by_user_id",
                "order_id",
                "call_number",
                "table_id",
                "table_name",
                "split_kind",
                "part_no",
                "part_count",
                "till_code",
                "till_session_id",
                "total_minor",
                "currency",
                "cash_minor",
                "recorded_external_minor",
                "tax_rate_percent",
                "tax_minor",
                "branch_id",
                "share_receipts",
            ],
            Self::RestaurantBillRefunds(_) => &[
                "refund_id",
                "bill_id",
                "receipt_number",
                "requested_at",
                "requested_by_user_id",
                "approval_id",
                "approved_by_user_id",
                "paid_at",
                "paid_by_user_id",
                "till_code",
                "till_session_id",
                "line_no",
                "product_id",
                "product_name",
                "quantity",
                "line_amount_minor",
                "value_minor",
                "amount_minor",
                "currency",
                "reason",
                "tax_rate_percent",
                "tax_minor",
                "branch_id",
                "bill_branch_id",
            ],
            Self::TransitTickets(_) => &[
                "ticket_id",
                "sale_id",
                "ticket_no",
                "receipt_number",
                "paid_at",
                "paid_by_user_id",
                "sold_by_user_id",
                "trip_id",
                "route_id",
                "route_name",
                "departs_at",
                "origin",
                "origin_name",
                "destination",
                "destination_name",
                "seat_no",
                "amount_minor",
                "currency",
                "status",
                "validated_at",
                "refunded_minor",
                "refunded_at",
                "till_code",
                "till_session_id",
                "cash_minor",
                "recorded_external_minor",
                "tax_rate_percent",
                "tax_minor",
                "branch_id",
            ],
        }
    }

    /// `scanpay-sales-2026-03-01-to-2026-03-31.csv`, or
    /// `scanpay-products.csv`: nothing a person typed.
    pub fn file_name(&self) -> String {
        let name = match self {
            Self::Sales(_) => "sales",
            Self::Products => "products",
            Self::Returns(_) => "returns",
            Self::CashRefunds(_) => "cash-refunds",
            Self::TillSessions(_) => "till-sessions",
            Self::RestaurantBills(_) => "restaurant-bills",
            Self::RestaurantBillRefunds(_) => "restaurant-bill-refunds",
            Self::TransitTickets(_) => "transit-tickets",
        };
        match self.period() {
            Some(period) => format!("scanpay-{name}-{}-to-{}.csv", period.from(), period.to()),
            None => format!("scanpay-{name}.csv"),
        }
    }
}

/// One line, ended by CRLF. An absent value is an empty field.
pub fn csv_line<'a>(values: impl IntoIterator<Item = Option<&'a str>>) -> String {
    let mut line = String::new();
    for (i, value) in values.into_iter().enumerate() {
        if i > 0 {
            line.push(',');
        }
        let value = value.unwrap_or_default();
        let quoted = value.contains([',', '"', '\r', '\n']);
        if quoted {
            line.push('"');
        }
        // A spreadsheet would run it as a formula; a number is safe as it is.
        if value.starts_with(['=', '+', '-', '@', '\t', '\r', '\n'])
            && value.parse::<i64>().is_err()
        {
            line.push('\'');
        }
        if quoted {
            line.push_str(&value.replace('"', "\"\""));
            line.push('"');
        } else {
            line.push_str(value);
        }
    }
    line.push_str("\r\n");
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    fn march() -> ReportPeriod {
        ReportPeriod::parse("2026-03-01", "2026-03-31").unwrap()
    }

    #[test]
    fn a_line_quotes_only_what_would_break_it_and_ends_in_crlf() {
        assert_eq!(csv_line([Some("Soda"), Some("1500")]), "Soda,1500\r\n");
        assert_eq!(csv_line([None, Some("x"), None]), ",x,\r\n");
        assert_eq!(
            csv_line([Some("Bread, sliced"), Some("12\" pan"), Some("a\nb\rc")]),
            "\"Bread, sliced\",\"12\"\" pan\",\"a\nb\rc\"\r\n"
        );
        assert_eq!(csv_line([Some("Nshima — ubwali")]), "Nshima — ubwali\r\n");
    }

    /// A spreadsheet runs a cell that starts like a formula, and a product's
    /// name is whatever someone typed. A leading apostrophe makes it text. A
    /// plain number is left alone, or a short count of cash would be spoiled.
    #[test]
    fn text_that_a_spreadsheet_would_run_is_marked_as_text() {
        for (typed, written) in [
            ("=1+1", "'=1+1"),
            ("+cmd|' /C calc'!A0", "'+cmd|' /C calc'!A0"),
            ("-2+3", "'-2+3"),
            ("@SUM(A1)", "'@SUM(A1)"),
            ("\t=1", "'\t=1"),
            (
                "=HYPERLINK(\"x\",\"y\")",
                "\"'=HYPERLINK(\"\"x\"\",\"\"y\"\")\"",
            ),
        ] {
            assert_eq!(csv_line([Some(typed)]), format!("{written}\r\n"));
        }
        for plain in ["-1000", "0", "a=b", "2026-03-09T01:30:00+02:00"] {
            assert_eq!(csv_line([Some(plain)]), format!("{plain}\r\n"));
        }
    }

    #[test]
    fn a_file_is_named_after_its_export_and_period() {
        assert_eq!(
            Export::CashRefunds(march()).file_name(),
            "scanpay-cash-refunds-2026-03-01-to-2026-03-31.csv"
        );
        assert_eq!(Export::Products.file_name(), "scanpay-products.csv");
        assert_eq!(Export::Products.period(), None);
        assert_eq!(Export::Sales(march()).period(), Some(march()));
    }

    /// Staff are ids only: no export has a column for a person's name or
    /// phone.
    #[test]
    fn no_export_has_a_column_for_personal_details() {
        for export in [
            Export::Sales(march()),
            Export::Products,
            Export::Returns(march()),
            Export::CashRefunds(march()),
            Export::TillSessions(march()),
        ] {
            for column in export.columns() {
                assert!(!column.contains("phone"), "{column}");
                assert!(
                    !column.contains("name") || matches!(*column, "name" | "product_name"),
                    "{column}"
                );
            }
        }
    }
}
