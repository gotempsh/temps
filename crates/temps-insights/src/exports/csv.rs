// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Writing CSV rows (RFC 4180) that are safe to open in a spreadsheet.
//!
//! Most exported text is written by whoever sends events (paths, titles,
//! event names, properties), so a text cell that a spreadsheet would read as
//! a formula (`=`, `+`, `-`, `@`, tab, carriage return, line feed) is
//! prefixed with `'` and kept as text: some spreadsheets skip a leading line
//! break and then read what follows as a formula.

/// One cell.
pub enum Cell<'a> {
    /// Text from events or users: quoted when needed and kept from being
    /// read as a formula.
    Text(&'a str),
    /// A number or a timestamp this server formatted.
    Plain(String),
    /// No value.
    Empty,
}

impl<'a> From<Option<&'a str>> for Cell<'a> {
    fn from(value: Option<&'a str>) -> Self {
        value.map_or(Cell::Empty, Cell::Text)
    }
}

/// A number, or nothing.
pub fn number<T: ToString>(value: Option<T>) -> Cell<'static> {
    value.map_or(Cell::Empty, |v| Cell::Plain(v.to_string()))
}

/// Append one row, ending in CRLF.
pub fn write_row(out: &mut String, cells: &[Cell<'_>]) {
    for (n, cell) in cells.iter().enumerate() {
        if n > 0 {
            out.push(',');
        }
        match cell {
            Cell::Text(text) => write_text(out, text),
            Cell::Plain(text) => write_text(out, text),
            Cell::Empty => {}
        }
    }
    out.push_str("\r\n");
}

/// Append a header row.
pub fn write_header(out: &mut String, names: &[&str]) {
    let cells: Vec<Cell<'_>> = names.iter().map(|n| Cell::Plain(n.to_string())).collect();
    write_row(out, &cells);
}

fn write_text(out: &mut String, text: &str) {
    let formula = text.starts_with(['=', '+', '-', '@', '\t', '\r', '\n']) && !is_number(text);
    let quote = formula || text.contains([',', '"', '\n', '\r']);
    if quote {
        out.push('"');
    }
    if formula {
        out.push('\'');
    }
    for c in text.chars() {
        if c == '"' {
            out.push('"');
        }
        out.push(c);
    }
    if quote {
        out.push('"');
    }
}

/// A plain number such as `-1.5`, which is safe as it is.
fn is_number(text: &str) -> bool {
    !text.is_empty()
        && text.parse::<f64>().is_ok()
        && !text.contains(['e', 'E', 'n', 'N', 'i', 'I'])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(cells: &[Cell<'_>]) -> String {
        let mut out = String::new();
        write_row(&mut out, cells);
        out
    }

    #[test]
    fn cells_are_quoted_only_when_needed() {
        assert_eq!(
            row(&[Cell::Text("/pricing"), Cell::Empty, number(Some(3))]),
            "/pricing,,3\r\n"
        );
        assert_eq!(
            row(&[
                Cell::Text("a,b"),
                Cell::Text("say \"hi\""),
                Cell::Text("two\nlines")
            ]),
            "\"a,b\",\"say \"\"hi\"\"\",\"two\nlines\"\r\n"
        );
    }

    #[test]
    fn text_a_spreadsheet_would_run_is_kept_as_text() {
        assert_eq!(
            row(&[Cell::Text("=HYPERLINK(\"http://x\")")]),
            "\"'=HYPERLINK(\"\"http://x\"\")\"\r\n"
        );
        for formula in ["+1+1", "-cmd", "@SUM(A1)", "\tx"] {
            assert!(row(&[Cell::Text(formula)]).starts_with("\"'"), "{formula}");
        }
        // A leading line break hides the formula after it from a naive check.
        assert_eq!(row(&[Cell::Text("\n=1+1")]), "\"'\n=1+1\"\r\n");
        assert_eq!(row(&[Cell::Text("\r=1+1")]), "\"'\r=1+1\"\r\n");
        // Negative numbers stay numbers.
        assert_eq!(row(&[Cell::Plain("-1.5".into())]), "-1.5\r\n");
        assert_eq!(row(&[Cell::Text("-inf")]), "\"'-inf\"\r\n");
    }

    #[test]
    fn a_header_is_a_plain_row() {
        let mut out = String::new();
        write_header(&mut out, &["id", "timestamp"]);
        assert_eq!(out, "id,timestamp\r\n");
    }
}
