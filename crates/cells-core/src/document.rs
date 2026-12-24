//! The cells of a file: a text document tokenized once, or a rectangular sheet
//! held column by column.
//!
//! Both answer the same handful of questions — what is in this cell, how many
//! rows are there, which line did this row start on — so nothing above here
//! needs to know which it is looking at. What separates them is what they cost:
//! a tokenized document holds every cell's bytes twice and twenty bytes of
//! bookkeeping per cell, which a report can afford and twelve million rows of
//! Parquet cannot.

use std::fs;
use std::ops::Range;
use std::time::UNIX_EPOCH;

use crate::tokenizer::{Field, RowSpan, tokenize};

/// Widens a stored offset to an index.
///
/// Total for every value a [`Field`] can hold: the load path bounds a document
/// at [`crate::tokenizer::MAX_DOCUMENT_BYTES`], which is below where `u32` runs
/// out.
const fn widen(value: u32) -> usize {
    value as usize
}

/// A text file, tokenized once.
///
/// `source` is the bytes as they were read and is what a save writes out;
/// `buffer` holds the same cells unescaped, and every cell is a slice of it, so
/// no per-cell allocation happens. `source` stays raw because byte-exactness is
/// the promise; `buffer` is repaired to UTF-8 as it is built, which costs
/// nothing on a well-formed file and never moves a byte of `source`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TextCells {
    pub source: Vec<u8>,
    pub buffer: String,
    pub fields: Vec<Field>,
    pub rows: Vec<RowSpan>,
    /// True when every cell in the row is empty.
    pub blank: Vec<bool>,
}

impl TextCells {
    fn field(&self, row: usize, col: usize) -> Option<&Field> {
        let span = self.rows.get(row)?;
        if col >= widen(span.field_count) {
            return None;
        }
        self.fields.get(widen(span.first_field) + col)
    }

    fn cell(&self, row: usize, col: usize) -> &str {
        self.field(row, col)
            .and_then(|field| {
                let start = widen(field.offset);
                self.buffer.get(start..start + widen(field.length))
            })
            .unwrap_or_default()
    }
}

/// One column's values, concatenated, with an offset per row.
///
/// `offsets` carries one more entry than the column has rows, so a cell is the
/// slice between two neighbours. That is four bytes of bookkeeping a cell where
/// a tokenized [`Field`] costs twenty, which on a hundred and seventy million
/// cells is the difference between three and a half gigabytes and seven hundred
/// megabytes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ColumnText {
    pub text: String,
    pub offsets: Vec<u32>,
}

impl ColumnText {
    pub const fn row_count(&self) -> usize {
        self.offsets.len().saturating_sub(1)
    }

    /// Empty for a row this column does not hold, which is what a short row
    /// gives a tokenized document too.
    pub fn value(&self, index: usize) -> &str {
        let start = widen(self.offsets.get(index).copied().unwrap_or(0));
        let end = widen(self.offsets.get(index + 1).copied().unwrap_or(0));
        self.text.get(start..end).unwrap_or_default()
    }
}

/// A run of consecutive rows, decoded and held column by column.
///
/// The window is the whole of what a lazy sheet has in memory. It is replaced
/// rather than added to, so it is state the event loop carries from one turn to
/// the next rather than a cache that fills up behind everyone's back.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RowWindow {
    /// First document row this holds. Row 0 is the header, which lives outside
    /// the window because every frame draws it.
    pub first_row: usize,
    pub columns: Vec<ColumnText>,
}

impl RowWindow {
    pub fn row_count(&self) -> usize {
        self.columns.first().map_or(0, ColumnText::row_count)
    }

    /// One past the last document row the window holds.
    pub fn last_row(&self) -> usize {
        self.first_row.saturating_add(self.row_count())
    }

    /// Whether every row in `first..=last` can be read.
    ///
    /// Row 0 is always readable, so a range that asks for nothing else is
    /// covered by an empty window.
    pub fn covers(&self, first: usize, last: usize) -> bool {
        let first = first.max(1);
        first > last || (first >= self.first_row && last < self.last_row())
    }
}

/// A rectangular sheet whose cells are decoded a window at a time.
///
/// Rectangular is not an assumption: the only files that arrive this way are
/// Parquet, and `parquet_obstacle` already refuses anything that is not one
/// table of one width. So a row's field count is the schema's, and no row is
/// blank.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ColumnCells {
    /// Row 0, always resident: it names the columns, every frame draws it, and
    /// it is one row.
    pub header: Vec<String>,
    /// Rows the sheet has, the header counted.
    pub total_rows: usize,
    /// What the file takes on disk. Reported rather than the text the cells
    /// would come to, which for Parquet is a different and far larger number.
    pub file_bytes: usize,
    pub window: RowWindow,
}

impl ColumnCells {
    /// Row 0 names the columns and is always here; every other row comes from
    /// the window, and reads empty when the window does not hold it.
    ///
    /// Empty rather than a failure because that is what [`Document::cell`]
    /// already promises for a coordinate it does not have. The event loop fills
    /// the window before it draws, so an empty cell here means a row nobody
    /// asked to see.
    fn cell(&self, row: usize, col: usize) -> &str {
        if row == 0 {
            return self.header.get(col).map_or("", String::as_str);
        }
        if row >= self.total_rows || row < self.window.first_row {
            return "";
        }
        self.window
            .columns
            .get(col)
            .map_or("", |column| column.value(row - self.window.first_row))
    }
}

/// Where a document's cells come from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cells {
    Text(TextCells),
    Columns(ColumnCells),
}

impl Default for Cells {
    fn default() -> Self {
        Self::Text(TextCells::default())
    }
}

/// A file's cells, plus what every reader of them needs to know.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Document {
    pub cells: Cells,
    pub max_field_count: usize,
    pub delimiter: u8,
    pub path: String,
}

/// What the file looked like when it was loaded.
///
/// So a save can notice that something regenerated the report underneath the
/// reader.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FileStamp {
    pub size: u64,
    pub mtime: i128,
}

pub fn read_file_bytes(path: &str) -> Result<Vec<u8>, String> {
    fs::read(path).map_err(|error| format!("{path}: {error}"))
}

/// Writes a temp file beside the target and renames it over.
///
/// A write that fails part way through therefore cannot destroy the file being
/// read.
pub fn write_file_bytes(path: &str, bytes: &[u8]) -> Result<(), String> {
    let temp = format!("{path}.cells-tmp");
    fs::write(&temp, bytes).map_err(|error| format!("{temp}: {error}"))?;

    // A file the reader could open keeps its own mode bits; a file that did not
    // exist yet keeps whatever the umask gave the temp.
    if let Ok(metadata) = fs::metadata(path) {
        let _ = fs::set_permissions(&temp, metadata.permissions());
    }

    fs::rename(&temp, path).map_err(|error| {
        let _ = fs::remove_file(&temp);
        format!("{path}: {error}")
    })
}

pub fn stat_file(path: &str) -> Option<FileStamp> {
    let metadata = fs::metadata(path).ok()?;
    let modified = metadata.modified().ok()?;
    // Only ever compared for equality, so any monotonic reading will do.
    let mtime = match modified.duration_since(UNIX_EPOCH) {
        Ok(since) => i128::try_from(since.as_nanos()).unwrap_or(i128::MAX),
        Err(before) => -i128::try_from(before.duration().as_nanos()).unwrap_or(i128::MAX),
    };
    Some(FileStamp { size: metadata.len(), mtime })
}

pub fn parse_document(source: Vec<u8>, delimiter: u8, path: String) -> Document {
    let parsed = tokenize(&source, delimiter);

    let max_field_count =
        parsed.rows.iter().map(|span| widen(span.field_count)).max().unwrap_or(0);
    let blank = parsed
        .rows
        .iter()
        .map(|span| {
            (0..span.field_count).all(|index| {
                parsed
                    .fields
                    .get(widen(span.first_field + index))
                    .is_none_or(|field| field.length == 0)
            })
        })
        .collect();

    Document {
        cells: Cells::Text(TextCells {
            source,
            buffer: parsed.values,
            fields: parsed.fields,
            rows: parsed.rows,
            blank,
        }),
        max_field_count,
        delimiter,
        path,
    }
}

impl Document {
    /// The tokenized cells, absent for a sheet held column by column.
    ///
    /// The one thing a columnar sheet genuinely cannot answer: it has no bytes
    /// of its own, so nothing that splices source can run against it.
    pub const fn text(&self) -> Option<&TextCells> {
        match &self.cells {
            Cells::Text(text) => Some(text),
            Cells::Columns(_) => None,
        }
    }

    pub const fn columns(&self) -> Option<&ColumnCells> {
        match &self.cells {
            Cells::Columns(columns) => Some(columns),
            Cells::Text(_) => None,
        }
    }

    /// The bytes a CSV save writes, empty for a sheet that never had any.
    pub fn source(&self) -> &[u8] {
        self.text().map_or(&[], |text| text.source.as_slice())
    }

    /// What the file takes on disk.
    ///
    /// Measured from the file rather than from the cells, because for a Parquet
    /// sheet the two are different numbers and the one worth reporting is the
    /// file. The old answer showed a gigabyte of synthesised text for a ninety
    /// megabyte file.
    pub const fn byte_size(&self) -> usize {
        match &self.cells {
            Cells::Text(text) => text.source.len(),
            Cells::Columns(columns) => columns.file_bytes,
        }
    }

    pub const fn row_count(&self) -> usize {
        match &self.cells {
            Cells::Text(text) => text.rows.len(),
            Cells::Columns(columns) => columns.total_rows,
        }
    }

    pub fn field_count(&self, row: usize) -> usize {
        match &self.cells {
            Cells::Text(text) => {
                text.rows.get(row).map_or(0, |span| widen(span.field_count))
            }
            Cells::Columns(columns) => {
                if row < columns.total_rows { columns.header.len() } else { 0 }
            }
        }
    }

    /// Returns an empty slice for out-of-range coordinates.
    ///
    /// Which is exactly what ragged rows need: a short row simply has empty
    /// cells to its right.
    pub fn cell(&self, row: usize, col: usize) -> &str {
        match &self.cells {
            Cells::Text(text) => text.cell(row, col),
            Cells::Columns(columns) => columns.cell(row, col),
        }
    }

    /// The byte range of `source` the cell was written as, quotes included.
    ///
    /// This is what a save copies through for every cell the reader did not
    /// touch, and the reason it is a range of `source` rather than text: the
    /// bytes go back exactly as they came, valid UTF-8 or not.
    pub fn cell_source(&self, row: usize, col: usize) -> Option<Range<usize>> {
        let field = self.text()?.field(row, col)?;
        let start = widen(field.source_offset);
        Some(start..start + widen(field.source_length))
    }

    /// Where a row ends in the source.
    ///
    /// Past its last cell and before the line terminator, which is where
    /// padding delimiters go. Absent for a row with no cells at all.
    pub fn row_source_end(&self, row: usize) -> Option<usize> {
        let span = self.text()?.rows.get(row)?;
        let last = span.field_count.checked_sub(1)?;
        self.cell_source(row, widen(last)).map(|range| range.end)
    }

    pub fn cell_quoted(&self, row: usize, col: usize) -> bool {
        self.text()
            .and_then(|text| text.field(row, col))
            .is_some_and(|field| field.quoted)
    }

    /// A Parquet row is never blank: every column has a value at every row, and
    /// a row past the end is what "blank" means for a coordinate nobody has.
    pub fn row_blank(&self, row: usize) -> bool {
        match &self.cells {
            Cells::Text(text) => text.blank.get(row).copied().unwrap_or(true),
            Cells::Columns(columns) => row >= columns.total_rows,
        }
    }

    /// 1-based physical line the row starts on.
    ///
    /// A columnar sheet has no physical lines, so a row is its own line, which
    /// is what the gutter shows and what an address means there.
    pub fn line(&self, row: usize) -> usize {
        match &self.cells {
            Cells::Text(text) => text.rows.get(row).map_or(0, |span| span.line as usize),
            Cells::Columns(columns) => {
                if row < columns.total_rows { row + 1 } else { 0 }
            }
        }
    }

    /// Count of cells in the row that are not empty.
    pub fn non_empty_count(&self, row: usize) -> usize {
        match &self.cells {
            Cells::Text(text) => text.rows.get(row).map_or(0, |span| {
                (0..span.field_count)
                    .filter(|index| {
                        text.fields
                            .get(widen(span.first_field + index))
                            .is_some_and(|field| field.length != 0)
                    })
                    .count()
            }),
            Cells::Columns(columns) => (0..columns.header.len())
                .filter(|&col| !columns.cell(row, col).is_empty())
                .count(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Document {
        parse_document(text.as_bytes().to_vec(), b',', "<test>".to_owned())
    }

    fn column_of(values: &[&str]) -> ColumnText {
        let mut text = String::new();
        let mut offsets = vec![0u32];
        for value in values {
            text.push_str(value);
            offsets.push(u32::try_from(text.len()).unwrap_or(u32::MAX));
        }
        ColumnText { text, offsets }
    }

    /// A columnar sheet built by hand, so the accessors can be pinned without a
    /// Parquet file behind them.
    fn columnar(
        header: &[&str],
        total_rows: usize,
        first_row: usize,
        columns: &[&[&str]],
    ) -> Document {
        Document {
            cells: Cells::Columns(ColumnCells {
                header: header.iter().map(|name| (*name).to_owned()).collect(),
                total_rows,
                file_bytes: 4096,
                window: RowWindow {
                    first_row,
                    columns: columns.iter().map(|values| column_of(values)).collect(),
                },
            }),
            max_field_count: header.len(),
            delimiter: b',',
            path: "<parquet>".to_owned(),
        }
    }

    #[test]
    fn a_columnar_sheet_reads_its_header_and_whatever_the_window_holds() {
        // Ten rows of payload under the header, of which the window holds
        // rows 4 and 5.
        let doc = columnar(&["name", "count"], 11, 4, &[&["d", "e"], &["4", "5"]]);

        assert_eq!(doc.row_count(), 11);
        assert_eq!(doc.field_count(0), 2);
        assert_eq!(doc.field_count(10), 2);
        assert_eq!(doc.field_count(11), 0);

        // The header is outside the window and always readable, because every
        // frame draws it.
        assert_eq!(doc.cell(0, 0), "name");
        assert_eq!(doc.cell(0, 1), "count");

        assert_eq!(doc.cell(4, 0), "d");
        assert_eq!(doc.cell(5, 1), "5");

        // A row the window does not hold reads empty, which is what an
        // out-of-range coordinate has always given.
        assert!(doc.cell(3, 0).is_empty());
        assert!(doc.cell(6, 0).is_empty());
        assert!(doc.cell(4, 9).is_empty());
    }

    #[test]
    fn a_window_says_which_rows_it_can_answer_for() {
        let window = RowWindow { first_row: 4, columns: vec![column_of(&["d", "e"])] };
        assert_eq!(window.row_count(), 2);
        assert_eq!(window.last_row(), 6);

        assert!(window.covers(4, 5));
        assert!(window.covers(5, 5));
        assert!(!window.covers(3, 5));
        assert!(!window.covers(4, 6));

        // Row 0 is the header and lives outside the window, so asking for it
        // alone is always answerable — including by a window holding nothing.
        assert!(window.covers(0, 0));
        assert!(RowWindow::default().covers(0, 0));
        assert!(!RowWindow::default().covers(0, 1));
    }

    #[test]
    fn a_columnar_sheet_reports_the_file_rather_than_the_text_it_would_come_to() {
        let doc = columnar(&["name"], 3, 1, &[&["a", "b"]]);
        assert_eq!(doc.byte_size(), 4096);

        // It has no bytes of its own, so nothing that splices source can run
        // against it and everything that would has to say so rather than
        // quietly rewrite the file as an empty one.
        assert!(doc.source().is_empty());
        assert_eq!(doc.cell_source(1, 0), None);
        assert_eq!(doc.row_source_end(1), None);
        assert!(!doc.cell_quoted(1, 0));
        assert!(doc.text().is_none());
        assert!(doc.columns().is_some());
    }

    #[test]
    fn a_columnar_row_is_its_own_line_and_is_never_blank() {
        let doc = columnar(&["name", "count"], 3, 1, &[&["a", ""], &["", ""]]);
        assert_eq!(doc.line(0), 1);
        assert_eq!(doc.line(2), 3);
        assert_eq!(doc.line(3), 0);

        // Every column has a value at every row, so a row of empty strings is
        // still a row. Only a row the sheet does not have is blank.
        assert!(!doc.row_blank(1));
        assert!(!doc.row_blank(2));
        assert!(doc.row_blank(3));

        assert_eq!(doc.non_empty_count(0), 2);
        assert_eq!(doc.non_empty_count(1), 1);
        assert_eq!(doc.non_empty_count(2), 0);
    }

    #[test]
    fn a_cell_may_mix_quoted_and_bare_runs() {
        // uProf writes headers this way, and a strict RFC 4180 reader mangles
        // them.
        let doc = parse("FUNCTION,\"CPU_TIME\" (seconds),Module\n");
        assert_eq!(doc.row_count(), 1);
        assert_eq!(doc.field_count(0), 3);
        assert_eq!(doc.cell(0, 0), "FUNCTION");
        assert_eq!(doc.cell(0, 1), "CPU_TIME (seconds)");
        assert_eq!(doc.cell(0, 2), "Module");
        assert!(doc.cell_quoted(0, 1));
        assert!(!doc.cell_quoted(0, 0));
    }

    #[test]
    fn doubled_quotes_collapse_to_one() {
        let doc = parse("\"a\"\"b\",plain\n");
        assert_eq!(doc.cell(0, 0), "a\"b");
        assert_eq!(doc.cell(0, 1), "plain");
    }

    #[test]
    fn delimiters_and_colons_inside_quotes_are_literal() {
        let doc = parse("\"scimark2 (PID:708524)\",25.67\n");
        assert_eq!(doc.field_count(0), 2);
        assert_eq!(doc.cell(0, 0), "scimark2 (PID:708524)");
        assert_eq!(doc.cell(0, 1), "25.67");
    }

    #[test]
    fn trailing_empty_cells_are_preserved() {
        let doc = parse("\"LU_factor\",,,,10.8200\n");
        assert_eq!(doc.field_count(0), 5);
        assert_eq!(doc.cell(0, 0), "LU_factor");
        assert!(doc.cell(0, 1).is_empty());
        assert!(doc.cell(0, 3).is_empty());
        assert_eq!(doc.cell(0, 4), "10.8200");
        assert_eq!(doc.non_empty_count(0), 2);
    }

    #[test]
    fn rows_keep_their_own_width() {
        let doc = parse("a,b,c\nd\ne,f\n");
        assert_eq!(doc.row_count(), 3);
        assert_eq!(doc.field_count(0), 3);
        assert_eq!(doc.field_count(1), 1);
        assert_eq!(doc.field_count(2), 2);
        assert_eq!(doc.max_field_count, 3);
        // Reading past the end of a short row yields an empty cell, not an
        // error.
        assert!(doc.cell(1, 2).is_empty());
    }

    #[test]
    fn a_quoted_newline_stays_inside_its_cell() {
        let doc = parse("a,\"line one\nline two\",c\nnext,row,here\n");
        assert_eq!(doc.row_count(), 2);
        assert_eq!(doc.cell(0, 1), "line one\nline two");
        assert_eq!(doc.line(0), 1);
        assert_eq!(doc.line(1), 3);
    }

    #[test]
    fn blank_lines_become_blank_rows() {
        let doc = parse("\nheader\n\nvalue\n");
        assert_eq!(doc.row_count(), 4);
        assert!(doc.row_blank(0));
        assert!(!doc.row_blank(1));
        assert!(doc.row_blank(2));
        assert_eq!(doc.line(1), 2);
    }

    #[test]
    fn crlf_line_endings() {
        let doc = parse("a,b\r\nc,d\r\n");
        assert_eq!(doc.row_count(), 2);
        assert_eq!(doc.cell(0, 1), "b");
        assert_eq!(doc.cell(1, 0), "c");
    }

    #[test]
    fn no_trailing_newline() {
        let doc = parse("a,b");
        assert_eq!(doc.row_count(), 1);
        assert_eq!(doc.cell(0, 1), "b");
    }

    #[test]
    fn a_trailing_newline_adds_no_phantom_row() {
        assert_eq!(parse("a\n").row_count(), 1);
    }

    #[test]
    fn empty_input() {
        assert_eq!(parse("").row_count(), 0);
    }

    #[test]
    fn unescaping_never_outgrows_the_buffer() {
        let doc = parse("\"aaa\",\"bbb\",\"ccc\"\n");
        assert_eq!(doc.cell(0, 0), "aaa");
        assert_eq!(doc.cell(0, 1), "bbb");
        assert_eq!(doc.cell(0, 2), "ccc");
    }

    #[test]
    fn invalid_utf8_is_repaired_for_reading_and_left_alone_for_writing() {
        let raw = b"caf\xe9,plain\n".to_vec();
        let doc = parse_document(raw.clone(), b',', "<test>".to_owned());
        assert_eq!(doc.cell(0, 0), "caf\u{fffd}");
        assert_eq!(doc.cell(0, 1), "plain");
        // The promise the repair must not break: the bytes a save copies
        // through are the ones that were read.
        assert_eq!(doc.source(), raw);
    }

    #[test]
    fn a_write_lands_the_bytes_on_disk_and_leaves_no_temp_behind() {
        let path = std::env::temp_dir().join("cells_write_test.csv");
        let path = path.to_string_lossy().into_owned();
        let _ = fs::remove_file(&path);

        let text = "a,\"b,c\"\r\nd,e";
        assert_eq!(write_file_bytes(&path, text.as_bytes()), Ok(()));
        assert!(!std::path::Path::new(&format!("{path}.cells-tmp")).exists());

        let written = read_file_bytes(&path).expect("the file was just written");
        assert_eq!(String::from_utf8_lossy(&written), text);

        let stamp = stat_file(&path).expect("the file exists");
        assert_eq!(usize::try_from(stamp.size), Ok(text.len()));

        // A file the reader could open keeps its own mode bits across the
        // rename.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = fs::Permissions::from_mode(0o600);
            fs::set_permissions(&path, mode).expect("chmod");
            assert_eq!(write_file_bytes(&path, text.as_bytes()), Ok(()));
            let after = fs::metadata(&path).expect("stat").permissions().mode() & 0o777;
            assert_eq!(after, 0o600);
        }

        let _ = fs::remove_file(&path);
        assert_eq!(stat_file(&path), None);
    }

    #[test]
    fn a_write_that_cannot_happen_says_so_rather_than_throwing() {
        let failed = write_file_bytes("/cells-no-such-directory/out.csv", b"a");
        assert!(failed.is_err());
    }
}
