//! `--dump` and `--dump-section`: the parsed model as plain text.
//!
//! The sections are not visible in the grid, so this is the only way to check
//! what the detection heuristics made of a new file. The output is a contract:
//! it is compared byte for byte against what the C++ produced.

use std::fmt::Write as _;

use crate::model::Model;
use crate::schema::format_double;
use crate::section::{ColumnInfo, Section};
use crate::types::{column_label, format_byte_size, trim_trailing_zeros, truncate};

/// Pads on the right to `width` codepoints, the way `{:<w}` would if it counted
/// characters rather than bytes.
fn pad_right(text: &str, width: usize) -> String {
    let padding = width.saturating_sub(text.chars().count());
    format!("{text}{}", " ".repeat(padding))
}

fn pad_left(text: &str, width: usize) -> String {
    let padding = width.saturating_sub(text.chars().count());
    format!("{}{text}", " ".repeat(padding))
}

fn column_summary(col: usize, column: &ColumnInfo) -> String {
    let mut line = format!(
        "    {}  {} {} width {}",
        pad_left(&column_label(col), 3),
        pad_right(&truncate(&column.name, 28), 28),
        pad_right(column.kind.name(), 7),
        pad_left(&column.content_width.to_string(), 3),
    );
    if let (Some(low), Some(high)) = (column.min_value, column.max_value) {
        let _ = write!(
            line,
            "  range {}..{}",
            trim_trailing_zeros(&format_double(low)),
            trim_trailing_zeros(&format_double(high)),
        );
    }
    line
}

fn dump_section_header(model: &Model, index: usize, section: &Section, out: &mut String) {
    let header = section
        .header_row
        .map_or_else(|| "none".to_owned(), |row| format!("line {}", model.doc.line(row)));
    let _ = writeln!(out, "[{index}] {}", section.label(&model.doc));
    let _ = writeln!(
        out,
        "    kind {}  lines {}-{}  rows {}  cols {}  header {header}",
        section.kind.name(),
        model.doc.line(section.first_row),
        model.doc.line(section.last_row),
        section.row_count(),
        section.column_count(),
    );
    for (col, column) in section.columns.iter().enumerate() {
        let _ = writeln!(out, "{}", column_summary(col, column));
    }
}

pub fn dump_model(model: &Model) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "file       {}", model.doc.path);
    let _ = writeln!(
        out,
        "size       {} ({} bytes)",
        format_byte_size(model.doc.byte_size()),
        model.doc.byte_size()
    );
    let _ = writeln!(out, "rows       {}", model.doc.row_count());
    let _ = writeln!(out, "widest row {} fields", model.doc.max_field_count);
    let _ = writeln!(out, "sections   {}\n", model.sections.len());
    for (index, section) in model.sections.iter().enumerate() {
        dump_section_header(model, index, section, &mut out);
        out.push('\n');
    }
    out
}

/// The heading a `--dump-section` listing opens with, absent when the file has
/// no such section.
///
/// Split out so a sheet that streams its rows off a file and one that holds
/// them both print the same thing above them.
pub fn dump_section_head(model: &Model, section_index: usize) -> Option<String> {
    let section = model.sections.get(section_index)?;
    let mut out = String::new();
    dump_section_header(model, section_index, section, &mut out);
    out.push('\n');
    Some(out)
}

/// One row of a `--dump-section` listing.
///
/// Takes the cells rather than reading them, so a row streamed off a file and
/// one read out of a document come out identical.
pub fn dump_row_line(row: usize, cells: &[&str]) -> String {
    let mut line = format!("{} |", pad_left(&(row + 1).to_string(), 5));
    for cell in cells {
        let _ = write!(line, " {cell} |");
    }
    line.push('\n');
    line
}

/// Every cell of one section, values only.
///
/// Numbered by document row so an address here and an address on screen agree.
/// Reads the document, so it is for a sheet that holds one; a windowed sheet is
/// streamed instead.
pub fn dump_section_rows(model: &Model, section_index: usize) -> String {
    let (Some(head), Some(section)) = (
        dump_section_head(model, section_index),
        model.sections.get(section_index),
    ) else {
        return format!(
            "no section {section_index} (the file has {})\n",
            model.sections.len()
        );
    };

    let mut out = head;
    for row in section.rows.iter() {
        let cells: Vec<&str> =
            (0..section.column_count()).map(|col| model.doc.cell(row, col)).collect();
        out.push_str(&dump_row_line(row, &cells));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::model_from_bytes;

    #[test]
    fn dump_model_includes_file_summary_sections_and_numeric_ranges() {
        let csv = "name,score\nalice,10.50\nbob,25.00\n";
        let model = model_from_bytes(csv.as_bytes().to_vec(), b',', "scores.csv".to_owned());
        let output = dump_model(&model);

        assert!(output.contains("file       scores.csv\n"));
        assert!(output.contains("rows       3\n"));
        assert!(output.contains("widest row 2 fields\n"));
        assert!(output.contains("sections   1\n"));
        assert!(output.contains("[0] "));
        assert!(output.contains("header line 1"));
        assert!(output.contains("range 10.5..25"));
    }

    #[test]
    fn dump_section_head_and_rows_handle_valid_and_out_of_range_indices() {
        let csv = "k,v\nx,1\ny,2\n";
        let model = model_from_bytes(csv.as_bytes().to_vec(), b',', "kv.csv".to_owned());

        let head = dump_section_head(&model, 0).expect("section 0 exists");
        assert!(head.starts_with("[0] "));
        assert!(dump_section_head(&model, 5).is_none());

        let rows = dump_section_rows(&model, 0);
        assert!(rows.contains("    2 | x | 1 |\n"));
        assert!(rows.contains("    3 | y | 2 |\n"));

        let missing = dump_section_rows(&model, 5);
        assert_eq!(missing, "no section 5 (the file has 1)\n");
    }

    #[test]
    fn dump_row_line_formats_one_based_index_and_cells() {
        assert_eq!(dump_row_line(0, &["alpha", "42"]), "    1 | alpha | 42 |\n");
        assert_eq!(dump_row_line(99999, &["z"]), "100000 | z |\n");
    }

    #[test]
    fn pad_helpers_count_unicode_characters_not_bytes() {
        assert_eq!(pad_right("é", 4), "é   ");
        assert_eq!(pad_left("é", 4), "   é");
        assert_eq!(pad_right("abcdef", 3), "abcdef");
    }
}
