//! A product list as a CSV file (slice 2e; POS-10; Mwapsam, 2 Jan 2027): the
//! whole file is read and checked before anything is added, so the answer
//! names every bad row at once. No I/O; the file is never kept (D-13).
//!
//! The first line names the columns, in any order: `name` and `price`, and
//! optionally `sku` and `barcode`. A price is in kwacha, with at most two
//! decimals, and is read digit by digit into ngwee, never as a float.
//! Proposed (05 §2): at most 5,000 products a file, and these column names.

use std::collections::HashMap;

use scanpay_types::Currency;
use serde::Serialize;

use super::product::{NewProduct, ProductError};

/// The most products one file adds (Proposed).
pub const ROWS_MAX: usize = 5_000;

/// Why a file can't be read at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ImportError {
    #[error("the file isn't a CSV file in UTF-8")]
    Unreadable,
    #[error("the first line names the columns: name, price, and optionally sku and barcode")]
    HeaderInvalid,
    #[error("the file has no products")]
    Empty,
    #[error("a file adds at most 5,000 products")]
    TooManyRows,
}

impl ImportError {
    /// The API refusal code (400), stable for clients.
    pub fn code(self) -> &'static str {
        match self {
            Self::Unreadable => "import_unreadable",
            Self::HeaderInvalid => "import_header_invalid",
            Self::Empty => "import_empty",
            Self::TooManyRows => "import_too_many_rows",
        }
    }
}

/// One thing wrong with one row. `row` is its line in the file, the column
/// names being line 1, as a spreadsheet numbers it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct BadRow {
    pub row: u64,
    /// The code `POST /v1/products` refuses the same value with, or
    /// `sku_repeated`, `barcode_repeated` or `name_repeated` for a value an
    /// earlier row of the file has.
    pub code: &'static str,
}

/// A product to add, and the row it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportRow {
    pub row: u64,
    pub product: NewProduct,
}

/// A file as read: its good rows, and what is wrong with the others.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProductFile {
    pub rows: Vec<ImportRow>,
    pub bad: Vec<BadRow>,
}

/// Kwacha as written, `15`, `15.5` or `15.50`, in ngwee; nothing else.
fn ngwee(raw: &str) -> Option<i64> {
    let (kwacha, part) = raw.split_once('.').unwrap_or((raw, "00"));
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if !digits(kwacha) || !digits(part) || part.len() > 2 {
        return None;
    }
    let part: i64 = match part.len() {
        1 => part.parse::<i64>().ok()? * 10,
        _ => part.parse().ok()?,
    };
    kwacha
        .parse::<i64>()
        .ok()?
        .checked_mul(100)?
        .checked_add(part)
}

/// Where each column is.
struct Columns {
    name: usize,
    price: usize,
    sku: Option<usize>,
    barcode: Option<usize>,
}

impl Columns {
    fn of(header: &csv::StringRecord) -> Result<Self, ImportError> {
        let mut at: HashMap<String, usize> = HashMap::new();
        for (i, column) in header.iter().enumerate() {
            let column = column.trim().to_ascii_lowercase();
            let known = matches!(column.as_str(), "name" | "price" | "sku" | "barcode");
            if !known || at.insert(column, i).is_some() {
                return Err(ImportError::HeaderInvalid);
            }
        }
        let required = |column| at.get(column).copied().ok_or(ImportError::HeaderInvalid);
        Ok(Self {
            name: required("name")?,
            price: required("price")?,
            sku: at.get("sku").copied(),
            barcode: at.get("barcode").copied(),
        })
    }
}

impl ProductFile {
    /// Reads the whole of `file`, or says why it can't be read. A row that is
    /// blank is skipped; every other is a product or is in `bad`.
    pub fn parse(file: &[u8]) -> Result<Self, ImportError> {
        let text = std::str::from_utf8(file).map_err(|_| ImportError::Unreadable)?;
        // A spreadsheet may save a byte order mark first.
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        let mut reader = csv::ReaderBuilder::new()
            .has_headers(true)
            .flexible(true)
            .from_reader(text.as_bytes());
        let header = reader
            .headers()
            .map_err(|_| ImportError::Unreadable)?
            .clone();
        let columns = Columns::of(&header)?;
        let mut parsed = Self {
            rows: Vec::new(),
            bad: Vec::new(),
        };
        let mut seen = Seen::default();
        let mut line = Line { at: 0, number: 1 };
        for record in reader.records() {
            let record = record.map_err(|_| ImportError::Unreadable)?;
            if record.iter().all(|field| field.trim().is_empty()) {
                continue;
            }
            if parsed.rows.len() + parsed.bad.len() >= ROWS_MAX {
                return Err(ImportError::TooManyRows);
            }
            let start = record.position().map_or(0, csv::Position::byte);
            let row = line.of_record(text, usize::try_from(start).unwrap_or(usize::MAX));
            match product(&record, &columns, header.len()) {
                Ok(product) => match seen.repeats(&product) {
                    None => parsed.rows.push(ImportRow { row, product }),
                    Some(code) => parsed.bad.push(BadRow { row, code }),
                },
                Err(code) => parsed.bad.push(BadRow { row, code }),
            }
        }
        if parsed.rows.is_empty() && parsed.bad.is_empty() {
            return Err(ImportError::Empty);
        }
        Ok(parsed)
    }
}

/// How far the file is read, in bytes and lines. The reader's own position is
/// where the record before ended: before the line feed of a CRLF and any blank
/// lines, so a record's line is counted from here.
struct Line {
    at: usize,
    number: u64,
}

impl Line {
    /// The line of the record that begins at or after `start`, past any line
    /// breaks there.
    fn of_record(&mut self, text: &str, start: usize) -> u64 {
        let bytes = text.as_bytes();
        while let Some(&byte) = bytes.get(self.at) {
            let breaks = matches!(byte, b'\r' | b'\n');
            if self.at >= start && !breaks {
                break;
            }
            // A CRLF is one break, counted at its line feed.
            if byte == b'\n' || (byte == b'\r' && bytes.get(self.at + 1) != Some(&b'\n')) {
                self.number += 1;
            }
            self.at += 1;
        }
        self.number
    }
}

fn product(
    record: &csv::StringRecord,
    columns: &Columns,
    width: usize,
) -> Result<NewProduct, &'static str> {
    // More or fewer cells than columns: a stray comma would put a price under
    // the wrong name.
    if record.len() != width {
        return Err("row_malformed");
    }
    let cell = |at: usize| record.get(at).unwrap_or_default().trim();
    let code = |at: Option<usize>| at.map(cell).filter(|value| !value.is_empty());
    let price = ngwee(cell(columns.price)).ok_or(ProductError::PriceInvalid.code());
    NewProduct::parse(
        cell(columns.name),
        price?,
        Currency::Zmw.as_str(),
        code(columns.sku),
        code(columns.barcode),
    )
    .map_err(ProductError::code)
}

/// What earlier rows hold.
#[derive(Default)]
struct Seen {
    skus: std::collections::HashSet<String>,
    barcodes: std::collections::HashSet<String>,
    names: std::collections::HashSet<String>,
}

impl Seen {
    /// Why `product` repeats an earlier row, or none, and then it is one. A
    /// name repeats only for a product with neither code: nothing else would
    /// tell the two apart.
    fn repeats(&mut self, product: &NewProduct) -> Option<&'static str> {
        let (sku, barcode) = (product.sku(), product.barcode());
        let name = product.name().to_lowercase();
        if sku.is_some_and(|sku| self.skus.contains(sku)) {
            return Some("sku_repeated");
        }
        if barcode.is_some_and(|barcode| self.barcodes.contains(barcode)) {
            return Some("barcode_repeated");
        }
        if sku.is_none() && barcode.is_none() && self.names.contains(&name) {
            return Some("name_repeated");
        }
        self.skus.extend(sku.map(str::to_owned));
        self.barcodes.extend(barcode.map(str::to_owned));
        self.names.insert(name);
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(file: &str) -> Result<ProductFile, ImportError> {
        ProductFile::parse(file.as_bytes())
    }

    #[test]
    fn pos_10_a_price_is_read_exactly_or_refused() {
        for (written, minor) in [
            ("15", 1_500),
            ("15.5", 1_550),
            ("15.50", 1_550),
            ("0.01", 1),
            ("0.29", 29),
            ("1.15", 115),
            ("1000000.00", 100_000_000),
        ] {
            assert_eq!(ngwee(written), Some(minor), "{written}");
        }
        for written in [
            "",
            ".",
            "15.",
            ".50",
            "15.505",
            "-1",
            "+1",
            "K15",
            "1,500",
            "1e3",
            "15 ",
            "١٥",
            "99999999999999999999",
        ] {
            assert_eq!(ngwee(written), None, "{written}");
        }
    }

    #[test]
    fn pos_10_columns_come_in_any_order_and_blank_rows_are_skipped() {
        let file = parse(
            "\u{feff}Barcode,Price,NAME,sku\r\n600100,15.50,\"Soda, 500 ml\",ab-1\r\n,,,\r\n\r\n,2,Bread,\r\n",
        )
        .unwrap();
        assert_eq!(file.bad, []);
        let first = &file.rows[0].product;
        assert_eq!(first.name(), "Soda, 500 ml");
        assert_eq!(first.unit_price_minor(), 1_550);
        assert_eq!(
            (first.sku(), first.barcode()),
            (Some("AB-1"), Some("600100"))
        );
        let second = &file.rows[1];
        assert_eq!(
            (second.product.sku(), second.product.barcode()),
            (None, None)
        );
        assert_eq!(
            (file.rows[0].row, second.row),
            (2, 5),
            "as a spreadsheet numbers them"
        );
    }

    #[test]
    fn pos_10_a_bad_row_keeps_its_line_whatever_ends_the_lines() {
        for end in ["\n", "\r\n", "\r"] {
            let file = [
                "name,price",
                "Soda,x",
                "",
                "Bread,2",
                "\"Two",
                "lines\",3",
                "Tea,x",
            ];
            let file = parse(&file.join(end)).unwrap();
            let bad: Vec<_> = file.bad.iter().map(|b| b.row).collect();
            assert_eq!(bad, [2, 5, 7], "{end:?}");
            assert_eq!(file.rows[0].row, 4, "{end:?}");
        }
    }

    #[test]
    fn pos_10_every_bad_row_is_named_with_its_reason() {
        let file = parse(
            "name,price,sku,barcode\n\
             Good,1,G1,1\n\
             ,1,,\n\
             No price,,,\n\
             Free,0,,\n\
             Bad sku,1,a b,\n\
             Excel,1,,6.00E+12\n\
             Same sku,1,g1,\n\
             Same barcode,1,,1\n\
             Loose,1,,\n\
             LOOSE,2,,\n\
             Loose,2,L2,\n\
             Short,1\n",
        )
        .unwrap();
        let bad: Vec<_> = file.bad.iter().map(|b| (b.row, b.code)).collect();
        assert_eq!(
            bad,
            [
                (3, "product_name_required"),
                (4, "price_invalid"),
                (5, "price_invalid"),
                (6, "sku_invalid"),
                (7, "barcode_invalid"),
                (8, "sku_repeated"),
                (9, "barcode_repeated"),
                (11, "name_repeated"),
                (13, "row_malformed"),
            ]
        );
        assert_eq!(
            file.rows.len(),
            3,
            "the good ones, and a code tells two apart"
        );
    }

    #[test]
    fn pos_10_a_file_that_cannot_be_read_says_why() {
        for (file, why) in [
            ("", ImportError::HeaderInvalid),
            ("name\nSoda\n", ImportError::HeaderInvalid),
            (
                "name,price,colour\nSoda,1,red\n",
                ImportError::HeaderInvalid,
            ),
            ("name,price,price\nSoda,1,2\n", ImportError::HeaderInvalid),
            ("name,price\n", ImportError::Empty),
            ("name,price\n,\n", ImportError::Empty),
        ] {
            assert_eq!(parse(file), Err(why), "{file:?}");
        }
        let latin = ProductFile::parse(b"name,price\nCaf\xe9,1\n");
        assert_eq!(latin, Err(ImportError::Unreadable));
    }

    #[test]
    fn pos_10_a_file_holds_5000_products_and_no_more() {
        let mut file = String::from("name,price\n");
        for n in 0..ROWS_MAX {
            file.push_str(&format!("Product {n},1\n"));
        }
        assert_eq!(parse(&file).unwrap().rows.len(), ROWS_MAX);
        file.push_str("One more,1\n");
        assert_eq!(parse(&file), Err(ImportError::TooManyRows));
    }
}
