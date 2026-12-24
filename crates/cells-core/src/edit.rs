//! Writing cells back into the file's own bytes.
//!
//! Every cell the reader did not touch is copied rather than re-serialised,
//! which is the whole reason a one-cell edit in a 176-line report gives a
//! one-line diff.

use std::collections::BTreeMap;

use crate::document::Document;
use crate::types::display_width;

/// One cell's new value.
///
/// Several of these commit together, which is what makes clearing a selected
/// block a single change rather than one per cell.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CellEdit {
    pub row: usize,
    pub col: usize,
    pub text: String,
}

/// The cells the reader has changed, ready to be read by coordinate.
///
/// Derived from the changes a sheet has run through rather than kept beside
/// them, and made fresh for the length of one event the way
/// [`crate::workbook::Workbook::active_view`] is. There is nothing to keep in
/// step because there is never a second copy: undo moves where the history
/// stands, and the overlay derived at the next event is the one that new
/// position implies.
///
/// It is also what makes an edit cost the same on a report and on twelve
/// million rows. The document is never rebuilt; an edit is one more entry here.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Edits {
    /// In (row, column) order, one entry per cell, so a lookup is a binary
    /// search and a save can walk them in file order.
    cells: Vec<CellEdit>,
}

impl Edits {
    /// The cells those changes leave behind, the later write to a cell winning.
    pub fn of<'change>(
        changes: impl IntoIterator<Item = &'change CellEdit>,
    ) -> Self {
        let mut latest: BTreeMap<(usize, usize), &str> = BTreeMap::new();
        for change in changes {
            let _ = latest.insert((change.row, change.col), change.text.as_str());
        }
        Self {
            cells: latest
                .into_iter()
                .map(|((row, col), text)| CellEdit { row, col, text: text.to_owned() })
                .collect(),
        }
    }

    pub const fn is_empty(&self) -> bool {
        self.cells.is_empty()
    }

    /// In (row, column) order, which is the order a splice wants them.
    pub fn as_slice(&self) -> &[CellEdit] {
        &self.cells
    }

    /// What was typed into that cell, if anything was.
    pub fn get(&self, row: usize, col: usize) -> Option<&str> {
        self.cells
            .binary_search_by_key(&(row, col), |edit| (edit.row, edit.col))
            .ok()
            .and_then(|at| self.cells.get(at))
            .map(|edit| edit.text.as_str())
    }

    /// What that cell holds now: what was typed into it, or what the file has.
    ///
    /// Everything that reads a cell goes through here, so a save and the grid
    /// cannot disagree about what is in one.
    pub fn cell<'read>(
        &'read self,
        doc: &'read Document,
        row: usize,
        col: usize,
    ) -> &'read str {
        self.get(row, col).unwrap_or_else(|| doc.cell(row, col))
    }

    /// The widest thing typed into each column, for the widths the grid fits.
    ///
    /// A column never narrows below what the file measured, so shortening its
    /// longest cell leaves the column a little wide until the file is reopened.
    /// Rescanning a column to reclaim those few spaces would cost the whole
    /// point of not rebuilding.
    pub fn column_widths(&self, columns: usize) -> Vec<usize> {
        let mut widths = vec![0usize; columns];
        for edit in &self.cells {
            if let Some(width) = widths.get_mut(edit.col) {
                *width = (*width).max(display_width(&edit.text));
            }
        }
        widths
    }
}

/// Wraps the value in quotes only when it cannot be written without them.
///
/// Any quote inside is doubled. A cell that was quoted for no reason in the
/// file loses its quotes once you retype it; every cell you did not touch keeps
/// whatever it had, because untouched cells are copied rather than written.
pub fn quote_field(value: &str, delimiter: u8) -> String {
    let bare = !value
        .bytes()
        .any(|byte| byte == delimiter || matches!(byte, b'"' | b'\n' | b'\r'));
    if bare {
        return value.to_owned();
    }
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('"');
    for character in value.chars() {
        if character == '"' {
            quoted.push('"');
        }
        quoted.push(character);
    }
    quoted.push('"');
    quoted
}

/// The edits, grouped by row and keyed by column.
///
/// So a row is rewritten once and the later of two edits to one cell wins. Rows
/// the document does not have are dropped: the cursor cannot reach them and a
/// row cannot be created this way.
fn group_by_row(doc: &Document, edits: &[CellEdit]) -> BTreeMap<usize, BTreeMap<usize, String>> {
    let mut grouped: BTreeMap<usize, BTreeMap<usize, String>> = BTreeMap::new();
    for edit in edits {
        if edit.row < doc.row_count() && doc.field_count(edit.row) > 0 {
            let _ = grouped.entry(edit.row).or_default().insert(edit.col, edit.text.clone());
        }
    }
    grouped
}

/// The source bytes a row's tail is replaced by.
///
/// Runs from the first edited column to whichever is further right: the row's
/// last cell, or the furthest column edited. Untouched cells inside that span
/// are copied rather than written, so only the cells named change shape — and
/// copied means bytes, not text, so a cell that is not valid UTF-8 survives.
fn rewritten_tail(
    doc: &Document,
    row: usize,
    cols: &BTreeMap<usize, String>,
    start: usize,
) -> Vec<u8> {
    let fields = doc.field_count(row);
    let furthest = cols.keys().next_back().copied().unwrap_or(0);
    let last_col = fields.saturating_sub(1).max(furthest);

    let mut tail: Vec<u8> = Vec::new();
    for col in start..=last_col {
        // A tail that begins past the row's last cell is appended to it rather
        // than replacing it, so it opens with the delimiter between the two.
        if col > start || start >= fields {
            tail.push(doc.delimiter);
        }
        if let Some(text) = cols.get(&col) {
            tail.extend_from_slice(quote_field(text, doc.delimiter).as_bytes());
        } else if col < fields
            && let Some(range) = doc.cell_source(row, col)
        {
            tail.extend_from_slice(doc.source().get(range).unwrap_or_default());
        }
    }
    tail
}

/// `doc.source` with those cells replaced, which is the whole of what a save
/// writes.
///
/// Untouched fields are copied byte for byte, so splicing nothing reproduces
/// the file exactly and splicing one cell leaves the rest of its line alone. A
/// column past the end of a short row pads the row with delimiters.
///
/// Edits outside the document's rows are ignored: the grid never puts the
/// cursor there, and a row cannot be created this way.
pub fn splice_cells(doc: &Document, edits: &[CellEdit]) -> Vec<u8> {
    let source = doc.source();
    let grouped = group_by_row(doc, edits);
    if grouped.is_empty() {
        return source.to_vec();
    }

    // One pass in file order. The rewritten regions cannot overlap, because
    // each is bounded by its own row, so everything between two of them is
    // copied straight through.
    let mut out: Vec<u8> = Vec::with_capacity(source.len());
    let mut copied = 0usize;
    for (&row, cols) in &grouped {
        let fields = doc.field_count(row);
        let Some(&first_edited) = cols.keys().next() else { continue };
        let Some(row_end) = doc.row_source_end(row) else { continue };
        let start = first_edited.min(fields);
        let begin = if start < fields {
            doc.cell_source(row, start).map_or(row_end, |range| range.start)
        } else {
            row_end
        };

        out.extend_from_slice(source.get(copied..begin).unwrap_or_default());
        out.extend_from_slice(&rewritten_tail(doc, row, cols, start));
        copied = row_end;
    }
    out.extend_from_slice(source.get(copied..).unwrap_or_default());
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixture::{load_fixture, parse_csv};
    use crate::model::Model;

    /// Splicing produces the bytes a save writes, so the two are the same test.
    fn spliced(model: &Model, edits: &[CellEdit]) -> String {
        String::from_utf8_lossy(&splice_cells(&model.doc, edits)).into_owned()
    }

    fn source_of(model: &Model) -> String {
        String::from_utf8_lossy(model.doc.source()).into_owned()
    }

    fn edit(row: usize, col: usize, text: &str) -> CellEdit {
        CellEdit { row, col, text: text.to_owned() }
    }

    #[test]
    fn an_overlay_keeps_the_last_write_to_each_cell_in_file_order() {
        let changes = [
            edit(2, 1, "first"),
            edit(0, 0, "top"),
            edit(2, 1, "second"),
            edit(1, 3, "right"),
        ];
        let overlay = Edits::of(changes.iter());

        assert_eq!(
            overlay.as_slice(),
            &[edit(0, 0, "top"), edit(1, 3, "right"), edit(2, 1, "second")]
        );
        assert_eq!(overlay.get(2, 1), Some("second"));
        assert_eq!(overlay.get(9, 9), None);
        assert!(!overlay.is_empty());
        assert!(Edits::default().is_empty());
    }

    #[test]
    fn a_cell_reads_as_what_was_typed_into_it_or_what_the_file_holds() {
        let model = parse_csv("a,b,c\nd,e,f\n");
        let overlay = Edits::of([edit(1, 1, "X")].iter());

        assert_eq!(overlay.cell(&model.doc, 1, 1), "X");
        assert_eq!(overlay.cell(&model.doc, 1, 0), "d");
        assert_eq!(overlay.cell(&model.doc, 0, 2), "c");
        // The document itself is untouched, which is the whole point.
        assert_eq!(model.doc.cell(1, 1), "e");
    }

    #[test]
    fn an_overlay_reports_the_widest_thing_typed_into_each_column() {
        let overlay = Edits::of(
            [edit(1, 0, "short"), edit(2, 0, "much longer"), edit(3, 2, "mid")].iter(),
        );
        assert_eq!(overlay.column_widths(4), vec![11, 0, 3, 0]);
        // A column past the end of the sheet is dropped rather than growing it.
        assert_eq!(overlay.column_widths(1), vec![11]);
    }

    #[test]
    fn a_save_splices_the_overlay_in_one_pass() {
        // What used to happen on every keystroke now happens once, here.
        let model = parse_csv("a,b,c\nd,e,f\ng,h,i\n");
        let overlay = Edits::of([edit(0, 0, "X"), edit(2, 2, "Y")].iter());
        assert_eq!(spliced(&model, overlay.as_slice()), "X,b,c\nd,e,f\ng,h,Y\n");
    }

    #[test]
    fn splicing_nothing_reproduces_the_file_byte_for_byte() {
        for name in ["report.csv", "pcm_core.csv"] {
            let model = load_fixture(name);
            assert_eq!(spliced(&model, &[]), source_of(&model), "{name}");
        }
    }

    #[test]
    fn a_files_own_bytes_survive_the_parse() {
        // The tokenizer unescapes into a buffer of its own, so what was read is
        // still there to be written back.
        let text = "a,\"b,c\",d\r\ne,f,g";
        let model = parse_csv(text);
        assert_eq!(source_of(&model), text);
        assert_eq!(model.doc.cell(0, 1), "b,c");
    }

    #[test]
    fn an_edit_changes_that_cells_bytes_and_nothing_else() {
        let model = parse_csv("a,b,c\nd,e,f\ng,h,i\n");
        assert_eq!(spliced(&model, &[edit(1, 1, "X")]), "a,b,c\nd,X,f\ng,h,i\n");
        assert_eq!(spliced(&model, &[edit(0, 0, "X")]), "X,b,c\nd,e,f\ng,h,i\n");
        assert_eq!(spliced(&model, &[edit(2, 2, "X")]), "a,b,c\nd,e,f\ng,h,X\n");
    }

    #[test]
    fn a_cell_keeps_the_quotes_it_was_written_with_when_its_neighbour_changes() {
        // uProf writes headers as `"CPU_TIME" (seconds)`, which no
        // re-serialization can reproduce: the parsed value has lost where the
        // quotes were.
        let text = "Function,\"CPU_TIME\" (seconds)\nLU_factor,10.82\n";
        let model = parse_csv(text);
        assert_eq!(model.doc.cell(0, 1), "CPU_TIME (seconds)");
        assert_eq!(
            spliced(&model, &[edit(0, 0, "Name")]),
            "Name,\"CPU_TIME\" (seconds)\nLU_factor,10.82\n"
        );
        assert_eq!(
            spliced(&model, &[edit(1, 1, "9")]),
            "Function,\"CPU_TIME\" (seconds)\nLU_factor,9\n"
        );
    }

    #[test]
    fn line_endings_and_a_missing_trailing_newline_survive_an_edit() {
        let crlf = parse_csv("a,b\r\nc,d\r\n");
        assert_eq!(spliced(&crlf, &[edit(1, 0, "X")]), "a,b\r\nX,d\r\n");

        let unterminated = parse_csv("a,b\nc,d");
        assert_eq!(spliced(&unterminated, &[edit(1, 1, "X")]), "a,b\nc,X");
        assert_eq!(spliced(&unterminated, &[edit(0, 0, "X")]), "X,b\nc,d");
    }

    #[test]
    fn a_value_is_quoted_only_when_it_cannot_be_written_without() {
        assert_eq!(quote_field("plain", b','), "plain");
        assert_eq!(quote_field("10.82", b','), "10.82");
        assert_eq!(quote_field("", b','), "");
        assert_eq!(quote_field("a,b", b','), "\"a,b\"");
        assert_eq!(quote_field("say \"hi\"", b','), "\"say \"\"hi\"\"\"");
        assert_eq!(quote_field("two\nlines", b','), "\"two\nlines\"");
        // The delimiter is whatever the file was opened with, so a comma is
        // ordinary text in a tab-separated file.
        assert_eq!(quote_field("a,b", b'\t'), "a,b");
        assert_eq!(quote_field("a\tb", b'\t'), "\"a\tb\"");
    }

    #[test]
    fn a_quoted_value_round_trips_through_a_splice() {
        let model = parse_csv("a,b\n");
        let written = spliced(&model, &[edit(0, 1, "x,\"y\"")]);
        assert_eq!(written, "a,\"x,\"\"y\"\"\"\n");
        assert_eq!(parse_csv(&written).doc.cell(0, 1), "x,\"y\"");
    }

    #[test]
    fn typing_past_the_end_of_a_short_row_pads_it_with_delimiters() {
        let model = parse_csv("a,b,c\nd\ne,f\n");
        assert_eq!(spliced(&model, &[edit(1, 2, "X")]), "a,b,c\nd,,X\ne,f\n");
        assert_eq!(spliced(&model, &[edit(1, 1, "X")]), "a,b,c\nd,X\ne,f\n");
        assert_eq!(spliced(&model, &[edit(2, 2, "X")]), "a,b,c\nd\ne,f,X\n");
        // A blank row is one empty cell, so column C on it needs two delimiters.
        let spaced = parse_csv("a,b,c\n\nd,e,f\n");
        assert_eq!(spliced(&spaced, &[edit(1, 2, "X")]), "a,b,c\n,,X\nd,e,f\n");
    }

    #[test]
    fn several_cells_splice_as_one_change() {
        let model = parse_csv("a,b,c\nd,e,f\ng,h,i\n");
        assert_eq!(
            spliced(&model, &[edit(0, 0, "X"), edit(2, 2, "Y")]),
            "X,b,c\nd,e,f\ng,h,Y\n"
        );
        // Two cells on one row, with an untouched cell between them copied
        // through.
        assert_eq!(
            spliced(&model, &[edit(1, 0, "X"), edit(1, 2, "Y")]),
            "a,b,c\nX,e,Y\ng,h,i\n"
        );
        // Out of file order, and one of them past the end of its row.
        assert_eq!(
            spliced(&model, &[edit(2, 4, "Y"), edit(0, 1, "X")]),
            "a,X,c\nd,e,f\ng,h,i,,Y\n"
        );
    }

    #[test]
    fn an_edit_outside_the_document_is_ignored_rather_than_growing_it() {
        let model = parse_csv("a,b\n");
        assert_eq!(spliced(&model, &[edit(9, 0, "X")]), "a,b\n");
    }

    #[test]
    fn a_real_report_survives_an_edit_with_one_line_changed() {
        let model = load_fixture("report.csv");
        let original = source_of(&model);
        let edited = spliced(&model, &[edit(83, 1, "99.99")]);
        assert_ne!(edited, original);

        let was: Vec<&str> = original.split('\n').collect();
        let now: Vec<&str> = edited.split('\n').collect();
        assert_eq!(was.len(), now.len());
        let differing = was.iter().zip(&now).filter(|(a, b)| a != b).count();
        assert_eq!(differing, 1);
    }

    #[test]
    fn an_untouched_cell_that_is_not_utf8_goes_back_as_the_bytes_it_came_as() {
        // The repaired buffer is what the reader sees; the splice copies source.
        let raw = b"caf\xe9,plain\n".to_vec();
        let model =
            crate::model::model_from_bytes(raw.clone(), b',', "<test>".to_owned());
        assert_eq!(splice_cells(&model.doc, &[]), raw);
        assert_eq!(
            splice_cells(&model.doc, &[edit(0, 1, "X")]),
            b"caf\xe9,X\n".to_vec()
        );
    }
}
